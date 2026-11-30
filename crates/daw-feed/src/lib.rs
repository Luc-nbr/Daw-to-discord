//! Lock-vrije ringbuffer in gedeeld geheugen tussen de VST3-plugin (schrijver)
//! en de app (lezer).
//!
//! De plugin schrijft vanuit de audiothread: geen allocaties, geen locks, geen
//! systeemaanroepen (op een klok-uitlezing na). Hij wacht nooit op de app: als
//! de app achterloopt, wordt oude audio gewoon overschreven. Zo kan de plugin
//! je DAW nooit vertragen.
//!
//! Indeling van het bestand (alle getallen little endian, atomisch benaderd):
//!
//! ```text
//! 0      Header (zie `Header`)
//! 4096   CAPACITY_FRAMES * 2 samples, f32-bits, interleaved L/R
//! ```
//!
//! Een nieuw (met nullen gevuld) bestand is meteen geldig, dus plugin en app
//! kunnen het in willekeurige volgorde aanmaken zonder initialisatierace.

use std::fs::OpenOptions;
use std::io;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use memmap2::MmapMut;

/// Verhoog dit (en dus de bestandsnaam) bij elke incompatibele wijziging.
pub const VERSION: u32 = 1;
const MAGIC: u64 = u64::from_le_bytes(*b"DAW2DSC1");

/// Ruimte voor ~2,7 s op 48 kHz. De app leest elke paar milliseconden, dus
/// dit is ruim genoeg om haperingen van de app op te vangen.
pub const CAPACITY_FRAMES: u64 = 1 << 17;
pub const CHANNELS: usize = 2;
const DATA_OFFSET: usize = 4096;
const FILE_SIZE: usize = DATA_OFFSET + CAPACITY_FRAMES as usize * CHANNELS * 4;

/// Na zoveel milliseconden zonder nieuwe audio geldt een schrijver als weg.
pub const STALE_MS: u64 = 1000;

#[repr(C)]
struct Header {
    magic: AtomicU64,
    version: AtomicU32,
    sample_rate: AtomicU32,
    /// Totaal aantal geschreven frames (loopt alleen op).
    write_pos: AtomicU64,
    /// ID van de plugin-instantie die nu schrijft (0 = niemand).
    owner: AtomicU64,
    /// Unix-tijd in ms van de laatste schrijfactie.
    heartbeat_ms: AtomicU64,
}

const _: () = assert!(std::mem::size_of::<Header>() <= DATA_OFFSET);

/// Standaardlocatie van het gedeelde bestand. Plugin en app draaien als
/// dezelfde gebruiker en zien dus dezelfde tijdelijke map. Met de
/// omgevingsvariabele `DAW_TO_DISCORD_FEED` kun je een ander pad kiezen.
pub fn default_path() -> PathBuf {
    if let Some(p) = std::env::var_os("DAW_TO_DISCORD_FEED") {
        return PathBuf::from(p);
    }
    std::env::temp_dir().join(format!("daw-to-discord-feed-v{VERSION}.bin"))
}

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Een geopende feed. Zowel de plugin als de app gebruikt dit type.
pub struct Feed {
    map: MmapMut,
}

// De mapping wordt alleen via atomische operaties benaderd.
unsafe impl Send for Feed {}
unsafe impl Sync for Feed {}

