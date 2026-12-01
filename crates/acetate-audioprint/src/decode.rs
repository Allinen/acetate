use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};

/// Everything is analysed at this rate, whatever the file's own.
pub const SAMPLE_RATE: u32 = 44_100;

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
    let mut buf = vec![0u8; 1 << 16];
    let mut carry: Vec<u8> = Vec::new();
    let mut samples: Vec<f32> = Vec::with_capacity(1 << 14);
    loop {
        let n = stdout.read(&mut buf).map_err(|e| format!("reading ffmpeg's output: {e}"))?;
        if n == 0 {
            break;
        }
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
    let output = child.wait_with_output().map_err(|e| format!("waiting for ffmpeg: {e}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("ffmpeg couldn't decode {}: {}", path.display(), stderr.trim()));
    }
    Ok(())
}
