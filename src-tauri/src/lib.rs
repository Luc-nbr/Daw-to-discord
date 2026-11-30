mod audio;
mod discord;

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use songbird::input::{Input, RawAdapter};
use songbird::tracks::TrackHandle;
use tauri::{AppHandle, Emitter, Manager, State};
use tauri_plugin_opener::OpenerExt;

use audio::{AudioDevice, Capture, LiveSource, SourceStatus};
use discord::{Bot, BotEvent, BotInfo, GuildInfo};

// --------------------------------------------------------------------------
// Instellingen
// --------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
struct Settings {
    token: String,
    device_id: Option<String>,
    first_channel: u16,
    bitrate_kbps: u32,
    buffer_ms: u32,
    volume: f32,
    guild_id: Option<String>,
    channel_id: Option<String>,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            token: String::new(),
            // Standaard: de masterfeed van de VST3-plugin.
            device_id: Some(audio::PLUGIN_ID.into()),
            first_channel: 1,
            bitrate_kbps: 128,
            buffer_ms: 60,
            volume: 1.0,
            guild_id: None,
            channel_id: None,
        }
    }
}

// --------------------------------------------------------------------------
// Toestand van de app
// --------------------------------------------------------------------------

struct ActiveCall {
    guild_id: u64,
    channel_id: u64,
    track: TrackHandle,
    bitrate_kbps: u32,
}

struct AppState {
    settings: Mutex<Settings>,
    settings_path: PathBuf,
    bot: tokio::sync::Mutex<Option<Bot>>,
    /// Verhoogd bij elke (her)verbinding, zodat late events van een oude bot genegeerd worden.
    bot_generation: AtomicU64,
    capture: Mutex<Option<Capture>>,
    call: Mutex<Option<ActiveCall>>,
}

impl AppState {
    fn save(&self) {
        let settings = self.settings.lock().clone();
        let result = (|| -> std::io::Result<()> {
            if let Some(dir) = self.settings_path.parent() {
                std::fs::create_dir_all(dir)?;
            }
            std::fs::write(&self.settings_path, serde_json::to_vec_pretty(&settings)?)
        })();
        if let Err(e) = result {
            tracing::warn!("instellingen opslaan mislukt: {e}");
        }
    }

    fn new_input(&self) -> Result<Input, String> {
        let capture = self.capture.lock();
        let capture = capture.as_ref().ok_or("kies eerst een audiobron")?;
        let shared = capture.shared.clone();
        let rate = shared.sample_rate();
        Ok(RawAdapter::new(LiveSource::new(shared), rate, 2).into())
    }
}

#[derive(Serialize, Clone)]
struct CaptureInfo {
    device_name: String,
    channels: u16,
    sample_rate: u32,
}

#[derive(Serialize, Clone)]
struct CallInfo {
    guild_id: String,
    channel_id: String,
    bitrate_kbps: u32,
}

#[derive(Serialize)]
struct Snapshot {
    settings: Settings,
    bot: Option<BotInfo>,
    capture: Option<CaptureInfo>,
    call: Option<CallInfo>,
}

#[derive(Serialize, Clone)]
struct Meter {
    peak: f32,
    buffered_ms: u32,
    underruns: u64,
    overruns: u64,
    streaming: bool,
    /// Alleen bij de plugin-bron: stuurt de plugin audio?
    source: Option<SourceStatus>,
}

#[derive(Serialize, Clone)]
struct UiEvent {
    kind: &'static str,
    message: Option<String>,
}

fn emit(app: &AppHandle, kind: &'static str, message: Option<String>) {
    let _ = app.emit("app-event", UiEvent { kind, message });
}

type CmdResult<T> = Result<T, String>;

fn err(e: impl std::fmt::Display) -> String {
    // anyhow's {:#} geeft de hele foutketen op één regel.
    format!("{e:#}")
}

fn capture_info(c: &Capture) -> CaptureInfo {
    CaptureInfo {
        device_name: c.device_name.clone(),
        channels: c.device_channels,
        sample_rate: c.shared.sample_rate(),
    }
}