impl Feed {
    /// Open of maak het gedeelde bestand. Niet aanroepen vanuit de audiothread.
    pub fn open(path: &std::path::Path) -> io::Result<Feed> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)?;
        if (file.metadata()?.len() as usize) < FILE_SIZE {
            file.set_len(FILE_SIZE as u64)?;
        }
        // SAFETY: het bestand is minstens FILE_SIZE groot en wordt alleen
        // atomisch gelezen en geschreven (ook door het andere proces).
        let map = unsafe { MmapMut::map_mut(&file)? };
        let feed = Feed { map };
        let header = feed.header();
        let magic = header.magic.load(Ordering::Acquire);
        if magic != MAGIC {
            if magic != 0 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("{} is geen DAW to Discord-feed", path.display()),
                ));
            }
            // Nieuw bestand: nullen zijn al een geldige begintoestand.
            header.version.store(VERSION, Ordering::Relaxed);
            header.magic.store(MAGIC, Ordering::Release);
        }
        Ok(feed)
    }

    pub fn open_default() -> io::Result<Feed> {
        Self::open(&default_path())
    }

    fn header(&self) -> &Header {
        // SAFETY: de mapping is page-aligned en groot genoeg voor de header.
        unsafe { &*(self.map.as_ptr() as *const Header) }
    }

    fn data(&self) -> &[AtomicU32] {
        // SAFETY: de mapping is groot genoeg; AtomicU32 heeft dezelfde layout als u32.
        unsafe {
            std::slice::from_raw_parts(
                self.map.as_ptr().add(DATA_OFFSET) as *const AtomicU32,
                CAPACITY_FRAMES as usize * CHANNELS,
            )
        }
    }

    // ------------------------------------------------------------------ schrijver

    /// Probeer schrijver te worden (of te blijven). Realtime-veilig.
    ///
    /// Er kan maar één plugin-instantie tegelijk schrijven. Een andere
    /// instantie neemt het pas over als de huidige `STALE_MS` stil is geweest.
    pub fn claim(&self, id: u64, now_ms: u64) -> bool {
        let h = self.header();
        let owner = h.owner.load(Ordering::Acquire);
        if owner == id {
            return true;
        }
        let stale = now_ms.saturating_sub(h.heartbeat_ms.load(Ordering::Relaxed)) > STALE_MS;
        if (owner == 0 || stale)
            && h.owner
                .compare_exchange(owner, id, Ordering::AcqRel, Ordering::Relaxed)
                .is_ok()
        {
            // Meteen de heartbeat verversen, zodat niemand anders het direct weer overneemt.
            h.heartbeat_ms.store(now_ms, Ordering::Relaxed);
            return true;
        }
        false
    }

    /// Geef het schrijverschap op (bij het verwijderen van de plugin).
    pub fn release(&self, id: u64) {
        let _ = self
            .header()
            .owner
            .compare_exchange(id, 0, Ordering::AcqRel, Ordering::Relaxed);
    }

    /// Schrijf een blok audio. `right` mag gelijk zijn aan `left` (mono).
    /// Realtime-veilig: alleen atomische stores, nooit wachten.
    pub fn write(&self, left: &[f32], right: &[f32], sample_rate: u32, now_ms: u64) {
        let h = self.header();
        let data = self.data();
        let n = left.len().min(right.len());
        let start = h.write_pos.load(Ordering::Relaxed);
        for i in 0..n {
            let idx = ((start + i as u64) % CAPACITY_FRAMES) as usize * CHANNELS;
            data[idx].store(left[i].to_bits(), Ordering::Relaxed);
            data[idx + 1].store(right[i].to_bits(), Ordering::Relaxed);
        }
        h.sample_rate.store(sample_rate, Ordering::Relaxed);
        h.write_pos.store(start + n as u64, Ordering::Release);
        h.heartbeat_ms.store(now_ms, Ordering::Relaxed);
    }

    // ------------------------------------------------------------------ lezer

    pub fn sample_rate(&self) -> Option<u32> {
        match self.header().sample_rate.load(Ordering::Relaxed) {
            0 => None,
            r => Some(r),
        }
    }

    /// Ms sinds de plugin voor het laatst audio schreef (`None`: nog nooit).
    pub fn ms_since_write(&self, now_ms: u64) -> Option<u64> {
        match self.header().heartbeat_ms.load(Ordering::Relaxed) {
            0 => None,
            t => Some(now_ms.saturating_sub(t)),
        }
    }

    /// Begin met lezen vanaf de huidige schrijfpositie (alleen nieuwe audio).
    pub fn reader(&self) -> Reader {
        Reader {
            pos: self.header().write_pos.load(Ordering::Acquire),
        }
    }
}

