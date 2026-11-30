//! Audio-opname: apparaten opsommen, een ingang (of op Windows: systeemaudio
//! via WASAPI-loopback) opnemen en die als live bron aan songbird geven.
//!
//! De geluidskaart en Discord lopen elk op hun eigen klok. Daartussen zit een
//! kleine jitterbuffer: bij een tekort sturen we stilte en wachten we tot de
//! buffer weer gevuld is, bij een overschot gooien we het oudste stuk weg
//! zodat de vertraging niet blijft oplopen.

use std::collections::VecDeque;
use std::io::{self, Read, Seek, SeekFrom};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;

use anyhow::{anyhow, bail, Context, Result};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{FromSample, SampleFormat, SizedSample};
use daw_feed::Feed;
use parking_lot::Mutex;
use serde::Serialize;
use symphonia::core::io::MediaSource;

/// Uitvoer is altijd stereo.
const OUT_CHANNELS: usize = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum DeviceKind {
    /// Een gewone ingang (virtuele kabel, audio-interface, microfoon).
    Input,
    /// Een uitgang die we via loopback opnemen (alleen Windows/WASAPI).
    Loopback,
    /// De masterfeed van de DAW to Discord-VST3-plugin.
    Plugin,
}

/// Apparaat-ID van de plugin-feed.
pub const PLUGIN_ID: &str = "plugin:master";
/// Zo lang mag de plugin stil zijn voordat we hem als "niet actief" tonen.
const PLUGIN_TIMEOUT_MS: u64 = 500;

#[derive(Debug, Clone, Serialize)]
pub struct AudioDevice {
    pub id: String,
    pub name: String,
    pub kind: DeviceKind,
    pub channels: u16,
    pub sample_rate: u32,
    pub is_default: bool,
}

/// Een apparaat-ID zoals de UI hem kent: `in:<cpal-id>` of `loop:<cpal-id>`.
fn make_id(kind: DeviceKind, device: &cpal::Device) -> Option<String> {
    let id = device.id().ok()?.to_string();
    Some(match kind {
        DeviceKind::Input => format!("in:{id}"),
        DeviceKind::Loopback => format!("loop:{id}"),
        DeviceKind::Plugin => return None,
    })
}

fn device_name(device: &cpal::Device) -> String {
    device
        .description()
        .map(|d| d.name().to_string())
        .unwrap_or_else(|_| "Onbekend apparaat".into())
}

pub fn list_devices() -> Result<Vec<AudioDevice>> {
    let host = cpal::default_host();
    let mut out = vec![AudioDevice {
        id: PLUGIN_ID.into(),
        name: "Masterfeed van de VST3-plugin".into(),
        kind: DeviceKind::Plugin,
        channels: 2,
        sample_rate: Feed::open_default()
            .ok()
            .and_then(|f| f.sample_rate())
            .unwrap_or(48_000),
        is_default: false,
    }];

    let default_in = host
        .default_input_device()
        .and_then(|d| d.id().ok())
        .map(|id| id.to_string());

    for device in host
        .input_devices()
        .context("kan audio-ingangen niet opvragen")?
    {
        let Ok(cfg) = device.default_input_config() else {
            continue;
        };
        let Some(id) = make_id(DeviceKind::Input, &device) else {
            continue;
        };
        let is_default = device.id().ok().map(|i| i.to_string()) == default_in;
        out.push(AudioDevice {
            id,
            name: device_name(&device),
            kind: DeviceKind::Input,
            channels: cfg.channels(),
            sample_rate: cfg.sample_rate(),
            is_default,
        });
    }

    // Op Windows kan WASAPI een uitgang opnemen ("wat je hoort").
    #[cfg(windows)]
    if host.id() == cpal::HostId::Wasapi {
        let default_out = host
            .default_output_device()
            .and_then(|d| d.id().ok())
            .map(|id| id.to_string());
        if let Ok(outputs) = host.output_devices() {
            for device in outputs {
                let Ok(cfg) = device.default_output_config() else {
                    continue;
                };
                let Some(id) = make_id(DeviceKind::Loopback, &device) else {
                    continue;
                };
                let is_default = device.id().ok().map(|i| i.to_string()) == default_out;
                out.push(AudioDevice {
                    id,
                    name: device_name(&device),
                    kind: DeviceKind::Loopback,
                    channels: cfg.channels(),
                    sample_rate: cfg.sample_rate(),
                    is_default,
                });
            }
        }
    }

    Ok(out)
}

