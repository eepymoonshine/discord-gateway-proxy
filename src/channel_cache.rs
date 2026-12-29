use std::{
    collections::{HashMap, HashSet},
    sync::{Mutex, MutexGuard},
};

use tracing::warn;
use twilight_model::{
    channel::{Channel, ChannelType},
    id::Id,
};

#[cfg(not(feature = "simd-json"))]
use serde_json::to_string;
#[cfg(feature = "simd-json")]
use simd_json::serde::to_string;

/// A cached channel stored as the JSON Discord sent us instead of the
/// 1224-byte `twilight_model::channel::Channel` struct with its heap strings.
struct CachedChannel {
    guild_id: u64,
    kind: ChannelType,
    json: Box<str>,
}

#[derive(Default)]
struct Inner {
    channels: HashMap<u64, CachedChannel>,
    guild_channels: HashMap<u64, HashSet<u64>>,
    thread_channels: usize,
    bytes: usize,
}

impl Inner {
    fn insert(&mut self, id: u64, guild_id: u64, kind: ChannelType, json: Box<str>) {
        if let Some(previous) = self.channels.get(&id) {
            self.bytes -= previous.json.len();
            if previous.kind.is_thread() {
                self.thread_channels -= 1;
            }
            if previous.guild_id != guild_id {
                let orphaned = if let Some(ids) = self.guild_channels.get_mut(&previous.guild_id) {
                    ids.remove(&id);
                    ids.is_empty()
                } else {
                    false
                };
                if orphaned {
                    self.guild_channels.remove(&previous.guild_id);
                }
            }
        }

        self.bytes += json.len();
        if kind.is_thread() {
            self.thread_channels += 1;
        }
        self.channels.insert(
            id,
            CachedChannel {
                guild_id,
                kind,
                json,
            },
        );
        self.guild_channels.entry(guild_id).or_default().insert(id);
    }

    fn remove(&mut self, id: u64) {
        let Some(channel) = self.channels.remove(&id) else {
            return;
        };
        self.bytes -= channel.json.len();
        if channel.kind.is_thread() {
            self.thread_channels -= 1;
        }
        let orphaned = if let Some(ids) = self.guild_channels.get_mut(&channel.guild_id) {
            ids.remove(&id);
            ids.is_empty()
        } else {
            false
        };
        if orphaned {
            self.guild_channels.remove(&channel.guild_id);
        }
    }

    fn delete_guild_channels(&mut self, guild_id: u64) {
        let Some(ids) = self.guild_channels.remove(&guild_id) else {
            return;
        };
        for id in ids {
            let Some(channel) = self.channels.remove(&id) else {
                continue;
            };
            self.bytes -= channel.json.len();
            if channel.kind.is_thread() {
                self.thread_channels -= 1;
            }
        }
    }
}

/// Compact per-shard channel store.
///
/// Stores each channel as its serialized gateway JSON plus its guild and kind,
/// which is all the proxy needs: channel -> guild resolution and splicing
/// channel/thread objects into replayed `GUILD_CREATE` payloads.
pub struct ChannelCache {
    inner: Mutex<Inner>,
    wants_channels: bool,
}

impl ChannelCache {
    pub fn new(wants_channels: bool) -> Self {
        Self {
            inner: Mutex::new(Inner::default()),
            wants_channels,
        }
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap()
    }

    fn serialize(channel: &Channel) -> Option<Box<str>> {
        match to_string(channel) {
            Ok(json) => Some(json.into_boxed_str()),
            Err(err) => {
                warn!(
                    "Failed to serialize channel {} for cache: {err}",
                    channel.id
                );
                None
            }
        }
    }

    /// Store a channel received from an event. Channels without a guild
    /// (DMs, group DMs) are skipped: nothing can ever resolve them to a guild.
    pub fn cache_channel(&self, channel: &Channel) {
        if !self.wants_channels {
            return;
        }
        let Some(guild_id) = channel.guild_id else {
            return;
        };
        let Some(json) = Self::serialize(channel) else {
            return;
        };
        self.lock()
            .insert(channel.id.get(), guild_id.get(), channel.kind, json);
    }

