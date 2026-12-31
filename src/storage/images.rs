//! Smaller copies of cover images, for clients that show many at once: `small` (200 px
//! on the longest side: rows, thumbnails) and `standard` (640 px: grids, a page's cover,
//! "now playing"). The original is always there too, unmodified.
//!
//! A copy is made the first time it's asked for (decoded, scaled, saved as JPEG) and kept
//! in the cache folder (`Config::cache_dir`, `images/<size>/<sha256>.jpg`); later requests
//! are a file read. Concurrent requests for the same `(size, sha256)` coalesce so the
//! image is decoded and resized once. An image never changes under its hash, so a copy is
//! good until the cache is evicted (oldest-used copies go when it grows past the limit),
//! and the folder can be emptied at any time (they're made again). An original that's
//! already that small is sent as it is.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use anyhow::Context;
use tokio::sync::Semaphore;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Size {
    Small,
    Standard,
}

impl Size {
    /// From the `size` query parameter.
    pub fn parse(text: &str) -> Option<Size> {
        match text {
            "small" => Some(Size::Small),
            "standard" => Some(Size::Standard),
            _ => None,
        }
    }

    /// The longest side, in pixels.
    pub fn pixels(self) -> u32 {
        match self {
            Size::Small => 200,
            Size::Standard => 640,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Size::Small => "small",
            Size::Standard => "standard",
        }
    }
}

/// What to send for a size.
pub enum Scaled {
    /// The copy, a JPEG.
    Resized(PathBuf),
    /// The original: it's that small already (or couldn't be read as an image).
    Original,
}

/// Default on-disk cap for cached resized cover copies (1 GB).
const DEFAULT_LIMIT_BYTES: u64 = 1_000_000_000;
/// A copy used again has its mtime refreshed on disk at most this often.
const TOUCH_AFTER: Duration = Duration::from_secs(24 * 3600);

#[derive(Clone, Copy)]
struct Entry {
    size: u64,
    used_at: SystemTime,
}

#[derive(Default)]
struct IndexState {
    initialized: bool,
    total_bytes: u64,
    entries: HashMap<PathBuf, Entry>,
}

struct DiskIndex {
    dir: PathBuf,
    limit_bytes: u64,
    state: Mutex<IndexState>,
    pruning: AtomicBool,
}

impl DiskIndex {
    fn new(dir: PathBuf, limit_bytes: u64) -> Self {
        DiskIndex {
            dir,
            limit_bytes,
            state: Mutex::new(IndexState::default()),
            pruning: AtomicBool::new(false),
        }
    }

    fn record_hit(&self, path: &Path, size: u64) {
        if self.limit_bytes == 0 {
            return;
        }
        let now = SystemTime::now();
        let mut state = self.state.lock().unwrap();
        let state = &mut *state;
        if let Some(entry) = state.entries.get_mut(path) {
            entry.used_at = now;
            if entry.size != size {
                state.total_bytes = state.total_bytes.saturating_sub(entry.size).saturating_add(size);
                entry.size = size;
            }
        } else {
            state.entries.insert(path.to_path_buf(), Entry { size, used_at: now });
            state.total_bytes = state.total_bytes.saturating_add(size);
        }
    }

    fn record_created(self: &Arc<Self>, path: PathBuf, size: u64) {
        if self.limit_bytes == 0 {
            return;
        }
        let needs_prune = {
            let mut state = self.state.lock().unwrap();
            let now = SystemTime::now();
            if let Some(old) = state.entries.insert(path, Entry { size, used_at: now }) {
                state.total_bytes = state.total_bytes.saturating_sub(old.size);
            }
            state.total_bytes = state.total_bytes.saturating_add(size);
            !state.initialized || state.total_bytes > self.limit_bytes
        };
        if needs_prune && !self.pruning.swap(true, Ordering::AcqRel) {
            let this = Arc::clone(self);
            tokio::spawn(async move {
                this.prune_locked().await;
            });
        }
    }

    #[cfg(test)]
    async fn prune(&self) {
        if self.limit_bytes == 0 || self.pruning.swap(true, Ordering::AcqRel) {
            return;
        }
        self.prune_locked().await;
    }

