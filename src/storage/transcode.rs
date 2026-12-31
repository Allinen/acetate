//! Transcoded copies of audio files, for listeners who aren't allowed the original
//! (`download_original`), for share links that don't give it, and for clients that ask for
//! one (`?transcode=true`): Opus in an Ogg file, with `ffmpeg`.
//!
//! A copy is made the first time it's asked for and kept in the cache folder
//! (`Config::cache_dir`, `transcodes/opus-<kbps>/ab/<sha256>.opus`), one set for each quality the
//! admin allows (`ACETATE_TRANSCODE_KBPS`: a list; a request for any other is refused). The whole file is made
//! before anything is sent, so it's served like any file: with its size and `Range`
//! requests (seeking). A file never changes under its hash, so a copy is good until the
//! folder is pruned: the oldest-used copies go when it grows past the limit
//! (`ACETATE_TRANSCODE_CACHE_GB`), and it can be emptied at any time (they're made again).
//! The bitrate is in the folder's name, so a new one starts a new set; the limit is for all.
//!
//! The original is never touched, and a copy carries nothing of the original's tags,
//! cover or chapters (even a file that's small already gets a copy: its tags are not for
//! those who aren't allowed the original): it's for listening.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use anyhow::Context;
use tokio::sync::Semaphore;

/// Longer than this and something is wrong (an hour-long mix takes about half a minute).
const TIME_LIMIT: Duration = Duration::from_secs(15 * 60);
/// A copy used again is marked as used (for pruning) if it wasn't for this long.
const TOUCH_AFTER: Duration = Duration::from_secs(24 * 3600);

#[derive(Debug)]
pub enum TranscodeError {
    /// `ffmpeg` isn't installed (or couldn't be started).
    NoFfmpeg,
    Failed(anyhow::Error),
}

#[derive(Clone, Copy)]
struct CacheEntry {
    size: u64,
    used_at: SystemTime,
}

#[derive(Default)]
struct CacheIndexState {
    initialized: bool,
    total_bytes: u64,
    entries: HashMap<PathBuf, CacheEntry>,
}

struct CacheIndex {
    root: PathBuf,
    limit_bytes: u64,
    state: Mutex<CacheIndexState>,
    pruning: AtomicBool,
    scans: AtomicUsize,
}

impl CacheIndex {
    fn new(root: PathBuf, limit_bytes: u64) -> Self {
        CacheIndex {
            root,
            limit_bytes,
            state: Mutex::new(CacheIndexState::default()),
            pruning: AtomicBool::new(false),
            scans: AtomicUsize::new(0),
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
            state.entries.insert(path.to_path_buf(), CacheEntry { size, used_at: now });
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
            if let Some(old) = state.entries.insert(path, CacheEntry { size, used_at: now }) {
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
            self.scans.fetch_add(1, Ordering::Relaxed);
            let scanned = scan_transcodes(&self.root).await;
            let mut state = self.state.lock().unwrap();
            for (path, entry) in scanned {
                state.entries.entry(path).or_insert(entry);
            }
            state.total_bytes = state.entries.values().map(|e| e.size).sum();
            state.initialized = true;
        }

        let target = (self.limit_bytes as u128 * 9 / 10) as u64;
        let victims: Vec<PathBuf> = {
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
                chosen.push(path);
            }
            chosen
        };

        let mut removed_paths = Vec::new();
        for path in victims {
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
            tracing::info!("pruned {removed} transcoded copies; {} MB left", left / 1_000_000);
        }
    }
}