    /// Replace a guild's cached channels with those embedded in `GUILD_CREATE`.
    /// Discord omits `guild_id` in those channel objects, so it is stamped like
    /// twilight's cache does.
    pub fn cache_guild_channels(&self, guild_id: u64, channels: &[Channel], threads: &[Channel]) {
        if !self.wants_channels {
            return;
        }
        let Some(guild_marker) = Id::new_checked(guild_id) else {
            return;
        };
        let mut inner = self.lock();
        inner.delete_guild_channels(guild_id);
        for channel in channels.iter().chain(threads.iter()) {
            let json = if channel.guild_id == Some(guild_marker) {
                Self::serialize(channel)
            } else {
                let mut stamped = channel.clone();
                stamped.guild_id = Some(guild_marker);
                Self::serialize(&stamped)
            };
            let Some(json) = json else {
                continue;
            };
            inner.insert(channel.id.get(), guild_id, channel.kind, json);
        }
    }

    /// Upsert threads from `THREAD_LIST_SYNC`.
    pub fn thread_list_sync(&self, guild_id: u64, threads: &[Channel]) {
        if !self.wants_channels {
            return;
        }
        let Some(guild_marker) = Id::new_checked(guild_id) else {
            return;
        };
        for thread in threads {
            let json = if thread.guild_id == Some(guild_marker) {
                Self::serialize(thread)
            } else {
                let mut stamped = thread.clone();
                stamped.guild_id = Some(guild_marker);
                Self::serialize(&stamped)
            };
            let Some(json) = json else {
                continue;
            };
            self.lock()
                .insert(thread.id.get(), guild_id, thread.kind, json);
        }
    }

    pub fn delete_channel(&self, channel_id: u64) {
        if !self.wants_channels {
            return;
        }
        self.lock().remove(channel_id);
    }

    pub fn delete_guild_channels(&self, guild_id: u64) {
        if !self.wants_channels {
            return;
        }
        self.lock().delete_guild_channels(guild_id);
    }

    pub fn clear(&self) {
        if !self.wants_channels {
            return;
        }
        let mut inner = self.lock();
        inner.channels.clear();
        inner.guild_channels.clear();
        inner.thread_channels = 0;
        inner.bytes = 0;
    }

    pub fn resolve_guild_id(&self, channel_id: u64) -> Option<u64> {
        let inner = self.lock();
        inner
            .channels
            .get(&channel_id)
            .map(|channel| channel.guild_id)
    }

    /// Build a JSON array of the guild's cached channels (`threads = false`) or
    /// threads (`threads = true`). Returns `"[]"` when there are none.
    pub fn json_array_for_guild(&self, guild_id: u64, threads: bool) -> String {
        let inner = self.lock();
        let Some(ids) = inner.guild_channels.get(&guild_id) else {
            return String::from("[]");
        };

        let mut out = String::new();
        out.push('[');
        let mut first = true;
        for id in ids {
            let Some(channel) = inner.channels.get(id) else {
                continue;
            };
            if channel.kind.is_thread() != threads {
                continue;
            }
            if !first {
                out.push(',');
            }
            first = false;
            out.push_str(&channel.json);
        }
        out.push(']');
        drop(inner);
        out
    }

    pub fn len(&self) -> usize {
        self.lock().channels.len()
    }

    pub fn thread_len(&self) -> usize {
        self.lock().thread_channels
    }