    async fn prune_locked(&self) {
        struct Reset<'a>(&'a AtomicBool);
        impl Drop for Reset<'_> {
            fn drop(&mut self) {
                self.0.store(false, Ordering::Release);
            }
        }
        let _reset = Reset(&self.pruning);

        let needs_scan = !self.state.lock().unwrap().initialized;
        if needs_scan {
            let scanned = scan_images(&self.dir).await;
            let mut state = self.state.lock().unwrap();
            for (path, entry) in scanned {
                state.entries.entry(path).or_insert(entry);
            }
            state.total_bytes = state.entries.values().map(|e| e.size).sum();
            state.initialized = true;
        }

        let target = (self.limit_bytes as u128 * 9 / 10) as u64;
        let victims: Vec<(PathBuf, u64)> = {
            let state = self.state.lock().unwrap();
            if state.total_bytes <= self.limit_bytes {
                return;
            }
            let mut ordered: Vec<(SystemTime, PathBuf, u64)> = state
                .entries
                .iter()
                .map(|(p, e)| (e.used_at, p.clone(), e.size))
                .collect();
            ordered.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
            let mut projected = state.total_bytes;
            let mut chosen = Vec::new();
            for (_, path, size) in ordered {
                if projected <= target {
                    break;
                }
                projected = projected.saturating_sub(size);
                chosen.push((path, size));
            }
            chosen
        };

        let mut removed_paths = Vec::new();
        for (path, _) in victims {
            match tokio::fs::remove_file(&path).await {
                Ok(()) => removed_paths.push(path),
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => removed_paths.push(path),
                Err(_) => {}
            }
        }

        let (removed, left) = {
            let mut state = self.state.lock().unwrap();
            let mut removed = 0usize;
            for path in removed_paths {
                if let Some(entry) = state.entries.remove(&path) {
                    state.total_bytes = state.total_bytes.saturating_sub(entry.size);
                    removed += 1;
                }
            }
            (removed, state.total_bytes)
        };
        if removed > 0 {
            tracing::info!("evicted {removed} cached cover copies; {} MB left", left / 1_000_000);
        }
    }
}

/// One-time async scan of existing cached JPEGs (`images/<size>/<sha256>.jpg`).
async fn scan_images(dir: &Path) -> Vec<(PathBuf, Entry)> {
    let mut found = Vec::new();
    let Ok(mut sizes) = tokio::fs::read_dir(dir).await else { return found };
    while let Ok(Some(size_dir)) = sizes.next_entry().await {
        let Ok(mut entries) = tokio::fs::read_dir(size_dir.path()).await else { continue };
        while let Ok(Some(entry)) = entries.next_entry().await {
            let path = entry.path();
            if path.extension().is_none_or(|e| e != "jpg") {
                continue;
            }
            if let Ok(meta) = entry.metadata().await {
                let used_at = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
                found.push((path, Entry { size: meta.len(), used_at }));
            }
        }
    }
    found
}

/// Cleans up an in-flight coalescing entry when the last waiter leaves (including on
/// task cancellation).
struct InFlightGuard {
    making: Arc<Mutex<HashMap<(Size, String), Arc<tokio::sync::Mutex<()>>>>>,
    key: (Size, String),
    lock: Arc<tokio::sync::Mutex<()>>,
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        let mut making = self.making.lock().unwrap();
        // Last one out clears the entry (this guard's `lock` and the map's are the two).
        if making.get(&self.key).is_some_and(|l| Arc::ptr_eq(l, &self.lock) && Arc::strong_count(l) <= 2) {
            making.remove(&self.key);
        }
    }
}

pub struct ImageCache {
    dir: PathBuf,
    /// Scaling is CPU work: this many at once (the rest wait), so a client asking for a
    /// whole grid of new covers doesn't starve everything else.
    working: Semaphore,
    /// Images being scaled right now, so concurrent requests for the same `(size, sha256)`
    /// decode and scale it once.
    making: Arc<Mutex<HashMap<(Size, String), Arc<tokio::sync::Mutex<()>>>>>,
    /// Tracks cached copies in memory for LRU disk eviction without repeated full walks.
    index: Arc<DiskIndex>,
    #[cfg(test)]
    builds: std::sync::atomic::AtomicUsize,
}

/// JPEG quality of the copies: sharp enough to not see at their size, a fraction of the
/// original's bytes.
const QUALITY: u8 = 88;

/// The largest picture a copy is made of: this many pixels a side, and this much memory
/// to decode it (a 10,000 × 10,000 picture takes 400 MB as RGBA, so the memory is what
/// stops the biggest). A picture over them is served as it is, like one that can't be read.
const MAX_SIDE: u32 = 12_000;
const MAX_DECODE_BYTES: u64 = 256 * 1024 * 1024;

