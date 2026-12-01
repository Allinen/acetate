#!/usr/bin/env python3
"""Checks audioprint's tolerances against real codecs and real edits.

    scripts/audioprint_calibrate.py song1.flac [song2.wav ...]

Each song is re-encoded the ways music gets passed around (all of which must read
"identical") and edited the ways uploads differ (each must read as different, or as its
transform), and every variant is compared against the song. Lossless sources say the most:
a lossy source's own artefacts are already in what's being compared against. Needs ffmpeg.
"""
import json
import subprocess
import sys
import tempfile
from pathlib import Path

root = Path(__file__).resolve().parent.parent
BIN = root / "target/release/audioprint"
MP3 = ["-c:a", "libmp3lame", "-b:a", "320k"]

# (name, what it should read as, ffmpeg output args, file extension)
VARIANTS = [
    ("mp3 128", "identical", ["-c:a", "libmp3lame", "-b:a", "128k"], "mp3"),
    ("mp3 320", "identical", MP3, "mp3"),
    ("aac 128", "identical", ["-c:a", "aac", "-b:a", "128k"], "m4a"),
    ("opus 64", "identical", ["-c:a", "libopus", "-b:a", "64k"], "opus"),
    ("mono, opus 96", "differs: width", ["-ac", "1", "-c:a", "libopus", "-b:a", "96k"], "opus"),
    ("volume -3 dB", "identical, level -3", ["-af", "volume=-3dB", "-c:a", "flac"], "flac"),
    ("bass boost +6", "differs: eq low", ["-af", "bass=g=6", *MP3], "mp3"),
    ("+3 dB at 4 kHz", "differs: eq high-mid", ["-af", "equalizer=f=4000:t=o:w=1:g=3", *MP3], "mp3"),
    ("louder, limited", "differs", ["-af", "volume=6dB,alimiter=limit=0.7", *MP3], "mp3"),
    ("pitch +1 semitone", "pitch +1", ["-af", "rubberband=pitch=1.059463", *MP3], "mp3"),
    ("nightcore 1.25", "speed_and_pitch 1.25", ["-af", "aresample=44100,asetrate=55125,aresample=44100", *MP3], "mp3"),
    ("slowed 0.85", "speed_and_pitch 0.85", ["-af", "aresample=44100,asetrate=37485,aresample=44100", *MP3], "mp3"),
    ("tempo 1.1", "speed 1.1", ["-af", "atempo=1.1", *MP3], "mp3"),
    ("5 s cut at 0:30", "two segments, a 30-35 unmatched", ["-af", "aresample=44100,aselect='not(between(t,30,35))',asetpts=N/SR/TB", *MP3], "mp3"),
    ("9 s silence added", "identical, trailing silence", ["-af", "apad=pad_dur=9", *MP3], "mp3"),
]


def ffmpeg(*args):
    subprocess.run(["ffmpeg", "-nostdin", "-v", "error", "-y", *args], check=True)


def describe(report):
    parts = []
    for s in report["segments"]:
        t, p = s["transform"], s["precise"]
        d = f"{s['a'][0]:.0f}-{s['a'][1]:.0f}s sim {s['similarity']:.2f}"
        if t["kind"] != "none":
            d += f" {t['kind']} x{t['speed']} {t['semitones']:+}st"
        if p:
            d += f" {p['verdict']} dev {p['deviation_db']} differs {p['differs_s']}s"
            if p["eq"]:
                d += " eq " + ",".join(f"{e['from_hz']:.0f}-{e['to_hz']:.0f}:{e['b_vs_a_db']:+}" for e in p["eq"])
            w = p["stereo_width_b_vs_a_db"]
            if w is not None and abs(w) >= 1:
                d += f" width {w:+}"
            if p["differs"]:
                d += " at " + ",".join(f"{x['a'][0]:.1f}-{x['a'][1]:.1f}" for x in p["differs"][:6])
        parts.append(d)
    out = " | ".join(parts) or "no match"
    if report["level_b_vs_a_db"]:
        out += f"; level {report['level_b_vs_a_db']}"
    for side in ("a", "b"):
        if report[f"unmatched_{side}"]:
            out += f"; unmatched_{side} {report[f'unmatched_{side}']}"
    out += f"; b cutoff {report['b']['cutoff_hz']:.0f}"
    if report["b"]["trailing_silence_s"] > 0.5:
        out += f"; b trailing silence {report['b']['trailing_silence_s']}"
    return out


def main():
    subprocess.run(["cargo", "build", "--quiet", "--release", "-p", "acetate-audioprint"], cwd=root, check=True)
    with tempfile.TemporaryDirectory() as work:
        work = Path(work)
        for song in sys.argv[1:]:
            print(f"== {song}")
            ref = work / "ref.print"
            info = json.loads(subprocess.run([BIN, "print", song, "-o", ref], capture_output=True, check=True).stdout)
            print(f"   {info['duration_s']}s, cutoff {info['cutoff_hz']} Hz, {info['loudness_lufs']} LUFS")
            files = []
            for i, (name, expected, args, ext) in enumerate(VARIANTS):
                out = work / f"v{i}.{ext}"
                ffmpeg("-i", song, "-vn", *args, out)
                files.append((name, expected, out))
            # Two lossy steps in a row: SoundCloud transcodes uploaded mp3s to its opus streams.
            ffmpeg("-i", song, "-vn", "-c:a", "libmp3lame", "-b:a", "128k", work / "t.mp3")
            ffmpeg("-i", work / "t.mp3", "-c:a", "libopus", "-b:a", "64k", work / "t.opus")
            files.append(("mp3 128, then opus 64", "identical", work / "t.opus"))
            # The song's own 1:00-1:02, 6 dB down, laid over 0:40: a sample added. (Something
            # 15-20 dB under the music changes band levels by a tenth of a dB, which nothing
            # that has to let lossy re-encodes through can see.)
            ffmpeg("-i", song, "-i", song, "-filter_complex",
                   "[1:a]atrim=60:62,asetpts=N/SR/TB,volume=-6dB,adelay=40000|40000[s];"
                   "[0:a][s]amix=inputs=2:duration=first:normalize=0", *MP3, work / "sample.mp3")
            files.append(("sample laid over 0:40-0:42", "differs at 40-42", work / "sample.mp3"))
            for name, expected, path in files:
                result = subprocess.run([BIN, "compare", ref, path], capture_output=True, text=True)
                if result.returncode:
                    print(f"   {name:27} [{expected}]\n      FAILED: {result.stderr.strip()}")
                    continue
                print(f"   {name:27} [{expected}]\n      {describe(json.loads(result.stdout))}")


if __name__ == "__main__":
    main()