fn find_device(id: &str) -> Result<(cpal::Device, DeviceKind)> {
    let (kind, raw) = if let Some(rest) = id.strip_prefix("in:") {
        (DeviceKind::Input, rest)
    } else if let Some(rest) = id.strip_prefix("loop:") {
        (DeviceKind::Loopback, rest)
    } else {
        bail!("onbekend apparaat-ID: {id}");
    };
    let cpal_id: cpal::DeviceId = raw
        .parse()
        .map_err(|e| anyhow!("ongeldig apparaat-ID {raw}: {e:?}"))?;
    let device = cpal::default_host()
        .device_by_id(&cpal_id)
        .ok_or_else(|| anyhow!("audio-apparaat niet gevonden; is het losgekoppeld?"))?;
    Ok((device, kind))
}

// --------------------------------------------------------------------------
// Gedeelde buffer
// --------------------------------------------------------------------------

struct Buffer {
    samples: VecDeque<f32>,
    primed: bool,
}

pub struct Shared {
    buf: Mutex<Buffer>,
    /// Aantal samples (L+R samen) waarmee we beginnen na een tekort.
    target: usize,
    /// Boven dit aantal snoeien we terug naar `target`.
    max: usize,
    sample_rate: u32,
    /// Hoogste piek sinds de laatste keer uitlezen, als f32-bits (altijd >= 0).
    peak_bits: AtomicU32,
    /// Leest Discord mee? Zo niet, dan houden we de buffer stil kort.
    reader_attached: AtomicBool,
    pub underruns: AtomicU64,
    pub overruns: AtomicU64,
}

impl Shared {
    pub fn new(sample_rate: u32, buffer_ms: u32) -> Self {
        let per_ms = (sample_rate as usize * OUT_CHANNELS) / 1000;
        let frame = per_ms * 20;
        let target = (per_ms * buffer_ms.clamp(20, 1000) as usize).max(frame);
        Shared {
            buf: Mutex::new(Buffer {
                samples: VecDeque::with_capacity(target * 4),
                primed: false,
            }),
            target,
            max: target + (frame * 10).max(target * 2),
            sample_rate,
            peak_bits: AtomicU32::new(0),
            reader_attached: AtomicBool::new(false),
            underruns: AtomicU64::new(0),
            overruns: AtomicU64::new(0),
        }
    }