    pub fn bytes(&self) -> usize {
        self.lock().bytes
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn channel(id: u64, guild_id: Option<u64>, kind: ChannelType) -> Channel {
        Channel {
            application_id: None,
            applied_tags: None,
            available_tags: None,
            bitrate: None,
            default_auto_archive_duration: None,
            default_forum_layout: None,
            default_reaction_emoji: None,
            default_sort_order: None,
            default_thread_rate_limit_per_user: None,
            flags: None,
            guild_id: guild_id.and_then(Id::new_checked),
            icon: None,
            id: Id::new(id),
            invitable: None,
            kind,
            last_message_id: None,
            last_pin_timestamp: None,
            managed: None,
            member: None,
            member_count: None,
            message_count: None,
            name: Some(format!("channel-{id}")),
            newly_created: None,
            nsfw: None,
            owner_id: None,
            parent_id: None,
            permission_overwrites: None,
            position: None,
            rate_limit_per_user: None,
            recipients: None,
            rtc_region: None,
            thread_metadata: None,
            topic: None,
            user_limit: None,
            video_quality_mode: None,
        }
    }

    #[test]
    fn guild_create_channels_are_stamped_and_split_by_kind() {
        let cache = ChannelCache::new(true);
        let channels = vec![channel(1, None, ChannelType::GuildText)];
        let threads = vec![channel(2, None, ChannelType::PublicThread)];

        cache.cache_guild_channels(100, &channels, &threads);

        assert_eq!(cache.resolve_guild_id(1), Some(100));
        assert_eq!(cache.resolve_guild_id(2), Some(100));
        assert_eq!(cache.resolve_guild_id(3), None);
        assert_eq!(cache.len(), 2);
        assert_eq!(cache.thread_len(), 1);
        assert!(cache.bytes() > 0);

        let channels_json = cache.json_array_for_guild(100, false);
        assert!(channels_json.starts_with('['));
        assert!(channels_json.contains("\"id\":\"1\""));
        assert!(channels_json.contains("\"guild_id\":\"100\""));
        assert!(!channels_json.contains("\"id\":\"2\""));

        let threads_json = cache.json_array_for_guild(100, true);
        assert!(threads_json.contains("\"id\":\"2\""));
        assert!(threads_json.contains("\"guild_id\":\"100\""));
        assert!(!threads_json.contains("\"id\":\"1\""));

        assert_eq!(cache.json_array_for_guild(999, false), "[]");
        assert_eq!(cache.json_array_for_guild(999, true), "[]");
    }

    #[test]
    fn channel_events_upsert_and_delete() {
        let cache = ChannelCache::new(true);
        let mut value = channel(5, Some(100), ChannelType::GuildText);

        cache.cache_channel(&value);
        let first_bytes = cache.bytes();
        assert_eq!(cache.len(), 1);
        assert_eq!(cache.resolve_guild_id(5), Some(100));

        value.name = Some(String::from("renamed"));
        cache.cache_channel(&value);
        assert_eq!(cache.len(), 1);
        assert_ne!(cache.bytes(), 0);
        assert_ne!(cache.bytes(), first_bytes);
        assert!(cache
            .json_array_for_guild(100, false)
            .contains("\"name\":\"renamed\""));

        cache.delete_channel(5);
        assert_eq!(cache.len(), 0);
        assert_eq!(cache.thread_len(), 0);
        assert_eq!(cache.bytes(), 0);
        assert_eq!(cache.resolve_guild_id(5), None);
        assert_eq!(cache.json_array_for_guild(100, false), "[]");

        // Deleting an unknown channel is a no-op.
        cache.delete_channel(5);
    }

    #[test]
    fn guild_less_channels_are_not_stored() {
        let cache = ChannelCache::new(true);
        cache.cache_channel(&channel(7, None, ChannelType::Private));
        assert_eq!(cache.len(), 0);
        assert_eq!(cache.bytes(), 0);
        assert_eq!(cache.resolve_guild_id(7), None);
    }

    #[test]
    fn thread_list_sync_stamps_and_upserts_threads() {
        let cache = ChannelCache::new(true);
        let threads = vec![
            channel(10, None, ChannelType::PublicThread),
            channel(11, Some(100), ChannelType::PrivateThread),
        ];

        cache.thread_list_sync(100, &threads);
        assert_eq!(cache.len(), 2);
        assert_eq!(cache.thread_len(), 2);
        assert_eq!(cache.resolve_guild_id(10), Some(100));
        assert_eq!(cache.resolve_guild_id(11), Some(100));
        assert!(cache.json_array_for_guild(100, false) == "[]");

        cache.thread_list_sync(100, &threads[..1]);
        assert_eq!(cache.len(), 2);

        let mut updated = channel(10, None, ChannelType::PublicThread);
        updated.name = Some(String::from("new-name"));
        cache.thread_list_sync(100, &[updated]);
        assert!(cache
            .json_array_for_guild(100, true)
            .contains("\"name\":\"new-name\""));
    }

    #[test]
    fn guild_create_replaces_stale_and_guild_delete_purges() {
        let cache = ChannelCache::new(true);
        cache.cache_guild_channels(
            100,
            &[
                channel(1, None, ChannelType::GuildText),
                channel(2, None, ChannelType::GuildText),
            ],
            &[channel(3, None, ChannelType::PublicThread)],
        );
        assert_eq!(cache.len(), 3);
        assert_eq!(cache.thread_len(), 1);

        cache.cache_guild_channels(100, &[channel(1, None, ChannelType::GuildText)], &[]);
        assert_eq!(cache.len(), 1);
        assert_eq!(cache.thread_len(), 0);
        assert_eq!(cache.resolve_guild_id(2), None);
        assert_eq!(cache.resolve_guild_id(3), None);

        cache.cache_guild_channels(200, &[channel(4, None, ChannelType::GuildText)], &[]);
        cache.delete_guild_channels(100);
        assert_eq!(cache.resolve_guild_id(1), None);
        assert_eq!(cache.resolve_guild_id(4), Some(200));
        assert_eq!(cache.len(), 1);
        assert_eq!(cache.bytes(), cache.lock().channels[&4].json.len());

        cache.delete_guild_channels(999);
        assert_eq!(cache.len(), 1);
    }

    #[test]
    fn disabled_cache_stores_nothing() {
        let cache = ChannelCache::new(false);
        cache.cache_guild_channels(
            100,
            &[channel(1, None, ChannelType::GuildText)],
            &[channel(2, None, ChannelType::PublicThread)],
        );
        cache.cache_channel(&channel(3, Some(100), ChannelType::GuildText));
        cache.thread_list_sync(100, &[channel(4, None, ChannelType::PublicThread)]);

        assert_eq!(cache.len(), 0);
        assert_eq!(cache.thread_len(), 0);
        assert_eq!(cache.bytes(), 0);
        assert_eq!(cache.resolve_guild_id(1), None);
        assert_eq!(cache.json_array_for_guild(100, false), "[]");
    }

    #[test]
    fn clear_removes_everything() {
        let cache = ChannelCache::new(true);
        cache.cache_guild_channels(
            100,
            &[channel(1, None, ChannelType::GuildText)],
            &[channel(2, None, ChannelType::PublicThread)],
        );
        cache.clear();
        assert_eq!(cache.len(), 0);
        assert_eq!(cache.thread_len(), 0);
        assert_eq!(cache.bytes(), 0);
        assert_eq!(cache.resolve_guild_id(1), None);
        assert_eq!(cache.json_array_for_guild(100, false), "[]");
    }

    #[test]
    fn moving_a_channel_between_guilds_cleans_old_set() {
        let cache = ChannelCache::new(true);
        cache.cache_channel(&channel(1, Some(100), ChannelType::GuildText));
        cache.cache_channel(&channel(1, Some(200), ChannelType::GuildText));

        assert_eq!(cache.resolve_guild_id(1), Some(200));
        assert_eq!(cache.json_array_for_guild(100, false), "[]");
        assert!(cache
            .json_array_for_guild(200, false)
            .contains("\"id\":\"1\""));
        assert_eq!(cache.len(), 1);
        assert!(!cache.lock().guild_channels.contains_key(&100));
    }
}