impl ImageCache {
    pub fn new(dir: PathBuf) -> ImageCache {
        Self::with_limit(dir, DEFAULT_LIMIT_BYTES)
    }

    pub fn with_limit(dir: PathBuf, limit_bytes: u64) -> ImageCache {
        let cores = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(2);
        let dir = dir.join("images");
        ImageCache {
            index: Arc::new(DiskIndex::new(dir.clone(), limit_bytes)),
            dir,
            working: Semaphore::new(cores.div_ceil(2)),
            making: Arc::new(Mutex::new(HashMap::new())),
            #[cfg(test)]
            builds: std::sync::atomic::AtomicUsize::new(0),
        }
    }

    fn path(&self, size: Size, sha256: &str) -> PathBuf {
        self.dir.join(size.name()).join(format!("{sha256}.jpg"))
    }

    /// Evicts oldest-used cached copies if over the disk limit.
    #[cfg(test)]
    pub async fn prune(&self) {
        self.index.prune().await;
    }

    /// The copy of `original` (the blob with this hash) at `size`: made now if it isn't
    /// there yet. Concurrent callers for the same `(size, sha256)` coalesce into one build.
    pub async fn sized(&self, original: &Path, sha256: &str, size: Size) -> anyhow::Result<Scaled> {
        let path = self.path(size, sha256);
        if let Some(bytes) = used(&path).await {
            self.index.record_hit(&path, bytes);
            return Ok(Scaled::Resized(path));
        }

        let key = (size, sha256.to_string());
        let lock = self.making.lock().unwrap().entry(key.clone()).or_default().clone();
        let guard = InFlightGuard { making: Arc::clone(&self.making), key, lock };
        let _one_at_a_time = guard.lock.lock().await;

        // Made meanwhile, by the request that was here first.
        if let Some(bytes) = used(&path).await {
            self.index.record_hit(&path, bytes);
            return Ok(Scaled::Resized(path));
        }

        let _permit = self.working.acquire().await?;
        let (original, target) = (original.to_path_buf(), path.clone());
        #[cfg(test)]
        self.builds.fetch_add(1, Ordering::Relaxed);
        let made = tokio::task::spawn_blocking(move || make(&original, &target, size.pixels())).await?;
        match made {
            Ok(MakeOutcome::Resized(bytes)) => {
                self.index.record_created(path.clone(), bytes);
                Ok(Scaled::Resized(path))
            }
            Ok(MakeOutcome::Original) => Ok(Scaled::Original),
            Err(err) => {
                // Not an image this can read (or scale): the original is still good.
                tracing::warn!("couldn't make the {} copy of image {sha256}: {err:#}", size.name());
                Ok(Scaled::Original)
            }
        }
    }
}

/// Checks if `path` exists; if so, returns its byte size and refreshes mtime at most once
/// per `TOUCH_AFTER` so disk mtimes stay roughly aligned with LRU usage across restarts.
async fn used(path: &Path) -> Option<u64> {
    let meta = tokio::fs::metadata(path).await.ok()?;
    let stale = meta.modified().ok().and_then(|at| at.elapsed().ok()).is_some_and(|age| age > TOUCH_AFTER);
    if stale && let Ok(file) = tokio::fs::File::open(path).await {
        let _ = file.into_std().await.set_modified(SystemTime::now());
    }
    Some(meta.len())
}

enum MakeOutcome {
    Resized(u64),
    Original,
}