fn call_info(c: &ActiveCall) -> CallInfo {
    CallInfo {
        guild_id: c.guild_id.to_string(),
        channel_id: c.channel_id.to_string(),
        bitrate_kbps: c.bitrate_kbps,
    }
}

fn parse_id(s: &str) -> CmdResult<u64> {
    s.parse().map_err(|_| format!("ongeldig ID: {s}"))
}

// --------------------------------------------------------------------------
// Commando's voor de UI
// --------------------------------------------------------------------------

#[tauri::command]
async fn get_state(state: State<'_, AppState>) -> CmdResult<Snapshot> {
    let bot = state.bot.lock().await.as_ref().map(|b| b.info.clone());
    Ok(Snapshot {
        settings: state.settings.lock().clone(),
        bot,
        capture: state.capture.lock().as_ref().map(capture_info),
        call: state.call.lock().as_ref().map(call_info),
    })
}

#[tauri::command]
fn list_devices() -> CmdResult<Vec<AudioDevice>> {
    audio::list_devices().map_err(err)
}

/// Kies (of herstart) de audiobron. Als er gestreamd wordt, schakelt de stream mee.
#[tauri::command]
async fn select_device(
    app: AppHandle,
    state: State<'_, AppState>,
    device_id: String,
    first_channel: u16,
) -> CmdResult<CaptureInfo> {
    open_source(&app, &state, device_id, first_channel).await
}

async fn open_source(
    app: &AppHandle,
    state: &State<'_, AppState>,
    device_id: String,
    first_channel: u16,
) -> CmdResult<CaptureInfo> {
    let buffer_ms = state.settings.lock().buffer_ms;
    let error_app = app.clone();
    let on_error = Box::new(move |msg: String| {
        tracing::error!("audiofout: {msg}");
        emit(&error_app, "audio-error", Some(msg));
    });

    // Eerst de oude opname sluiten: sommige drivers staan maar één opname tegelijk toe.
    state.capture.lock().take();
    let capture = Capture::start(&device_id, first_channel, buffer_ms, on_error).map_err(err)?;
    let info = capture_info(&capture);
    *state.capture.lock() = Some(capture);

    {
        let mut s = state.settings.lock();
        s.device_id = Some(device_id);
        s.first_channel = first_channel;
    }
    state.save();

    restart_track(state).await?;
    Ok(info)
}

/// Als we in een voicekanaal zitten: begin opnieuw met afspelen vanuit de huidige opname.
async fn restart_track(state: &State<'_, AppState>) -> CmdResult<()> {
    let Some((guild_id, bitrate)) = state
        .call
        .lock()
        .as_ref()
        .map(|c| (c.guild_id, c.bitrate_kbps))
    else {
        return Ok(());
    };
    let input = state.new_input()?;
    let volume = state.settings.lock().volume;
    let bot = state.bot.lock().await;
    let bot = bot.as_ref().ok_or("de bot is niet verbonden")?;
    let track = bot.play(guild_id, input, bitrate).await.map_err(err)?;
    let _ = track.set_volume(volume);
    if let Some(call) = state.call.lock().as_mut() {
        call.track = track;
    }
    Ok(())
}