/// One-time async scan of existing cached copies (`transcodes/opus-<kbps>/<shard>/<sha>.opus`),
/// skipping in-progress `.part` files.
async fn scan_transcodes(dir: &Path) -> Vec<(PathBuf, CacheEntry)> {
    let mut files = Vec::new();
    let Ok(mut sets) = tokio::fs::read_dir(dir).await else { return files };
    while let Ok(Some(set)) = sets.next_entry().await {
        let Ok(mut shards) = tokio::fs::read_dir(set.path()).await else { continue };
        while let Ok(Some(shard)) = shards.next_entry().await {
            let Ok(mut entries) = tokio::fs::read_dir(shard.path()).await else { continue };
            while let Ok(Some(entry)) = entries.next_entry().await {
                let path = entry.path();
                // A copy being made (`.part`) isn't counted or touched.
                if path.extension().is_none_or(|e| e != "opus") {
                    continue;
                }
                if let Ok(meta) = entry.metadata().await {
                    files.push((
                        path,
                        CacheEntry {
                            size: meta.len(),
                            used_at: meta.modified().unwrap_or(SystemTime::UNIX_EPOCH),
                        },
                    ));
                }
            }
        }
    }
    files
}

pub struct TranscodeCache {
    /// `transcodes/`: a folder for each bitrate in it.
    root: PathBuf,
    /// The qualities allowed, the first being the default.
    allowed: Vec<u32>,
    /// Encoding is CPU work: this many at once (the rest wait).
    working: Semaphore,
    /// Files being made now, so two requests for the same one make it once.
    making: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    /// In-memory LRU index so `prune()` avoids repeated synchronous full-directory walks.
    index: Arc<CacheIndex>,
}

impl TranscodeCache {
    pub fn new(cache_dir: PathBuf, allowed: Vec<u32>, limit_bytes: u64) -> TranscodeCache {
        assert!(!allowed.is_empty(), "at least one quality");
        let cores = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(2);
        let root = cache_dir.join("transcodes");
        TranscodeCache {
            index: Arc::new(CacheIndex::new(root.clone(), limit_bytes)),
            root,
            allowed,
            working: Semaphore::new(cores.div_ceil(2)),
            making: Mutex::new(HashMap::new()),
        }
    }

    /// The content type of a copy.
    pub fn mime(&self) -> mime::Mime {
        "audio/ogg".parse().expect("a valid content type")
    }

    /// The qualities that can be asked for (kbps), the default first.
    pub fn allowed(&self) -> &[u32] {
        &self.allowed
    }

    /// The bitrate to make: what was asked for, if that's allowed; the default if nothing
    /// was. The error says what's allowed.
    pub fn pick(&self, asked: Option<u32>) -> Result<u32, String> {
        match asked {
            None => Ok(self.allowed[0]),
            Some(kbps) if self.allowed.contains(&kbps) => Ok(kbps),
            Some(kbps) => {
                let list: Vec<String> = self.allowed.iter().map(|k| k.to_string()).collect();
                Err(format!("this server doesn't make copies at {kbps} kbps: it makes {}", list.join(", ")))
            }
        }
    }

    fn path(&self, sha256: &str, kbps: u32) -> PathBuf {
        self.root.join(format!("opus-{kbps}")).join(&sha256[..2]).join(format!("{sha256}.opus"))
    }

    /// Evicts the least recently used copies until the cache is under 90% of its byte limit.
    /// Uses the in-memory index (populated by a single async scan on first run) rather than
    /// walking the cache directory synchronously on every prune.
    #[cfg(test)]
    pub async fn prune(&self) {
        self.index.prune().await;
    }

    /// The copy of `original` (the blob with this hash): made now if it isn't there yet.
    /// `kbps` is one of `allowed` (see `pick`).
    pub async fn get(self: &Arc<Self>, original: &Path, sha256: &str, kbps: u32) -> Result<PathBuf, TranscodeError> {
        let path = self.path(sha256, kbps);
        if let Some(size) = used(&path).await {
            self.index.record_hit(&path, size);
            return Ok(path);
        }
        // The work goes on in a task of its own, so a listener who gives up (skips the
        // track) doesn't waste it: the next request finds the copy.
        let this = self.clone();
        let (original, sha256) = (original.to_path_buf(), sha256.to_string());
        tokio::spawn(async move { this.make_once(&original, &sha256, kbps, &path).await.map(|()| path) })
            .await
            .map_err(|err| TranscodeError::Failed(err.into()))?
    }

