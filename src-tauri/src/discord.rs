//! De Discord-bot: inloggen, servers/voicekanalen opsommen en de audio in een
//! voicekanaal afspelen via songbird (met DAVE-encryptie).

use std::sync::Arc;
use std::time::Duration;

use anyhow::{anyhow, Context as _, Result};
use parking_lot::Mutex;
use serde::Serialize;
use serenity::all::{
    Cache, ChannelId, ChannelType, Client, Context, EventHandler, GatewayIntents, Guild,
    GuildChannel, GuildId, Http, Ready, ShardManager, UnavailableGuild, VoiceState,
};
use serenity::async_trait;
use songbird::driver::Bitrate;
use songbird::input::Input;
use songbird::tracks::TrackHandle;
use songbird::{SerenityInit, Songbird};
use tokio::sync::oneshot;

/// Rechten die de bot nodig heeft: kanaal zien, verbinden, spreken.
const INVITE_PERMISSIONS: u64 = (1 << 10) | (1 << 20) | (1 << 21);

#[derive(Debug, Clone)]
pub enum BotEvent {
    /// Servers of kanalen zijn veranderd; de UI moet de lijst verversen.
    GuildsChanged,
    /// De bot is uit het voicekanaal gegooid of de verbinding is verbroken.
    CallEnded { guild_id: u64 },
    /// De gateway-verbinding is gestopt.
    Disconnected(String),
}

pub type EventSink = Arc<dyn Fn(BotEvent) + Send + Sync + 'static>;