    pub fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    /// Voeg interleaved stereo-samples toe (vanuit de audiothread).
    pub fn push(&self, stereo: &[f32]) {
        let mut peak = 0f32;
        for s in stereo {
            peak = peak.max(s.abs());
        }
        if peak.is_finite() {
            // Voor niet-negatieve floats volgt de bitvolgorde de getalvolgorde.
            self.peak_bits.fetch_max(peak.to_bits(), Ordering::Relaxed);
        }

        let mut b = self.buf.lock();
        b.samples.extend(stereo.iter().copied());
        if b.samples.len() > self.max {
            let mut drop = b.samples.len() - self.target;
            drop -= drop % OUT_CHANNELS; // links/rechts niet verwisselen
            b.samples.drain(..drop);
            if self.reader_attached.load(Ordering::Relaxed) {
                self.overruns.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    /// Haal maximaal `want` samples op. `None` betekent: stuur stilte.
    fn take(&self, want: usize) -> Option<Vec<f32>> {
        let mut b = self.buf.lock();
        if !b.primed {
            if b.samples.len() < self.target {
                return None;
            }
            b.primed = true;
        }
        if b.samples.len() < OUT_CHANNELS {
            b.primed = false;
            self.underruns.fetch_add(1, Ordering::Relaxed);
            return None;
        }
        let mut n = want.min(b.samples.len());
        n -= n % OUT_CHANNELS;
        Some(b.samples.drain(..n).collect())
    }

    /// Hoogste piek sinds de vorige aanroep (0.0 ..= 1.0+).
    pub fn take_peak(&self) -> f32 {
        f32::from_bits(self.peak_bits.swap(0, Ordering::Relaxed))
    }

    pub fn buffered_ms(&self) -> u32 {
        let len = self.buf.lock().samples.len();
        (len * 1000 / (self.sample_rate as usize * OUT_CHANNELS)) as u32
    }

    fn reset(&self) {
        let mut b = self.buf.lock();
        b.samples.clear();
        b.primed = false;
        self.underruns.store(0, Ordering::Relaxed);
        self.overruns.store(0, Ordering::Relaxed);
    }
}

// --------------------------------------------------------------------------
// Live bron voor songbird
// --------------------------------------------------------------------------

/// Leest de gedeelde buffer als een eindeloze stroom f32-PCM (little endian).
/// Geeft nooit 0 bytes terug (dat zou "einde bestand" betekenen): bij een
/// tekort komt er stilte uit.
pub struct LiveSource {
    shared: Arc<Shared>,
    carry: Vec<u8>,
    carry_pos: usize,
}

impl LiveSource {
    pub fn new(shared: Arc<Shared>) -> Self {
        shared.reset();
        shared.reader_attached.store(true, Ordering::Relaxed);
        LiveSource {
            shared,
            carry: Vec::new(),
            carry_pos: 0,
        }
    }

    fn refill(&mut self, want_bytes: usize) {
        let frame = self.shared.sample_rate as usize / 50 * OUT_CHANNELS; // 20 ms
        let want = (want_bytes / 4).max(OUT_CHANNELS);
        let samples = self.shared.take(want).unwrap_or_else(|| vec![0.0; frame]);
        self.carry.clear();
        self.carry_pos = 0;
        self.carry.reserve(samples.len() * 4);
        for s in samples {
            self.carry.extend_from_slice(&s.to_le_bytes());
        }
    }
}

impl Drop for LiveSource {
    fn drop(&mut self) {
        self.shared.reader_attached.store(false, Ordering::Relaxed);
    }
}

impl Read for LiveSource {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        if self.carry_pos >= self.carry.len() {
            self.refill(buf.len());
        }
        let n = buf.len().min(self.carry.len() - self.carry_pos);
        buf[..n].copy_from_slice(&self.carry[self.carry_pos..self.carry_pos + n]);
        self.carry_pos += n;
        Ok(n)
    }
}

impl Seek for LiveSource {
    fn seek(&mut self, _pos: SeekFrom) -> io::Result<u64> {
        Err(io::ErrorKind::Unsupported.into())
    }
}

impl MediaSource for LiveSource {
    fn is_seekable(&self) -> bool {
        false
    }

    fn byte_len(&self) -> Option<u64> {
        None
    }
}

// --------------------------------------------------------------------------
// Opname
// --------------------------------------------------------------------------

enum Backend {
    Device(#[allow(dead_code)] cpal::Stream),
    Plugin(PluginReader),
}

pub struct Capture {
    _backend: Backend,
    pub shared: Arc<Shared>,
    pub device_name: String,
    pub device_channels: u16,
}

/// Toestand van de plugin-feed, voor de UI.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum SourceStatus {
    /// De plugin stuurt audio.
    PluginActive,
    /// Nog geen (recente) audio van de plugin.
    PluginWaiting,
}

/// Leest de gedeelde ringbuffer van de plugin in een eigen thread en zet de
/// audio in de jitterbuffer.
struct PluginReader {
    feed: Arc<Feed>,
    stop: Arc<AtomicBool>,
    /// Gezet als de DAW een andere samplerate gebruikt dan waarmee we startten.
    rate_changed: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl PluginReader {
    fn start(feed: Arc<Feed>, shared: Arc<Shared>) -> Result<PluginReader> {
        let stop = Arc::new(AtomicBool::new(false));
        let rate_changed = Arc::new(AtomicBool::new(false));
        let thread = {
            let (feed, stop, rate_changed) = (feed.clone(), stop.clone(), rate_changed.clone());
            std::thread::Builder::new()
                .name("plugin-feed".into())
                .spawn(move || {
                    let mut reader = feed.reader();
                    let mut buf = Vec::with_capacity(16_384);
                    while !stop.load(Ordering::Relaxed) {
                        buf.clear();
                        let stats = reader.read(&feed, &mut buf);
                        if stats.lost_frames > 0 {
                            shared.overruns.fetch_add(1, Ordering::Relaxed);
                        }
                        if !buf.is_empty() {
                            shared.push(&buf);
                        }
                        if feed
                            .sample_rate()
                            .is_some_and(|r| r != shared.sample_rate())
                        {
                            rate_changed.store(true, Ordering::Relaxed);
                        }
                        std::thread::sleep(std::time::Duration::from_millis(2));
                    }
                })
                .context("kan de leesthread niet starten")?
        };
        Ok(PluginReader {
            feed,
            stop,
            rate_changed,
            thread: Some(thread),
        })
    }
}

impl Drop for PluginReader {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

pub type ErrorCallback = Box<dyn FnMut(String) + Send + 'static>;

impl Capture {
    /// Start opname van `device_id`. `first_channel` is 1-gebaseerd: 1 neemt
    /// kanaal 1+2, 3 neemt kanaal 3+4, enz. Mono-apparaten gaan naar L en R.
    pub fn start(
        device_id: &str,
        first_channel: u16,
        buffer_ms: u32,
        on_error: ErrorCallback,
    ) -> Result<Capture> {
        if device_id == PLUGIN_ID {
            return Self::start_plugin(buffer_ms);
        }
        let (device, kind) = find_device(device_id)?;
        let name = device_name(&device);
        let supported = match kind {
            DeviceKind::Input => device.default_input_config(),
            DeviceKind::Loopback => device.default_output_config(),
            DeviceKind::Plugin => unreachable!("de plugin is hierboven al afgehandeld"),
        }
        .with_context(|| format!("kan instellingen van {name} niet lezen"))?;

        let channels = supported.channels();
        let first = first_channel.max(1) - 1;
        let (left, right) = if channels == 1 {
            (0usize, 0usize)
        } else if first + 1 < channels {
            (first as usize, first as usize + 1)
        } else {
            bail!(
                "{name} heeft {channels} kanalen; kanaal {} en {} bestaan niet",
                first + 1,
                first + 2
            );
        };

        let config = supported.config();
        let shared = Arc::new(Shared::new(config.sample_rate, buffer_ms));
        let ch = channels as usize;

        let stream = match supported.sample_format() {
            SampleFormat::F32 => build::<f32>(&device, &config, ch, left, right, &shared, on_error),
            SampleFormat::I16 => build::<i16>(&device, &config, ch, left, right, &shared, on_error),
            SampleFormat::I32 => build::<i32>(&device, &config, ch, left, right, &shared, on_error),
            SampleFormat::U16 => build::<u16>(&device, &config, ch, left, right, &shared, on_error),
            SampleFormat::F64 => build::<f64>(&device, &config, ch, left, right, &shared, on_error),
            other => bail!("sampleformaat {other} wordt niet ondersteund"),
        }
        .with_context(|| format!("kan {name} niet openen"))?;
        stream
            .play()
            .with_context(|| format!("kan {name} niet starten"))?;

        tracing::info!(
            "opname gestart: {name} ({kind:?}), {} Hz, {channels} kanalen, gebruikt {}+{}",
            config.sample_rate,
            left + 1,
            right + 1
        );

        Ok(Capture {
            _backend: Backend::Device(stream),
            shared,
            device_name: name,
            device_channels: channels,
        })
    }

    fn start_plugin(buffer_ms: u32) -> Result<Capture> {
        let path = daw_feed::default_path();
        let feed = Arc::new(
            Feed::open(&path)
                .with_context(|| format!("kan de plugin-feed ({}) niet openen", path.display()))?,
        );
        let rate = feed.sample_rate().unwrap_or(48_000);
        let shared = Arc::new(Shared::new(rate, buffer_ms));
        let reader = PluginReader::start(feed, shared.clone())?;
        tracing::info!("plugin-feed geopend: {} ({rate} Hz)", path.display());
        Ok(Capture {
            _backend: Backend::Plugin(reader),
            shared,
            device_name: "DAW-plugin (masterbus)".into(),
            device_channels: 2,
        })
    }

    /// Alleen voor de plugin: stuurt hij op dit moment audio?
    pub fn source_status(&self) -> Option<SourceStatus> {
        let Backend::Plugin(reader) = &self._backend else {
            return None;
        };
        let active = reader
            .feed
            .ms_since_write(daw_feed::now_ms())
            .is_some_and(|ms| ms < PLUGIN_TIMEOUT_MS);
        Some(if active {
            SourceStatus::PluginActive
        } else {
            SourceStatus::PluginWaiting
        })
    }

    /// De DAW draait inmiddels op een andere samplerate; opnieuw starten.
    pub fn needs_restart(&self) -> bool {
        matches!(&self._backend, Backend::Plugin(r) if r.rate_changed.load(Ordering::Relaxed))
    }
}

fn build<T>(
    device: &cpal::Device,
    config: &cpal::StreamConfig,
    channels: usize,
    left: usize,
    right: usize,
    shared: &Arc<Shared>,
    mut on_error: ErrorCallback,
) -> Result<cpal::Stream>
where
    T: SizedSample + Send + 'static,
    f32: FromSample<T>,
{
    let shared = shared.clone();
    let mut scratch: Vec<f32> = Vec::with_capacity(8192);
    let stream = device.build_input_stream::<T, _, _>(
        *config,
        move |data: &[T], _info| {
            scratch.clear();
            for frame in data.chunks_exact(channels) {
                scratch.push(frame[left].to_sample::<f32>());
                scratch.push(frame[right].to_sample::<f32>());
            }
            shared.push(&scratch);
        },
        move |err| on_error(err.to_string()),
        None,
    )?;
    Ok(stream)
}

// --------------------------------------------------------------------------
// Tests
// --------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    const RATE: u32 = 48_000;
    const FRAME: usize = 960 * 2; // 20 ms stereo

    fn tone(samples: usize, value: f32) -> Vec<f32> {
        vec![value; samples]
    }

    fn read_floats(src: &mut LiveSource, bytes: usize) -> Vec<f32> {
        let mut buf = vec![0u8; bytes];
        let mut filled = 0;
        while filled < bytes {
            let n = src.read(&mut buf[filled..]).unwrap();
            assert!(n > 0, "LiveSource mag nooit 0 bytes teruggeven");
            filled += n;
        }
        buf.chunks_exact(4)
            .map(|c| f32::from_le_bytes(c.try_into().unwrap()))
            .collect()
    }

    #[test]
    fn stilte_tot_de_buffer_gevuld_is() {
        let shared = Arc::new(Shared::new(RATE, 60));
        let mut src = LiveSource::new(shared.clone());
        shared.push(&tone(FRAME * 2, 0.5)); // 40 ms < 60 ms
        assert!(read_floats(&mut src, FRAME * 4).iter().all(|&s| s == 0.0));
        shared.push(&tone(FRAME, 0.5)); // nu 60 ms
        assert!(read_floats(&mut src, FRAME * 4).iter().all(|&s| s == 0.5));
    }

    #[test]
    fn tekort_geeft_stilte_en_telt_mee() {
        let shared = Arc::new(Shared::new(RATE, 20));
        let mut src = LiveSource::new(shared.clone());
        shared.push(&tone(FRAME, 0.25));
        assert!(read_floats(&mut src, FRAME * 4).iter().all(|&s| s == 0.25));
        assert!(read_floats(&mut src, FRAME * 4).iter().all(|&s| s == 0.0));
        assert_eq!(shared.underruns.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn overschot_wordt_teruggesnoeid() {
        let shared = Arc::new(Shared::new(RATE, 60));
        let _src = LiveSource::new(shared.clone());
        for _ in 0..200 {
            shared.push(&tone(FRAME, 0.1));
        }
        assert!(shared.buffered_ms() <= 60 + 20 * 11);
        assert!(shared.overruns.load(Ordering::Relaxed) > 0);
        assert_eq!(shared.buf.lock().samples.len() % 2, 0);
    }

    #[test]
    fn rare_leesgroottes_houden_samples_heel() {
        let shared = Arc::new(Shared::new(RATE, 20));
        let mut src = LiveSource::new(shared.clone());
        let data: Vec<f32> = (0..FRAME * 3).map(|i| i as f32 / 10_000.0).collect();
        shared.push(&data);
        // Lees in stukjes die geen veelvoud van 4 of 8 zijn.
        let mut bytes = Vec::new();
        let mut chunk = [0u8; 7];
        while bytes.len() < FRAME * 3 * 4 {
            let n = src.read(&mut chunk).unwrap();
            bytes.extend_from_slice(&chunk[..n]);
        }
        let floats: Vec<f32> = bytes[..FRAME * 3 * 4]
            .chunks_exact(4)
            .map(|c| f32::from_le_bytes(c.try_into().unwrap()))
            .collect();
        assert_eq!(floats, data);
    }

    #[test]
    fn piek_wordt_bijgehouden_en_gereset() {
        let shared = Shared::new(RATE, 60);
        shared.push(&[0.1, -0.7, 0.3, 0.2]);
        assert!((shared.take_peak() - 0.7).abs() < 1e-6);
        assert_eq!(shared.take_peak(), 0.0);
    }

    #[test]
    fn zonder_lezer_geen_overloop_meldingen() {
        let shared = Shared::new(RATE, 60);
        for _ in 0..200 {
            shared.push(&tone(FRAME, 0.1));
        }
        assert_eq!(shared.overruns.load(Ordering::Relaxed), 0);
        assert!(shared.buffered_ms() <= 60 + 20 * 11);
    }

    /// Controleert dat songbird's eigen raw-decoder onze stroom accepteert
    /// (header, formaat, sample rate) en de samples ongeschonden teruggeeft.
    #[tokio::test]
    async fn songbird_leest_de_live_bron() {
        use songbird::input::codecs::{get_codec_registry, get_probe};
        use songbird::input::{Input, RawAdapter};
        use symphonia::core::audio::{AudioBufferRef, Signal};

        let rate = 44_100; // ook een andere rate dan 48k moet werken
        let shared = Arc::new(Shared::new(rate, 20));
        let input: Input = RawAdapter::new(LiveSource::new(shared.clone()), rate, 2).into();
        let frame = rate as usize / 50 * 2;
        let data: Vec<f32> = (0..frame * 3)
            .map(|i| if i % 2 == 0 { 0.25 } else { -0.5 })
            .collect();
        shared.push(&data);

        let input = input
            .make_playable_async(get_codec_registry(), get_probe())
            .await
            .expect("songbird kan de bron niet openen");
        let Input::Live(mut live, _) = input else {
            panic!("verwacht een live bron")
        };
        let parsed = live.parsed_mut().expect("niet geparsed");
        let mut got = Vec::new();
        for _ in 0..3 {
            let packet = parsed.format.next_packet().unwrap();
            match parsed.decoder.decode(&packet).unwrap() {
                AudioBufferRef::F32(buf) => {
                    assert_eq!(buf.spec().rate, rate);
                    assert_eq!(buf.spec().channels.count(), 2);
                    for i in 0..buf.frames() {
                        got.push((buf.chan(0)[i], buf.chan(1)[i]));
                    }
                }
                _ => panic!("verwacht f32"),
            }
        }
        assert_eq!(got.len(), frame / 2 * 3);
        assert!(got.iter().all(|&(l, r)| l == 0.25 && r == -0.5));
        // Daarna: stilte in plaats van einde-van-de-stroom.
        let packet = parsed.format.next_packet().expect("mag niet eindigen");
        assert!(packet.buf().iter().all(|&b| b == 0));
    }

    /// Plugin -> gedeeld geheugen -> app -> songbird-bron, zoals in het echt.
    #[test]
    fn plugin_feed_komt_in_de_app_aan() {
        let path =
            std::env::temp_dir().join(format!("daw-feed-app-test-{}.bin", std::process::id()));
        let _ = std::fs::remove_file(&path);
        std::env::set_var("DAW_TO_DISCORD_FEED", &path);

        // "Plugin": eerst een blokje zodat de samplerate bekend is.
        let plugin = Feed::open(&path).unwrap();
        assert!(plugin.claim(42, daw_feed::now_ms()));
        plugin.write(&[0.0; 64], &[0.0; 64], 44_100, daw_feed::now_ms());

        let cap = Capture::start(PLUGIN_ID, 1, 20, Box::new(|e| panic!("{e}"))).unwrap();
        assert_eq!(cap.shared.sample_rate(), 44_100);
        assert_eq!(cap.source_status(), Some(SourceStatus::PluginActive));
        let mut src = LiveSource::new(cap.shared.clone());

        // 200 ms aan DAW-blokken van 10 ms.
        for _ in 0..20 {
            plugin.write(&[0.5; 441], &[-0.25; 441], 44_100, daw_feed::now_ms());
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
        let floats = read_floats(&mut src, 882 * 4 * 4);
        let pairs: Vec<(f32, f32)> = floats.chunks_exact(2).map(|c| (c[0], c[1])).collect();
        assert!(
            pairs.iter().all(|&p| p == (0.5, -0.25)),
            "verkeerde samples: {:?}",
            &pairs[..4]
        );
        assert!(!cap.needs_restart());

        // DAW schakelt naar 48 kHz: de app moet de bron opnieuw openen.
        plugin.write(&[0.0; 64], &[0.0; 64], 48_000, daw_feed::now_ms());
        std::thread::sleep(std::time::Duration::from_millis(20));
        assert!(cap.needs_restart());

        // Plugin weg: status wordt "wachten".
        plugin.release(42);
        std::thread::sleep(std::time::Duration::from_millis(PLUGIN_TIMEOUT_MS + 100));
        assert_eq!(cap.source_status(), Some(SourceStatus::PluginWaiting));

        drop(src);
        drop(cap);
        std::env::remove_var("DAW_TO_DISCORD_FEED");
        let _ = std::fs::remove_file(path);
    }

    /// Echte opname van het standaardapparaat: `cargo test -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn echte_opname_van_standaardapparaat() {
        let devices = list_devices().unwrap();
        for d in &devices {
            println!(
                "{:?} {} [{} ch, {} Hz] {}",
                d.kind, d.name, d.channels, d.sample_rate, d.id
            );
        }
        let dev = devices
            .iter()
            .find(|d| d.is_default)
            .or(devices.first())
            .expect("geen apparaat");
        let cap = Capture::start(&dev.id, 1, 60, Box::new(|e| panic!("{e}"))).unwrap();
        let mut src = LiveSource::new(cap.shared.clone());
        let mut peak = 0f32;
        let mut buf = vec![0u8; 3840 * 2];
        for _ in 0..50 {
            std::thread::sleep(std::time::Duration::from_millis(20));
            let n = src.read(&mut buf).unwrap();
            assert!(n > 0);
            peak = peak.max(cap.shared.take_peak());
        }
        println!(
            "piek {peak:.3}, buffer {} ms, haperingen {}",
            cap.shared.buffered_ms(),
            cap.shared.underruns.load(Ordering::Relaxed)
        );
        assert!(peak > 0.0, "geen signaal opgevangen");
    }
}