    async fn make_once(&self, original: &Path, sha256: &str, kbps: u32, path: &Path) -> Result<(), TranscodeError> {
        let key = format!("{sha256}-{kbps}");
        let lock = self.making.lock().unwrap().entry(key.clone()).or_default().clone();
        let result = async {
            let _one_at_a_time = lock.lock().await;
            // Made meanwhile, by the request that was here first.
            if let Some(size) = used(path).await {
                self.index.record_hit(path, size);
                return Ok(());
            }
            let _permit = self.working.acquire().await.map_err(|err| TranscodeError::Failed(err.into()))?;
            let size = encode(original, path, kbps).await?;
            self.index.record_created(path.to_path_buf(), size);
            Ok(())
        }
        .await;
        let mut making = self.making.lock().unwrap();
        // Last one out clears the entry (this task's `lock` and the map's are the two).
        if making.get(&key).is_some_and(|l| Arc::strong_count(l) <= 2) {
            making.remove(&key);
        }
        result
    }
}

/// Whether the copy is there; if so, returns its size and marks it as used now (at most
/// once a day: a write for every play isn't worth it).
async fn used(path: &Path) -> Option<u64> {
    let meta = tokio::fs::metadata(path).await.ok()?;
    let stale = meta.modified().ok().and_then(|at| at.elapsed().ok()).is_some_and(|age| age > TOUCH_AFTER);
    if stale && let Ok(file) = tokio::fs::File::open(path).await {
        let _ = file.into_std().await.set_modified(SystemTime::now());
    }
    Some(meta.len())
}

