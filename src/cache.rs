#[cfg(feature = "simd-json")]
use halfbrown::hashmap;
use serde::Serialize;
#[cfg(not(feature = "simd-json"))]
use serde_json::{to_string, to_value, Value as OwnedValue};
#[cfg(feature = "simd-json")]
use simd_json::{serde::to_owned_value, to_string, OwnedValue};
use twilight_cache_inmemory::{InMemoryCache, InMemoryCacheStats};
use twilight_model::{
    channel::{message::Sticker, StageInstance},
    gateway::{
        event::Event,
        payload::incoming::{GuildCreate, GuildDelete},
        presence::{Presence, UserOrId},
        OpCode,
    },
    guild::{scheduled_event::GuildScheduledEvent, Emoji, Guild, Member, Role},
    id::{
        marker::{GuildMarker, UserMarker},
        Id,
    },
    voice::VoiceState,
};

use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Mutex},
};

use crate::{channel_cache::ChannelCache, model::JsonObject};

#[derive(Serialize)]
pub struct Payload<T> {
    pub d: T,
    pub op: OpCode,
    pub t: &'static str,
    pub s: usize,
}

pub struct Guilds {
    cache: Arc<InMemoryCache>,
    channels: ChannelCache,
    /// Per-guild serialized `GUILD_CREATE` `d` object (without channels/threads),
    /// cached across client IDENTIFYs and invalidated when a shell-contributing
    /// cache resource changes.
    shells: Mutex<HashMap<u64, Box<str>>>,
}

impl Guilds {
    pub fn new(cache: Arc<InMemoryCache>, wants_channels: bool) -> Self {
        Self {
            cache,
            channels: ChannelCache::new(wants_channels),
            shells: Mutex::new(HashMap::new()),
        }
    }

    fn drop_shell(&self, guild_id: u64) {
        self.shells.lock().unwrap().remove(&guild_id);
    }

    fn clear_shells(&self) {
        self.shells.lock().unwrap().clear();
    }

    pub fn update(&self, event: Event) {
        match &event {
            Event::ChannelCreate(ev) => self.channels.cache_channel(&ev.0),
            Event::ChannelUpdate(ev) => self.channels.cache_channel(&ev.0),
            Event::ChannelDelete(ev) => self.channels.delete_channel(ev.0.id.get()),
            Event::ThreadCreate(ev) => self.channels.cache_channel(&ev.0),
            Event::ThreadUpdate(ev) => self.channels.cache_channel(&ev.0),
            Event::ThreadDelete(ev) => self.channels.delete_channel(ev.id.get()),
            Event::ThreadListSync(ev) => {
                self.channels
                    .thread_list_sync(ev.guild_id.get(), &ev.threads);
            }
            Event::GuildCreate(ev) => match ev.as_ref() {
                GuildCreate::Available(guild) => {
                    self.channels.cache_guild_channels(
                        guild.id.get(),
                        &guild.channels,
                        &guild.threads,
                    );
                    self.drop_shell(guild.id.get());
                }
                GuildCreate::Unavailable(unavailable) => {
                    self.channels.delete_guild_channels(unavailable.id.get());
                    self.drop_shell(unavailable.id.get());
                }
            },
            Event::GuildDelete(ev) => {
                self.channels.delete_guild_channels(ev.id.get());
                self.drop_shell(ev.id.get());
            }
            Event::UnavailableGuild(ev) => {
                self.channels.delete_guild_channels(ev.id.get());
                self.drop_shell(ev.id.get());
            }
            Event::GuildUpdate(ev) => self.drop_shell(ev.0.id.get()),
            Event::RoleCreate(ev) => self.drop_shell(ev.guild_id.get()),
            Event::RoleUpdate(ev) => self.drop_shell(ev.guild_id.get()),
            Event::RoleDelete(ev) => self.drop_shell(ev.guild_id.get()),
            Event::MemberAdd(ev) => self.drop_shell(ev.guild_id.get()),
            Event::MemberUpdate(ev) => self.drop_shell(ev.guild_id.get()),
            Event::MemberRemove(ev) => self.drop_shell(ev.guild_id.get()),
            Event::MemberChunk(ev) => self.drop_shell(ev.guild_id.get()),
            Event::GuildEmojisUpdate(ev) => self.drop_shell(ev.guild_id.get()),
            Event::GuildStickersUpdate(ev) => self.drop_shell(ev.guild_id.get()),
            Event::StageInstanceCreate(ev) => self.drop_shell(ev.0.guild_id.get()),
            Event::StageInstanceDelete(ev) => self.drop_shell(ev.0.guild_id.get()),
            Event::StageInstanceUpdate(ev) => self.drop_shell(ev.0.guild_id.get()),
            Event::GuildScheduledEventCreate(ev) => self.drop_shell(ev.0.guild_id.get()),
            Event::GuildScheduledEventDelete(ev) => self.drop_shell(ev.0.guild_id.get()),
            Event::GuildScheduledEventUpdate(ev) => self.drop_shell(ev.0.guild_id.get()),
            Event::VoiceStateUpdate(ev) => {
                if let Some(guild_id) = ev.0.guild_id {
                    self.drop_shell(guild_id.get());
                }
            }
            Event::PresenceUpdate(ev) => self.drop_shell(ev.0.guild_id.get()),
            // Mutates the shared user object embedded in cached members.
            Event::UserUpdate(_) => self.clear_shells(),
            // A new session starts fresh; GUILD_CREATE events repopulate.
            Event::Ready(_) => {
                self.channels.clear();
                self.clear_shells();
            }
            _ => {}
        }

        self.cache.update(event);
    }