#[tauri::command]
async fn connect_bot(
    app: AppHandle,
    state: State<'_, AppState>,
    token: String,
) -> CmdResult<BotInfo> {
    // Eerst de generatie ophogen, zodat events van de oude bot genegeerd worden.
    let generation = state.bot_generation.fetch_add(1, Ordering::SeqCst) + 1;
    let old = state.bot.lock().await.take();
    state.call.lock().take();
    if let Some(old) = old {
        old.shutdown().await;
    }

    let event_app = app.clone();
    let sink: discord::EventSink = Arc::new(move |event| {
        let app = event_app.clone();
        let state = app.state::<AppState>();
        if state.bot_generation.load(Ordering::SeqCst) != generation {
            return; // een oude verbinding
        }
        match event {
            BotEvent::GuildsChanged => emit(&app, "guilds-changed", None),
            BotEvent::CallEnded { guild_id } => {
                let mut call = state.call.lock();
                if call.as_ref().is_some_and(|c| c.guild_id == guild_id) {
                    call.take();
                    drop(call);
                    emit(
                        &app,
                        "call-ended",
                        Some("de bot is uit het voicekanaal gehaald".into()),
                    );
                }
            }
            BotEvent::Disconnected(msg) => {
                state.call.lock().take();
                let app2 = app.clone();
                tauri::async_runtime::spawn(async move {
                    let state = app2.state::<AppState>();
                    if state.bot_generation.load(Ordering::SeqCst) == generation {
                        state.bot.lock().await.take();
                    }
                });
                emit(&app, "bot-disconnected", Some(msg));
            }
        }
    });

    let bot = Bot::connect(&token, sink).await.map_err(err)?;
    let info = bot.info.clone();
    *state.bot.lock().await = Some(bot);
    state.settings.lock().token = token.trim().to_string();
    state.save();
    Ok(info)
}

#[tauri::command]
async fn disconnect_bot(state: State<'_, AppState>) -> CmdResult<()> {
    state.bot_generation.fetch_add(1, Ordering::SeqCst);
    state.call.lock().take();
    let bot = state.bot.lock().await.take();
    if let Some(bot) = bot {
        bot.shutdown().await;
    }
    Ok(())
}

#[tauri::command]
async fn list_guilds(state: State<'_, AppState>) -> CmdResult<Vec<GuildInfo>> {
    let bot = state.bot.lock().await;
    Ok(bot.as_ref().map(|b| b.guilds()).unwrap_or_default())
}

#[tauri::command]
async fn join_channel(
    state: State<'_, AppState>,
    guild_id: String,
    channel_id: String,
) -> CmdResult<CallInfo> {
    let guild = parse_id(&guild_id)?;
    let channel = parse_id(&channel_id)?;
    let input = state.new_input()?;
    let (wanted_kbps, volume) = {
        let s = state.settings.lock();
        (s.bitrate_kbps, s.volume)
    };

    let previous = state.call.lock().as_ref().map(|c| c.guild_id);
    let bot_guard = state.bot.lock().await;
    let bot = bot_guard.as_ref().ok_or("verbind eerst de bot")?;

    // Eén stream tegelijk: zit de bot in een andere server, dan eerst daar weg.
    if let Some(prev) = previous.filter(|&p| p != guild) {
        bot.leave(prev).await;
    }

    let channel_kbps = bot.channel_bitrate(guild, channel).unwrap_or(64);
    let kbps = wanted_kbps.min(channel_kbps).max(8);

    bot.join(guild, channel).await.map_err(err)?;
    let track = bot.play(guild, input, kbps).await.map_err(err)?;
    let _ = track.set_volume(volume);
    drop(bot_guard);

    let active = ActiveCall {
        guild_id: guild,
        channel_id: channel,
        track,
        bitrate_kbps: kbps,
    };
    let info = call_info(&active);
    *state.call.lock() = Some(active);
    {
        let mut s = state.settings.lock();
        s.guild_id = Some(guild_id);
        s.channel_id = Some(channel_id);
    }
    state.save();
    Ok(info)
}

#[tauri::command]
async fn leave_channel(state: State<'_, AppState>) -> CmdResult<()> {
    let call = state.call.lock().take();
    if let Some(call) = call {
        if let Some(bot) = state.bot.lock().await.as_ref() {
            bot.leave(call.guild_id).await;
        }
    }
    Ok(())
}

#[tauri::command]
fn set_volume(state: State<'_, AppState>, volume: f32) -> CmdResult<()> {
    let volume = volume.clamp(0.0, 2.0);
    if let Some(call) = state.call.lock().as_ref() {
        let _ = call.track.set_volume(volume);
    }
    state.settings.lock().volume = volume;
    state.save();
    Ok(())
}