#[derive(Debug, Clone, Serialize)]
pub struct BotInfo {
    pub name: String,
    pub id: String,
    pub invite_url: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct VoiceChannelInfo {
    pub id: String,
    pub name: String,
    pub bitrate_kbps: u32,
    pub members: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct GuildInfo {
    pub id: String,
    pub name: String,
    pub channels: Vec<VoiceChannelInfo>,
}

type ReadySender = Arc<Mutex<Option<oneshot::Sender<Result<(), String>>>>>;

struct Handler {
    events: EventSink,
    ready_tx: ReadySender,
}

#[async_trait]
impl EventHandler for Handler {
    async fn ready(&self, _ctx: Context, ready: Ready) {
        tracing::info!("ingelogd als {}", ready.user.name);
        if let Some(tx) = self.ready_tx.lock().take() {
            let _ = tx.send(Ok(()));
        }
    }

    async fn cache_ready(&self, _ctx: Context, _guilds: Vec<GuildId>) {
        (self.events)(BotEvent::GuildsChanged);
    }

    async fn guild_create(&self, _ctx: Context, _guild: Guild, _is_new: Option<bool>) {
        (self.events)(BotEvent::GuildsChanged);
    }

    async fn guild_delete(
        &self,
        _ctx: Context,
        _incomplete: UnavailableGuild,
        _full: Option<Guild>,
    ) {
        (self.events)(BotEvent::GuildsChanged);
    }

    async fn channel_create(&self, _ctx: Context, _channel: GuildChannel) {
        (self.events)(BotEvent::GuildsChanged);
    }

    async fn channel_update(&self, _ctx: Context, _old: Option<GuildChannel>, _new: GuildChannel) {
        (self.events)(BotEvent::GuildsChanged);
    }

    async fn channel_delete(
        &self,
        _ctx: Context,
        _channel: GuildChannel,
        _messages: Option<Vec<serenity::all::Message>>,
    ) {
        (self.events)(BotEvent::GuildsChanged);
    }

    async fn voice_state_update(&self, ctx: Context, _old: Option<VoiceState>, new: VoiceState) {
        if new.user_id == ctx.cache.current_user().id && new.channel_id.is_none() {
            if let Some(guild_id) = new.guild_id {
                (self.events)(BotEvent::CallEnded {
                    guild_id: guild_id.get(),
                });
            }
        }
        (self.events)(BotEvent::GuildsChanged);
    }
}

pub struct Bot {
    pub info: BotInfo,
    cache: Arc<Cache>,
    songbird: Arc<Songbird>,
    shard_manager: Arc<ShardManager>,
    task: tokio::task::JoinHandle<()>,
}

impl Bot {
    pub async fn connect(token: &str, events: EventSink) -> Result<Bot> {
        let token = token.trim();
        if token.is_empty() {
            return Err(anyhow!("vul eerst een bot-token in"));
        }

        // Eerst het token controleren: dat geeft een duidelijkere foutmelding.
        let http = Http::new(token);
        let me = http.get_current_user().await.map_err(|_| {
            anyhow!(
                "Discord accepteert dit token niet. Kopieer het opnieuw uit het Developer Portal."
            )
        })?;
        let app_id = http
            .get_current_application_info()
            .await
            .map(|a| a.id.get())
            .unwrap_or(me.id.get());

        let songbird = Songbird::serenity();
        let (ready_tx, ready_rx) = oneshot::channel();
        let ready_tx = Arc::new(Mutex::new(Some(ready_tx)));

        let intents = GatewayIntents::GUILDS | GatewayIntents::GUILD_VOICE_STATES;
        let mut client = Client::builder(token, intents)
            .event_handler(Handler {
                events: events.clone(),
                ready_tx: ready_tx.clone(),
            })
            .register_songbird_with(songbird.clone())
            .await
            .context("kan de Discord-client niet maken")?;

        let cache = client.cache.clone();
        let shard_manager = client.shard_manager.clone();

        let task = tokio::spawn(async move {
            let result = client.start().await;
            let msg = match result {
                Ok(()) => "verbinding met Discord gesloten".to_string(),
                Err(e) => format!("verbinding met Discord verbroken: {e}"),
            };
            if let Some(tx) = ready_tx.lock().take() {
                let _ = tx.send(Err(msg.clone()));
            }
            events(BotEvent::Disconnected(msg));
        });

        match tokio::time::timeout(Duration::from_secs(30), ready_rx).await {
            Ok(Ok(Ok(()))) => {}
            Ok(Ok(Err(e))) => {
                task.abort();
                return Err(anyhow!(e));
            }
            Ok(Err(_)) | Err(_) => {
                shard_manager.shutdown_all().await;
                task.abort();
                return Err(anyhow!("Discord reageerde niet binnen 30 seconden"));
            }
        }

        Ok(Bot {
            info: BotInfo {
                name: me.name.clone(),
                id: me.id.get().to_string(),
                invite_url: format!(
                    "https://discord.com/oauth2/authorize?client_id={app_id}&scope=bot&permissions={INVITE_PERMISSIONS}"
                ),
            },
            cache,
            songbird,
            shard_manager,
            task,
        })
    }

    pub fn guilds(&self) -> Vec<GuildInfo> {
        let mut out: Vec<GuildInfo> = self
            .cache
            .guilds()
            .into_iter()
            .filter_map(|id| {
                let guild = self.cache.guild(id)?;
                let mut channels: Vec<(u16, VoiceChannelInfo)> = guild
                    .channels
                    .values()
                    .filter(|c| c.kind == ChannelType::Voice)
                    .map(|c| {
                        let members = guild
                            .voice_states
                            .values()
                            .filter(|v| v.channel_id == Some(c.id))
                            .count();
                        (
                            c.position,
                            VoiceChannelInfo {
                                id: c.id.get().to_string(),
                                name: c.name.clone(),
                                bitrate_kbps: c.bitrate.unwrap_or(64_000) / 1000,
                                members,
                            },
                        )
                    })
                    .collect();
                channels.sort_by_key(|(pos, _)| *pos);
                Some(GuildInfo {
                    id: id.get().to_string(),
                    name: guild.name.clone(),
                    channels: channels.into_iter().map(|(_, c)| c).collect(),
                })
            })
            .collect();
        out.sort_by_key(|g| g.name.to_lowercase());
        out
    }

    /// Bitrate van een voicekanaal in kbps, als we het kennen.
    pub fn channel_bitrate(&self, guild_id: u64, channel_id: u64) -> Option<u32> {
        let guild = self.cache.guild(GuildId::new(guild_id))?;
        let channel = guild.channels.get(&ChannelId::new(channel_id))?;
        channel.bitrate.map(|b| b / 1000)
    }

    pub async fn join(&self, guild_id: u64, channel_id: u64) -> Result<()> {
        let guild = GuildId::new(guild_id);
        let call = match self.songbird.join(guild, ChannelId::new(channel_id)).await {
            Ok(call) => call,
            Err(e) => {
                let _ = self.songbird.remove(guild).await;
                return Err(anyhow!(
                    "kan niet verbinden met het voicekanaal ({e}). Heeft de bot de rechten 'Verbinden' en 'Spreken'?"
                ));
            }
        };
        let mut call = call.lock().await;
        if let Err(e) = call.deafen(true).await {
            tracing::warn!("kon mezelf niet doof zetten: {e}");
        }
        Ok(())
    }

    /// Speel `input` af in het gesprek van deze server (vervangt wat er speelde).
    pub async fn play(
        &self,
        guild_id: u64,
        input: Input,
        bitrate_kbps: u32,
    ) -> Result<TrackHandle> {
        let call = self
            .songbird
            .get(GuildId::new(guild_id))
            .ok_or_else(|| anyhow!("de bot zit niet in een voicekanaal"))?;
        let mut call = call.lock().await;
        call.set_bitrate(Bitrate::Bits(bitrate_kbps as i32 * 1000));
        Ok(call.play_only_input(input))
    }

    pub async fn set_bitrate(&self, guild_id: u64, bitrate_kbps: u32) {
        if let Some(call) = self.songbird.get(GuildId::new(guild_id)) {
            call.lock()
                .await
                .set_bitrate(Bitrate::Bits(bitrate_kbps as i32 * 1000));
        }
    }

    pub async fn leave(&self, guild_id: u64) {
        let guild = GuildId::new(guild_id);
        if let Some(call) = self.songbird.get(guild) {
            call.lock().await.stop();
        }
        if let Err(e) = self.songbird.remove(guild).await {
            tracing::debug!("verlaten: {e}");
        }
    }

    pub async fn shutdown(self) {
        for guild in self.cache.guilds() {
            if self.songbird.get(guild).is_some() {
                let _ = self.songbird.remove(guild).await;
            }
        }
        self.shard_manager.shutdown_all().await;
        self.task.abort();
    }
}
