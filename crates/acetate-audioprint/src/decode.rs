use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

/// Everything is analysed at this rate, whatever the file's own.
pub const SAMPLE_RATE: u32 = 44_100;

/// Upper bound on how long `ffmpeg` may take to decode a single file before we kill it.
const DECODE_TIMEOUT: Duration = Duration::from_secs(10 * 60);
const MAX_STDERR_BYTES: usize = 64 * 1024;

/// Decodes a file with ffmpeg into interleaved stereo f32 at [`SAMPLE_RATE`], handing it to
/// `sink` in chunks so an hour-long mix never sits in memory whole. ffmpeg rather than
/// symphonia: it reads every codec a library ends up with (opus, wma, ...).
pub fn decode_file(path: &Path, mut sink: impl FnMut(&[f32])) -> Result<(), String> {
    let mut child = Command::new("ffmpeg")
        .args(["-nostdin", "-v", "error", "-i"])
        .arg(path)
        .args(["-map", "0:a:0", "-f", "f32le", "-ac", "2", "-ar", &SAMPLE_RATE.to_string(), "-"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("can't run ffmpeg: {e}"))?;
    let mut stdout = child.stdout.take().expect("piped");
    let mut stderr = child.stderr.take().expect("piped");

    // Drain stderr concurrently so ffmpeg cannot deadlock on a full pipe buffer.
    let stderr_handle = std::thread::spawn(move || {
        let mut collected = Vec::new();
        let mut tmp = [0u8; 4096];
        loop {
            match stderr.read(&mut tmp) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    let room = MAX_STDERR_BYTES.saturating_sub(collected.len());
                    if room > 0 {
                        collected.extend_from_slice(&tmp[..n.min(room)]);
                    }
                }
            }
        }
        collected
    });

    let child = Arc::new(Mutex::new(child));
    let timed_out = Arc::new(AtomicBool::new(false));
    let (done_tx, done_rx) = mpsc::channel::<()>();
    let watchdog_child = Arc::clone(&child);
    let watchdog_timed_out = Arc::clone(&timed_out);
    let watchdog_handle = std::thread::spawn(move || {
        if matches!(done_rx.recv_timeout(DECODE_TIMEOUT), Err(mpsc::RecvTimeoutError::Timeout)) {
            watchdog_timed_out.store(true, Ordering::Relaxed);
            if let Ok(mut guard) = watchdog_child.lock() {
                let _ = guard.kill();
            }
        }
    });

    let mut buf = vec![0u8; 1 << 16];
    let mut carry: Vec<u8> = Vec::new();
    let mut samples: Vec<f32> = Vec::with_capacity(1 << 14);
    let mut read_err: Option<String> = None;
    loop {
        match stdout.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                carry.extend_from_slice(&buf[..n]);
                // Whole stereo frames only (8 bytes); the rest waits for the next read.
                let whole = carry.len() / 8 * 8;
                samples.clear();
                samples.extend(carry[..whole].as_chunks::<4>().0.iter().map(|b| f32::from_le_bytes(*b)));
                carry.drain(..whole);
                if !samples.is_empty() {
                    sink(&samples);
                }
            }
            Err(e) => {
                read_err = Some(format!("reading ffmpeg's output: {e}"));
                break;
            }
        }
    }

    drop(stdout);
    if read_err.is_some()
        && let Ok(mut guard) = child.lock()
    {
        let _ = guard.kill();
    }
    drop(done_tx);
    let _ = watchdog_handle.join();
    let stderr_bytes = stderr_handle.join().unwrap_or_default();
    let status = child
        .lock()
        .expect("child mutex")
        .wait()
        .map_err(|e| format!("waiting for ffmpeg: {e}"))?;

    if timed_out.load(Ordering::Relaxed) {
        return Err(format!(
            "ffmpeg timed out after {}s decoding {}",
            DECODE_TIMEOUT.as_secs(),
            path.display()
        ));
    }
    if let Some(err) = read_err {
        return Err(err);
    }
    if !status.success() {
        let stderr_text = String::from_utf8_lossy(&stderr_bytes);
        let summary: String = stderr_text.trim().chars().take(400).collect();
        return Err(format!("ffmpeg couldn't decode {}: {summary}", path.display()));
    }
    Ok(())
}