/// Runs `ffmpeg`: `original` → Opus at `kbps` in `target` (through a temporary file in the
/// same folder, so a half-written copy is never served). Returns the written file size.
async fn encode(original: &Path, target: &Path, kbps: u32) -> Result<u64, TranscodeError> {
    let dir = target.parent().context("the cache folder").map_err(TranscodeError::Failed)?;
    tokio::fs::create_dir_all(dir)
        .await
        .with_context(|| format!("making {}", dir.display()))
        .map_err(TranscodeError::Failed)?;
    let temp = tempfile::Builder::new()
        .suffix(".part")
        .tempfile_in(dir)
        .context("making a temporary file")
        .map_err(TranscodeError::Failed)?;
    let output = tokio::process::Command::new("ffmpeg")
        .args(["-nostdin", "-hide_banner", "-loglevel", "error", "-y", "-i"])
        .arg(original)
        // The first audio stream only, without tags or pictures: a copy to listen to.
        .args(["-map", "0:a:0", "-vn", "-map_metadata", "-1", "-map_chapters", "-1", "-bitexact"])
        .args(["-c:a", "libopus", "-application", "audio", "-vbr", "on", "-b:a"])
        .arg(format!("{kbps}k"))
        .args(["-f", "ogg"])
        .arg(temp.path())
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true)
        .output();
    let output = match tokio::time::timeout(TIME_LIMIT, output).await {
        Ok(Ok(output)) => output,
        Ok(Err(err)) if err.kind() == std::io::ErrorKind::NotFound => return Err(TranscodeError::NoFfmpeg),
        Ok(Err(err)) => return Err(TranscodeError::Failed(anyhow::Error::new(err).context("running ffmpeg"))),
        Err(_) => return Err(TranscodeError::Failed(anyhow::anyhow!("ffmpeg took more than {} minutes", TIME_LIMIT.as_secs() / 60))),
    };
    if !output.status.success() {
        let said = String::from_utf8_lossy(&output.stderr);
        let said = said.trim();
        let tail: String = said.chars().rev().take(400).collect::<Vec<_>>().into_iter().rev().collect();
        return Err(TranscodeError::Failed(anyhow::anyhow!("ffmpeg failed ({}): {tail}", output.status)));
    }
    let size = tokio::fs::metadata(temp.path()).await.map(|m| m.len()).unwrap_or(0);
    temp.persist(target)
        .map_err(|err| TranscodeError::Failed(anyhow::Error::new(err.error).context("saving the copy")))?;
    Ok(size)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cache(dir: &Path) -> Arc<TranscodeCache> {
        Arc::new(TranscodeCache::new(dir.to_path_buf(), vec![128, 64], 0))
    }

    #[test]
    fn only_the_listed_qualities_can_be_asked_for() {
        let dir = tempfile::tempdir().unwrap();
        let cache = cache(dir.path());
        assert_eq!(cache.pick(None), Ok(128), "the first listed is the default");
        assert_eq!(cache.pick(Some(64)), Ok(64));
        let refused = cache.pick(Some(320)).unwrap_err();
        assert!(refused.contains("320") && refused.contains("128, 64"), "{refused}");
    }

    #[tokio::test]
    async fn pruning_drops_the_oldest_first_without_re_walking() {
        let dir = tempfile::tempdir().unwrap();
        let shard = dir.path().join("transcodes").join("opus-128").join("ab");
        std::fs::create_dir_all(&shard).unwrap();
        let now = SystemTime::now();
        for (name, age) in [("old", 300), ("mid", 200), ("new", 100)] {
            let path = shard.join(format!("{name}.opus"));
            std::fs::write(&path, vec![0u8; 1000]).unwrap();
            std::fs::File::open(&path).unwrap().set_modified(now - Duration::from_secs(age)).unwrap();
        }
        std::fs::write(shard.join("half.part"), vec![0u8; 5000]).unwrap();

        let cache = TranscodeCache::new(dir.path().to_path_buf(), vec![128], 2500);
        cache.prune().await;
        assert!(!shard.join("old.opus").exists());
        assert!(shard.join("mid.opus").exists() && shard.join("new.opus").exists());
        assert!(shard.join("half.part").exists());
        assert_eq!(cache.index.scans.load(Ordering::Relaxed), 1, "scanned disk once");

        // Adding another file via the index and pruning again uses the in-memory index
        // without another directory walk.
        let newer = shard.join("newer.opus");
        std::fs::write(&newer, vec![0u8; 1000]).unwrap();
        {
            let mut state = cache.index.state.lock().unwrap();
            state.entries.insert(newer.clone(), CacheEntry { size: 1000, used_at: SystemTime::now() });
            state.total_bytes += 1000;
        }
        cache.prune().await;
        assert!(!shard.join("mid.opus").exists(), "next oldest evicted");
        assert!(shard.join("new.opus").exists() && newer.exists());
        assert_eq!(cache.index.scans.load(Ordering::Relaxed), 1, "no second directory walk");
    }

    /// With ffmpeg installed: a file becomes an Ogg Opus copy, once (the second ask finds it).
    #[tokio::test]
    async fn makes_a_copy_once() {
        let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("test-audio").join("01 - Glass Harbor.flac");
        let dir = tempfile::tempdir().unwrap();
        let cache = cache(dir.path());
        let sha = "ab".repeat(32);
        let path = match cache.get(&source, &sha, 128).await {
            Ok(path) => path,
            Err(TranscodeError::NoFfmpeg) => return, // no ffmpeg here
            Err(TranscodeError::Failed(err)) => panic!("{err:#}"),
        };
        let bytes = std::fs::read(&path).unwrap();
        assert_eq!(&bytes[..4], b"OggS");
        // Nothing of the original's tags (Glass Harbor's title, artist, cover…).
        let has = |needle: &[u8]| bytes.windows(needle.len()).any(|w| w.eq_ignore_ascii_case(needle));
        assert!(!has(b"Glass Harbor") && !has(b"Mira Vale") && !has(b"METADATA_BLOCK_PICTURE"));
        assert!(bytes.windows(8).any(|w| w == b"OpusHead"));
        let again = cache.get(Path::new("/nonexistent"), &sha, 128).await.ok();
        assert_eq!(again, Some(path), "found, not made again");
    }
}