#[tauri::command]
async fn set_bitrate(state: State<'_, AppState>, kbps: u32) -> CmdResult<Option<CallInfo>> {
    let kbps = kbps.clamp(8, 512);
    state.settings.lock().bitrate_kbps = kbps;
    state.save();

    let Some((guild, channel)) = state
        .call
        .lock()
        .as_ref()
        .map(|c| (c.guild_id, c.channel_id))
    else {
        return Ok(None);
    };
    let bot = state.bot.lock().await;
    let Some(bot) = bot.as_ref() else {
        return Ok(None);
    };
    let effective = kbps
        .min(bot.channel_bitrate(guild, channel).unwrap_or(64))
        .max(8);
    bot.set_bitrate(guild, effective).await;
    let mut call = state.call.lock();
    Ok(call.as_mut().map(|c| {
        c.bitrate_kbps = effective;
        call_info(c)
    }))
}

#[tauri::command]
async fn set_buffer(app: AppHandle, state: State<'_, AppState>, buffer_ms: u32) -> CmdResult<()> {
    state.settings.lock().buffer_ms = buffer_ms.clamp(20, 1000);
    state.save();
    let (device, first) = {
        let s = state.settings.lock();
        (s.device_id.clone(), s.first_channel)
    };
    let capturing = state.capture.lock().is_some();
    if let (Some(device), true) = (device, capturing) {
        open_source(&app, &state, device, first).await?;
    }
    Ok(())
}

#[tauri::command]
fn open_link(app: AppHandle, url: String) -> CmdResult<()> {
    // Alleen Discord-links openen.
    if !url.starts_with("https://discord.com/") {
        return Err("deze link mag niet geopend worden".into());
    }
    app.opener().open_url(url, None::<&str>).map_err(err)
}

// --------------------------------------------------------------------------
// Opstarten
// --------------------------------------------------------------------------

fn meter_loop(app: AppHandle) {
    tauri::async_runtime::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_millis(50));
        loop {
            tick.tick().await;
            let state = app.state::<AppState>();

            // De DAW draait op een andere samplerate: bron opnieuw openen.
            let restart = state
                .capture
                .lock()
                .as_ref()
                .is_some_and(|c| c.needs_restart());
            if restart {
                let (device, first) = {
                    let s = state.settings.lock();
                    (s.device_id.clone(), s.first_channel)
                };
                if let Some(device) = device {
                    tracing::info!("samplerate van de DAW gewijzigd, bron wordt opnieuw geopend");
                    if let Err(e) = open_source(&app, &state, device, first).await {
                        emit(&app, "audio-error", Some(e));
                    }
                }
            }

            let meter = state.capture.lock().as_ref().map(|c| Meter {
                peak: c.shared.take_peak(),
                buffered_ms: c.shared.buffered_ms(),
                underruns: c.shared.underruns.load(Ordering::Relaxed),
                overruns: c.shared.overruns.load(Ordering::Relaxed),
                streaming: false,
                source: c.source_status(),
            });
            if let Some(mut meter) = meter {
                meter.streaming = state.call.lock().is_some();
                let _ = app.emit("meter", meter);
            }
        }
    });
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "daw_to_discord_lib=info,songbird=warn,serenity=warn".into()),
        )
        .init();

    tauri::Builder::default()
        .plugin(tauri_plugin_opener::init())
        .setup(|app| {
            let dir = app.path().app_config_dir()?;
            let settings_path = dir.join("settings.json");
            let settings: Settings = std::fs::read(&settings_path)
                .ok()
                .and_then(|b| serde_json::from_slice(&b).ok())
                .unwrap_or_default();
            app.manage(AppState {
                settings: Mutex::new(settings),
                settings_path,
                bot: tokio::sync::Mutex::new(None),
                bot_generation: AtomicU64::new(0),
                capture: Mutex::new(None),
                call: Mutex::new(None),
            });
            meter_loop(app.handle().clone());
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            get_state,
            list_devices,
            select_device,
            connect_bot,
            disconnect_bot,
            list_guilds,
            join_channel,
            leave_channel,
            set_volume,
            set_bitrate,
            set_buffer,
            open_link,
        ])
        .run(tauri::generate_context!())
        .expect("fout bij het starten van DAW to Discord");
}