    #[allow(clippy::missing_const_for_fn)]
    pub fn stats(&self) -> InMemoryCacheStats<'_> {
        self.cache.stats()
    }

    /// Needs the `voice_states` cache resource.
    pub fn has_voice_state(&self, guild_id: u64, user_id: u64) -> bool {
        let (Some(guild_id), Some(user_id)) = (Id::new_checked(guild_id), Id::new_checked(user_id))
        else {
            return false;
        };
        self.cache.voice_state(user_id, guild_id).is_some()
    }

    pub fn resolve_guild_id_for_channel(&self, channel_id: u64) -> Option<u64> {
        self.channels.resolve_guild_id(channel_id)
    }

    pub fn channel_count(&self) -> usize {
        self.channels.len()
    }

    pub fn thread_channel_count(&self) -> usize {
        self.channels.thread_len()
    }

    pub fn channel_bytes(&self) -> usize {
        self.channels.bytes()
    }

    pub fn shell_bytes(&self) -> usize {
        let shells = self.shells.lock().unwrap();
        shells.values().map(|shell| shell.len()).sum()
    }

    /// Get a READY payload for the client.
    ///
    /// If `authorized_guilds` is Some, only those guilds are included in the READY.
    /// If `authorized_guilds` is None, all guilds are included (original behavior).
    pub fn get_ready_payload(
        &self,
        mut ready: JsonObject,
        sequence: &mut usize,
        authorized_guilds: Option<&HashSet<u64>>,
    ) -> Payload<JsonObject> {
        *sequence += 1;

        let guild_id_to_json = |guild_id: Id<GuildMarker>| {
            #[cfg(feature = "simd-json")]
            {
                OwnedValue::Object(Box::new(hashmap! {
                    String::from("id") => guild_id.to_string().into(),
                    String::from("unavailable") => true.into(),
                }))
            }
            #[cfg(not(feature = "simd-json"))]
            {
                serde_json::json!({
                    "id": guild_id.to_string(),
                    "unavailable": true
                })
            }
        };

        // Helper to check if guild is authorized
        let is_authorized = |guild_id: Id<GuildMarker>| -> bool {
            match authorized_guilds {
                Some(guilds) => guilds.contains(&guild_id.get()),
                None => true, // No filter, all guilds authorized
            }
        };

        let guilds: Vec<_> = self
            .cache
            .iter()
            .guilds()
            .filter_map(|guild| {
                if !is_authorized(guild.id()) {
                    return None;
                }
                if guild.unavailable() == Some(true) {
                    // Will be part of unavailable_guilds iterator
                    None
                } else {
                    Some(guild_id_to_json(guild.id()))
                }
            })
            .chain(
                self.cache
                    .iter()
                    .unavailable_guilds()
                    .filter(|guild_id| is_authorized(*guild_id))
                    .map(guild_id_to_json),
            )
            .collect();

        ready.insert(String::from("guilds"), OwnedValue::Array(guilds.into()));

        Payload {
            d: ready,
            op: OpCode::Dispatch,
            t: "READY",
            s: *sequence,
        }
    }

    fn presences_in_guild(&self, guild_id: Id<GuildMarker>) -> Vec<Presence> {
        self.cache
            .guild_presences(guild_id)
            .map(|reference| {
                reference
                    .iter()
                    .filter_map(|user_id| {
                        let presence = self.cache.presence(guild_id, *user_id)?;

                        Some(Presence {
                            activities: presence.activities().to_vec(),
                            client_status: presence.client_status().clone(),
                            guild_id: presence.guild_id(),
                            status: presence.status(),
                            user: UserOrId::UserId {
                                id: presence.user_id(),
                            },
                        })
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    fn emojis_in_guild(&self, guild_id: Id<GuildMarker>) -> Vec<Emoji> {
        self.cache
            .guild_emojis(guild_id)
            .map(|reference| {
                reference
                    .iter()
                    .filter_map(|emoji_id| {
                        let emoji = self.cache.emoji(*emoji_id)?;

                        Some(Emoji {
                            animated: emoji.animated(),
                            available: emoji.available(),
                            id: emoji.id(),
                            managed: emoji.managed(),
                            name: emoji.name().to_string(),
                            require_colons: emoji.require_colons(),
                            roles: emoji.roles().to_vec(),
                            user: emoji.user_id().and_then(|id| {
                                self.cache.user(id).map(|user| user.value().clone())
                            }),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    fn member(&self, guild_id: Id<GuildMarker>, user_id: Id<UserMarker>) -> Option<Member> {
        let member = self.cache.member(guild_id, user_id)?;

        Some(Member {
            avatar: member.avatar(),
            avatar_decoration_data: None,
            banner: None,
            communication_disabled_until: member.communication_disabled_until(),
            deaf: member.deaf().unwrap_or_default(),
            flags: member.flags(),
            joined_at: member.joined_at(),
            mute: member.mute().unwrap_or_default(),
            nick: member.nick().map(ToString::to_string),
            pending: member.pending(),
            premium_since: member.premium_since(),
            roles: member.roles().to_vec(),
            user: self.cache.user(member.user_id())?.value().clone(),
        })
    }

    fn members_in_guild(&self, guild_id: Id<GuildMarker>) -> Vec<Member> {
        self.cache
            .guild_members(guild_id)
            .map(|reference| {
                reference
                    .iter()
                    .filter_map(|user_id| self.member(guild_id, *user_id))
                    .collect()
            })
            .unwrap_or_default()
    }

    fn roles_in_guild(&self, guild_id: Id<GuildMarker>) -> Vec<Role> {
        self.cache
            .guild_roles(guild_id)
            .map(|reference| {
                reference
                    .iter()
                    .filter_map(|role_id| {
                        Some(self.cache.role(*role_id)?.value().resource().clone())
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    fn scheduled_events_in_guild(&self, guild_id: Id<GuildMarker>) -> Vec<GuildScheduledEvent> {
        self.cache
            .scheduled_events(guild_id)
            .map(|reference| {
                reference
                    .iter()
                    .filter_map(|event_id| {
                        Some(
                            self.cache
                                .scheduled_event(*event_id)?
                                .value()
                                .resource()
                                .clone(),
                        )
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    fn stage_instances_in_guild(&self, guild_id: Id<GuildMarker>) -> Vec<StageInstance> {
        self.cache
            .guild_stage_instances(guild_id)
            .map(|reference| {
                reference
                    .iter()
                    .filter_map(|stage_id| {
                        Some(
                            self.cache
                                .stage_instance(*stage_id)?
                                .value()
                                .resource()
                                .clone(),
                        )
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    fn stickers_in_guild(&self, guild_id: Id<GuildMarker>) -> Vec<Sticker> {
        self.cache
            .guild_stickers(guild_id)
            .map(|reference| {
                reference
                    .iter()
                    .filter_map(|sticker_id| {
                        let sticker = self.cache.sticker(*sticker_id)?;

                        Some(Sticker {
                            available: sticker.available(),
                            description: Some(sticker.description().to_string()),
                            format_type: sticker.format_type(),
                            guild_id: Some(sticker.guild_id()),
                            id: sticker.id(),
                            kind: sticker.kind(),
                            name: sticker.name().to_string(),
                            pack_id: sticker.pack_id(),
                            sort_value: sticker.sort_value(),
                            tags: sticker.tags().to_string(),
                            user: sticker.user_id().and_then(|id| {
                                self.cache.user(id).map(|user| user.value().clone())
                            }),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    fn voice_states_in_guild(&self, guild_id: Id<GuildMarker>) -> Vec<VoiceState> {
        self.cache
            .guild_voice_states(guild_id)
            .map(|reference| {
                reference
                    .iter()
                    .filter_map(|user_id| {
                        let voice_state = self.cache.voice_state(*user_id, guild_id)?;

                        Some(VoiceState {
                            channel_id: Some(voice_state.channel_id()),
                            deaf: voice_state.deaf(),
                            guild_id: Some(voice_state.guild_id()),
                            member: self.member(guild_id, *user_id),
                            mute: voice_state.mute(),
                            self_deaf: voice_state.self_deaf(),
                            self_mute: voice_state.self_mute(),
                            self_stream: voice_state.self_stream(),
                            self_video: voice_state.self_video(),
                            session_id: voice_state.session_id().to_string(),
                            suppress: voice_state.suppress(),
                            user_id: voice_state.user_id(),
                            request_to_speak_timestamp: voice_state.request_to_speak_timestamp(),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Get `GUILD_CREATE`/`GUILD_DELETE` payloads for the client.
    ///
    /// If `authorized_guilds` is Some, only those guilds are included.
    /// If `authorized_guilds` is None, all guilds are included (original behavior).
    #[allow(clippy::too_many_lines)]
    pub fn get_guild_payloads<'a>(
        &'a self,
        sequence: &'a mut usize,
        authorized_guilds: Option<&'a HashSet<u64>>,
    ) -> impl Iterator<Item = String> + 'a {
        self.cache
            .iter()
            .guilds()
            .filter(move |guild| {
                match authorized_guilds {
                    Some(guilds) => guilds.contains(&guild.id().get()),
                    None => true, // No filter, all guilds authorized
                }
            })
            .map(move |guild| {
                *sequence += 1;

                if guild.unavailable() == Some(true) {
                    to_string(&Payload {
                        d: GuildDelete {
                            id: guild.id(),
                            unavailable: Some(true),
                        },
                        op: OpCode::Dispatch,
                        t: "GUILD_DELETE",
                        s: *sequence,
                    })
                    .unwrap()
                } else {
                    let guild_id = guild.id().get();
                    // Fast path: reuse the cached serialized guild shell. Build
                    // the envelope while holding the guard so the shell is not
                    // copied.
                    let cached = {
                        let shells = self.shells.lock().unwrap();
                        shells.get(&guild_id).map(|shell| {
                            format!(
                                "{{\"d\":{shell},\"op\":0,\"t\":\"GUILD_CREATE\",\"s\":{}}}",
                                *sequence
                            )
                        })
                    };

                    let mut payload = if let Some(payload) = cached {
                        payload
                    } else {
                        let presences = self.presences_in_guild(guild.id());
                        let emojis = self.emojis_in_guild(guild.id());
                        let members = self.members_in_guild(guild.id());
                        let roles = self.roles_in_guild(guild.id());
                        let scheduled_events = self.scheduled_events_in_guild(guild.id());
                        let stage_instances = self.stage_instances_in_guild(guild.id());
                        let stickers = self.stickers_in_guild(guild.id());
                        let voice_states = self.voice_states_in_guild(guild.id());

                        let new_guild = Guild {
                            afk_channel_id: guild.afk_channel_id(),
                            afk_timeout: guild.afk_timeout(),
                            application_id: guild.application_id(),
                            approximate_member_count: None, // Only present in with_counts HTTP endpoint
                            banner: guild.banner().map(ToOwned::to_owned),
                            approximate_presence_count: None, // Only present in with_counts HTTP endpoint
                            // Spliced in from the raw cached channel JSON below.
                            channels: Vec::new(),
                            default_message_notifications: guild.default_message_notifications(),
                            description: guild.description().map(ToString::to_string),
                            discovery_splash: guild.discovery_splash().map(ToOwned::to_owned),
                            emojis,
                            explicit_content_filter: guild.explicit_content_filter(),
                            features: guild.features().cloned().collect(),
                            guild_scheduled_events: scheduled_events,
                            icon: guild.icon().map(ToOwned::to_owned),
                            id: guild.id(),
                            joined_at: guild.joined_at(),
                            large: guild.large(),
                            max_members: guild.max_members(),
                            max_presences: guild.max_presences(),
                            max_stage_video_channel_users: guild.max_stage_video_channel_users(),
                            max_video_channel_users: guild.max_video_channel_users(),
                            member_count: guild.member_count(),
                            members,
                            mfa_level: guild.mfa_level(),
                            name: guild.name().to_string(),
                            nsfw_level: guild.nsfw_level(),
                            owner_id: guild.owner_id(),
                            owner: guild.owner(),
                            permissions: guild.permissions(),
                            public_updates_channel_id: guild.public_updates_channel_id(),
                            preferred_locale: guild.preferred_locale().to_string(),
                            premium_progress_bar_enabled: guild.premium_progress_bar_enabled(),
                            premium_subscription_count: guild.premium_subscription_count(),
                            premium_tier: guild.premium_tier(),
                            presences,
                            roles,
                            rules_channel_id: guild.rules_channel_id(),
                            safety_alerts_channel_id: guild.safety_alerts_channel_id(),
                            splash: guild.splash().map(ToOwned::to_owned),
                            stage_instances,
                            stickers,
                            system_channel_flags: guild.system_channel_flags(),
                            system_channel_id: guild.system_channel_id(),
                            // Spliced in from the raw cached channel JSON below.
                            threads: Vec::new(),
                            unavailable: Some(false),
                            vanity_url_code: guild.vanity_url_code().map(ToString::to_string),
                            verification_level: guild.verification_level(),
                            voice_states,
                            widget_channel_id: guild.widget_channel_id(),
                            widget_enabled: guild.widget_enabled(),
                        };

                        let mut guild_value = {
                            #[cfg(not(feature = "simd-json"))]
                            {
                                to_value(&new_guild).unwrap()
                            }
                            #[cfg(feature = "simd-json")]
                            {
                                to_owned_value(&new_guild).unwrap()
                            }
                        };
                        if let OwnedValue::Object(ref mut object) = guild_value {
                            if !object.contains_key("guild_scheduled_events") {
                                let empty_events = {
                                    #[cfg(not(feature = "simd-json"))]
                                    {
                                        to_value(Vec::<GuildScheduledEvent>::new()).unwrap()
                                    }
                                    #[cfg(feature = "simd-json")]
                                    {
                                        to_owned_value(Vec::<GuildScheduledEvent>::new()).unwrap()
                                    }
                                };
                                object.insert(String::from("guild_scheduled_events"), empty_events);
                            }
                        }

                        let shell = to_string(&guild_value).unwrap();
                        let payload = format!(
                            "{{\"d\":{shell},\"op\":0,\"t\":\"GUILD_CREATE\",\"s\":{}}}",
                            *sequence
                        );
                        self.shells
                            .lock()
                            .unwrap()
                            .insert(guild_id, shell.into_boxed_str());
                        payload
                    };

                    // Channels and threads are already serialized JSON, so splice
                    // them into the empty arrays instead of re-parsing/generating.
                    // The replacement target is unambiguous: quotes inside JSON
                    // strings are escaped, so this exact sequence can only be the
                    // real field.
                    let channels = self.channels.json_array_for_guild(guild_id, false);
                    if channels != "[]" {
                        payload = payload.replacen(
                            "\"channels\":[]",
                            &format!("\"channels\":{channels}"),
                            1,
                        );
                    }
                    let threads = self.channels.json_array_for_guild(guild_id, true);
                    if threads != "[]" {
                        payload = payload.replacen(
                            "\"threads\":[]",
                            &format!("\"threads\":{threads}"),
                            1,
                        );
                    }

                    payload
                }
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use twilight_cache_inmemory::ResourceType;
    use twilight_model::{
        channel::Channel,
        gateway::payload::incoming::{
            ChannelCreate, ChannelDelete, ChannelUpdate, GuildUpdate, RoleUpdate, ThreadDelete,
            UnavailableGuild,
        },
        guild::{Guild, PartialGuild, Role},
        id::Id,
    };

    #[cfg(feature = "simd-json")]
    fn parse_json<T: serde::de::DeserializeOwned>(json: &str) -> T {
        let mut bytes = json.as_bytes().to_vec();
        simd_json::serde::from_slice(&mut bytes).unwrap()
    }

    #[cfg(not(feature = "simd-json"))]
    fn parse_json<T: serde::de::DeserializeOwned>(json: &str) -> T {
        serde_json::from_str(json).unwrap()
    }

    fn guilds_with_channels() -> Guilds {
        let cache = InMemoryCache::builder()
            .resource_types(ResourceType::GUILD | ResourceType::USER_CURRENT | ResourceType::ROLE)
            .message_cache_size(0)
            .build();
        Guilds::new(Arc::new(cache), true)
    }

    fn guild_payloads(guilds: &Guilds) -> Vec<String> {
        let mut sequence = 0;
        guilds.get_guild_payloads(&mut sequence, None).collect()
    }

    fn guild_fixture() -> Guild {
        parse_json(
            r#"{
                "id": "100",
                "name": "guild",
                "afk_timeout": 300,
                "default_message_notifications": 0,
                "explicit_content_filter": 0,
                "features": [],
                "mfa_level": 0,
                "owner_id": "200",
                "preferred_locale": "en-US",
                "roles": [],
                "system_channel_flags": 0,
                "premium_progress_bar_enabled": false,
                "verification_level": 0,
                "nsfw_level": 0,
                "channels": [
                    {"id": "1", "type": 0, "name": "general", "topic": "\"channels\":[] and \"threads\":[]"},
                    {"id": "2", "type": 2, "name": "voice"}
                ],
                "threads": [
                    {"id": "3", "type": 11, "name": "thread"}
                ]
            }"#,
        )
    }

    fn channel_fixture(id: &str, guild_id: &str, name: &str) -> Channel {
        parse_json(&format!(
            r#"{{"id": "{id}", "type": 0, "guild_id": "{guild_id}", "name": "{name}"}}"#
        ))
    }

    #[derive(serde::Deserialize)]
    struct GuildFrame {
        d: GuildFrameData,
    }

    #[derive(serde::Deserialize)]
    struct GuildFrameData {
        name: String,
        channels: Vec<FrameChannel>,
        threads: Vec<FrameChannel>,
        roles: Vec<FrameRole>,
    }

    #[derive(serde::Deserialize)]
    struct FrameRole {
        name: String,
    }

    #[derive(serde::Deserialize)]
    struct FrameChannel {
        id: String,
        name: Option<String>,
        topic: Option<String>,
    }

    #[test]
    fn guild_create_payload_splices_cached_channels_and_threads() {
        let guilds = guilds_with_channels();
        guilds.update(Event::GuildCreate(Box::new(GuildCreate::Available(
            guild_fixture(),
        ))));

        assert_eq!(guilds.resolve_guild_id_for_channel(1), Some(100));
        assert_eq!(guilds.resolve_guild_id_for_channel(2), Some(100));
        assert_eq!(guilds.resolve_guild_id_for_channel(3), Some(100));
        assert_eq!(guilds.resolve_guild_id_for_channel(99), None);
        assert_eq!(guilds.channel_count(), 3);
        assert_eq!(guilds.thread_channel_count(), 1);
        assert!(guilds.channel_bytes() > 0);

        let mut sequence = 0;
        let payloads: Vec<String> = guilds.get_guild_payloads(&mut sequence, None).collect();
        assert_eq!(payloads.len(), 1);

        let frame: GuildFrame = parse_json(&payloads[0]);
        let mut channel_ids: Vec<&str> = frame.d.channels.iter().map(|c| c.id.as_str()).collect();
        channel_ids.sort_unstable();
        assert_eq!(channel_ids, ["1", "2"]);
        let general = frame.d.channels.iter().find(|c| c.id == "1").unwrap();
        assert_eq!(general.name.as_deref(), Some("general"));
        assert_eq!(
            general.topic.as_deref(),
            Some("\"channels\":[] and \"threads\":[]")
        );
        let mut thread_ids: Vec<&str> = frame.d.threads.iter().map(|c| c.id.as_str()).collect();
        thread_ids.sort_unstable();
        assert_eq!(thread_ids, ["3"]);
        assert_eq!(frame.d.threads[0].name.as_deref(), Some("thread"));
    }

    #[test]
    fn channel_events_and_guild_delete_update_channel_cache() {
        let guilds = guilds_with_channels();
        guilds.update(Event::GuildCreate(Box::new(GuildCreate::Available(
            guild_fixture(),
        ))));

        let created = channel_fixture("4", "100", "new-channel");
        guilds.update(Event::ChannelCreate(Box::new(ChannelCreate(
            created.clone(),
        ))));
        assert_eq!(guilds.resolve_guild_id_for_channel(4), Some(100));

        let updated = channel_fixture("4", "100", "updated-channel");
        guilds.update(Event::ChannelUpdate(Box::new(ChannelUpdate(updated))));

        let mut sequence = 0;
        let payloads: Vec<String> = guilds.get_guild_payloads(&mut sequence, None).collect();
        let frame: GuildFrame = parse_json(&payloads[0]);
        assert_eq!(
            frame
                .d
                .channels
                .iter()
                .find(|c| c.id == "4")
                .and_then(|c| c.name.as_deref()),
            Some("updated-channel")
        );

        guilds.update(Event::ChannelDelete(Box::new(ChannelDelete(created))));
        assert_eq!(guilds.resolve_guild_id_for_channel(4), None);

        guilds.update(Event::ThreadDelete(ThreadDelete {
            guild_id: Id::new(100),
            id: Id::new(3),
            kind: twilight_model::channel::ChannelType::PublicThread,
            parent_id: Id::new(1),
        }));
        assert_eq!(guilds.resolve_guild_id_for_channel(3), None);
        assert_eq!(guilds.thread_channel_count(), 0);

        guilds.update(Event::GuildDelete(GuildDelete {
            id: Id::new(100),
            unavailable: None,
        }));
        assert_eq!(guilds.channel_count(), 0);
        assert_eq!(guilds.channel_bytes(), 0);
        assert_eq!(guilds.resolve_guild_id_for_channel(1), None);
    }

    fn role_fixture(id: &str, name: &str) -> Role {
        parse_json(&format!(
            r#"{{"id": "{id}", "name": "{name}", "permissions": "0", "position": 1, "color": 0, "hoist": false, "managed": false, "mentionable": false, "flags": 0}}"#
        ))
    }

    fn partial_guild_fixture(name: &str) -> PartialGuild {
        parse_json(&format!(
            r#"{{
                "id": "100",
                "name": "{name}",
                "afk_timeout": 300,
                "default_message_notifications": 0,
                "emojis": [],
                "explicit_content_filter": 0,
                "features": [],
                "mfa_level": 0,
                "nsfw_level": 0,
                "owner_id": "200",
                "preferred_locale": "en-US",
                "premium_progress_bar_enabled": false,
                "premium_tier": 0,
                "roles": [],
                "system_channel_flags": 0,
                "verification_level": 0
            }}"#
        ))
    }

    #[test]
    fn consecutive_identifies_produce_identical_payloads() {
        let guilds = guilds_with_channels();
        guilds.update(Event::GuildCreate(Box::new(GuildCreate::Available(
            guild_fixture(),
        ))));

        let first = guild_payloads(&guilds);
        let second = guild_payloads(&guilds);
        assert_eq!(first, second);
    }

    #[test]
    fn shell_is_reused_and_invalidated_by_role_events() {
        let guilds = guilds_with_channels();
        guilds.update(Event::GuildCreate(Box::new(GuildCreate::Available(
            guild_fixture(),
        ))));

        // First identify builds and caches the shell.
        let payload = guild_payloads(&guilds);
        let frame: GuildFrame = parse_json(&payload[0]);
        assert!(frame.d.roles.is_empty());
        assert!(guilds.shells.lock().unwrap().contains_key(&100));

        let role = role_fixture("300", "new-role");
        // Bypass Guilds::update: the twilight cache changes but the shell is not
        // invalidated.
        guilds.cache.update(Event::RoleUpdate(RoleUpdate {
            guild_id: Id::new(100),
            role: role.clone(),
        }));

        // Second identify reuses the stale shell (proves no recompute).
        let payload = guild_payloads(&guilds);
        let frame: GuildFrame = parse_json(&payload[0]);
        assert!(frame.d.roles.is_empty());

        // Routing the event through Guilds::update invalidates the shell.
        guilds.update(Event::RoleUpdate(RoleUpdate {
            guild_id: Id::new(100),
            role,
        }));
        assert!(!guilds.shells.lock().unwrap().contains_key(&100));

        let payload = guild_payloads(&guilds);
        let frame: GuildFrame = parse_json(&payload[0]);
        assert_eq!(frame.d.roles.len(), 1);
        assert_eq!(frame.d.roles[0].name, "new-role");
        assert!(guilds.shells.lock().unwrap().contains_key(&100));
    }

    #[test]
    fn shell_is_reused_and_invalidated_by_guild_updates() {
        let guilds = guilds_with_channels();
        guilds.update(Event::GuildCreate(Box::new(GuildCreate::Available(
            guild_fixture(),
        ))));

        let payload = guild_payloads(&guilds);
        let frame: GuildFrame = parse_json(&payload[0]);
        assert_eq!(frame.d.name, "guild");

        // Direct cache mutation without invalidation leaves the cached shell.
        guilds.cache.update(Event::GuildUpdate(Box::new(GuildUpdate(
            partial_guild_fixture("renamed-guild"),
        ))));
        let payload = guild_payloads(&guilds);
        let frame: GuildFrame = parse_json(&payload[0]);
        assert_eq!(frame.d.name, "guild");

        // Going through Guilds::update drops the shell so it rebuilds.
        guilds.update(Event::GuildUpdate(Box::new(GuildUpdate(
            partial_guild_fixture("renamed-guild"),
        ))));
        assert!(!guilds.shells.lock().unwrap().contains_key(&100));
        let payload = guild_payloads(&guilds);
        let frame: GuildFrame = parse_json(&payload[0]);
        assert_eq!(frame.d.name, "renamed-guild");
    }

    #[test]
    fn shell_is_dropped_on_guild_lifecycle_and_user_update() {
        let guilds = guilds_with_channels();
        guilds.update(Event::GuildCreate(Box::new(GuildCreate::Available(
            guild_fixture(),
        ))));
        let _ = guild_payloads(&guilds);
        assert!(guilds.shells.lock().unwrap().contains_key(&100));

        // A fresh GUILD_CREATE drops the shell so replayed data is rebuilt.
        guilds.update(Event::GuildCreate(Box::new(GuildCreate::Available(
            guild_fixture(),
        ))));
        assert!(!guilds.shells.lock().unwrap().contains_key(&100));

        // UserUpdate clears every shell.
        let _ = guild_payloads(&guilds);
        assert!(guilds.shells.lock().unwrap().contains_key(&100));
        guilds.update(Event::UserUpdate(parse_json(
            r#"{"id": "200", "username": "bot", "discriminator": "0000", "avatar": null, "mfa_enabled": false}"#,
        )));
        assert!(guilds.shells.lock().unwrap().is_empty());

        // GuildDelete drops the shell and purges channels.
        let _ = guild_payloads(&guilds);
        assert!(guilds.shells.lock().unwrap().contains_key(&100));
        guilds.update(Event::GuildDelete(GuildDelete {
            id: Id::new(100),
            unavailable: None,
        }));
        assert!(!guilds.shells.lock().unwrap().contains_key(&100));

        // UnavailableGuild drops the shell as well.
        guilds.update(Event::GuildCreate(Box::new(GuildCreate::Available(
            guild_fixture(),
        ))));
        let _ = guild_payloads(&guilds);
        assert!(guilds.shells.lock().unwrap().contains_key(&100));
        guilds.update(Event::UnavailableGuild(UnavailableGuild {
            id: Id::new(100),
        }));
        assert!(!guilds.shells.lock().unwrap().contains_key(&100));
    }
}