/// Leespositie van de app.
pub struct Reader {
    pos: u64,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct ReadStats {
    pub frames: usize,
    /// Audio die al overschreven was voordat we hem konden lezen.
    pub lost_frames: u64,
}

impl Reader {
    /// Lees alle nieuwe frames (interleaved L/R) en voeg ze toe aan `out`.
    pub fn read(&mut self, feed: &Feed, out: &mut Vec<f32>) -> ReadStats {
        let h = feed.header();
        let data = feed.data();
        let mut stats = ReadStats::default();

        let write = h.write_pos.load(Ordering::Acquire);
        if write < self.pos {
            // Het bestand is opnieuw begonnen; volg de schrijver.
            self.pos = write;
            return stats;
        }
        // Houd marge: frames vlak achter de schrijfpositie kunnen al overschreven worden.
        let safe = CAPACITY_FRAMES - CAPACITY_FRAMES / 4;
        if write - self.pos > safe {
            let new_pos = write - safe / 2;
            stats.lost_frames = new_pos - self.pos;
            self.pos = new_pos;
        }

        let n = (write - self.pos) as usize;
        let start_len = out.len();
        out.reserve(n * CHANNELS);
        for i in 0..n {
            let idx = ((self.pos + i as u64) % CAPACITY_FRAMES) as usize * CHANNELS;
            out.push(f32::from_bits(data[idx].load(Ordering::Relaxed)));
            out.push(f32::from_bits(data[idx + 1].load(Ordering::Relaxed)));
        }

        // Controleer of de schrijver ons tijdens het kopiëren heeft ingehaald.
        let after = h.write_pos.load(Ordering::Acquire);
        if after - self.pos > CAPACITY_FRAMES {
            out.truncate(start_len);
            stats.lost_frames += n as u64;
            self.pos = after;
            return stats;
        }

        self.pos = write;
        stats.frames = n;
        stats
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_feed(name: &str) -> (Feed, PathBuf) {
        let path =
            std::env::temp_dir().join(format!("daw-feed-test-{name}-{}.bin", std::process::id()));
        let _ = std::fs::remove_file(&path);
        (Feed::open(&path).unwrap(), path)
    }

    #[test]
    fn schrijven_en_lezen_via_twee_mappings() {
        let (writer, path) = temp_feed("rw");
        let reader_feed = Feed::open(&path).unwrap(); // zoals een tweede proces
        let mut reader = reader_feed.reader();

        let left: Vec<f32> = (0..512).map(|i| i as f32).collect();
        let right: Vec<f32> = (0..512).map(|i| -(i as f32)).collect();
        writer.write(&left, &right, 44_100, now_ms());

        let mut out = Vec::new();
        let stats = reader.read(&reader_feed, &mut out);
        assert_eq!(stats.frames, 512);
        assert_eq!(out[0..4], [0.0, -0.0, 1.0, -1.0]);
        assert_eq!(out[1022..1024], [511.0, -511.0]);
        assert_eq!(reader_feed.sample_rate(), Some(44_100));

        // Niets nieuws: niets gelezen.
        assert_eq!(reader.read(&reader_feed, &mut out).frames, 0);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn rondgaan_over_het_einde_van_de_buffer() {
        let (feed, path) = temp_feed("wrap");
        let block = vec![0.5f32; 1000];
        let mut reader = feed.reader();
        let mut out = Vec::new();
        let mut total = 0;
        for _ in 0..(CAPACITY_FRAMES as usize / 1000 * 3) {
            feed.write(&block, &block, 48_000, now_ms());
            out.clear();
            total += reader.read(&feed, &mut out).frames;
            assert!(out.iter().all(|&s| s == 0.5));
        }
        assert_eq!(total as u64, CAPACITY_FRAMES / 1000 * 3 * 1000);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn trage_lezer_springt_vooruit() {
        let (feed, path) = temp_feed("slow");
        let mut reader = feed.reader();
        let block = vec![0.1f32; 4096];
        for _ in 0..(CAPACITY_FRAMES as usize / 4096 * 2) {
            feed.write(&block, &block, 48_000, now_ms());
        }
        let mut out = Vec::new();
        let stats = reader.read(&feed, &mut out);
        assert!(stats.lost_frames > 0);
        assert!(stats.frames as u64 <= CAPACITY_FRAMES);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn maar_een_schrijver_tegelijk() {
        let (feed, path) = temp_feed("owner");
        let t = 1_000_000;
        assert!(feed.claim(1, t));
        feed.write(&[0.0], &[0.0], 48_000, t);
        assert!(
            !feed.claim(2, t + 10),
            "tweede instantie mag niet overnemen"
        );
        assert!(feed.claim(1, t + 10));
        assert!(
            feed.claim(2, t + STALE_MS + 10),
            "na stilte mag een ander overnemen"
        );
        feed.release(1); // oude eigenaar: verandert niets
        assert!(!feed.claim(3, t + STALE_MS + 20));
        feed.release(2);
        assert!(feed.claim(3, t + STALE_MS + 20));
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn vreemd_bestand_wordt_geweigerd() {
        let path =
            std::env::temp_dir().join(format!("daw-feed-test-foreign-{}.bin", std::process::id()));
        std::fs::write(&path, b"dit is iets anders dan een feed").unwrap();
        assert!(Feed::open(&path).is_err());
        let _ = std::fs::remove_file(path);
    }
}
