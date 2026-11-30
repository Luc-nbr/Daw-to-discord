//! DAW to Discord, de VST3-plugin.
//!
//! Zet hem als laatste plugin op je masterbus. Hij verandert niets aan het
//! geluid en voegt geen latency toe: de audio gaat ongewijzigd door, en een
//! kopie gaat via gedeeld geheugen naar de DAW to Discord-app.

use std::num::NonZeroU32;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use daw_feed::Feed;
use nih_plug::prelude::*;

pub struct DawToDiscord {
    params: Arc<SendParams>,
    feed: Option<Feed>,
    instance_id: u64,
    sample_rate: u32,
}

#[derive(Params)]
pub struct SendParams {
    /// Doorsturen naar de app aan/uit. Het geluid in je DAW blijft altijd gelijk.
    #[id = "send"]
    pub send: BoolParam,
}

impl Default for SendParams {
    fn default() -> Self {
        Self {
            send: BoolParam::new("Doorsturen", true)
                .with_value_to_string(Arc::new(|on| if on { "Aan" } else { "Uit" }.to_string())),
        }
    }
}

/// Uniek ID per plugin-instantie (binnen en tussen processen).
fn new_instance_id() -> u64 {
    static COUNTER: AtomicU64 = AtomicU64::new(1);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id() as u64;
    let t = daw_feed::now_ms();
    // Nooit 0: dat betekent "geen eigenaar".
    (pid << 40 ^ t << 16 ^ n) | 1
}

impl Default for DawToDiscord {
    fn default() -> Self {
        Self {
            params: Arc::new(SendParams::default()),
            feed: None,
            instance_id: new_instance_id(),
            sample_rate: 48_000,
        }
    }
}

impl Plugin for DawToDiscord {
    const NAME: &'static str = "DAW to Discord";
    const VENDOR: &'static str = "DAW to Discord";
    const URL: &'static str = "https://github.com/luc-nbr/daw-to-discord";
    const EMAIL: &'static str = "";
    const VERSION: &'static str = env!("CARGO_PKG_VERSION");

    const AUDIO_IO_LAYOUTS: &'static [AudioIOLayout] = &[
        AudioIOLayout {
            main_input_channels: NonZeroU32::new(2),
            main_output_channels: NonZeroU32::new(2),
            ..AudioIOLayout::const_default()
        },
        AudioIOLayout {
            main_input_channels: NonZeroU32::new(1),
            main_output_channels: NonZeroU32::new(1),
            ..AudioIOLayout::const_default()
        },
    ];

    const MIDI_INPUT: MidiConfig = MidiConfig::None;
    const SAMPLE_ACCURATE_AUTOMATION: bool = false;

    type SysExMessage = ();
    type BackgroundTask = ();

    fn params(&self) -> Arc<dyn Params> {
        self.params.clone()
    }

    fn initialize(
        &mut self,
        _audio_io_layout: &AudioIOLayout,
        buffer_config: &BufferConfig,
        context: &mut impl InitContext<Self>,
    ) -> bool {
        // Geen extra latency: we geven de audio ongewijzigd door.
        context.set_latency_samples(0);
        self.sample_rate = buffer_config.sample_rate.round() as u32;

        // Het gedeelde bestand openen gebeurt hier, niet in de audiothread.
        if self.feed.is_none() {
            match Feed::open_default() {
                Ok(feed) => self.feed = Some(feed),
                Err(e) => nih_error!("DAW to Discord: kan de feed niet openen: {e}"),
            }
        }
        // Ook zonder feed blijft de plugin gewoon doorgeven.
        true
    }

    fn process(
        &mut self,
        buffer: &mut Buffer,
        _aux: &mut AuxiliaryBuffers,
        _context: &mut impl ProcessContext<Self>,
    ) -> ProcessStatus {
        // De buffer is zowel in- als uitgang. We lezen hem alleen, dus de
        // audio in je DAW blijft bit-voor-bit gelijk.
        let Some(feed) = &self.feed else {
            return ProcessStatus::Normal;
        };
        if !self.params.send.value() || buffer.samples() == 0 {
            return ProcessStatus::Normal;
        }

        let now = daw_feed::now_ms();
        if !feed.claim(self.instance_id, now) {
            return ProcessStatus::Normal; // een andere instantie stuurt al door
        }

        let channels = buffer.as_slice_immutable();
        match channels {
            [left, right, ..] => feed.write(left, right, self.sample_rate, now),
            [mono] => feed.write(mono, mono, self.sample_rate, now),
            [] => {}
        }

        ProcessStatus::Normal
    }
}

impl Drop for DawToDiscord {
    fn drop(&mut self) {
        if let Some(feed) = &self.feed {
            feed.release(self.instance_id);
        }
    }
}

impl Vst3Plugin for DawToDiscord {
    const VST3_CLASS_ID: [u8; 16] = *b"DawToDiscordSend";
    const VST3_SUBCATEGORIES: &'static [Vst3SubCategory] =
        &[Vst3SubCategory::Fx, Vst3SubCategory::Tools];
}

nih_export_vst3!(DawToDiscord);