/// Decodes `original`, scales it to fit `pixels` (keeping its shape) and writes it to
/// `target` as a JPEG (through a temporary file, so a half-written copy is never served).
fn make(original: &Path, target: &Path, pixels: u32) -> anyhow::Result<MakeOutcome> {
    // Small enough already: no copy (the header says, without decoding it).
    if let Ok(dimensions) = imagesize::size(original)
        && dimensions.width.max(dimensions.height) <= pixels as usize
    {
        return Ok(MakeOutcome::Original);
    }
    let bytes = std::fs::read(original).context("reading the original")?;
    // Within limits: a small file can claim to be an enormous picture, and decoding it
    // would take the memory that says. Covers are nowhere near either limit.
    let mut reader = image::ImageReader::new(std::io::Cursor::new(&bytes)).with_guessed_format().context("telling what it is")?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MAX_SIDE);
    limits.max_image_height = Some(MAX_SIDE);
    limits.max_alloc = Some(MAX_DECODE_BYTES);
    reader.limits(limits);
    let image = reader.decode().context("decoding it")?;
    let scaled = image.resize(pixels, pixels, image::imageops::FilterType::CatmullRom).to_rgb8();
    let mut out = Vec::new();
    let encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, QUALITY);
    scaled.write_with_encoder(encoder).context("encoding the copy")?;
    let dir = target.parent().context("the cache folder")?;
    std::fs::create_dir_all(dir).with_context(|| format!("making {}", dir.display()))?;
    let temp = tempfile::NamedTempFile::new_in(dir)?;
    std::fs::write(temp.path(), &out)?;
    temp.persist(target)?;
    Ok(MakeOutcome::Resized(out.len() as u64))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A test image: `width`×`height`, a gradient (so scaling has something to do).
    fn png(dir: &Path, width: u32, height: u32) -> PathBuf {
        let image = image::RgbImage::from_fn(width, height, |x, y| image::Rgb([(x % 256) as u8, (y % 256) as u8, 128]));
        let path = dir.join(format!("{width}x{height}.png"));
        image.save(&path).unwrap();
        path
    }

    #[tokio::test]
    async fn copies_are_made_once_and_small_originals_stay() {
        let dir = tempfile::tempdir().unwrap();
        let cache = ImageCache::new(dir.path().join("cache"));
        let big = png(dir.path(), 1200, 900);

        let Scaled::Resized(path) = cache.sized(&big, "abc", Size::Standard).await.unwrap() else { panic!("a copy") };
        let copy = image::open(&path).unwrap();
        assert_eq!((copy.width(), copy.height()), (640, 480), "fits 640, keeps its shape");
        let made = std::fs::metadata(&path).unwrap().modified().unwrap();
        let Scaled::Resized(again) = cache.sized(&big, "abc", Size::Standard).await.unwrap() else { panic!("a copy") };
        assert_eq!((again.clone(), std::fs::metadata(&again).unwrap().modified().unwrap()), (path, made), "kept, not made again");

        let Scaled::Resized(small) = cache.sized(&big, "abc", Size::Small).await.unwrap() else { panic!("a copy") };
        assert_eq!(image::open(small).unwrap().width(), 200);

        let tiny = png(dir.path(), 150, 150);
        assert!(matches!(cache.sized(&tiny, "def", Size::Small).await.unwrap(), Scaled::Original));

        let broken = dir.path().join("broken.png");
        std::fs::write(&broken, b"not an image").unwrap();
        assert!(matches!(cache.sized(&broken, "ghi", Size::Small).await.unwrap(), Scaled::Original));
    }

    #[tokio::test]
    async fn concurrent_requests_for_same_image_coalesce() {
        let dir = tempfile::tempdir().unwrap();
        let cache = Arc::new(ImageCache::new(dir.path().join("cache")));
        let big = png(dir.path(), 1200, 900);

        let mut handles = Vec::new();
        for _ in 0..8 {
            let cache = Arc::clone(&cache);
            let big = big.clone();
            handles.push(tokio::spawn(async move {
                cache.sized(&big, "coalesce-sha", Size::Standard).await.unwrap()
            }));
        }
        for handle in handles {
            assert!(matches!(handle.await.unwrap(), Scaled::Resized(_)));
        }
        assert_eq!(cache.builds.load(Ordering::Relaxed), 1, "decoded and resized only once");
        assert!(cache.making.lock().unwrap().is_empty(), "in-flight map cleaned up");
    }

    #[tokio::test]
    async fn disk_eviction_drops_oldest_copies_first() {
        let dir = tempfile::tempdir().unwrap();
        let cache_root = dir.path().join("cache");
        let small_dir = cache_root.join("images").join("small");
        std::fs::create_dir_all(&small_dir).unwrap();
        let now = SystemTime::now();
        for (name, age) in [("old", 300), ("mid", 200), ("new", 100)] {
            let path = small_dir.join(format!("{name}.jpg"));
            std::fs::write(&path, vec![0u8; 1000]).unwrap();
            std::fs::File::open(&path).unwrap().set_modified(now - Duration::from_secs(age)).unwrap();
        }
        let cache = ImageCache::with_limit(cache_root, 2500);
        cache.prune().await;
        assert!(!small_dir.join("old.jpg").exists(), "oldest evicted");
        assert!(small_dir.join("mid.jpg").exists() && small_dir.join("new.jpg").exists(), "newer kept");
    }
}
