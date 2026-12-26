#!/usr/bin/env python3
"""Additive, idempotent demo database seeder for Acetate.

Populates a disposable local Acetate database (`*_dev`, `*_test`, or `*_scratch` on
loopback) with realistic showcase data covering every major feature and review/admin
workflow: users, groups, sessions, restricted items, custom vocabulary, showcase
artists/albums/tracks, groupings, extras, lost songs, all review flag kinds, all
proposal kinds (including stale & rejected), duplicate covers, ingest problems, all
trash kinds (including grace-period-elapsed items), playlists, shares, and a stale
staged cover.

Usage:
    scripts/seed-demo-data.py --database-url postgres://acetate:acetate@127.0.0.1:5432/acetate_demo_dev \\
                              --data-dir ./demo-data

If `--server` is omitted, this script runs `./target/debug/acetate migrate`, starts an
ephemeral `./target/debug/acetate serve` on a free loopback port with
`ACETATE_PRINT_WORKERS=0`, seeds everything through the HTTP API (plus 5 minimal SQL
statements where the HTTP API intentionally forbids creation), and stops the server
cleanly on exit.
"""

from __future__ import annotations

import argparse
import base64
import datetime as dt
import io
import json
import math
import os
import re
import socket
import struct
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.parse
import urllib.request
import zipfile
from pathlib import Path
from typing import Any, Callable

REPO_ROOT = Path(__file__).resolve().parent.parent
LOOPBACK_HOSTS = {"127.0.0.1", "localhost", "::1"}
SAFE_DB_RE = re.compile(r"^[A-Za-z0-9_]+_(dev|test|scratch)$")
PG_URL_RE = re.compile(
    r"^postgres(?:ql)?://(?P<user>[^:@/]+)(?::[^@]*)?@(?P<host>\[::1\]|[^:/]+)(?::(?P<port>\d+))?/(?P<db>[^?]+)"
)


class ApiError(RuntimeError):
    def __init__(self, method: str, path: str, status: int, body: str):
        super().__init__(f"{method} {path} -> HTTP {status}: {body}")
        self.method = method
        self.path = path
        self.status = status
        self.body = body


def parse_and_validate_db_url(url: str) -> tuple[str, str, int, str]:
    m = PG_URL_RE.match(url.strip())
    if not m:
        raise SystemExit(f"ERROR: cannot parse --database-url: {url!r}")
    user = m.group("user")
    host = m.group("host").strip("[]")
    port = int(m.group("port") or 5432)
    db = m.group("db")
    if host not in LOOPBACK_HOSTS:
        raise SystemExit(f"ERROR: refusing non-loopback database host {host!r} (allowed: {sorted(LOOPBACK_HOSTS)})")
    if not SAFE_DB_RE.match(db):
        raise SystemExit(
            f"ERROR: refusing database {db!r}: only disposable names matching *_dev, *_test, or *_scratch are allowed"
        )
    return user, host, port, db


def validate_server_url(url: str) -> str:
    parsed = urllib.parse.urlparse(url.strip())
    if parsed.scheme not in ("http", "https"):
        raise SystemExit(f"ERROR: invalid --server scheme in {url!r}")
    host = (parsed.hostname or "").strip("[]")
    if host not in LOOPBACK_HOSTS:
        raise SystemExit(f"ERROR: refusing non-loopback server host {host!r}")
    return url.rstrip("/")


def pick_free_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
        s.bind(("127.0.0.1", 0))
        return int(s.getsockname()[1])


class PsqlHelper:
    """Thin wrapper around `docker compose exec -T postgres psql` for read-only lookups
    and the 5 minimal SQL adjustments where the HTTP API intentionally forbids creation."""

    def __init__(self, user: str, dbname: str):
        self.user = user
        self.dbname = dbname

    def _run(self, sql: str, extra_args: list[str] | None = None) -> str:
        cmd = [
            "docker", "compose", "exec", "-T", "postgres",
            "psql", "-q", "-v", "ON_ERROR_STOP=1",
            "-U", self.user, "-d", self.dbname,
        ]
        if extra_args:
            cmd.extend(extra_args)
        proc = subprocess.run(
            cmd,
            input=sql,
            text=True,
            capture_output=True,
            cwd=REPO_ROOT,
        )
        if proc.returncode != 0:
            raise RuntimeError(f"psql failed (rc={proc.returncode}):\nSQL:\n{sql}\nSTDERR:\n{proc.stderr}")
        return proc.stdout

    def exec(self, sql: str) -> None:
        self._run(sql)

    def scalar(self, sql: str) -> str | None:
        out = self._run(sql, ["-t", "-A"]).strip()
        return out if out != "" else None

    def rows(self, sql: str) -> list[list[str]]:
        out = self._run(sql, ["-t", "-A", "-F", "\t"]).splitlines()
        return [line.split("\t") for line in out if line != ""]


def sql_quote(val: str) -> str:
    return "'" + val.replace("'", "''") + "'"


class ManagedServer:
    """Runs `acetate migrate` and starts an ephemeral `acetate serve` if `--server` is omitted."""

    def __init__(self, database_url: str, data_dir: Path | None, external_server: str | None):
        self.database_url = database_url
        self.data_dir = data_dir
        self.external_server = external_server
        self.base_url: str = ""
        self._proc: subprocess.Popen[bytes] | None = None
        self._log_file: Any = None
        self._log_path: Path | None = None

    def __enter__(self) -> str:
        if self.external_server:
            self.base_url = validate_server_url(self.external_server)
            self._wait_ready(timeout=15.0)
            return self.base_url

        if self.data_dir is None:
            raise SystemExit("ERROR: --data-dir (or ACETATE_DATA_DIR) is required when --server is not provided")
        binary = REPO_ROOT / "target" / "debug" / "acetate"
        if not binary.is_file():
            raise SystemExit(f"ERROR: server binary not found at {binary}; build it with `SQLX_OFFLINE=true cargo build`")

        self.data_dir.mkdir(parents=True, exist_ok=True)
        port = pick_free_port()
        self.base_url = f"http://127.0.0.1:{port}"

        env = os.environ.copy()
        env.update({
            "DATABASE_URL": self.database_url,
            "ACETATE_DATA_DIR": str(self.data_dir),
            "ACETATE_BIND": f"127.0.0.1:{port}",
            "ACETATE_PRINT_WORKERS": "0",
            # Explicitly override optional .env values so the ephemeral server stays isolated.
            "ACETATE_VOLUMES": "",
            "ACETATE_CACHE_DIR": "",
            "ACETATE_SECURE_COOKIES": "false",
            "ACETATE_TRUST_PROXY": "false",
            "RUST_LOG": env.get("RUST_LOG", "acetate=warn,tower_http=warn"),
        })

        print(f"Running migrations on {self.database_url.rsplit('@', 1)[-1]}...", flush=True)
        mig = subprocess.run([str(binary), "migrate"], env=env, cwd=REPO_ROOT, capture_output=True, text=True)
        if mig.returncode != 0:
            raise RuntimeError(f"acetate migrate failed:\n{mig.stdout}\n{mig.stderr}")

        fd, log_name = tempfile.mkstemp(prefix="acetate-demo-serve-", suffix=".log")
        self._log_path = Path(log_name)
        self._log_file = os.fdopen(fd, "wb")
        print(f"Starting ephemeral acetate serve on {self.base_url}...", flush=True)
        self._proc = subprocess.Popen(
            [str(binary), "serve"],
            env=env,
            cwd=REPO_ROOT,
            stdout=self._log_file,
            stderr=subprocess.STDOUT,
        )
        try:
            self._wait_ready(timeout=30.0)
        except Exception:
            self.__exit__(None, None, None)
            raise
        return self.base_url

    def _wait_ready(self, timeout: float) -> None:
        deadline = time.monotonic() + timeout
        last_err: Exception | None = None
        while time.monotonic() < deadline:
            if self._proc is not None and self._proc.poll() is not None:
                log_tail = ""
                if self._log_path and self._log_path.exists():
                    log_tail = self._log_path.read_text(errors="replace")[-2000:]
                raise RuntimeError(
                    f"acetate serve exited early (rc={self._proc.returncode}):\n{log_tail}"
                )
            try:
                with urllib.request.urlopen(f"{self.base_url}/api/version", timeout=2.0) as resp:
                    if resp.status == 200:
                        return
            except Exception as exc:
                last_err = exc
            time.sleep(0.2)
        raise RuntimeError(f"Timed out waiting for {self.base_url}/api/version: {last_err}")

    def __exit__(self, exc_type, exc, tb) -> None:
        if self._proc is not None:
            if self._proc.poll() is None:
                self._proc.terminate()
                try:
                    self._proc.wait(timeout=5.0)
                except subprocess.TimeoutExpired:
                    self._proc.kill()
                    self._proc.wait(timeout=5.0)
            self._proc = None
        if self._log_file is not None:
            try:
                self._log_file.close()
            except Exception:
                pass
            self._log_file = None
        if self._log_path is not None:
            try:
                self._log_path.unlink(missing_ok=True)
            except Exception:
                pass
            self._log_path = None


class AcetateClient:
    """Minimal stdlib HTTP client for Acetate's JSON & multipart APIs."""

    def __init__(self, base_url: str, token: str | None = None, user_agent: str = "Acetate Demo Seeder"):
        self.base_url = base_url.rstrip("/")
        self.token = token
        self.user_agent = user_agent

    def _headers(self, extra: dict[str, str] | None = None) -> dict[str, str]:
        h = {"User-Agent": self.user_agent}
        if self.token:
            h["Authorization"] = f"Bearer {self.token}"
        if extra:
            h.update(extra)
        return h

    def request(
        self,
        method: str,
        path: str,
        json_body: Any = None,
        headers: dict[str, str] | None = None,
        expected: tuple[int, ...] = (200, 204),
    ) -> Any:
        data: bytes | None = None
        hdrs = self._headers(headers)
        if json_body is not None:
            data = json.dumps(json_body).encode("utf-8")
            hdrs["Content-Type"] = "application/json"
        req = urllib.request.Request(f"{self.base_url}{path}", data=data, headers=hdrs, method=method)
        try:
            with urllib.request.urlopen(req, timeout=120.0) as resp:
                status = resp.status
                raw = resp.read()
        except urllib.error.HTTPError as err:
            status = err.code
            raw = err.read()
            if status not in expected:
                raise ApiError(method, path, status, raw.decode("utf-8", errors="replace"))
        if status not in expected:
            raise ApiError(method, path, status, raw.decode("utf-8", errors="replace"))
        if not raw:
            return None
        try:
            return json.loads(raw.decode("utf-8"))
        except json.JSONDecodeError:
            return raw

    def get(self, path: str, expected: tuple[int, ...] = (200,)) -> Any:
        return self.request("GET", path, expected=expected)

    def post(self, path: str, json_body: Any = None, expected: tuple[int, ...] = (200, 204)) -> Any:
        return self.request("POST", path, json_body=json_body, expected=expected)

    def put(self, path: str, json_body: Any = None, expected: tuple[int, ...] = (200, 204)) -> Any:
        return self.request("PUT", path, json_body=json_body, expected=expected)

    def patch(self, path: str, json_body: Any = None, expected: tuple[int, ...] = (200, 204)) -> Any:
        return self.request("PATCH", path, json_body=json_body, expected=expected)

    def delete(self, path: str, json_body: Any = None, expected: tuple[int, ...] = (200, 204)) -> Any:
        return self.request("DELETE", path, json_body=json_body, expected=expected)

    def multipart(
        self,
        path: str,
        parts: list[tuple[str, str, bytes | None, str | None]],
        expected: tuple[int, ...] = (200,),
    ) -> Any:
        """`parts`: ordered list of `(field_name, text_or_filename, file_bytes_or_None, content_type_or_None)`.
        If `file_bytes_or_None` is None, sends a plain text field `(field_name, text_or_filename)`.
        """
        boundary = f"----AcetateDemoBoundary{int(time.time() * 1000)}"
        buf = io.BytesIO()
        for name, val_or_fname, fbytes, ctype in parts:
            buf.write(f"--{boundary}\r\n".encode("ascii"))
            if fbytes is None:
                buf.write(f'Content-Disposition: form-data; name="{name}"\r\n\r\n'.encode("utf-8"))
                buf.write(val_or_fname.encode("utf-8"))
                buf.write(b"\r\n")
            else:
                safe_fname = val_or_fname.replace('"', "_")
                buf.write(
                    f'Content-Disposition: form-data; name="{name}"; filename="{safe_fname}"\r\n'.encode("utf-8")
                )
                buf.write(f"Content-Type: {ctype or 'application/octet-stream'}\r\n\r\n".encode("ascii"))
                buf.write(fbytes)
                buf.write(b"\r\n")
        buf.write(f"--{boundary}--\r\n".encode("ascii"))
        body = buf.getvalue()
        hdrs = self._headers({"Content-Type": f"multipart/form-data; boundary={boundary}"})
        req = urllib.request.Request(f"{self.base_url}{path}", data=body, headers=hdrs, method="POST")
        try:
            with urllib.request.urlopen(req, timeout=180.0) as resp:
                status = resp.status
                raw = resp.read()
        except urllib.error.HTTPError as err:
            status = err.code
            raw = err.read()
            if status not in expected:
                raise ApiError("POST", path, status, raw.decode("utf-8", errors="replace"))
        if status not in expected:
            raise ApiError("POST", path, status, raw.decode("utf-8", errors="replace"))
        return json.loads(raw.decode("utf-8")) if raw else None

    def login(self, username: str, password: str, user_agent: str | None = None) -> tuple[str, dict[str, Any]]:
        hdrs = {"User-Agent": user_agent} if user_agent else None
        resp = self.request(
            "POST",
            "/api/auth/login",
            json_body={"username": username, "password": password},
            headers=hdrs,
            expected=(200,),
        )
        return resp["token"], resp["user"]

    def logout(self) -> None:
        if self.token:
            try:
                self.post("/api/auth/logout", expected=(204, 200, 401))
            except Exception:
                pass


# ---------------------------------------------------------------------------
# Deterministic synthetic media generators (ffmpeg + ImageMagick)
# ---------------------------------------------------------------------------


def _picture_block(jpeg: bytes, width: int = 600, height: int = 600) -> str:
    """Base64 FLAC METADATA_BLOCK_PICTURE for embedding cover art in Opus Vorbis comments."""
    def lp(b: bytes) -> bytes:
        return struct.pack(">I", len(b)) + b

    block = (
        struct.pack(">I", 3)
        + lp(b"image/jpeg")
        + lp(b"")
        + struct.pack(">IIII", width, height, 24, 0)
        + lp(jpeg)
    )
    return base64.b64encode(block).decode("ascii")


def _audio_expr(seed_idx: int) -> str:
    """Generates a harmonically varied stereo-friendly audio expression unique to `seed_idx`.
    Uses distinct root pitch, chord steps, melody arpeggio, bassline, and tempo so unrelated
    tracks never falsely match in `acetate-audioprint`, while remaining rich in 80-700 Hz
    time-frequency peaks for reliable constellation hashing."""
    roots = [82.41, 87.31, 92.50, 98.00, 103.83, 110.00, 116.54, 123.47, 130.81, 138.59, 146.83, 155.56]
    scales = [
        [0, 3, 7, 10, 12, 15, 19, 22],
        [0, 2, 5, 7, 10, 14, 17, 19],
        [0, 4, 7, 11, 14, 16, 19, 23],
        [0, 3, 5, 8, 12, 15, 17, 20],
        [0, 2, 4, 7, 9, 12, 14, 16],
        [0, 1, 5, 7, 8, 12, 13, 17],
    ]
    bpms = [86, 94, 102, 110, 118, 126, 134, 142, 150]
    root = roots[seed_idx % len(roots)] * (1.0 + 0.013 * ((seed_idx // len(roots)) % 5))
    scale = scales[(seed_idx * 3 + 1) % len(scales)]
    bpm = bpms[(seed_idx * 5 + 2) % len(bpms)]
    bar = 240.0 / bpm
    step = bar / 4.0
    sub = step / 2.0

    # Pick 4 chord roots & 8 melodic notes deterministically from seed_idx
    c_idx = [(seed_idx + i * 2) % 6 for i in range(4)]
    c = [root * (2.0 ** (scale[k] / 12.0)) for k in c_idx]
    m_idx = [(seed_idx * 3 + i * 5 + 1) % len(scale) for i in range(8)]
    m = [root * 2.0 * (2.0 ** (scale[k] / 12.0)) for k in m_idx]

    # Piecewise chord frequency over 4 bars
    cf = (
        f"if(lt(mod(t,{4*bar:.4f}),{bar:.4f}),{c[0]:.3f},"
        f"if(lt(mod(t,{4*bar:.4f}),{2*bar:.4f}),{c[1]:.3f},"
        f"if(lt(mod(t,{4*bar:.4f}),{3*bar:.4f}),{c[2]:.3f},{c[3]:.3f})))"
    )
    # Piecewise melody frequency changing every half-beat
    mf = f"{m[7]:.3f}"
    for i in range(6, -1, -1):
        mf = f"if(lt(mod(t,{8*sub:.4f}),{(i+1)*sub:.4f}),{m[i]:.3f},{mf})"

    # Time-varying harmonic sweep to keep every segment spectrally distinct
    sweep = f"(1+0.08*sin(2*PI*{(0.23 + (seed_idx % 7) * 0.07):.3f}*t))"
    pad = f"(sin(2*PI*{cf}*t)+0.65*sin(2*PI*{cf}*1.5*t)+0.4*sin(2*PI*{cf}*2*t))"
    lead = f"(sin(2*PI*{mf}*{sweep}*t)+0.45*sin(2*PI*{mf}*1.997*t))*exp(-mod(t,{sub:.4f})*4.5)"
    bass = f"sin(2*PI*({cf}*0.5)*t)*(0.5+0.5*exp(-mod(t,{step:.4f})*5))"
    kick = f"0.7*sin(2*PI*(48+95*exp(-mod(t,{step:.4f})*28))*t)*exp(-mod(t,{step:.4f})*8)"
    return f"0.14*{pad}+0.22*{lead}+0.20*{bass}+0.24*{kick}"


class MediaFactory:
    def __init__(self, workdir: Path):
        self.workdir = workdir
        self._audio_seq = 10
        self._img_seq = 10

    def next_audio_seed(self) -> int:
        self._audio_seq += 1
        return self._audio_seq

    def next_img_seed(self) -> int:
        self._img_seq += 1
        return self._img_seq

    def render_image(
        self,
        seed: int,
        size: int = 600,
        fmt: str = "jpg",
        quality: int = 88,
        label: str = "",
        detailed: bool = True,
    ) -> bytes:
        """Generates crisp cover/gallery artwork with ImageMagick."""
        palettes = [
            ("#17253b", "#4e8098", "#d9e8f5"),
            ("#2b193d", "#8c4a6b", "#f4d1ae"),
            ("#132a13", "#4f772d", "#ecf39e"),
            ("#3a1c1a", "#b56576", "#eaac8b"),
            ("#102542", "#2b59c3", "#f87060"),
            ("#1f2421", "#216869", "#9cc5a1"),
            ("#2d1e2f", "#f7b32b", "#fcf6b1"),
            ("#1b1b3a", "#693668", "#f8c7cc"),
        ]
        bg1, bg2, accent = palettes[seed % len(palettes)]
        angle = (seed * 47) % 360
        out = self.workdir / f"img_{seed}_{size}_{quality}_{self.next_img_seed()}.{fmt}"
        args = [
            "magick",
            "-size", f"{size}x{size}",
            f"gradient:{bg1}-{bg2}",
            "-virtual-pixel", "edge",
            "-distort", "SRT", str(angle),
        ]
        if detailed:
            # Crisp geometric motifs + fine grid + subtle film grain so imageprint sharpness
            # analysis sees real high-frequency detail (and can spot upscales cleanly).
            cx = int(size * (0.3 + 0.4 * ((seed * 19) % 10) / 10.0))
            cy = int(size * (0.3 + 0.4 * ((seed * 31) % 10) / 10.0))
            r1 = int(size * 0.28)
            r2 = int(size * 0.16)
            step = max(24, size // 18)
            draws: list[str] = []
            for k in range(step, size, step):
                draws.append(f"line 0,{k} {size},{k}")
                draws.append(f"line {k},0 {k},{size}")
            args += [
                "-stroke", f"{accent}44", "-strokewidth", "1", "-fill", "none",
                "-draw", " ".join(draws),
                "-stroke", accent, "-strokewidth", str(max(2, size // 150)),
                "-fill", f"{bg1}55",
                "-draw", f"circle {cx},{cy} {cx+r1},{cy}",
                "-fill", f"{accent}40",
                "-draw", f"circle {size-cx},{size-cy} {size-cx+r2},{size-cy}",
                "-stroke", "#ffffffaa", "-strokewidth", str(max(1, size // 240)),
                "-draw", f"rectangle {int(size*0.08)},{int(size*0.08)} {int(size*0.92)},{int(size*0.92)}",
                "-seed", str(seed + 1000), "-attenuate", "0.28", "+noise", "Gaussian",
            ]
        if label:
            pts = max(18, size // 22)
            safe = label.replace("\\", "").replace("'", "")
            args += [
                "-gravity", "South",
                "-fill", "#ffffffdd",
                "-pointsize", str(pts),
                "-annotate", f"+0+{int(size*0.1)}", safe,
            ]
        if fmt in ("jpg", "jpeg"):
            args += ["-quality", str(quality)]
        args.append(str(out))
        subprocess.run(args, check=True)
        return out.read_bytes()

    def make_dup_cover_pair(self, kind: str, seed: int, label: str) -> tuple[bytes, bytes, str, str]:
        """Creates one of the 4 duplicate-cover pairs `(bytes_a, bytes_b, fname_a, fname_b)`."""
        base_size = 1200 if kind == "upscaled" else (1000 if kind == "quality" else (800 if kind == "sourced" else 600))
        master_png = self.workdir / f"dup_master_{kind}_{seed}.png"
        master_png.write_bytes(self.render_image(seed, size=base_size, fmt="png", label=label, detailed=True))

        if kind == "identical":
            # 600x600 PNG vs 600x600 q95 JPEG
            a = master_png.read_bytes()
            b_path = self.workdir / f"dup_{kind}_{seed}_b.jpg"
            subprocess.run(["magick", str(master_png), "-quality", "95", str(b_path)], check=True)
            return a, b_path.read_bytes(), "cover_600.png", "cover_600_q95.jpg"
        elif kind == "quality":
            # 1000x1000 PNG vs 600x600 q35 JPEG
            a = master_png.read_bytes()
            b_path = self.workdir / f"dup_{kind}_{seed}_b.jpg"
            subprocess.run(
                ["magick", str(master_png), "-resize", "600x600!", "-sampling-factor", "4:2:0", "-quality", "35", str(b_path)],
                check=True,
            )
            return a, b_path.read_bytes(), "cover_1000.png", "cover_600_q35.jpg"
        elif kind == "upscaled":
            # Native 600x600 PNG vs 300x300 upscaled to 1200x1200 JPEG (triggers likely_upscaled!)
            a_path = self.workdir / f"dup_{kind}_{seed}_native600.png"
            b_path = self.workdir / f"dup_{kind}_{seed}_upscaled1200.jpg"
            subprocess.run(["magick", str(master_png), "-resize", "600x600!", str(a_path)], check=True)
            subprocess.run(
                [
                    "magick", str(master_png),
                    "-resize", "300x300!",
                    "-filter", "Triangle",
                    "-resize", "1200x1200!",
                    "-quality", "90",
                    str(b_path),
                ],
                check=True,
            )
            return a_path.read_bytes(), b_path.read_bytes(), "cover_native_600.png", "cover_upscaled_1200.jpg"
        elif kind == "sourced":
            # 800x800 PNG vs 800x800 q85 JPEG
            a = master_png.read_bytes()
            b_path = self.workdir / f"dup_{kind}_{seed}_b.jpg"
            subprocess.run(["magick", str(master_png), "-quality", "85", str(b_path)], check=True)
            return a, b_path.read_bytes(), "cover_800_bandcamp.png", "cover_800_q85.jpg"
        raise ValueError(f"unknown dup cover pair kind: {kind}")

    def make_wav(self, seed: int, duration: float = 24.0) -> Path:
        expr = _audio_expr(seed)
        path = self.workdir / f"audio_{seed}_{int(duration)}s.wav"
        if path.exists():
            return path
        fade_out_st = max(1.0, duration - 1.5)
        cmd = [
            "ffmpeg", "-hide_banner", "-loglevel", "error", "-y",
            "-f", "lavfi",
            "-i", f"aevalsrc='{expr}|{expr}':s=44100:d={duration:.2f}",
            "-af", f"afade=t=in:d=0.6,afade=t=out:st={fade_out_st:.2f}:d=1.5",
            "-c:a", "pcm_s16le",
            str(path),
        ]
        subprocess.run(cmd, check=True)
        return path

    def encode_from_wav(
        self,
        wav_path: Path,
        fmt: str,
        tags: dict[str, str] | None = None,
        cover_jpeg: bytes | None = None,
        opus_bitrate: str = "64k",
    ) -> bytes:
        out = self.workdir / f"enc_{wav_path.stem}_{self.next_audio_seed()}.{fmt}"
        cmd = ["ffmpeg", "-hide_banner", "-loglevel", "error", "-y", "-i", str(wav_path)]
        meta = dict(tags or {})
        if fmt == "opus":
            if cover_jpeg is not None:
                meta["METADATA_BLOCK_PICTURE"] = _picture_block(cover_jpeg)
            cmd += ["-c:a", "libopus", "-b:a", opus_bitrate, "-ac", "2", "-ar", "48000"]
            for k, v in meta.items():
                cmd += ["-metadata", f"{k}={v}"]
            cmd.append(str(out))
        elif fmt == "flac":
            if cover_jpeg is not None:
                cpath = self.workdir / f"cov_{self.next_img_seed()}.jpg"
                cpath.write_bytes(cover_jpeg)
                cmd += ["-i", str(cpath), "-map", "0:a", "-map", "1:v", "-c:v", "copy", "-disposition:v", "attached_pic"]
            cmd += ["-c:a", "flac", "-ac", "2", "-ar", "44100"]
            for k, v in meta.items():
                cmd += ["-metadata", f"{k}={v}"]
            cmd.append(str(out))
        elif fmt == "wav":
            cmd += ["-c:a", "pcm_s16le"]
            for k, v in meta.items():
                cmd += ["-metadata", f"{k}={v}"]
            cmd.append(str(out))
        else:
            raise ValueError(f"unsupported audio format: {fmt}")
        subprocess.run(cmd, check=True)
        return out.read_bytes()

    def make_audio(
        self,
        seed: int,
        duration: float = 16.0,
        fmt: str = "opus",
        tags: dict[str, str] | None = None,
        cover_jpeg: bytes | None = None,
        opus_bitrate: str = "64k",
    ) -> bytes:
        wav = self.make_wav(seed, duration=duration)
        return self.encode_from_wav(wav, fmt=fmt, tags=tags, cover_jpeg=cover_jpeg, opus_bitrate=opus_bitrate)

    def make_video(self, seed: int, duration: float = 4.0) -> bytes:
        """Generates a 4s synthetic H.264 + AAC .mp4 video."""
        out = self.workdir / f"vid_{seed}_{self.next_audio_seed()}.mp4"
        expr = _audio_expr(seed)
        cmd = [
            "ffmpeg", "-hide_banner", "-loglevel", "error", "-y",
            "-f", "lavfi", "-i", f"testsrc2=size=640x360:rate=24:duration={duration:.2f}",
            "-f", "lavfi", "-i", f"aevalsrc='{expr}|{expr}':s=44100:d={duration:.2f}",
            "-c:v", "libx264", "-pix_fmt", "yuv420p", "-preset", "ultrafast", "-crf", "28",
            "-c:a", "aac", "-b:a", "96k",
            "-movflags", "+faststart",
            "-shortest",
            str(out),
        ]
        subprocess.run(cmd, check=True)
        return out.read_bytes()


# ---------------------------------------------------------------------------
# Seeder implementation (Stages 1 - 13)
# ---------------------------------------------------------------------------


class DemoSeeder:
    def __init__(self, api: AcetateClient, db: PsqlHelper, media: MediaFactory, admin_user: str, admin_password: str):
        self.api = api
        self.db = db
        self.media = media
        self.admin_user = admin_user
        self.admin_password = admin_password

        self.admin_id: str = ""
        self.groups: dict[str, str] = {}
        self.users: dict[str, str] = {}
        self.artists: dict[str, str] = {}
        self.albums: dict[str, str] = {}
        self.tracks: dict[str, str] = {}
        self.groupings: dict[str, str] = {}
        self.extras: dict[str, str] = {}
        self.lost_songs: dict[str, str] = {}
        self.sources: dict[str, str] = {}
        self.covers: dict[str, str] = {}

    def run(self) -> None:
        me = self.api.get("/api/auth/me")
        self.admin_id = me["id"]

        self.seed_01_users_groups_sessions()
        self.seed_02_vocabulary()
        self.seed_03_artists()
        self.seed_04_albums()
        self.seed_05_tracks_and_lost_songs()
        self.seed_06_groupings()
        self.seed_07_extras()
        self.seed_08_review_flags_and_track_proposals()
        self.seed_09_tool_proposals()
        self.seed_10_duplicate_covers()
        self.seed_11_ingest_problems()
        self.seed_12_trash()
        self.seed_13_playlists_shares_staged_cover()

    # ---- Helper lookups (idempotency) ----

    def find_artist(self, name: str, disambiguation: str | None = None, include_merged: bool = False) -> str | None:
        conds = [f"lower(name) = lower({sql_quote(name)})"]
        if not include_merged:
            conds.append("merged_into IS NULL")
        if disambiguation is not None:
            conds.append(f"lower(disambiguation) = lower({sql_quote(disambiguation)})")
        return self.db.scalar(f"SELECT id FROM artists WHERE {' AND '.join(conds)} ORDER BY id LIMIT 1")

    def ensure_artist(self, name: str, disambiguation: str = "", aliases: list[str] | None = None) -> str:
        existing = self.find_artist(name, disambiguation if disambiguation else None)
        if existing:
            return existing
        payload: dict[str, Any] = {"name": name, "disambiguation": disambiguation}
        if aliases:
            payload["aliases"] = [{"name": a} for a in aliases]
        res = self.api.post("/api/artists", payload)
        return res["id"]

    def find_album(self, title: str, include_merged: bool = False) -> str | None:
        cond = "" if include_merged else "AND merged_into IS NULL"
        return self.db.scalar(
            f"SELECT id FROM albums WHERE lower(title) = lower({sql_quote(title)}) {cond} ORDER BY id LIMIT 1"
        )

    def ensure_album(
        self,
        title: str,
        kind: str,
        release_date: str | None = None,
        credits: list[dict[str, Any]] | None = None,
    ) -> str:
        existing = self.find_album(title)
        if existing:
            return existing
        payload: dict[str, Any] = {
            "title": title,
            "kind": kind,
            "release_date": release_date,
            "credits": credits or [],
        }
        res = self.api.post("/api/albums", payload)
        return res["id"]

    def find_track(self, title: str, include_merged: bool = False) -> str | None:
        cond = "" if include_merged else "AND merged_into IS NULL"
        return self.db.scalar(
            f"SELECT id FROM tracks WHERE lower(title) = lower({sql_quote(title)}) {cond} ORDER BY id LIMIT 1"
        )

    def find_track_by_filename(self, filename: str, include_merged: bool = False) -> str | None:
        cond = "" if include_merged else "AND t.merged_into IS NULL"
        return self.db.scalar(
            f"SELECT t.id FROM tracks t JOIN files f ON f.id = t.file_id "
            f"WHERE f.uploaded_filename = {sql_quote(filename)} {cond} ORDER BY t.id LIMIT 1"
        )

    def find_track_by_source(self, platform: str, external_id: str) -> str | None:
        return self.db.scalar(
            f"SELECT s.track_id FROM sources s JOIN tracks t ON t.id = s.track_id "
            f"WHERE s.platform = {sql_quote(platform)} AND s.external_id = {sql_quote(external_id)} "
            f"AND s.trashed_at IS NULL AND t.merged_into IS NULL LIMIT 1"
        )

    def upload_track_once(
        self,
        filename: str,
        seed: int,
        tags: dict[str, str],
        origin: dict[str, Any],
        sources: list[dict[str, Any]] | None = None,
        status: str = "released",
        restrict_to: list[str] | None = None,
        duration: float = 16.0,
        fmt: str = "opus",
        cover_jpeg: bytes | None = None,
        wav_path: Path | None = None,
        lookup_title: str | None = None,
        album_id: str | None = None,
    ) -> tuple[str, bool]:
        """Uploads a synthetic track via `POST /api/ingest` (when `album_id` is given to
        attach cleanly to an existing album) or `POST /api/upload`. Returns `(track_id, created_now)`."""
        existing = self.find_track_by_filename(filename)
        if not existing and lookup_title:
            existing = self.find_track(lookup_title)
        if existing:
            return existing, False

        if wav_path is not None:
            audio = self.media.encode_from_wav(wav_path, fmt=fmt, tags=tags, cover_jpeg=cover_jpeg)
        else:
            audio = self.media.make_audio(seed, duration=duration, fmt=fmt, tags=tags, cover_jpeg=cover_jpeg)

        ctype = {"opus": "audio/ogg", "flac": "audio/flac", "wav": "audio/wav"}[fmt]

        if album_id is not None:
            desc: dict[str, Any] = {
                "origin": origin,
                "status": status,
                "album": {"id": album_id},
            }
            if sources:
                desc["track"] = {"sources": sources}
            if restrict_to is not None:
                desc["restrict_to"] = restrict_to
            res = self.api.multipart(
                "/api/ingest",
                [
                    ("description", json.dumps(desc), None, None),
                    ("file", filename, audio, ctype),
                ],
            )
            if not res or res.get("status") not in ("created", "duplicate") or not res.get("track_id"):
                raise RuntimeError(f"ingest of {filename} failed: {res}")
            return res["track_id"], res["status"] == "created"

        parts: list[tuple[str, str, bytes | None, str | None]] = [("status", status, None, None)]
        if restrict_to is not None:
            parts.append(("restrict_to", json.dumps(restrict_to), None, None))
        parts.append(("origin", json.dumps(origin), None, None))
        if sources:
            parts.append(("sources", json.dumps(sources), None, None))
        parts.append(("file", filename, audio, ctype))

        res = self.api.multipart("/api/upload", parts)
        if not res or res[0]["status"] not in ("created", "duplicate") or not res[0].get("track_id"):
            raise RuntimeError(f"upload of {filename} failed: {res}")
        return res[0]["track_id"], res[0]["status"] == "created"

    def find_grouping(self, name: str) -> str | None:
        return self.db.scalar(f"SELECT id FROM groupings WHERE lower(name) = lower({sql_quote(name)}) LIMIT 1")

    def ensure_grouping(self, kind: str, name: str, description: str) -> str:
        existing = self.find_grouping(name)
        if existing:
            return existing
        res = self.api.post("/api/groupings", {"kind": kind, "name": name, "description": description, "reason": "Demo seed"})
        return res["id"]

    def find_extra(self, name: str, include_merged: bool = False) -> str | None:
        cond = "" if include_merged else "AND merged_into IS NULL AND trashed_at IS NULL"
        return self.db.scalar(
            f"SELECT id FROM extras WHERE lower(name) = lower({sql_quote(name)}) {cond} ORDER BY id LIMIT 1"
        )

    def ensure_extra(
        self,
        name: str,
        kind: str,
        links: list[dict[str, Any]] | None = None,
        description: str = "",
        source: str = "",
        access: dict[str, Any] | None = None,
    ) -> tuple[str, bool]:
        existing = self.find_extra(name)
        if existing:
            return existing, False
        payload: dict[str, Any] = {
            "name": name,
            "kind": kind,
            "links": links or [],
            "description": description,
            "source": source,
            "reason": "Demo seed",
        }
        if access is not None:
            payload["access"] = access
        res = self.api.post("/api/extras", payload)
        return res["id"], True

    def ensure_extra_file(self, extra_id: str, filename: str, data: bytes | Callable[[], bytes], ctype: str = "application/octet-stream") -> str:
        detail = self.api.get(f"/api/extras/{extra_id}")
        for f in detail["files"]:
            if f["name"] == filename:
                return f["id"]
        raw = data() if callable(data) else data
        res = self.api.multipart(
            f"/api/extras/{extra_id}/files",
            [
                ("reason", "Demo seed file", None, None),
                ("file", filename, raw, ctype),
            ],
        )
        if res["files"]:
            return res["files"][0]
        # Already stored on this extra
        detail = self.api.get(f"/api/extras/{extra_id}")
        for f in detail["files"]:
            if f["name"] == filename:
                return f["id"]
        raise RuntimeError(f"failed to attach file {filename} to extra {extra_id}: {res}")

    def ensure_lost_song(
        self,
        name: str,
        artist_ids: list[str],
        lost: dict[str, Any],
        description: str = "",
        sources: list[dict[str, Any]] | None = None,
    ) -> tuple[str, bool]:
        existing = self.find_extra(name)
        if existing:
            return existing, False
        res = self.api.post(
            "/api/lost-songs",
            {
                "name": name,
                "artist_ids": artist_ids,
                "lost": lost,
                "description": description,
                "sources": sources or [],
                "reason": "Demo seed",
            },
        )
        return res["id"], True

    def add_source(self, owner_kind: str, owner_id: str, platform: str, data: dict[str, Any], secondary: bool | None = None) -> str:
        path_map = {
            "track": f"/api/tracks/{owner_id}/sources",
            "album": f"/api/albums/{owner_id}/sources",
            "artist": f"/api/artists/{owner_id}/sources",
            "grouping": f"/api/groupings/{owner_id}/sources",
            "extra": f"/api/extras/{owner_id}/sources",
            "cover": f"/api/covers/{owner_id}/sources",
        }
        payload: dict[str, Any] = {"platform": platform, "data": data}
        if secondary is not None:
            payload["secondary_source"] = secondary
        res = self.api.post(path_map[owner_kind], payload)
        return res["source_id"]

    def ensure_note(self, owner_key: str, owner_id: str, title: str, body: str, edited_body: str | None = None, hidden: bool = False) -> str:
        col = {"track_id": "track_id", "album_id": "album_id", "artist_id": "artist_id"}[owner_key]
        existing = self.db.scalar(
            f"SELECT id FROM notes WHERE {col} = {sql_quote(owner_id)}::uuid AND title = {sql_quote(title)} LIMIT 1"
        )
        if existing:
            return existing
        res = self.api.post("/api/notes", {owner_key: owner_id, "title": title, "body": body, "reason": "Demo note"})
        nid, rev = res["id"], res["revision_id"]
        if edited_body is not None:
            self.api.put(f"/api/notes/{nid}", {"base_revision_id": rev, "title": title, "body": edited_body, "reason": "Expanded note details"})
        if hidden:
            self.api.post(f"/api/notes/{nid}/hidden", {"hidden": True, "reason": "Superseded draft note"})
        return nid

    def track_has_proposal(self, track_id: str, key: str) -> bool:
        return (
            self.db.scalar(
                f"SELECT 1 FROM review_flags WHERE track_id = {sql_quote(track_id)}::uuid "
                f"AND kind = 'proposal' AND related ->> 'key' = {sql_quote(key)} LIMIT 1"
            )
            is not None
        )

    def has_proposal(self, kind: str, key: str) -> bool:
        return (
            self.db.scalar(
                f"SELECT 1 FROM proposals WHERE kind = {sql_quote(kind)} "
                f"AND proposal ->> 'key' = {sql_quote(key)} LIMIT 1"
            )
            is not None
        )

    # ------------------------------------------------------------------
    # Stage 1: Users, Groups, and Multiple Admin Sessions
    # ------------------------------------------------------------------
    def seed_01_users_groups_sessions(self) -> None:
        print("[1/13] Users, groups & admin sessions...", flush=True)
        existing_groups = {g["name"]: g for g in self.api.get("/api/groups")}
        group_specs = [
            (
                "editor",
                "Can upload, edit metadata/sources, manage extras, and create shares",
                [
                    "browse", "stream", "upload", "edit_metadata", "view_history",
                    "restore_revision", "edit_relations", "replace_file",
                    "edit_sources", "edit_files", "share", "download_original",
                ],
            ),
            ("listener", "Standard listener (browse and stream only)", ["browse", "stream"]),
            ("vault", "Restricted archive access group", ["browse", "stream", "download_original"]),
        ]
        for name, desc, perms in group_specs:
            if name in existing_groups:
                self.groups[name] = existing_groups[name]["id"]
            else:
                created = self.api.post("/api/groups", {"name": name, "description": desc, "permissions": perms})
                self.groups[name] = created["id"]

        existing_users = {u["username"].lower(): u for u in self.api.get("/api/users")}
        user_specs = [
            ("editor", "editoreditor", ["editor"]),
            ("listener", "listener123", ["listener"]),
            ("vaultmember", "vaultmember", ["vault"]),
        ]
        for username, password, groups in user_specs:
            if username in existing_users:
                self.users[username] = existing_users[username]["id"]
            else:
                created = self.api.post("/api/users", {"username": username, "password": password, "groups": groups})
                self.users[username] = created["id"]

        # Ensure admin has 2 distinct active device sessions for Settings -> Account
        sessions = self.api.get("/api/auth/sessions")
        existing_uas = {s.get("user_agent") or "" for s in sessions}
        for ua in ("Acetate Desktop (Demo Linux)", "Acetate Android (Demo Phone)"):
            if ua not in existing_uas:
                self.api.login(self.admin_user, self.admin_password, user_agent=ua)

    # ------------------------------------------------------------------
    # Stage 2: Custom Vocabulary
    # ------------------------------------------------------------------
    def seed_02_vocabulary(self) -> None:
        print("[2/13] Custom vocabulary...", flush=True)
        existing = {(w["list"], w["word"]) for w in self.api.get("/api/vocabulary")}
        words = [
            {
                "list": "review_kind",
                "word": "needs_remaster_check",
                "label": "Needs remaster check",
                "description": "Flagged for audio remastering or loudness verification",
            },
            {
                "list": "extra_kind",
                "word": "artwork",
                "label": "Artwork",
                "description": "Scans, press photos, posters, and liner notes",
            },
            {
                "list": "status",
                "word": "bootleg",
                "label": "Bootleg",
                "description": "Unofficial live or fan-compiled recording",
            },
            {
                "list": "credit_role",
                "word": "mixer",
                "label": "Mixer",
                "description": "Mixing engineer",
            },
        ]
        for w in words:
            if (w["list"], w["word"]) not in existing:
                self.api.post("/api/vocabulary", w)

    # ------------------------------------------------------------------
    # Stage 3: Artists
    # ------------------------------------------------------------------
    def seed_03_artists(self) -> None:
        print("[3/13] Showcase & scenario artists...", flush=True)

        # Core artists (reuse if make-demo-library.py already created them)
        vc_id = self.ensure_artist("Velvet Choir")
        self.artists["Velvet Choir"] = vc_id

        # Enrich Velvet Choir to >= 3 revisions, disambiguation, 2+ aliases, 4 platform sources, edited note
        vc = self.api.get(f"/api/artists/{vc_id}")
        revs = vc.get("revisions") or []
        target_aliases = {"Velvet Choir (UK)", "V. Choir"}
        have_aliases = {a["name"] for a in vc["aliases"]}
        if len(revs) < 3 or vc["disambiguation"] != "Manchester dream-pop trio" or not target_aliases.issubset(have_aliases):
            # Step 1: intermediate revision if needed to guarantee >= 3 total revisions
            if len(revs) < 2:
                rev_id = vc["revision_id"]
                aliases_payload = [{"id": a["id"], "name": a["name"]} for a in vc["aliases"]]
                if "Velvet Choir (UK)" not in have_aliases:
                    aliases_payload.append({"name": "Velvet Choir (UK)"})
                self.api.put(
                    f"/api/artists/{vc_id}",
                    {
                        "base_revision_id": rev_id,
                        "name": "Velvet Choir",
                        "disambiguation": "Manchester dream-pop band",
                        "aliases": aliases_payload,
                        "reason": "Add disambiguation and UK regional alias",
                    },
                )
                vc = self.api.get(f"/api/artists/{vc_id}")
            # Final canonical showcase state
            rev_id = vc["revision_id"]
            by_name = {a["name"]: a["id"] for a in vc["aliases"]}
            final_aliases = [{"id": a["id"], "name": a["name"]} for a in vc["aliases"]]
            for alias_name in ("Velvet Choir (UK)", "V. Choir"):
                if alias_name not in by_name:
                    final_aliases.append({"name": alias_name})
            self.api.put(
                f"/api/artists/{vc_id}",
                {
                    "base_revision_id": rev_id,
                    "name": "Velvet Choir",
                    "disambiguation": "Manchester dream-pop trio",
                    "aliases": final_aliases,
                    "reason": "Refine disambiguation to trio and add short alias V. Choir",
                },
            )
            vc = self.api.get(f"/api/artists/{vc_id}")

        for a in vc["aliases"]:
            if a["name"] == "V. Choir":
                self.artists["V. Choir:alias"] = a["id"]

        self.add_source("artist", vc_id, "soundcloud", {"artist_id": 910001, "artist_permalinks": ["velvet-choir"], "artist_permalink": "velvet-choir"})
        self.add_source("artist", vc_id, "bandcamp", {"band_id": 920001, "url": "https://velvetchoir.bandcamp.com", "subdomain": "velvetchoir"})
        self.add_source("artist", vc_id, "spotify", {"artist_id": "4VlvCh01rDem0Art1st001"})
        self.add_source("artist", vc_id, "youtube", {"channel": "UCVelvetChoirDemo00001"})
        self.ensure_note(
            "artist_id",
            vc_id,
            "Recording History",
            "Formed in Manchester in 2020 by three tape-loop enthusiasts.",
            edited_body=(
                "Formed in Manchester in 2020 by three tape-loop enthusiasts. "
                "Recorded Harbor Glass EP (2023) and the double-disc Saltwater Sessions (2023) "
                "on 8-track reel-to-reel at Harbor Analog Studios."
            ),
        )
        # Star & rate Velvet Choir (only if not already set)
        if not vc["annotation"]["starred"]:
            self.api.post(f"/api/artists/{vc_id}/star")
        if vc["annotation"]["rating"] != 10:
            self.api.put(f"/api/artists/{vc_id}/rating", {"rating": 10})

        # Two same-name artists: "Kestrel" (MUST exist before uploading Kestrel tracks!)
        self.artists["Kestrel (Bristol)"] = self.ensure_artist("Kestrel", disambiguation="Bristol ambient producer")
        self.artists["Kestrel (Oslo)"] = self.ensure_artist("Kestrel", disambiguation="Oslo dream-pop duo")

        # Supporting artists (reuse if present from make-demo-library.py)
        for name in ("Pale Atlas", "Marlowe", "Sable Strand", "Juno Lind", "808 Ferro", "Wren Lund"):
            self.artists[name] = self.ensure_artist(name)

        # Duplicate artist ready for merge & targeted by artist merge proposal
        dup_pa = self.ensure_artist("Pale Atlas (Duplicate)", disambiguation="Duplicate import spelling")
        self.artists["Pale Atlas (Duplicate)"] = dup_pa
        self.add_source("artist", dup_pa, "bandcamp", {"band_id": 920009, "url": "https://paleatlas-dup.bandcamp.com", "subdomain": "paleatlas-dup"})

        # Collective-candidate artist (tracks, album, source, extra -> ready for ToCollective)
        tc_id = self.ensure_artist("Tidepool Collective", disambiguation="Tape label / collective candidate")
        self.artists["Tidepool Collective"] = tc_id
        self.add_source("artist", tc_id, "soundcloud", {"artist_id": 910020, "artist_permalinks": ["tidepool-collective"]})

        # Orphan artist (0 tracks, 0 albums, 0 groupings, 0 extras -> Review "Nobody uses")
        self.artists["Orchard Ghost"] = self.ensure_artist("Orchard Ghost", disambiguation="Unused artist record")

        # Artist with 0 tracks/albums + 1 attached non-lost extra (hidden-extras UX test)
        sv_id = self.ensure_artist("Silent Visualist", disambiguation="Sleeve art & photography collaborator")
        self.artists["Silent Visualist"] = sv_id

        # Artist holding misplaced SoundCloud accounts (910050 label move, 910051 reposter remove)
        jl_id = self.artists["Juno Lind"]
        self.add_source("artist", jl_id, "soundcloud", {"artist_id": 910050, "artist_permalinks": ["glassline-label-archive"]})
        self.add_source("artist", jl_id, "soundcloud", {"artist_id": 910051, "artist_permalinks": ["daily-dream-reposts"]})

        # Artist with an ID-less SoundCloud permalink source (accounts/without-id)
        wl_id = self.artists["Wren Lund"]
        has_idless = self.db.scalar(
            f"SELECT id FROM sources WHERE artist_id = {sql_quote(wl_id)}::uuid "
            f"AND platform = 'soundcloud' AND external_id IS NULL AND trashed_at IS NULL LIMIT 1"
        )
        if not has_idless:
            self.add_source("artist", wl_id, "soundcloud", {"artist_permalinks": ["wren-lund-tapes"]})

    # ------------------------------------------------------------------
    # Stage 4: Albums
    # ------------------------------------------------------------------
    def seed_04_albums(self) -> None:
        print("[4/13] Showcase & scenario albums...", flush=True)
        vc = self.artists["Velvet Choir"]
        jl = self.artists["Juno Lind"]
        tc = self.artists["Tidepool Collective"]

        # 1. Multi-disc showcase album: Saltwater Sessions (album)
        ss_id = self.ensure_album(
            "Saltwater Sessions",
            kind="album",
            release_date="2023",
            credits=[{"artist_id": vc, "role": "primary"}],
        )
        self.albums["Saltwater Sessions"] = ss_id
        ss = self.api.get(f"/api/albums/{ss_id}")
        if len(ss.get("revisions") or []) < 2 or ss.get("release_date") != "2023-09-15":
            self.api.put(
                f"/api/albums/{ss_id}",
                {
                    "base_revision_id": ss["revision_id"],
                    "title": "Saltwater Sessions",
                    "kind": "album",
                    "release_date": "2023-09-15",
                    "credits": [{"artist_id": vc, "role": "primary"}],
                    "reason": "Set full release date from vinyl pressing sheet",
                },
            )
            ss = self.api.get(f"/api/albums/{ss_id}")

        # 3 distinct covers with descriptions & cover source on Saltwater Sessions
        if len(ss["covers"]) < 3:
            cover_specs = [
                (201, "Saltwater Sessions", "Front cover (deluxe 2xLP edition)"),
                (202, "Saltwater Back", "Back cover tracklist scan"),
                (203, "Saltwater Gatefold", "Inner gatefold lyric sheet"),
            ]
            existing_descs = {c.get("description") for c in ss["covers"]}
            for seed, lbl, desc in cover_specs:
                if desc in existing_descs:
                    continue
                img = self.media.render_image(seed, size=700, fmt="png", label=lbl)
                added = self.api.multipart(
                    f"/api/albums/{ss_id}/covers",
                    [("description", desc, None, None), ("file", f"saltwater_{seed}.png", img, "image/png")],
                )
                if seed == 201:
                    self.covers["saltwater_main"] = added["id"]
                    self.add_source(
                        "cover",
                        added["id"],
                        "bandcamp",
                        {"art_id": 880001, "url": "https://f4.bcbits.com/img/a0880001_10.jpg"},
                    )
            ss = self.api.get(f"/api/albums/{ss_id}")
        if ss["covers"]:
            self.covers["saltwater_main"] = ss["covers"][0]["id"]

        # Album sources: Bandcamp, SoundCloud, Spotify, Qobuz
        self.add_source("album", ss_id, "bandcamp", {"album_id": 930001, "url": "https://velvetchoir.bandcamp.com/album/saltwater-sessions", "band_id": 920001, "release_date": "2023-09-15"})
        self.add_source("album", ss_id, "soundcloud", {"album_id": 931001, "album_permalinks": ["velvet-choir/sets/saltwater-sessions"]})
        self.add_source("album", ss_id, "spotify", {"album_id": "5SltWtrSssnsDem0Alb001", "upc": "00123456789012"})
        self.add_source("album", ss_id, "custom", {"label": "qobuz", "url": "https://www.qobuz.com/us-en/album/saltwater-sessions-velvet-choir/0012345678901"})
        self.ensure_note(
            "album_id",
            ss_id,
            "Pressing Notes",
            "Double 180g sea-glass vinyl edition. Disc 1 contains the studio album; Disc 2 gathers live harbor room sessions.",
        )
        if not ss["annotation"]["starred"]:
            self.api.post(f"/api/albums/{ss_id}/star")
        if ss["annotation"]["rating"] != 9:
            self.api.put(f"/api/albums/{ss_id}/rating", {"rating": 9})

        # 2. EP: Harbor Glass EP (also gets a deliberately wrong source for an album proposal!)
        hg_id = self.ensure_album(
            "Harbor Glass EP",
            kind="ep",
            release_date="2023-04-14",
            credits=[{"artist_id": vc, "role": "primary"}],
        )
        self.albums["Harbor Glass EP"] = hg_id
        wrong_src = self.add_source(
            "album",
            hg_id,
            "bandcamp",
            {"album_id": 999999, "url": "https://wrongband.bandcamp.com/album/unrelated-ep"},
        )
        self.sources["harbor_glass_wrong_bandcamp"] = wrong_src

        # 3. Single: Amber Pier (lone-single album)
        self.albums["Amber Pier"] = self.ensure_album(
            "Amber Pier",
            kind="single",
            release_date="2024-01-19",
            credits=[{"artist_id": vc, "role": "primary"}],
        )

        # 4. Mixtape: Late Night Tapes Vol. 1
        self.albums["Late Night Tapes Vol. 1"] = self.ensure_album(
            "Late Night Tapes Vol. 1",
            kind="mixtape",
            release_date="2022-11-03",
            credits=[{"artist_id": vc, "role": "primary"}],
        )

        # 5. Compilation: Saltwater Anthology
        sa_id = self.ensure_album(
            "Saltwater Anthology",
            kind="compilation",
            release_date="2024-06-21",
            credits=[{"artist_id": vc, "role": "primary"}, {"artist_id": jl, "role": "primary"}],
        )
        self.albums["Saltwater Anthology"] = sa_id
        # Ensure Saltwater Anthology has a real compilation kind even if track upload created it earlier
        sa = self.api.get(f"/api/albums/{sa_id}")
        if sa["kind"] != "compilation":
            self.api.put(
                f"/api/albums/{sa_id}",
                {
                    "base_revision_id": sa["revision_id"],
                    "title": "Saltwater Anthology",
                    "kind": "compilation",
                    "release_date": "2024-06-21",
                    "credits": [{"artist_id": vc, "role": "primary"}, {"artist_id": jl, "role": "primary"}],
                    "reason": "Set kind to compilation",
                },
            )

        # 6. Duplicate album pair sharing matching track titles (for AlbumMergeView)
        self.albums["Nocturne Drift"] = self.ensure_album(
            "Nocturne Drift",
            kind="ep",
            release_date="2024-02-10",
            credits=[{"artist_id": vc, "role": "primary"}],
        )
        self.albums["Nocturne Drift (Bandcamp Edition)"] = self.ensure_album(
            "Nocturne Drift (Bandcamp Edition)",
            kind="ep",
            release_date="2024-02-10",
            credits=[{"artist_id": vc, "role": "primary"}],
        )

        # 7. Orphan 0-track album with 1 note + 1 extra (Review "Nobody uses" + empty-album UX check)
        us_id = self.ensure_album(
            "Unfinished Sketches EP",
            kind="ep",
            release_date="2021",
            credits=[{"artist_id": vc, "role": "primary"}],
        )
        self.albums["Unfinished Sketches EP"] = us_id
        self.ensure_note(
            "album_id",
            us_id,
            "Session Log",
            "Four rough cassette sketches recorded in winter 2021; audio masters still awaiting transfer.",
        )

        # 8. Collective-candidate album & Coverless Notes EP (kept intentionally coverless!)
        self.albums["Tidepool Compilation Vol. 1"] = self.ensure_album(
            "Tidepool Compilation Vol. 1",
            kind="compilation",
            release_date="2022-07-01",
            credits=[{"artist_id": tc, "role": "primary"}],
        )
        self.albums["Coverless Notes EP"] = self.ensure_album(
            "Coverless Notes EP",
            kind="ep",
            release_date="2023-05-05",
            credits=[{"artist_id": vc, "role": "primary"}],
        )

    # ------------------------------------------------------------------
    # Stage 5: Synthetic Tracks & Lost Songs
    # ------------------------------------------------------------------
    def seed_05_tracks_and_lost_songs(self) -> None:
        print("[5/13] Synthetic tracks, kitchen-sink track, merges & lost songs...", flush=True)
        vc = self.artists["Velvet Choir"]
        vc_alias = self.artists["V. Choir:alias"]
        jl = self.artists["Juno Lind"]
        ferro = self.artists["808 Ferro"]
        pa = self.artists["Pale Atlas"]
        vault_gid = self.groups["vault"]

        ss_id = self.albums["Saltwater Sessions"]
        hg_id = self.albums["Harbor Glass EP"]
        ap_id = self.albums["Amber Pier"]
        lnt_id = self.albums["Late Night Tapes Vol. 1"]
        sa_id = self.albums["Saltwater Anthology"]

        # ---- 5A. Accepted & Proposed Lost Songs (created before found-track source so trigger fires!) ----
        ls_undertow, _ = self.ensure_lost_song(
            "Midnight Undertow (Lost Mix)",
            artist_ids=[vc],
            lost={"status": "lost", "artists_shown": "Velvet Choir", "release_date": "2020-08", "duration_ms": 198000},
            description="Deleted early SoundCloud mix shared briefly in August 2020.",
            sources=[{"platform": "soundcloud", "data": {"song_id": 880101, "song_permalinks": ["velvet-choir/midnight-undertow-lost-mix"]}}],
        )
        self.lost_songs["Midnight Undertow (Lost Mix)"] = ls_undertow

        ls_copper, _ = self.ensure_lost_song(
            "Copper Rain (2019 SoundCloud Demo)",
            artist_ids=[vc],
            lost={"status": "lost", "artists_shown": "Velvet Choir", "release_date": "2019"},
            description="Early 2019 SoundCloud demo with incomplete date/length metadata.",
            sources=[
                {"platform": "soundcloud", "data": {"song_id": 880102, "song_permalinks": ["velvet-choir/copper-rain-demo"]}},
                {"platform": "youtube", "data": {"song_id": "WrngLstSng1"}},
            ],
        )
        self.lost_songs["Copper Rain (2019 SoundCloud Demo)"] = ls_copper
        copper_detail = self.api.get(f"/api/extras/{ls_copper}")
        for s in copper_detail["sources"]:
            if s["platform"] == "youtube" and s.get("external_id") == "WrngLstSng1":
                self.sources["copper_rain_wrong_yt"] = s["id"]

        ls_snippet, _ = self.ensure_lost_song(
            "Static Bloom (15s Instagram Snippet)",
            artist_ids=[vc, jl],
            lost={"status": "snippet", "artists_shown": "Velvet Choir feat. Juno Lind", "release_date": "2022-03-11", "duration_ms": 15000},
            description="Short preview posted to Instagram Stories during Harbor Glass sessions.",
            sources=[{"platform": "custom", "data": {"label": "instagram", "description": "Story preview posted March 2022"}}],
        )
        self.lost_songs["Static Bloom (15s Instagram Snippet)"] = ls_snippet
        self.ensure_extra_file(ls_snippet, "static_bloom_ig_snippet.opus", lambda: self.media.make_audio(150, duration=12.0, fmt="opus"), "audio/ogg")
        self.ensure_extra_file(ls_snippet, "static_bloom_cover.jpg", lambda: self.media.render_image(150, size=600, fmt="jpg", label="Static Bloom"), "image/jpeg")

        # Accepted lost song used for stale lost_song proposal
        ls_stale, _ = self.ensure_lost_song(
            "Tidewater Echo (2018 Demo)",
            artist_ids=[pa],
            lost={"status": "lost", "artists_shown": "Pale Atlas", "release_date": "2018"},
            description="Referenced in 2018 gig flyer; metadata updated manually after tool run.",
            sources=[{"platform": "soundcloud", "data": {"song_id": 880104, "song_permalinks": ["pale-atlas/tidewater-echo"]}}],
        )
        self.lost_songs["Tidewater Echo (2018 Demo)"] = ls_stale

        # 3 Proposed lost songs (Review -> "Proposed lost songs")
        for pname, aids, shown, rdate, psrc in [
            (
                "Glass Highway (Deleted Upload)",
                [vc],
                "Velvet Choir",
                "2020-02-14",
                {"platform": "soundcloud", "data": {"song_id": 880201, "song_permalinks": ["velvet-choir/glass-highway"]}},
            ),
            (
                "Harbor Bells (Live Bootleg)",
                [vc, jl],
                "Velvet Choir & Juno Lind",
                "2021-11",
                {"platform": "youtube", "data": {"song_id": "HrbrBllsLv1"}},
            ),
            (
                "Wires in Winter (Demo)",
                [pa],
                "Pale Atlas",
                "2019-12",
                {"platform": "soundcloud", "data": {"song_id": 880203, "song_permalinks": ["pale-atlas/wires-in-winter"]}},
            ),
        ]:
            lid, _ = self.ensure_lost_song(
                pname,
                artist_ids=aids,
                lost={"status": "proposed", "artists_shown": shown, "release_date": rdate},
                description="Discovered in archived platform crawl; awaiting review.",
                sources=[psrc],
            )
            self.lost_songs[pname] = lid

        # ---- 5A-bis. Merged artist ("Marlowe feat. Sable Strand" -> "Marlowe", flag_for_review=true) ----
        merged_artist_id = self.find_artist("Marlowe feat. Sable Strand", include_merged=True)
        if not merged_artist_id:
            ma_id = self.api.post("/api/artists", {"name": "Marlowe feat. Sable Strand", "disambiguation": "Compound credit to split"})["id"]
            cov = self.media.render_image(101, size=600, fmt="jpg", label="Silver Harbor Dusk")
            tid, _ = self.upload_track_once(
                "silver_harbor_dusk.opus",
                seed=101,
                tags={
                    "title": "Silver Harbor Dusk",
                    "artist": "Marlowe feat. Sable Strand",
                    "album": "Saltwater Anthology",
                    "date": "2024-06-21",
                    "genre": "Dream Pop",
                },
                origin={"platform": "bandcamp", "data": {"song_id": 820101, "url": "https://marlowe.bandcamp.com/track/silver-harbor-dusk"}},
                cover_jpeg=cov,
                lookup_title="Silver Harbor Dusk",
                album_id=sa_id,
            )
            self.tracks["Silver Harbor Dusk"] = tid
            self.api.post(
                f"/api/artists/{ma_id}/merge",
                {
                    "into": self.artists["Marlowe"],
                    "keep_name_as_alias": False,
                    "flag_for_review": True,
                    "reason": "Merge compound credit into Marlowe; re-credit Sable Strand as featured",
                },
            )
            self.artists["Marlowe feat. Sable Strand"] = ma_id
        else:
            self.artists["Marlowe feat. Sable Strand"] = merged_artist_id
            tid = self.find_track("Silver Harbor Dusk")
            if tid:
                self.tracks["Silver Harbor Dusk"] = tid

        # ---- 5B. Kitchen-sink showcase track: "Lanterns Over Harbor" ----
        cov_lanterns_1 = self.media.render_image(301, size=600, fmt="jpg", label="Lanterns Over Harbor")
        lanterns_id, lanterns_created = self.upload_track_once(
            "lanterns_over_harbor_early.opus",
            seed=301,
            tags={
                "title": "Lanterns Over Harbor",
                "artist": "Velvet Choir",
                "album": "Saltwater Sessions",
                "album_artist": "Velvet Choir",
                "discnumber": "1",
                "track": "1/3",
                "date": "2023-09-15",
                "genre": "Dream Pop",
            },
            origin={"platform": "soundcloud", "secondary_source": False, "data": {"song_id": 810001, "song_permalinks": ["velvet-choir/lanterns-over-harbor"]}},
            duration=18.0,
            fmt="opus",
            cover_jpeg=cov_lanterns_1,
            lookup_title="Lanterns Over Harbor",
            album_id=ss_id,
        )
        self.tracks["Lanterns Over Harbor"] = lanterns_id

        td = self.api.get(f"/api/tracks/{lanterns_id}")

        # Replace file with lossless FLAC master (leave replaced Opus file UN-TRASHED for "Earlier files" + Trash -> "Old files"!)
        if not (td.get("file_history") or []):
            flac_bytes = self.media.make_audio(
                302,
                duration=20.0,
                fmt="flac",
                tags={
                    "title": "Lanterns Over Harbor",
                    "artist": "Velvet Choir",
                    "album": "Saltwater Sessions",
                    "date": "2023-09-15",
                    "genre": "Dream Pop",
                },
            )
            self.api.multipart(
                f"/api/tracks/{lanterns_id}/file",
                [
                    (
                        "origin",
                        json.dumps({
                            "platform": "bandcamp",
                            "data": {
                                "song_id": 820001,
                                "url": "https://velvetchoir.bandcamp.com/track/lanterns-over-harbor",
                                "album_id": 930001,
                                "band_id": 920001,
                                "release_date": "2023-09-15",
                            },
                        }),
                        None,
                        None,
                    ),
                    ("reason", "Lossless 24-bit FLAC master upgrade from Bandcamp", None, None),
                    ("file", "lanterns_over_harbor_master.flac", flac_bytes, "audio/flac"),
                ],
            )
            td = self.api.get(f"/api/tracks/{lanterns_id}")

        # Mark current file as OG file
        if td["file"].get("original_filename") != "lanterns_over_harbor_24bit_final.wav":
            self.api.put(
                f"/api/files/{td['file']['id']}/original-filename",
                {"original_filename": "lanterns_over_harbor_24bit_final.wav", "reason": "Confirmed studio master bounce filename"},
            )

        # Ensure 4 sources (official SoundCloud, Bandcamp, secondary YouTube, Spotify)
        sc_src = self.add_source("track", lanterns_id, "soundcloud", {"song_id": 810001, "song_permalinks": ["velvet-choir/lanterns-over-harbor"]}, secondary=False)
        bc_src = self.add_source("track", lanterns_id, "bandcamp", {"song_id": 820001, "url": "https://velvetchoir.bandcamp.com/track/lanterns-over-harbor", "album_id": 930001, "band_id": 920001, "release_date": "2023-09-15"})
        self.add_source("track", lanterns_id, "youtube", {"song_id": "LntrnHrbr01", "song_release_date": "2023-09-18"}, secondary=True)
        self.add_source("track", lanterns_id, "spotify", {"song_id": "3LntrnHrbrDem0Trk00001", "isrc": "GBVC2300001"})

        # Origin change history (switch origin to SoundCloud then back to Bandcamp so OriginChanges shows!)
        td = self.api.get(f"/api/tracks/{lanterns_id}")
        if not (td.get("origin_changes") or []):
            fid = td["file"]["id"]
            self.api.put(f"/api/files/{fid}/origin", {"source_id": sc_src, "reason": "Initial SoundCloud attribution"})
            self.api.put(f"/api/files/{fid}/origin", {"source_id": bc_src, "reason": "Corrected origin to Bandcamp lossless download"})

        # 3 metadata variants (renamed + edited + canon/primary) + >= 3 revisions
        td = self.api.get(f"/api/tracks/{lanterns_id}")
        if len(td["variants"]) < 3:
            v1 = td["variants"][0]
            self.api.patch(f"/api/tracks/{lanterns_id}/variants/{v1['id']}", {"label": "Album Master"})
            # Edit v1 (canon)
            self.api.put(
                f"/api/tracks/{lanterns_id}/variants/{v1['id']}",
                {
                    "base_revision_id": v1["revision_id"],
                    "data": {
                        "title": "Lanterns Over Harbor",
                        "release_date": "2023-09-15",
                        "genres": ["Dream Pop", "Shoegaze"],
                        "comment": "Lead single from Saltwater Sessions (Disc 1).",
                        "credits": [
                            {"artist_id": vc, "role": "primary"},
                            {"artist_id": jl, "role": "featured"},
                            {"artist_id": ferro, "role": "producer"},
                        ],
                    },
                    "reason": "Verified credits and genres from vinyl liner notes",
                    "is_canon": True,
                },
            )
            # Second edit on v1 for extra revision depth
            td = self.api.get(f"/api/tracks/{lanterns_id}")
            v1 = next(v for v in td["variants"] if v["id"] == v1["id"])
            self.api.put(
                f"/api/tracks/{lanterns_id}/variants/{v1['id']}",
                {
                    "base_revision_id": v1["revision_id"],
                    "data": {
                        "title": "Lanterns Over Harbor",
                        "release_date": "2023-09-15",
                        "genres": ["Dream Pop", "Shoegaze", "Ambient"],
                        "comment": "Lead single from Saltwater Sessions (Disc 1, track 1). Recorded at Harbor Analog.",
                        "credits": [
                            {"artist_id": vc, "role": "primary"},
                            {"artist_id": jl, "role": "featured"},
                            {"artist_id": ferro, "role": "producer"},
                        ],
                    },
                    "reason": "Added studio recording note and Ambient tag",
                    "is_canon": True,
                },
            )
            # Variant 2: SoundCloud Upload
            v2 = self.api.post(f"/api/tracks/{lanterns_id}/variants", {"label": "SoundCloud Upload", "copy_from": v1["id"]})
            self.api.put(
                f"/api/tracks/{lanterns_id}/variants/{v2['variant_id']}",
                {
                    "base_revision_id": v2["revision_id"],
                    "data": {
                        "title": "lanterns over harbor (sc upload)",
                        "release_date": "2023-09-14",
                        "genres": ["Dream Pop"],
                        "comment": "Original lowercase SoundCloud title posted one day before LP release.",
                        "credits": [{"artist_id": vc, "role": "primary"}, {"artist_id": jl, "role": "featured"}],
                    },
                    "reason": "Record original SoundCloud metadata",
                    "is_canon": True,
                },
            )
            # Variant 3: Bandcamp Deluxe (created, renamed, edited, set primary then restored to Album Master)
            v3 = self.api.post(f"/api/tracks/{lanterns_id}/variants", {"label": "Bandcamp Temp", "copy_from": v1["id"]})
            self.api.patch(f"/api/tracks/{lanterns_id}/variants/{v3['variant_id']}", {"label": "Bandcamp Deluxe"})
            self.api.put(
                f"/api/tracks/{lanterns_id}/variants/{v3['variant_id']}",
                {
                    "base_revision_id": v3["revision_id"],
                    "data": {
                        "title": "Lanterns Over Harbor (24-bit Master)",
                        "release_date": "2023-09-15",
                        "genres": ["Dream Pop", "Shoegaze"],
                        "comment": "Bandcamp deluxe download metadata.",
                        "credits": [
                            {"artist_id": vc, "role": "primary"},
                            {"artist_id": jl, "role": "featured"},
                            {"artist_id": ferro, "role": "producer"},
                        ],
                    },
                    "reason": "Bandcamp deluxe variant",
                    "is_canon": False,
                },
            )
            self.api.put(f"/api/tracks/{lanterns_id}/primary-variant", {"variant_id": v3["variant_id"]})
            self.api.put(f"/api/tracks/{lanterns_id}/primary-variant", {"variant_id": v1["id"]})

        # Multiple covers with descriptions & cover sources
        td = self.api.get(f"/api/tracks/{lanterns_id}")
        if len(td["covers"]) < 2:
            if td["covers"]:
                c0 = td["covers"][0]["id"]
                self.api.patch(f"/api/covers/{c0}", {"description": "Single cover artwork (3000px digital)"})
                self.add_source("cover", c0, "soundcloud", {"artwork_id": "sc-art-810001", "url": "https://i1.sndcdn.com/artworks-810001-t500x500.jpg"})
            cov2 = self.media.render_image(303, size=650, fmt="png", label="Lanterns Tour Sleeve")
            c1 = self.api.multipart(
                f"/api/tracks/{lanterns_id}/covers",
                [("description", "Alternate tour poster sleeve", None, None), ("file", "lanterns_tour_sleeve.png", cov2, "image/png")],
            )["id"]
            self.add_source("cover", c1, "bandcamp", {"art_id": 880002, "url": "https://f4.bcbits.com/img/a0880002_10.jpg"})

        # Synced LRC official lyrics (edited -> >=2 revisions) + unsynced lyrics + removed lyrics
        td = self.api.get(f"/api/tracks/{lanterns_id}")
        if not td["lyrics"] and not td["removed_lyrics"]:
            lrc_v1 = (
                "[00:01.50][Verse 1]\n"
                "[00:02.00]Hold the lantern high above the pier\n"
                "[00:06.00]Saltwater rising in the amber light\n"
                "[00:10.00][Chorus]\n"
                "[00:11.00]Every signal fades into the harbor night\n"
                "[00:15.00]We kept the static burning till dawn"
            )
            lrc_v2 = lrc_v1 + "\n[00:18.00]Lanterns over harbor, shining clear"
            ly1 = self.api.post(
                f"/api/tracks/{lanterns_id}/lyrics",
                {"body": lrc_v1, "is_official": True, "language": "en", "reason": "Official synced liner notes"},
            )
            self.api.put(
                f"/api/lyrics/{ly1['id']}",
                {"base_revision_id": ly1["revision_id"], "body": lrc_v2, "is_official": True, "language": "en", "reason": "Add closing refrain line"},
            )
            self.api.post(
                f"/api/tracks/{lanterns_id}/lyrics",
                {
                    "body": "Verse 1\nHold the lantern high above the pier\nSaltwater rising in the amber light\n\nChorus\nEvery signal fades into the harbor night",
                    "is_official": False,
                    "language": "en",
                    "reason": "Plain text transcription",
                },
            )
            ly3 = self.api.post(
                f"/api/tracks/{lanterns_id}/lyrics",
                {"body": "Rough ear transcription (incomplete draft)", "is_official": False, "language": "en", "reason": "Early draft"},
            )
            q = urllib.parse.urlencode({"base_revision_id": ly3["revision_id"], "reason": "Superseded by official synced lyrics"})
            self.api.delete(f"/api/lyrics/{ly3['id']}?{q}")

        # Active edited note + hidden note
        self.ensure_note(
            "track_id",
            lanterns_id,
            "Mixing & Mastering",
            "Mixed on SSL console, mastered to 1/4-inch tape.",
            edited_body="Mixed on SSL console at Harbor Analog, mastered to 1/4-inch tape at -10.5 LUFS. Guest vocal recorded remotely by Juno Lind.",
        )
        self.ensure_note(
            "track_id",
            lanterns_id,
            "Draft Liner Credit",
            "Placeholder note before producer credit was confirmed.",
            hidden=True,
        )

        # Starred, rated, and played annotations (deterministic play keys -> idempotent!)
        if not td["annotation"]["starred"]:
            self.api.post(f"/api/tracks/{lanterns_id}/star")
        if td["annotation"]["rating"] != 9:
            self.api.put(f"/api/tracks/{lanterns_id}/rating", {"rating": 9})
        if td["annotation"]["play_count"] < 3:
            now = dt.datetime.now(dt.timezone.utc)
            play_keys = [
                (1, "01950000-0000-7000-8000-000000000001"),
                (3, "01950000-0000-7000-8000-000000000002"),
                (6, "01950000-0000-7000-8000-000000000003"),
            ]
            for days_ago, key in play_keys:
                played_at = (now - dt.timedelta(days=days_ago)).isoformat().replace("+00:00", "Z")
                self.api.post(f"/api/tracks/{lanterns_id}/played", {"played_at": played_at, "key": key})

        # ---- 5C. Multi-disc Saltwater Sessions companion tracks + track relations + V. Choir alias ----
        def upload_showcase(fname: str, seed: int, title: str, artist: str, album: str | None, disc: str | None, trk: str | None, date: str | None, genre: str, song_id: int, status: str = "released", with_cover: bool = True, restrict_to: list[str] | None = None, origin: dict[str, Any] | None = None, album_id_override: str | None = None) -> str:
            existing = self.find_track_by_filename(fname) or self.find_track(title)
            if existing:
                self.tracks[title] = existing
                return existing
            t: dict[str, str] = {"title": title, "artist": artist, "genre": genre}
            if album:
                t["album"] = album
                t["album_artist"] = artist
            if disc:
                t["discnumber"] = disc
            if trk:
                t["track"] = trk
            if date:
                t["date"] = date
            cov = self.media.render_image(seed, size=600, fmt="jpg", label=title) if with_cover else None
            orig = origin or {"platform": "bandcamp", "data": {"song_id": song_id, "url": f"https://velvetchoir.bandcamp.com/track/demo-{song_id}"}}
            aid = album_id_override if album_id_override is not None else (self.albums.get(album) if album else None)
            tid, _ = self.upload_track_once(fname, seed=seed, tags=t, origin=orig, status=status, restrict_to=restrict_to, cover_jpeg=cov, lookup_title=title, album_id=aid)
            self.tracks[title] = tid
            return tid

        # Disc 1 tracks 2 & 3, Disc 2 tracks 1 & 2 on Saltwater Sessions
        t_reprise = upload_showcase("saltwater_reprise.opus", 310, "Saltwater Reprise", "Velvet Choir", "Saltwater Sessions", "1", "2/3", "2023-09-15", "Dream Pop", 820310)
        t_suite = upload_showcase("saltwater_suite_medley.opus", 311, "Saltwater Suite (Medley)", "Velvet Choir", "Saltwater Sessions", "1", "3/3", "2023-09-15", "Shoegaze", 820311)
        t_afterglow = upload_showcase("harbor_afterglow.opus", 312, "Harbor Afterglow", "Velvet Choir", "Saltwater Sessions", "2", "1/2", "2023-09-15", "Dream Pop", 820312)
        t_acoustic = upload_showcase("lanterns_acoustic_alt.opus", 313, "Lanterns Over Harbor (Acoustic Alternate)", "Velvet Choir", "Saltwater Sessions", "2", "2/2", "2023-09-15", "Dream Pop", 820313)

        # Companion relation tracks (remix_of, instrumental_of, same_beat + credited via V. Choir alias!)
        t_remix = upload_showcase("lanterns_808ferro_remix.opus", 314, "Lanterns Over Harbor (808 Ferro Remix)", "Velvet Choir", "Late Night Tapes Vol. 1", "1", "1/2", "2022-11-03", "Electronic", 820314)
        t_inst = upload_showcase("lanterns_instrumental.opus", 315, "Lanterns Over Harbor (Instrumental)", "Velvet Choir", "Late Night Tapes Vol. 1", "1", "2/2", "2022-11-03", "Dream Pop", 820315)
        t_dub = upload_showcase("harbor_glass_vchoir_dub.opus", 316, "Harbor Glass (V. Choir Dub)", "Velvet Choir", "Harbor Glass EP", "1", "1/2", "2023-04-14", "Dream Pop", 820316)

        # Actively credit Velvet Choir via alias_id ("V. Choir") on "Harbor Glass (V. Choir Dub)"!
        dub_d = self.api.get(f"/api/tracks/{t_dub}")
        if not any(c.get("alias_id") == vc_alias for c in dub_d["credits"]):
            v0 = dub_d["variants"][0]
            self.api.put(
                f"/api/tracks/{t_dub}/variants/{v0['id']}",
                {
                    "base_revision_id": v0["revision_id"],
                    "data": {
                        "title": "Harbor Glass (V. Choir Dub)",
                        "release_date": "2023-04-14",
                        "genres": ["Dream Pop"],
                        "credits": [{"artist_id": vc, "role": "primary", "alias_id": vc_alias}],
                    },
                    "reason": "Credit under short alias V. Choir as printed on cassette J-card",
                },
            )

        # Wire all 5 track relations onto Lanterns Over Harbor: remix_of, instrumental_of, alternate, same_beat, contains
        for src_tid, rel_kind in [
            (t_remix, "remix_of"),
            (t_inst, "instrumental_of"),
            (t_acoustic, "alternate"),
            (t_dub, "same_beat"),
            (t_suite, "contains"),
        ]:
            d = self.api.get(f"/api/tracks/{src_tid}")
            rels = [{"kind": r["kind"], "track_id": r["track_id"]} for r in d["relations"]]
            target_rel = {"kind": rel_kind, "track_id": lanterns_id}
            if target_rel not in rels:
                rels.append(target_rel)
                albums_payload = [
                    {"album_id": a["album_id"], "disc_number": a["disc_number"], "track_number": a["track_number"]}
                    for a in d["albums"]
                ]
                self.api.put(
                    f"/api/tracks/{src_tid}/facts",
                    {
                        "base_revision_id": d["external_revision_id"],
                        "status": d["status"],
                        "albums": albums_payload,
                        "relations": rels,
                        "reason": f"Link {rel_kind} relation to Lanterns Over Harbor",
                    },
                )

        # Undoable prior album merge into Saltwater Sessions
        merged_alb_id = self.find_album("Saltwater Sessions (Import Copy)", include_merged=True)
        if not merged_alb_id:
            dup_alb = self.api.post(
                "/api/albums",
                {
                    "title": "Saltwater Sessions (Import Copy)",
                    "kind": "album",
                    "release_date": "2023-09-15",
                    "credits": [{"artist_id": vc, "role": "primary"}],
                },
            )["id"]
            upload_showcase("saltwater_bonus_sketch.opus", 317, "Saltwater Bonus Sketch", "Velvet Choir", "Saltwater Sessions (Import Copy)", "2", "3/3", "2023-09-15", "Ambient", 820317, album_id_override=dup_alb)
            self.api.post(
                f"/api/albums/{dup_alb}/merge",
                {"into": ss_id, "reason": "Consolidate duplicate import edition of Saltwater Sessions"},
            )

        # Lone-single track ("Amber Pier")
        upload_showcase("amber_pier.opus", 318, "Amber Pier", "Velvet Choir", "Amber Pier", "1", "1/1", "2024-01-19", "Shoegaze", 820318)

        # Duplicate album pair tracks ("Nocturne Drift" & "Nocturne Drift (Bandcamp Edition)")
        upload_showcase("nocturne_drift_1_a.opus", 319, "Nocturne Drift I", "Velvet Choir", "Nocturne Drift", "1", "1/2", "2024-02-10", "Ambient", 820319)
        upload_showcase("nocturne_drift_2_a.opus", 320, "Nocturne Drift II", "Velvet Choir", "Nocturne Drift", "1", "2/2", "2024-02-10", "Ambient", 820320)
        # Note: pass lookup_title=None because title intentionally matches Album A's tracks!
        for idx, (fname, seed, ttl, trk, sid) in enumerate([
            ("nocturne_drift_1_b.opus", 321, "Nocturne Drift I", "1/2", 820321),
            ("nocturne_drift_2_b.opus", 322, "Nocturne Drift II", "2/2", 820322),
        ]):
            cov = self.media.render_image(seed, size=600, fmt="jpg", label=ttl)
            self.upload_track_once(
                fname,
                seed=seed,
                tags={
                    "title": ttl,
                    "artist": "Velvet Choir",
                    "album": "Nocturne Drift (Bandcamp Edition)",
                    "album_artist": "Velvet Choir",
                    "discnumber": "1",
                    "track": trk,
                    "date": "2024-02-10",
                    "genre": "Ambient",
                },
                origin={"platform": "bandcamp", "data": {"song_id": sid, "url": f"https://velvetchoir.bandcamp.com/track/nocturne-b-{idx+1}"}},
                cover_jpeg=cov,
                album_id=self.albums["Nocturne Drift (Bandcamp Edition)"],
            )

        # Title with inline credits -> triggers `credits_in_title` + tests `parse:` Check panel
        upload_showcase(
            "midnight_static_inline_credits.opus",
            325,
            "Velvet Choir - Midnight Static (feat. Juno Lind) [prod. 808 Ferro]",
            "Velvet Choir",
            "Harbor Glass EP",
            "1",
            "2/2",
            "2023-04-14",
            "Dream Pop",
            820325,
        )

        # Undoable merged track ("Signal Drift" <- "Signal Drift (Old Webrip)")
        t_sig = upload_showcase("signal_drift_keep.opus", 326, "Signal Drift", "Velvet Choir", "Saltwater Anthology", "1", "1/2", "2024-06-21", "Dream Pop", 820326)
        merged_sig = self.find_track("Signal Drift (Old Webrip)", include_merged=True)
        if not merged_sig:
            t_sig_old, _ = self.upload_track_once(
                "signal_drift_old_webrip.opus",
                seed=327,
                tags={"title": "Signal Drift (Old Webrip)", "artist": "Velvet Choir", "album": "Saltwater Anthology", "date": "2024-06-21", "genre": "Dream Pop"},
                origin={"platform": "soundcloud", "data": {"song_id": 810327}},
                cover_jpeg=self.media.render_image(327, size=600, fmt="jpg", label="Signal Drift"),
                album_id=sa_id,
            )
            self.api.post(
                f"/api/tracks/{t_sig}/merge",
                {"from": t_sig_old, "reason": "Merged lower-bitrate SoundCloud webrip into master"},
            )

        # Non-released statuses: unreleased, demo, unfinished, deleted
        upload_showcase("glass_shoreline_unreleased.opus", 330, "Glass Shoreline (2021 Unreleased)", "Velvet Choir", "Saltwater Anthology", "1", "2/2", "2021-08-12", "Dream Pop", 820330, status="unreleased")
        upload_showcase("paper_lanterns_demo.opus", 331, "Paper Lanterns (4-Track Demo)", "Velvet Choir", "Late Night Tapes Vol. 1", None, None, "2022-05-01", "Dream Pop", 820331, status="demo")
        upload_showcase("saltwater_sketch_wip.opus", 332, "Saltwater Sketch 04 (WIP)", "Velvet Choir", "Late Night Tapes Vol. 1", None, None, "2022-09-10", "Ambient", 820332, status="unfinished")
        upload_showcase("vanished_pier_deleted.opus", 333, "Vanished Pier (Deleted SoundCloud)", "Velvet Choir", "Saltwater Anthology", None, None, "2020-11-22", "Shoegaze", 820333, status="deleted")

        # Duplicate artist's track & Collective-candidate artist's tracks
        upload_showcase("driftwood_echo_dup_artist.opus", 335, "Driftwood Echo (Dup Import)", "Pale Atlas (Duplicate)", "Saltwater Anthology", None, None, "2022-04-04", "Ambient", 820335)
        upload_showcase("tidepool_session_01.opus", 336, "Tidepool Session 01", "Tidepool Collective", "Tidepool Compilation Vol. 1", "1", "1/2", "2022-07-01", "Lo-fi", 820336)
        upload_showcase("tidepool_session_02.opus", 337, "Tidepool Session 02", "Tidepool Collective", "Tidepool Compilation Vol. 1", "1", "2/2", "2022-07-01", "Lo-fi", 820337)

        # 3 Kestrel tracks -> triggers real `ambiguous_artist` flags (both Kestrel artists already exist!)
        for idx, (fname, seed, title, sid) in enumerate([
            ("kestrel_signal_1.opus", 340, "Kestrel Signal I", 820340),
            ("kestrel_signal_2.opus", 341, "Kestrel Signal II", 820341),
            ("kestrel_signal_3.opus", 342, "Kestrel Signal III", 820342),
        ]):
            cov = self.media.render_image(seed, size=600, fmt="jpg", label=title)
            tid, _ = self.upload_track_once(
                fname,
                seed=seed,
                tags={"title": title, "artist": "Kestrel", "album": "Kestrel Split EP", "date": "2023-03-03", "genre": "Ambient"},
                origin={"platform": "bandcamp", "data": {"song_id": sid, "url": f"https://kestrel.bandcamp.com/track/signal-{idx+1}"}},
                cover_jpeg=cov,
                lookup_title=title,
            )
            self.tracks[title] = tid

        # Automatic review check triggers:
        # 1) missing_album (x3 for Bulk -> Make singles)
        for idx, (fname, seed, title, sid) in enumerate([
            ("orphan_tide_1.opus", 350, "Orphan Tide I", 820350),
            ("orphan_tide_2.opus", 351, "Orphan Tide II", 820351),
            ("orphan_tide_3.opus", 352, "Orphan Tide III", 820352),
        ]):
            upload_showcase(fname, seed, title, "Velvet Choir", None, None, None, "2024-03-01", "Dream Pop", sid)

        # 2) missing_cover (no embedded cover + on coverless album)
        upload_showcase("coverless_horizon.opus", 353, "Coverless Horizon", "Velvet Choir", "Coverless Notes EP", "1", "1/1", "2023-05-05", "Shoegaze", 820353, with_cover=False)

        # 3) missing_artists (upload then clear credits via HTTP API)
        t_noart = upload_showcase("uncredited_tape_loop.opus", 354, "Uncredited Tape Loop", "Velvet Choir", "Saltwater Anthology", None, None, "2023-02-02", "Ambient", 820354)
        d_noart = self.api.get(f"/api/tracks/{t_noart}")
        if d_noart["credits"]:
            v0 = d_noart["variants"][0]
            self.api.put(
                f"/api/tracks/{t_noart}/variants/{v0['id']}",
                {
                    "base_revision_id": v0["revision_id"],
                    "data": {
                        "title": "Uncredited Tape Loop",
                        "release_date": "2023-02-02",
                        "genres": ["Ambient"],
                        "credits": [],
                    },
                    "reason": "Artist credit pending verification",
                },
            )

        # 4) missing_title (SQL case #1: minimal SQL update of latest internal revision + tracks.title = '')
        t_notitle = self.find_track_by_filename("untitled_placeholder_77.opus")
        if not t_notitle:
            t_notitle, _ = self.upload_track_once(
                "untitled_placeholder_77.opus",
                seed=355,
                tags={"title": "Untitled Placeholder 77", "artist": "Velvet Choir", "album": "Saltwater Anthology", "date": "2023-07-07", "genre": "Ambient"},
                origin={"platform": "bandcamp", "data": {"song_id": 820355, "url": "https://velvetchoir.bandcamp.com/track/untitled-77"}},
                cover_jpeg=self.media.render_image(355, size=600, fmt="jpg", label="Untitled"),
                album_id=sa_id,
            )
            # SQL CASE 1/5: HTTP API refuses empty title; set empty title in latest internal revision + tracks.title
            # (deferred trigger `tracks_check_missing` raises `missing_title`).
            self.db.exec(f"""
                UPDATE track_revisions
                SET data = jsonb_set(data, '{{title}}', '""'::jsonb)
                WHERE id = (
                    SELECT id FROM track_revisions
                    WHERE track_id = {sql_quote(t_notitle)}::uuid AND kind = 'internal'
                    ORDER BY id DESC LIMIT 1
                );
                UPDATE tracks SET title = '' WHERE id = {sql_quote(t_notitle)}::uuid;
            """)
        self.tracks["<missing_title>"] = t_notitle

        # 5) weak_source (origin = unknown platform)
        upload_showcase(
            "mystery_tape_fragment.opus",
            356,
            "Mystery Tape Fragment",
            "Velvet Choir",
            "Saltwater Anthology",
            None,
            None,
            "2021-01-01",
            "Ambient",
            820356,
            origin={"platform": "unknown", "data": {"description": "Found unlabeled on old archive USB drive"}},
        )

        # 6) Track with null release_date
        upload_showcase("undated_harbor_sketch.opus", 357, "Undated Harbor Sketch", "Velvet Choir", "Saltwater Anthology", None, None, None, "Dream Pop", 820357)

        # Restricted tracks (2 total: vault-restricted + admins-only) + unrestricted duplicate pair (access mismatch!)
        upload_showcase("vault_tape_01_harbor_outtake.opus", 360, "Vault Tape 01 (Harbor Outtake)", "Velvet Choir", "Saltwater Anthology", None, None, "2022-12-01", "Dream Pop", 820360, status="unreleased", restrict_to=[vault_gid])
        upload_showcase("studio_master_99_admins_only.opus", 361, "Studio Master 99 (Admins Only)", "Velvet Choir", "Saltwater Anthology", None, None, "2023-08-01", "Ambient", 820361, status="unreleased", restrict_to=[])
        upload_showcase("vault_tape_01_unrestricted_mix.opus", 362, "Vault Tape 01 (Unrestricted Mix)", "Velvet Choir", "Saltwater Anthology", None, None, "2022-12-01", "Dream Pop", 820362, status="unreleased")

        # Track turned into an extra (`POST /api/tracks/{id}/to-extra`) -> "Made from a track" + "Make it a track again…"
        conv_extra = self.find_extra("Harbor Interlude (Studio Banter)")
        if not conv_extra:
            t_banter, _ = self.upload_track_once(
                "harbor_interlude_studio_banter.opus",
                seed=365,
                tags={"title": "Harbor Interlude (Studio Banter)", "artist": "Velvet Choir", "album": "Saltwater Sessions", "date": "2023-09-15", "genre": "Ambient"},
                origin={"platform": "bandcamp", "data": {"song_id": 820365, "url": "https://velvetchoir.bandcamp.com/track/harbor-banter"}},
                cover_jpeg=self.media.render_image(365, size=600, fmt="jpg", label="Studio Banter"),
                lookup_title="Harbor Interlude (Studio Banter)",
                album_id=ss_id,
            )
            conv_res = self.api.post(
                f"/api/tracks/{t_banter}/to-extra",
                {
                    "kind": "clip",
                    "name": "Harbor Interlude (Studio Banter)",
                    "description": "Studio chatter and tape rewind recorded between takes of Lanterns Over Harbor.",
                    "belongs_to": lanterns_id,
                    "reason": "Studio chatter clip, not a standalone song",
                },
            )
            conv_extra = conv_res["extra_id"]
        self.extras["Harbor Interlude (Studio Banter)"] = conv_extra

        # Track sharing SoundCloud 880101 with accepted lost song -> triggers `lost_song_found`!
        t_found = upload_showcase(
            "midnight_undertow_found_bootleg.opus",
            368,
            "Midnight Undertow (Found Bootleg)",
            "Velvet Choir",
            "Saltwater Anthology",
            None,
            None,
            "2020-08-20",
            "Dream Pop",
            820368,
            origin={"platform": "soundcloud", "data": {"song_id": 880101, "song_permalinks": ["velvet-choir/midnight-undertow-lost-mix"]}},
        )
        self.tracks["Midnight Undertow (Found Bootleg)"] = t_found

        # Possible duplicate (a): Audio-verified identical pair (same 28s WAV -> Opus 64k + FLAC via POST /api/upload)
        t_dup_opus = self.find_track_by_filename("echoes_of_glass_64k.opus") or self.find_track("Echoes of Glass (Web Stream)")
        t_dup_flac = self.find_track_by_filename("echoes_of_glass_lossless.flac") or self.find_track("Echoes of Glass (CD Rip)")
        if not t_dup_opus or not t_dup_flac:
            dup_wav = self.media.make_wav(370, duration=28.0)
            dup_cov = self.media.render_image(370, size=600, fmt="jpg", label="Echoes of Glass")
            t_dup_opus, _ = self.upload_track_once(
                "echoes_of_glass_64k.opus",
                seed=370,
                tags={"title": "Echoes of Glass (Web Stream)", "artist": "Velvet Choir", "album": "Echoes of Glass", "album_artist": "Velvet Choir", "date": "2023-11-11", "genre": "Dream Pop"},
                origin={"platform": "soundcloud", "data": {"song_id": 810370, "song_permalinks": ["velvet-choir/echoes-of-glass"]}},
                fmt="opus",
                cover_jpeg=dup_cov,
                wav_path=dup_wav,
                lookup_title="Echoes of Glass (Web Stream)",
            )
            t_dup_flac, _ = self.upload_track_once(
                "echoes_of_glass_lossless.flac",
                seed=370,
                tags={"title": "Echoes of Glass (CD Rip)", "artist": "Velvet Choir", "album": "Echoes of Glass", "album_artist": "Velvet Choir", "date": "2023-11-11", "genre": "Dream Pop"},
                origin={"platform": "bandcamp", "data": {"song_id": 820371, "url": "https://velvetchoir.bandcamp.com/track/echoes-of-glass"}},
                fmt="flac",
                cover_jpeg=dup_cov,
                wav_path=dup_wav,
                lookup_title="Echoes of Glass (CD Rip)",
            )
        self.tracks["Echoes of Glass (Web Stream)"] = t_dup_opus
        self.tracks["Echoes of Glass (CD Rip)"] = t_dup_flac

        # Possible duplicate (b): Same-platform-song duplicate (same SoundCloud song_id 810077, distinct audio)
        upload_showcase(
            "velvet_horizon_take1.opus",
            375,
            "Velvet Horizon (Take 1)",
            "Velvet Choir",
            "Saltwater Anthology",
            None,
            None,
            "2023-10-05",
            "Shoegaze",
            820375,
            origin={"platform": "soundcloud", "data": {"song_id": 810077, "song_permalinks": ["velvet-choir/velvet-horizon"]}},
        )
        upload_showcase(
            "velvet_horizon_take2.opus",
            491,
            "Velvet Horizon (Take 2)",
            "Velvet Choir",
            "Saltwater Anthology",
            None,
            None,
            "2023-10-05",
            "Shoegaze",
            820376,
            origin={"platform": "soundcloud", "data": {"song_id": 810077, "song_permalinks": ["velvet-choir/velvet-horizon"]}},
        )

    # ------------------------------------------------------------------
    # Stage 6: Groupings
    # ------------------------------------------------------------------
    def seed_06_groupings(self) -> None:
        print("[6/13] Groupings...", flush=True)
        vc = self.artists["Velvet Choir"]
        jl = self.artists["Juno Lind"]
        ss_art = self.artists["Sable Strand"]
        pa = self.artists["Pale Atlas"]

        # 1. Collective: Harbor Tape Collective (3 members, 2 albums, 5 tracks incl. non-member credits, SC source)
        htc = self.ensure_grouping("collective", "Harbor Tape Collective", "Manchester-based DIY cassette collective founded in 2021.")
        self.groupings["Harbor Tape Collective"] = htc
        self.api.post(f"/api/groupings/{htc}/members/add", {"artist_ids": [vc, jl, ss_art], "reason": "Core collective members"})
        # Tracks include Lanterns Over Harbor (credits non-member 808 Ferro!), Silver Harbor Dusk (credits non-member Marlowe!),
        # and Driftwood Echo (credits Pale Atlas (Duplicate)) -> quick-add `+ Name N` chips appear!
        self.api.post(
            f"/api/groupings/{htc}/add",
            {
                "album_ids": [self.albums["Saltwater Sessions"], self.albums["Harbor Glass EP"]],
                "track_ids": [
                    self.tracks["Lanterns Over Harbor"],
                    self.tracks["Saltwater Reprise"],
                    self.tracks["Harbor Afterglow"],
                    self.tracks["Silver Harbor Dusk"],
                    self.tracks["Driftwood Echo (Dup Import)"],
                ],
                "reason": "Collective releases and showcase tracks",
            },
        )
        self.add_source("grouping", htc, "soundcloud", {"artist_id": 910080, "artist_permalinks": ["harbor-tape-collective"]})

        # 2. Label: Glassline Records (2 members, 2 albums, 4 tracks, Bandcamp source)
        glr = self.ensure_grouping("label", "Glassline Records", "Independent dream-pop and ambient record label.")
        self.groupings["Glassline Records"] = glr
        self.api.post(f"/api/groupings/{glr}/members/add", {"artist_ids": [vc, pa], "reason": "Label roster"})
        self.api.post(
            f"/api/groupings/{glr}/add",
            {
                "album_ids": [self.albums["Saltwater Anthology"], self.albums["Late Night Tapes Vol. 1"]],
                "track_ids": [
                    self.tracks["Signal Drift"],
                    self.tracks["Amber Pier"],
                    self.tracks["Lanterns Over Harbor (808 Ferro Remix)"],
                    self.tracks["Lanterns Over Harbor (Instrumental)"],
                ],
                "reason": "Glassline Records catalog",
            },
        )
        self.add_source("grouping", glr, "bandcamp", {"band_id": 920081, "url": "https://glasslinerecords.bandcamp.com", "subdomain": "glasslinerecords"})

        # 3. Era: Saltwater Sessions (2022–2023)
        era = self.ensure_grouping("era", "Saltwater Sessions (2022–2023)", "Winter studio recordings and companion EPs leading up to the double LP.")
        self.groupings["Saltwater Sessions (2022–2023)"] = era
        self.api.post(
            f"/api/groupings/{era}/add",
            {
                "album_ids": [self.albums["Saltwater Sessions"]],
                "track_ids": [
                    self.tracks["Lanterns Over Harbor"],
                    self.tracks["Saltwater Reprise"],
                    self.tracks["Harbor Glass (V. Choir Dub)"],
                ],
                "reason": "Saltwater era recordings",
            },
        )

        # 4. Project: Midnight Signals OST
        ost = self.ensure_grouping("project", "Midnight Signals OST", "Original soundtrack and incidental cues for the short film Midnight Signals.")
        self.groupings["Midnight Signals OST"] = ost
        self.api.post(
            f"/api/groupings/{ost}/add",
            {
                "album_ids": [self.albums["Nocturne Drift"]],
                "track_ids": [self.tracks["Nocturne Drift I"], self.tracks["Nocturne Drift II"]],
                "reason": "Soundtrack cues",
            },
        )

        # 5. Completely empty grouping (Delete button renders!)
        self.groupings["Empty Scratch Grouping"] = self.ensure_grouping("project", "Empty Scratch Grouping", "Empty placeholder grouping with no linked items.")

    # ------------------------------------------------------------------
    # Stage 7: Extras (linked, unlinked, gallery, video, restricted, merged)
    # ------------------------------------------------------------------
    def seed_07_extras(self) -> None:
        print("[7/13] Linked, unlinked, gallery, video, restricted & merged extras...", flush=True)
        lanterns_id = self.tracks["Lanterns Over Harbor"]
        vc_id = self.artists["Velvet Choir"]
        ss_id = self.albums["Saltwater Sessions"]
        htc_id = self.groupings["Harbor Tape Collective"]
        ost_id = self.groupings["Midnight Signals OST"]

        # 1. Linked stems (2 active audio files + 1 hidden/taken-off file)
        stems_id, _ = self.ensure_extra(
            "Lanterns Over Harbor (Multitrack Stems)",
            "stems",
            links=[{"kind": "track", "id": lanterns_id}],
            description="Individual drum and synth pad stems exported from the final mix.",
            source="Harbor Analog Studios tape archive",
        )
        self.extras["stems"] = stems_id
        self.ensure_extra_file(stems_id, "drums_stem.opus", lambda: self.media.make_audio(401, duration=12.0, fmt="opus"), "audio/ogg")
        self.ensure_extra_file(stems_id, "synth_pad_stem.opus", lambda: self.media.make_audio(402, duration=12.0, fmt="opus"), "audio/ogg")
        click_fid = self.ensure_extra_file(stems_id, "guide_click_old.opus", lambda: self.media.make_audio(403, duration=8.0, fmt="opus"), "audio/ogg")
        stems_d = self.api.get(f"/api/extras/{stems_id}")
        for f in stems_d["files"]:
            if f["id"] == click_fid and not f["hidden"]:
                self.api.post(f"/api/extra-files/{click_fid}/hidden", {"hidden": True, "reason": "Superseded by quantized click stem"})

        # 2. Linked instrumental
        inst_id, _ = self.ensure_extra(
            "Harbor Glass (TV Track Instrumental)",
            "instrumental",
            links=[{"kind": "album", "id": self.albums["Harbor Glass EP"]}],
            description="Backing track without lead vocals prepared for radio session.",
        )
        self.ensure_extra_file(inst_id, "harbor_glass_tv_track.opus", lambda: self.media.make_audio(404, duration=14.0, fmt="opus"), "audio/ogg")

        # 3. Linked image gallery (3 synthetic JPG/PNG images with subfolder filenames!)
        gal_id, _ = self.ensure_extra(
            "Saltwater Sessions Press & Liner Gallery",
            "artwork",
            links=[{"kind": "album", "id": ss_id}, {"kind": "artist", "id": vc_id}],
            description="Press photography and scanned gatefold insert from the Saltwater Sessions campaign.",
        )
        self.extras["gallery"] = gal_id
        self.ensure_extra_file(gal_id, "press-photos/01.jpg", lambda: self.media.render_image(405, size=800, fmt="jpg", label="Press Photo 01"), "image/jpeg")
        self.ensure_extra_file(gal_id, "press-photos/02.png", lambda: self.media.render_image(406, size=800, fmt="png", label="Press Photo 02"), "image/png")
        self.ensure_extra_file(gal_id, "liner-notes/insert.jpg", lambda: self.media.render_image(407, size=800, fmt="jpg", label="Liner Notes"), "image/jpeg")

        # 4. Linked single-image extra (single-image YouTube banner UX bug check!)
        simg_id, _ = self.ensure_extra(
            "Saltwater Tour Flyer",
            "artwork",
            links=[{"kind": "artist", "id": vc_id}],
            description="Single-image autumn 2023 Manchester & Bristol tour poster.",
        )
        self.ensure_extra_file(simg_id, "tour-flyer-2023.jpg", lambda: self.media.render_image(408, size=700, fmt="jpg", label="Autumn Tour 2023"), "image/jpeg")

        # 5. Linked 4s synthetic H.264+AAC .mp4 video (linked to showcase track + collective grouping -> "Watch video"!)
        vid_id, _ = self.ensure_extra(
            "Lanterns Over Harbor (Official Video)",
            "video",
            links=[{"kind": "track", "id": lanterns_id}, {"kind": "grouping", "id": htc_id}],
            description="Official 16mm-style harbor promenade music video.",
            source="https://www.youtube.com/watch?v=LntrnHrbr01",
        )
        self.extras["video"] = vid_id
        self.ensure_extra_file(vid_id, "lanterns_over_harbor_official.mp4", lambda: self.media.make_video(409, duration=4.0), "video/mp4")

        # 6. Restricted extra (clip, vault group)
        v_ext, _ = self.ensure_extra(
            "Vault Unmastered Tape Reel",
            "clip",
            links=[{"kind": "track", "id": self.tracks["Vault Tape 01 (Harbor Outtake)"]}],
            description="Restricted vault reel transfer for authorized listeners only.",
            access={"restricted": True, "groups": [self.groups["vault"]]},
        )
        self.extras["vault_extra"] = v_ext
        self.ensure_extra_file(v_ext, "vault_tape_reel_excerpt.opus", lambda: self.media.make_audio(410, duration=10.0, fmt="opus"), "audio/ogg")

        # 7. Artist-only extra on "Silent Visualist" (0 tracks/albums)
        sv_ext, _ = self.ensure_extra(
            "Cover Art Concepts (Silent Visualist)",
            "artwork",
            links=[{"kind": "artist", "id": self.artists["Silent Visualist"]}],
            description="Preliminary sleeve mockups stored on an artist with no tracks or albums.",
        )
        self.ensure_extra_file(sv_ext, "concept_mockup_01.png", lambda: self.media.render_image(411, size=600, fmt="png", label="Concept 01"), "image/png")

        # 8. Album-only extra on orphan 0-track album "Unfinished Sketches EP"
        us_ext, _ = self.ensure_extra(
            "Unfinished Sketches Tape Cover",
            "artwork",
            links=[{"kind": "album", "id": self.albums["Unfinished Sketches EP"]}],
            description="Cassette J-card scan attached to a 0-track album.",
        )
        self.ensure_extra_file(us_ext, "unfinished_sketches_jcard.png", lambda: self.media.render_image(412, size=600, fmt="png", label="Sketches J-Card"), "image/png")

        # 9. Collective-candidate extra on "Tidepool Collective"
        tc_ext, _ = self.ensure_extra(
            "Tidepool Liner Notes",
            "artwork",
            links=[{"kind": "artist", "id": self.artists["Tidepool Collective"]}],
            description="Scanned zine insert for Tidepool Collective.",
        )
        self.ensure_extra_file(tc_ext, "tidepool_zine.png", lambda: self.media.render_image(413, size=600, fmt="png", label="Tidepool Zine"), "image/png")

        # 10. Project grouping extra on "Midnight Signals OST"
        ost_ext, _ = self.ensure_extra(
            "Midnight Signals Cue Sheet",
            "project",
            links=[{"kind": "grouping", "id": ost_id}],
            description="Timecode cue sheet for Midnight Signals short film.",
        )
        self.ensure_extra_file(ost_ext, "midnight_signals_cues.txt", b"00:00:00 Nocturne Drift I\n00:02:14 Nocturne Drift II\n", "text/plain")

        # 11. Unlinked extras (for Review -> "Unlinked extras")
        u_clip, _ = self.ensure_extra("Radio Jingle Take 2", "clip", description="Unlinked radio station ident recorded at Harbor FM.")
        self.ensure_extra_file(u_clip, "radio_jingle_take_2.opus", lambda: self.media.make_audio(420, duration=8.0, fmt="opus"), "audio/ogg")

        u_vid, _ = self.ensure_extra("Velvet Choir - Signal Drift (Live) [VlvCh01rDmo]", "video", description="Live club video with YouTube-style ID in filename.")
        self.ensure_extra_file(u_vid, "Velvet Choir - Signal Drift (Live) [VlvCh01rDmo].mp4", lambda: self.media.make_video(421, duration=4.0), "video/mp4")

        u_img, _ = self.ensure_extra("Promotional Poster Scan", "artwork", description="Unlinked high-res gig poster scan.")
        self.ensure_extra_file(u_img, "promo_poster_scan.jpg", lambda: self.media.render_image(422, size=700, fmt="jpg", label="Live Poster"), "image/jpeg")

        u_proj, _ = self.ensure_extra("Harbor Synth Patches", "project", description="Unlinked synthesizer preset bank archive.")
        def _make_patch_zip() -> bytes:
            zbuf = io.BytesIO()
            with zipfile.ZipFile(zbuf, "w", compression=zipfile.ZIP_STORED) as zf:
                zf.writestr("README.txt", "Harbor Glass Juno-60 & DX7 patch sheets\n")
                zf.writestr("patches/lantern_pad.json", json.dumps({"name": "Lantern Pad", "cutoff": 0.42, "resonance": 0.18}))
            return zbuf.getvalue()
        self.ensure_extra_file(u_proj, "harbor_synth_patches.zip", _make_patch_zip, "application/zip")

        # 2 mergeable unlinked extras
        u_a, _ = self.ensure_extra("Studio Outtakes (Tape A)", "stems", description="Reel A unlinked studio outtakes.")
        self.ensure_extra_file(u_a, "outtakes_tape_a.opus", lambda: self.media.make_audio(423, duration=10.0, fmt="opus"), "audio/ogg")
        u_b, _ = self.ensure_extra("Studio Outtakes (Tape B)", "stems", description="Reel B unlinked studio outtakes.")
        self.ensure_extra_file(u_b, "outtakes_tape_b.opus", lambda: self.media.make_audio(424, duration=10.0, fmt="opus"), "audio/ogg")

        # 12. Already-merged extra -> puts merged extra in Trash!
        dup_extra_id = self.find_extra("Vocal Takes (Duplicate)", include_merged=True)
        keep_extra_id, _ = self.ensure_extra(
            "Vocal Takes (Keep)",
            "vocals",
            links=[{"kind": "track", "id": lanterns_id}],
            description="Consolidated vocal tracking reels.",
        )
        self.ensure_extra_file(keep_extra_id, "vocal_take_main.opus", lambda: self.media.make_audio(425, duration=10.0, fmt="opus"), "audio/ogg")
        if not dup_extra_id:
            dup_extra_id = self.api.post(
                "/api/extras",
                {"name": "Vocal Takes (Duplicate)", "kind": "vocals", "description": "Duplicate vocal folder before merge", "reason": "Demo seed"},
            )["id"]
            self.ensure_extra_file(dup_extra_id, "vocal_take_alt.opus", lambda: self.media.make_audio(426, duration=10.0, fmt="opus"), "audio/ogg")
            self.api.post(
                f"/api/extras/{keep_extra_id}/merge",
                {"sources": [dup_extra_id], "reason": "Consolidate duplicate vocal takes into one extra"},
            )

    # ------------------------------------------------------------------
    # Stage 8: Review Flags & Track Proposals
    # ------------------------------------------------------------------
    def seed_08_review_flags_and_track_proposals(self) -> None:
        print("[8/13] Review flags (all kinds) & track proposals (3 agents + stale)...", flush=True)
        vc = self.artists["Velvet Choir"]
        t_reprise = self.tracks["Saltwater Reprise"]
        t_afterglow = self.tracks["Harbor Afterglow"]
        t_undated = self.tracks["Undated Harbor Sketch"]
        t_unrel = self.tracks["Glass Shoreline (2021 Unreleased)"]
        t_coverless = self.tracks["Coverless Horizon"]
        t_orphan1 = self.tracks["Orphan Tide I"]
        t_orphan2 = self.tracks["Orphan Tide II"]
        t_amber = self.tracks["Amber Pier"]
        t_wip = self.tracks["Saltwater Sketch 04 (WIP)"]
        t_demo = self.tracks["Paper Lanterns (4-Track Demo)"]
        t_vault = self.tracks["Vault Tape 01 (Harbor Outtake)"]
        t_vault_pub = self.tracks["Vault Tape 01 (Unrestricted Mix)"]

        # fix_later (x2) + custom review_kind needs_remaster_check (x2)
        self.api.post(
            "/api/tracks/edit",
            {
                "reason": "Demo review flags",
                "tracks": [
                    {"track_id": t_reprise, "flags": {"add": ["fix_later", "needs_remaster_check"]}},
                    {"track_id": t_afterglow, "flags": {"add": ["fix_later"]}},
                    {"track_id": t_demo, "flags": {"add": ["needs_remaster_check"]}},
                ],
            },
        )
        # SQL CASE 2/5: populate `related.note` on one fix_later flag
        self.db.exec(f"""
            UPDATE review_flags
            SET related = '{{"note": "Verify mastering date and guest vocal credit"}}'::jsonb
            WHERE track_id = {sql_quote(t_reprise)}::uuid
              AND kind = 'fix_later'
              AND resolved_at IS NULL;
        """)

        # Possible duplicate (c): tool-proposed duplicate with evidence + access mismatch (vault vs public!)
        has_vault_dup = self.db.scalar(
            f"SELECT 1 FROM review_flags WHERE track_id = {sql_quote(t_vault_pub)}::uuid "
            f"AND kind = 'possible_duplicate' AND resolved_at IS NULL LIMIT 1"
        )
        if not has_vault_dup:
            self.api.post(
                "/api/tracks/edit",
                {
                    "reason": "Tool-proposed duplicate with access mismatch",
                    "tracks": [
                        {
                            "track_id": t_vault_pub,
                            "flags": {
                                "add": [
                                    {
                                        "possible_duplicate": {
                                            "tracks": [t_vault],
                                            "reason": "Matches restricted vault outtake duration and title",
                                            "agent": "enrich/dedupe-bot",
                                            "job_id": "run-dedupe-2026-01",
                                            "evidence": [
                                                {
                                                    "label": "Vault tape manifest",
                                                    "url": "https://example.invalid/vault/tape-01",
                                                    "finding_id": "dup-vault-01",
                                                    "quote": "Tape 01 is an alternate bounce of the public harbor outtake",
                                                }
                                            ],
                                        }
                                    }
                                ]
                            },
                        }
                    ],
                },
            )

        # ---- Track proposals across 3 agent runs: enrich/metadata-bot, enrich/status-bot, audioprint ----

        # 1. Field patch with evidence (enrich/metadata-bot)
        if not self.track_has_proposal(t_undated, "demo:track:patch-date-genres"):
            d = self.api.get(f"/api/tracks/{t_undated}")
            self.api.post(
                "/api/tracks/edit",
                {
                    "tracks": [
                        {
                            "track_id": t_undated,
                            "flags": {
                                "add": [
                                    {
                                        "proposal": {
                                            "key": "demo:track:patch-date-genres",
                                            "agent": "enrich/metadata-bot",
                                            "job_id": "run-meta-2026-01",
                                            "base_revision_id": d["variants"][0]["revision_id"],
                                            "patch": {
                                                "release_date": "2022-08-19",
                                                "genres": ["Dream Pop", "Ambient"],
                                                "comment": "Recorded during late-summer harbor sketch sessions.",
                                            },
                                            "reason": "Found original Bandcamp upload date and genre tags",
                                            "evidence": [
                                                {
                                                    "label": "Bandcamp archive capture",
                                                    "url": "https://velvetchoir.bandcamp.com/track/undated-harbor-sketch",
                                                    "finding_id": "meta-001",
                                                    "quote": "released August 19, 2022 — tags: dream pop, ambient",
                                                }
                                            ],
                                        }
                                    }
                                ]
                            },
                        }
                    ]
                },
            )

        # 2. New artist by name ("Solstice Vance") (enrich/metadata-bot)
        if not self.track_has_proposal(t_unrel, "demo:track:new-artist-solstice"):
            d = self.api.get(f"/api/tracks/{t_unrel}")
            self.api.post(
                "/api/tracks/edit",
                {
                    "tracks": [
                        {
                            "track_id": t_unrel,
                            "flags": {
                                "add": [
                                    {
                                        "proposal": {
                                            "key": "demo:track:new-artist-solstice",
                                            "agent": "enrich/metadata-bot",
                                            "job_id": "run-meta-2026-01",
                                            "base_revision_id": d["variants"][0]["revision_id"],
                                            "patch": {
                                                "credits": [
                                                    {"artist_id": vc, "role": "primary"},
                                                    {"name": "Solstice Vance", "role": "featured"},
                                                ]
                                            },
                                            "reason": "Guest vocalist Solstice Vance credited in SoundCloud description",
                                            "evidence": [
                                                {
                                                    "label": "SoundCloud liner note",
                                                    "url": "https://soundcloud.com/velvet-choir/glass-shoreline",
                                                    "quote": "vocals on bridge by Solstice Vance",
                                                }
                                            ],
                                        }
                                    }
                                ]
                            },
                        }
                    ]
                },
            )

        # 3. Staged cover + new album (enrich/metadata-bot)
        if not self.track_has_proposal(t_coverless, "demo:track:staged-cover-new-album"):
            staged_bytes = self.media.render_image(503, size=600, fmt="png", label="Horizons Restored")
            staged = self.api.multipart("/api/covers/staged", [("file", "horizons_restored.png", staged_bytes, "image/png")])
            self.api.post(
                "/api/tracks/edit",
                {
                    "tracks": [
                        {
                            "track_id": t_coverless,
                            "flags": {
                                "add": [
                                    {
                                        "proposal": {
                                            "key": "demo:track:staged-cover-new-album",
                                            "agent": "enrich/metadata-bot",
                                            "job_id": "run-meta-2026-01",
                                            "covers": [{"staged": staged["blob_sha256"], "main": True, "description": "Restored high-res EP sleeve"}],
                                            "albums": [
                                                {
                                                    "new_album": {
                                                        "title": "Horizons Restored EP",
                                                        "kind": "ep",
                                                        "release_date": "2023-06-01",
                                                        "credits": [{"artist_id": vc, "role": "primary"}],
                                                        "sources": [
                                                            {
                                                                "platform": "bandcamp",
                                                                "data": {"album_id": 930077, "url": "https://velvetchoir.bandcamp.com/album/horizons-restored-ep"},
                                                            }
                                                        ],
                                                    },
                                                    "disc_number": 1,
                                                    "track_number": 1,
                                                }
                                            ],
                                            "reason": "Matched coverless track to Bandcamp EP with artwork",
                                            "evidence": [
                                                {"label": "Bandcamp EP page", "url": "https://velvetchoir.bandcamp.com/album/horizons-restored-ep"}
                                            ],
                                        }
                                    }
                                ]
                            },
                        }
                    ]
                },
            )

        # 4. copy_of existing cover UUID (enrich/metadata-bot)
        if not self.track_has_proposal(t_orphan1, "demo:track:copy-cover"):
            self.api.post(
                "/api/tracks/edit",
                {
                    "tracks": [
                        {
                            "track_id": t_orphan1,
                            "flags": {
                                "add": [
                                    {
                                        "proposal": {
                                            "key": "demo:track:copy-cover",
                                            "agent": "enrich/metadata-bot",
                                            "job_id": "run-meta-2026-01",
                                            "covers": [{"copy_of": self.covers["saltwater_main"], "main": False, "description": "Saltwater Sessions companion artwork"}],
                                            "reason": "Reuse Saltwater Sessions front sleeve for companion orphan track",
                                            "evidence": [{"label": "Sleeve archive match"}],
                                        }
                                    }
                                ]
                            },
                        }
                    ]
                },
            )

        # 5. status: "deleted" + secondary source (enrich/status-bot)
        if not self.track_has_proposal(t_afterglow, "demo:track:status-deleted"):
            self.api.post(
                "/api/tracks/edit",
                {
                    "tracks": [
                        {
                            "track_id": t_afterglow,
                            "flags": {
                                "add": [
                                    {
                                        "proposal": {
                                            "key": "demo:track:status-deleted",
                                            "agent": "enrich/status-bot",
                                            "job_id": "run-status-2026-02",
                                            "status": "deleted",
                                            "sources": [
                                                {
                                                    "platform": "soundcloud",
                                                    "secondary_source": True,
                                                    "data": {"song_id": 819901, "song_permalinks": ["archive-reuploads/harbor-afterglow-rip"]},
                                                }
                                            ],
                                            "reason": "Official upload returned 404; only a fan re-upload remains live",
                                            "evidence": [
                                                {
                                                    "label": "HTTP availability check",
                                                    "url": "https://soundcloud.com/archive-reuploads/harbor-afterglow-rip",
                                                    "finding_id": "status-404-01",
                                                    "quote": "Original SoundCloud page removed; re-uploaded by archive-reuploads",
                                                }
                                            ],
                                        }
                                    }
                                ]
                            },
                        }
                    ]
                },
            )

        # 6. new_variant (enrich/metadata-bot)
        if not self.track_has_proposal(t_reprise, "demo:track:new-variant-jp"):
            self.api.post(
                "/api/tracks/edit",
                {
                    "tracks": [
                        {
                            "track_id": t_reprise,
                            "flags": {
                                "add": [
                                    {
                                        "proposal": {
                                            "key": "demo:track:new-variant-jp",
                                            "agent": "enrich/metadata-bot",
                                            "job_id": "run-meta-2026-01",
                                            "new_variant": {
                                                "label": "Japanese Bonus Edition",
                                                "data": {
                                                    "title": "Saltwater Reprise (Tokyo Edit)",
                                                    "release_date": "2023-10-01",
                                                    "genres": ["Dream Pop"],
                                                    "comment": "Alternate title on Tokyo CD bonus issue.",
                                                    "credits": [{"artist_id": vc, "role": "primary"}],
                                                },
                                            },
                                            "reason": "Alternate release metadata from Japanese CD issue",
                                            "evidence": [{"label": "Tokyo CD Obi strip scan"}],
                                        }
                                    }
                                ]
                            },
                        }
                    ]
                },
            )

        # 7. relations (same_beat) (audioprint)
        if not self.track_has_proposal(t_amber, "demo:track:audioprint-same-beat"):
            self.api.post(
                "/api/tracks/edit",
                {
                    "tracks": [
                        {
                            "track_id": t_amber,
                            "flags": {
                                "add": [
                                    {
                                        "proposal": {
                                            "key": "demo:track:audioprint-same-beat",
                                            "agent": "audioprint",
                                            "job_id": "run-audio-2026-03",
                                            "relations": [{"kind": "same_beat", "track_id": t_reprise}],
                                            "reason": "Shared instrumental groove detected across 14s aligned segment",
                                            "evidence": [
                                                {"label": "AudioPrint constellation alignment (score 42, offset +0.2s)"}
                                            ],
                                        }
                                    }
                                ]
                            },
                        }
                    ]
                },
            )

        # 8. single: true (enrich/status-bot)
        if not self.track_has_proposal(t_orphan2, "demo:track:make-single"):
            self.api.post(
                "/api/tracks/edit",
                {
                    "tracks": [
                        {
                            "track_id": t_orphan2,
                            "flags": {
                                "add": [
                                    {
                                        "proposal": {
                                            "key": "demo:track:make-single",
                                            "agent": "enrich/status-bot",
                                            "job_id": "run-status-2026-02",
                                            "single": True,
                                            "reason": "Released as a standalone digital single on Bandcamp",
                                            "evidence": [{"label": "Bandcamp single listing"}],
                                        }
                                    }
                                ]
                            },
                        }
                    ]
                },
            )

        # 9. Genuinely STALE track proposal (proposed at rev1, then track edited to rev2)
        if not self.track_has_proposal(t_wip, "demo:track:stale-patch"):
            d = self.api.get(f"/api/tracks/{t_wip}")
            v0 = d["variants"][0]
            rev1 = v0["revision_id"]
            self.api.post(
                "/api/tracks/edit",
                {
                    "tracks": [
                        {
                            "track_id": t_wip,
                            "flags": {
                                "add": [
                                    {
                                        "proposal": {
                                            "key": "demo:track:stale-patch",
                                            "agent": "enrich/metadata-bot",
                                            "job_id": "run-meta-2026-01",
                                            "base_revision_id": rev1,
                                            "patch": {"comment": "Automated note from old spreadsheet crawl"},
                                            "reason": "Fill in recording note from session log",
                                            "evidence": [{"label": "Session spreadsheet row 14"}],
                                        }
                                    }
                                ]
                            },
                        }
                    ]
                },
            )
            # Now edit the track to rev2 so the proposal above is genuinely stale!
            new_data = dict(v0["data"])
            new_data["comment"] = "Manually curated studio note (edited after bot crawl)."
            self.api.put(
                f"/api/tracks/{t_wip}/variants/{v0['id']}",
                {"base_revision_id": rev1, "data": new_data, "reason": "Manual note update (supersedes bot base rev)"},
            )

    # ------------------------------------------------------------------
    # Stage 9: Proposals from Tools (`POST /api/proposals`)
    # ------------------------------------------------------------------
    def seed_09_tool_proposals(self) -> None:
        print("[9/13] Tool proposals (artist, album, account, lost_song + stale + rejected)...", flush=True)
        vc = self.artists["Velvet Choir"]
        pa = self.artists["Pale Atlas"]
        pa_dup = self.artists["Pale Atlas (Duplicate)"]
        tc = self.artists["Tidepool Collective"]
        jl = self.artists["Juno Lind"]
        wl = self.artists["Wren Lund"]
        marlowe = self.artists["Marlowe"]

        # ---- 9A. Artist proposals ----
        if not self.has_proposal("artist", "demo:artist:aliases-disambig"):
            self.api.post(
                "/api/proposals",
                {
                    "kind": "artist",
                    "on": pa,
                    "proposal": {
                        "key": "demo:artist:aliases-disambig",
                        "agent": "research.aliases/claude",
                        "job_id": "run-artist-01",
                        "patch": {
                            "disambiguation": "Ambient tape electronics artist",
                            "aliases_add": ["Pale Atlas Project"],
                        },
                        "reason": "Official Bandcamp bio lists side-project alias Pale Atlas Project",
                        "evidence": [{"label": "Bandcamp bio", "url": "https://paleatlas.bandcamp.com"}],
                    },
                },
            )

        if not self.has_proposal("artist", "demo:artist:rename-tidepool"):
            self.api.post(
                "/api/proposals",
                {
                    "kind": "artist",
                    "on": tc,
                    "proposal": {
                        "key": "demo:artist:rename-tidepool",
                        "agent": "research.aliases/claude",
                        "job_id": "run-artist-01",
                        "patch": {"name": "Tidepool Tapes"},
                        "reason": "Rebranded from Tidepool Collective to Tidepool Tapes in 2024",
                        "evidence": [{"label": "SoundCloud header", "quote": "Tidepool Tapes (fka Tidepool Collective)"}],
                    },
                },
            )

        if not self.has_proposal("artist", "demo:artist:merge-pale-atlas-dup"):
            self.api.post(
                "/api/proposals",
                {
                    "kind": "artist",
                    "on": pa,
                    "proposal": {
                        "key": "demo:artist:merge-pale-atlas-dup",
                        "agent": "research.aliases/claude",
                        "job_id": "run-artist-01",
                        "patch": {"merge_from": pa_dup},
                        "reason": "Duplicate import entry referring to the same artist",
                        "evidence": [{"label": "Shared track title and release catalog"}],
                    },
                },
            )

        # Colliding alias triggering `also_named` (proposing "Sable Strand" on Juno Lind!)
        if not self.has_proposal("artist", "demo:artist:colliding-alias"):
            self.api.post(
                "/api/proposals",
                {
                    "kind": "artist",
                    "on": jl,
                    "proposal": {
                        "key": "demo:artist:colliding-alias",
                        "agent": "research.aliases/claude",
                        "job_id": "run-artist-01",
                        "patch": {"aliases_add": ["Sable Strand"]},
                        "reason": "Billed alongside Sable Strand on festival poster (check collision)",
                        "evidence": [{"label": "Festival lineup OCR", "quote": "Juno Lind / Sable Strand"}],
                    },
                },
            )

        # Stale artist proposal (propose disambiguation with `base`, then edit artist!)
        if not self.has_proposal("artist", "demo:artist:stale-wren"):
            wl_d = self.api.get(f"/api/artists/{wl}")
            rev1 = wl_d["revision_id"]
            self.api.post(
                "/api/proposals",
                {
                    "kind": "artist",
                    "on": wl,
                    "proposal": {
                        "key": "demo:artist:stale-wren",
                        "agent": "research.aliases/claude",
                        "job_id": "run-artist-01",
                        "base": rev1,
                        "patch": {"disambiguation": "Glasgow synth producer"},
                        "reason": "Inferred city from early SoundCloud bio",
                        "evidence": [{"label": "2020 SoundCloud bio snapshot"}],
                    },
                },
            )
            self.api.put(
                f"/api/artists/{wl}",
                {
                    "base_revision_id": rev1,
                    "name": wl_d["name"],
                    "disambiguation": "Edinburgh electronic producer",
                    "aliases": [{"id": a["id"], "name": a["name"]} for a in wl_d["aliases"]],
                    "reason": "Confirmed current location from 2025 interview",
                },
            )

        # ---- 9B. Album proposals ----
        if not self.has_proposal("album", "demo:album:add-sources-anthology"):
            self.api.post(
                "/api/proposals",
                {
                    "kind": "album",
                    "on": self.albums["Saltwater Anthology"],
                    "proposal": {
                        "key": "demo:album:add-sources-anthology",
                        "agent": "research.releases/claude",
                        "job_id": "run-album-01",
                        "sources": [
                            {"platform": "spotify", "data": {"album_id": "5SltWtrAnthDem0Alb0003"}},
                            {"platform": "bandcamp", "data": {"album_id": 930003, "url": "https://velvetchoir.bandcamp.com/album/saltwater-anthology", "band_id": 920001}},
                        ],
                        "reason": "Matched Saltwater Anthology on Spotify and Bandcamp by tracklist & UPC",
                        "evidence": [{"label": "Spotify album page", "url": "https://open.spotify.com/album/5SltWtrAnthDem0Alb0003"}],
                    },
                },
            )

        if not self.has_proposal("album", "demo:album:replace-wrong-source-hg"):
            self.api.post(
                "/api/proposals",
                {
                    "kind": "album",
                    "on": self.albums["Harbor Glass EP"],
                    "proposal": {
                        "key": "demo:album:replace-wrong-source-hg",
                        "agent": "research.releases/claude",
                        "job_id": "run-album-01",
                        "remove_sources": [self.sources["harbor_glass_wrong_bandcamp"]],
                        "sources": [
                            {"platform": "bandcamp", "data": {"album_id": 930002, "url": "https://velvetchoir.bandcamp.com/album/harbor-glass-ep", "band_id": 920001}},
                            {"platform": "spotify", "data": {"album_id": "5HrbGlssEpDem0Alb00002"}},
                        ],
                        "reason": "Existing Bandcamp link points to an unrelated artist; replace with Velvet Choir's official EP page",
                        "evidence": [
                            {"label": "Official Bandcamp EP", "url": "https://velvetchoir.bandcamp.com/album/harbor-glass-ep"}
                        ],
                    },
                },
            )

        # ---- 9C. Account proposals (all 5 shapes!) ----
        if not self.has_proposal("account", "demo:account:add-marlowe"):
            self.api.post(
                "/api/proposals",
                {
                    "kind": "account",
                    "on": marlowe,
                    "proposal": {
                        "key": "demo:account:add-marlowe",
                        "agent": "research.accounts/qwen3",
                        "job_id": "run-acct-01",
                        "platform": "soundcloud",
                        "data": {"artist_id": 910060, "artist_permalinks": ["marlowe-official"]},
                        "change": "add",
                        "reason": "Verified official SoundCloud account linked from Marlowe's Bandcamp",
                        "evidence": [{"label": "SoundCloud profile", "url": "https://soundcloud.com/marlowe-official"}],
                    },
                },
            )

        if not self.has_proposal("account", "demo:account:move-label"):
            self.api.post(
                "/api/proposals",
                {
                    "kind": "account",
                    "on": jl,
                    "proposal": {
                        "key": "demo:account:move-label",
                        "agent": "research.accounts/qwen3",
                        "job_id": "run-acct-01",
                        "platform": "soundcloud",
                        "data": {"artist_id": 910050, "artist_permalinks": ["glassline-label-archive"]},
                        "change": "move",
                        "to": {"new_grouping": {"kind": "label", "name": "Glassline Label Archive"}},
                        "tracks": [self.tracks["Lanterns Over Harbor"], self.tracks["Harbor Afterglow"]],
                        "reason": "Account 910050 is a multi-artist label archive channel, not Juno Lind's personal profile",
                        "evidence": [{"label": "SoundCloud profile bio", "quote": "Archive uploads for all Glassline artists"}],
                    },
                },
            )

        if not self.has_proposal("account", "demo:account:remove-reposter"):
            self.api.post(
                "/api/proposals",
                {
                    "kind": "account",
                    "on": jl,
                    "proposal": {
                        "key": "demo:account:remove-reposter",
                        "agent": "research.accounts/qwen3",
                        "job_id": "run-acct-01",
                        "platform": "soundcloud",
                        "data": {"artist_id": 910051, "artist_permalinks": ["daily-dream-reposts"]},
                        "change": "remove",
                        "reason": "Third-party promo/repost aggregator, not owned by Juno Lind",
                        "evidence": [{"label": "Account repost feed", "quote": "Daily dream-pop premieres & reposts"}],
                    },
                },
            )

        if not self.has_proposal("account", "demo:account:group-unheld"):
            self.api.post(
                "/api/proposals",
                {
                    "kind": "account",
                    "on": None,
                    "proposal": {
                        "key": "demo:account:group-unheld",
                        "agent": "research.accounts/qwen3",
                        "job_id": "run-acct-01",
                        "platform": "soundcloud",
                        "data": {"artist_id": 910061, "artist_permalinks": ["north-sea-tapes"]},
                        "change": "group",
                        "to": {"new_grouping": {"kind": "collective", "name": "North Sea Tapes"}},
                        "tracks": [self.tracks["Saltwater Reprise"]],
                        "reason": "Unheld SoundCloud collective channel posting multiple library artists",
                        "evidence": [{"label": "Collective SoundCloud page", "url": "https://soundcloud.com/north-sea-tapes"}],
                    },
                },
            )

        if not self.has_proposal("account", "demo:account:add-new-artist"):
            self.api.post(
                "/api/proposals",
                {
                    "kind": "account",
                    "on": None,
                    "proposal": {
                        "key": "demo:account:add-new-artist",
                        "agent": "research.accounts/qwen3",
                        "job_id": "run-acct-01",
                        "platform": "soundcloud",
                        "data": {"artist_id": 910062, "artist_permalinks": ["solstice-vance-music"]},
                        "change": "add",
                        "to": {"new_artist": {"name": "Solstice Vance", "disambiguation": "Guest dream-pop vocalist"}},
                        "reason": "Unheld SoundCloud account belonging to newcomer collaborator Solstice Vance",
                        "evidence": [{"label": "SoundCloud profile", "url": "https://soundcloud.com/solstice-vance-music"}],
                    },
                },
            )

        # ---- 9D. Lost song proposals (enrich + secondary/remove + stale) ----
        ls_copper = self.lost_songs["Copper Rain (2019 SoundCloud Demo)"]
        if not self.has_proposal("lost_song", "demo:lost:copper-enrich"):
            self.api.post(
                "/api/proposals",
                {
                    "kind": "lost_song",
                    "on": ls_copper,
                    "proposal": {
                        "key": "demo:lost:copper-enrich",
                        "agent": "research.hunt/code",
                        "job_id": "run-hunt-01",
                        "sources": [
                            {"platform": "bandcamp", "data": {"song_id": 829102, "url": "https://velvetchoir.bandcamp.com/track/copper-rain-demo"}}
                        ],
                        "release_date": "2019-10-04",
                        "duration_ms": 214000,
                        "reason": "Recovered exact release date, runtime, and archived Bandcamp track ID from Wayback capture",
                        "evidence": [{"label": "Wayback Machine snapshot", "quote": "Copper Rain (3:34) — October 4, 2019"}],
                    },
                },
            )

        if not self.has_proposal("lost_song", "demo:lost:copper-secondary-remove"):
            self.api.post(
                "/api/proposals",
                {
                    "kind": "lost_song",
                    "on": ls_copper,
                    "proposal": {
                        "key": "demo:lost:copper-secondary-remove",
                        "agent": "research.hunt/code",
                        "job_id": "run-hunt-01",
                        "sources": [
                            {"platform": "soundcloud", "secondary_source": True, "data": {"song_id": 880102, "song_permalinks": ["velvet-choir/copper-rain-demo"]}}
                        ],
                        "remove_sources": [self.sources["copper_rain_wrong_yt"]],
                        "reason": "SoundCloud 880102 is a secondary mirror; YouTube link WrngLstSng1 is an unrelated song",
                        "evidence": [{"label": "Uploader verification check"}],
                    },
                },
            )

        # Stale lost_song proposal (propose release_date + duration_ms, then edit lost song!)
        ls_stale = self.lost_songs["Tidewater Echo (2018 Demo)"]
        if not self.has_proposal("lost_song", "demo:lost:stale-tidewater"):
            self.api.post(
                "/api/proposals",
                {
                    "kind": "lost_song",
                    "on": ls_stale,
                    "proposal": {
                        "key": "demo:lost:stale-tidewater",
                        "agent": "research.hunt/code",
                        "job_id": "run-hunt-01",
                        "release_date": "2018-06-15",
                        "duration_ms": 185000,
                        "reason": "Estimated date and duration from blog post",
                        "evidence": [{"label": "Indie tape blog archive"}],
                    },
                },
            )
            cur = self.api.get(f"/api/extras/{ls_stale}")
            lost = dict(cur["lost"])
            lost["release_date"] = "2018-07-01"
            lost["duration_ms"] = 192000
            self.api.put(
                f"/api/extras/{ls_stale}",
                {
                    "name": cur["name"],
                    "kind": cur["kind"],
                    "description": cur["description"],
                    "source": cur["source"],
                    "lost": lost,
                    "reason": "Updated date and runtime from cassette sleeve (makes bot proposal stale)",
                },
            )

        # ---- 9E. 2 Rejected proposals for resolved history ----
        if not self.has_proposal("artist", "demo:artist:rejected-vc-wrong"):
            self.api.post(
                "/api/proposals",
                {
                    "kind": "artist",
                    "on": vc,
                    "proposal": {
                        "key": "demo:artist:rejected-vc-wrong",
                        "agent": "research.aliases/claude",
                        "job_id": "run-artist-00",
                        "patch": {"aliases_add": ["V.C. Wrong"]},
                        "reason": "Unverified initials match on Discogs",
                    },
                },
            )
            pid = self.db.scalar("SELECT id FROM proposals WHERE kind = 'artist' AND proposal ->> 'key' = 'demo:artist:rejected-vc-wrong' LIMIT 1")
            if pid:
                self.api.post(f"/api/proposals/{pid}/resolve", {"resolution": "Different band sharing the same initials"})

        if not self.has_proposal("album", "demo:album:rejected-bootleg-src"):
            self.api.post(
                "/api/proposals",
                {
                    "kind": "album",
                    "on": self.albums["Late Night Tapes Vol. 1"],
                    "proposal": {
                        "key": "demo:album:rejected-bootleg-src",
                        "agent": "research.releases/claude",
                        "job_id": "run-album-00",
                        "sources": [{"platform": "bandcamp", "data": {"album_id": 999888, "url": "https://unofficial-rips.bandcamp.com/album/late-night-tapes"}}],
                        "reason": "Found matching title on unofficial Bandcamp page",
                    },
                },
            )
            pid = self.db.scalar("SELECT id FROM proposals WHERE kind = 'album' AND proposal ->> 'key' = 'demo:album:rejected-bootleg-src' LIMIT 1")
            if pid:
                self.api.post(f"/api/proposals/{pid}/resolve", {"resolution": "Unofficial bootleg re-upload, not an artist release page"})

    # ------------------------------------------------------------------
    # Stage 10: Duplicate Covers (4 distinct pairs + health check sweep)
    # ------------------------------------------------------------------
    def seed_10_duplicate_covers(self) -> None:
        print("[10/13] Duplicate covers (4 pairs) & health sweep...", flush=True)
        existing_dups = int(self.db.scalar("SELECT count(*) FROM cover_duplicates WHERE resolved_at IS NULL") or "0")
        if existing_dups < 4:
            targets = [
                ("album", self.albums["Late Night Tapes Vol. 1"], "identical", 601, "Late Night Tapes", None, None),
                ("album", self.albums["Saltwater Anthology"], "quality", 602, "Saltwater Anthology", None, None),
                ("album", self.albums["Harbor Glass EP"], "upscaled", 603, "Harbor Glass EP", None, None),
                (
                    "track",
                    self.tracks["Lanterns Over Harbor (808 Ferro Remix)"],
                    "sourced",
                    604,
                    "808 Ferro Remix",
                    "Original Bandcamp high-res artwork",
                    ("bandcamp", {"art_id": 880044, "url": "https://f4.bcbits.com/img/a0880044_10.jpg"}),
                ),
            ]
            for owner_kind, owner_id, pair_kind, seed, lbl, desc_a, src_a in targets:
                ep = f"/api/{owner_kind}s/{owner_id}"
                detail = self.api.get(ep)
                # Only upload if this owner doesn't already have >= 2 covers for this demo pair
                need = 2 if owner_kind == "album" else 3  # track already has 1 embedded cover
                if len(detail["covers"]) < need:
                    ba, bb, fa, fb = self.media.make_dup_cover_pair(pair_kind, seed, lbl)
                    parts_a: list[tuple[str, str, bytes | None, str | None]] = []
                    if desc_a:
                        parts_a.append(("description", desc_a, None, None))
                    parts_a.append(("file", fa, ba, "image/png"))
                    cid_a = self.api.multipart(f"{ep}/covers", parts_a)["id"]
                    if src_a:
                        self.add_source("cover", cid_a, src_a[0], src_a[1])
                    self.api.multipart(f"{ep}/covers", [("file", fb, bb, "image/jpeg")])

            # Trigger `duplicate-covers` health check and poll until finished
            self.api.post("/api/health/run", {"checks": ["duplicate-covers"]})
            deadline = time.monotonic() + 90.0
            while time.monotonic() < deadline:
                st = self.api.get("/api/health")
                if st.get("running") is None:
                    break
                time.sleep(0.3)
            else:
                raise RuntimeError("Timed out waiting for duplicate-covers health check to finish")

    # ------------------------------------------------------------------
    # Stage 11: Ingest Problems ("Didn't import")
    # ------------------------------------------------------------------
    def seed_11_ingest_problems(self) -> None:
        print("[11/13] Ingest problems (untagged, WAV, 2 videos, corrupt FLAC, resolved-to-trash)...", flush=True)
        origin = json.dumps({"platform": "custom", "data": {"label": "demo-drop", "description": "Unorganized demo folder"}})

        def upload_problem(fname: str, data: bytes | Callable[[], bytes], ctype: str) -> None:
            exists = self.db.scalar(
                f"SELECT id FROM ingest_problems WHERE uploaded_filename = {sql_quote(fname)} LIMIT 1"
            )
            if exists:
                return
            raw = data() if callable(data) else data
            res = self.api.multipart(
                "/api/upload",
                [("origin", origin, None, None), ("file", fname, raw, ctype)],
            )
            if not res or res[0]["status"] not in ("skipped", "error"):
                raise RuntimeError(f"Expected {fname} to be recorded as an ingest problem, got: {res}")

        # 1. Untagged Opus
        upload_problem("untagged_session_01.opus", lambda: self.media.make_audio(701, duration=8.0, fmt="opus"), "audio/ogg")
        # 2. Titled-no-artist Opus with embedded cover
        upload_problem(
            "harbor_midnight_no_artist.opus",
            lambda: self.media.make_audio(
                702,
                duration=8.0,
                fmt="opus",
                tags={"title": "Harbor Midnight"},
                cover_jpeg=self.media.render_image(702, size=600, fmt="jpg", label="Harbor Midnight"),
            ),
            "audio/ogg",
        )
        # 3. Artist-no-title Opus
        upload_problem(
            "velvet_choir_no_title.opus",
            lambda: self.media.make_audio(703, duration=8.0, fmt="opus", tags={"artist": "Velvet Choir"}),
            "audio/ogg",
        )
        # 4. Untagged WAV file (for "WAV files are original files" bulk toggle!)
        upload_problem("tape_bounce_24bit_untagged.wav", lambda: self.media.make_audio(704, duration=6.0, fmt="wav"), "audio/wav")
        # 5. Two short synthetic .mp4 videos (for "Keep the N videos shown as music videos"!)
        upload_problem("velvet_choir_live_clip_01.mp4", lambda: self.media.make_video(705, duration=4.0), "video/mp4")
        upload_problem("velvet_choir_live_clip_02.mp4", lambda: self.media.make_video(706, duration=4.0), "video/mp4")
        # 6. Corrupt .flac
        upload_problem("corrupt_rip_01.flac", b"fLaC" + bytes((i * 37) % 256 for i in range(512)), "audio/flac")
        # 7. Untagged Opus marked resolved in SQL without track_id -> populates `problem` kind in Trash!
        upload_problem("discarded_scratch_take.opus", lambda: self.media.make_audio(707, duration=6.0, fmt="opus"), "audio/ogg")
        # SQL CASE 3/5: resolve ingest problem without track_id so it appears in Trash as kind `problem`
        self.db.exec(f"""
            UPDATE ingest_problems
            SET resolved_at = now(),
                resolved_by = {sql_quote(self.admin_id)}::uuid,
                resolution = 'Discarded duplicate scratch take'
            WHERE uploaded_filename = 'discarded_scratch_take.opus'
              AND resolved_at IS NULL
              AND track_id IS NULL;
        """)

    # ------------------------------------------------------------------
    # Stage 12: Trash (all 5 kinds + backdated 10d purgeable cover & grouping source)
    # ------------------------------------------------------------------
    def seed_12_trash(self) -> None:
        print("[12/13] Trash items (all kinds + 10-day backdated purgeable items)...", flush=True)
        trash_items = self.api.get("/api/trash")
        by_kind: dict[str, list[dict[str, Any]]] = {}
        for item in trash_items:
            by_kind.setdefault(item["kind"], []).append(item)

        # 1. Covers in trash (x2, one backdated 10 days -> immediately purgeable!)
        if len(by_kind.get("cover", [])) < 2:
            # Recent trashed cover on Amber Pier
            c_recent = self.api.multipart(
                f"/api/tracks/{self.tracks['Amber Pier']}/covers",
                [("description", "Discarded draft cover", None, None), ("file", "draft_discard.jpg", self.media.render_image(801, size=500, fmt="jpg", label="Draft"), "image/jpeg")],
            )["id"]
            self.api.delete(f"/api/covers/{c_recent}")

            # Old trashed cover on Saltwater Reprise (backdated 10 days)
            c_old = self.api.multipart(
                f"/api/tracks/{self.tracks['Saltwater Reprise']}/covers",
                [("description", "Old low-res cover to purge", None, None), ("file", "old_purgeable.jpg", self.media.render_image(802, size=400, fmt="jpg", label="Old Cover"), "image/jpeg")],
            )["id"]
            self.api.delete(f"/api/covers/{c_old}")
            # SQL CASE 4a/5: backdate trashed cover by 10 days (> TRASH_GRACE_DAYS=7)
            self.db.exec(f"UPDATE covers SET trashed_at = now() - interval '10 days' WHERE id = {sql_quote(c_old)}::uuid;")

        # 2. Sources in trash (x2: 1 track source + 1 grouping source backdated 10 days!)
        trashed_sources = by_kind.get("source", [])
        if not any(s.get("owner_kind") == "track" for s in trashed_sources):
            ts_id = self.add_source(
                "track",
                self.tracks["Amber Pier"],
                "custom",
                {"label": "dead-mirror", "description": "Broken third-party mirror link"},
            )
            self.api.delete(f"/api/sources/{ts_id}")

        if not any(s.get("owner_kind") == "grouping" for s in trashed_sources):
            gs_id = self.add_source(
                "grouping",
                self.groupings["Harbor Tape Collective"],
                "bandcamp",
                {"band_id": 920089, "url": "https://old-harbor-collective.bandcamp.com"},
            )
            self.api.delete(f"/api/sources/{gs_id}")
            # SQL CASE 4b/5: backdate trashed grouping source by 10 days (> TRASH_GRACE_DAYS=7)
            self.db.exec(f"UPDATE sources SET trashed_at = now() - interval '10 days' WHERE id = {sql_quote(gs_id)}::uuid;")

        # 3. Replaced file moved to trash (`file` kind) on Saltwater Reprise
        # (Note: Lanterns Over Harbor's replaced file intentionally stays UN-TRASHED for Trash -> "Old files"!)
        if not by_kind.get("file"):
            t_rep = self.tracks["Saltwater Reprise"]
            flac_upg = self.media.make_audio(
                805,
                duration=17.0,
                fmt="flac",
                tags={"title": "Saltwater Reprise", "artist": "Velvet Choir", "album": "Saltwater Sessions", "date": "2023-09-15", "genre": "Dream Pop"},
            )
            rep = self.api.multipart(
                f"/api/tracks/{t_rep}/file",
                [
                    ("origin", json.dumps({"platform": "bandcamp", "data": {"song_id": 820805, "url": "https://velvetchoir.bandcamp.com/track/saltwater-reprise-flac"}}), None, None),
                    ("reason", "FLAC upgrade; old Opus ready for trash", None, None),
                    ("file", "saltwater_reprise_upgrade.flac", flac_upg, "audio/flac"),
                ],
            )
            self.api.post("/api/files/trash", {"file_ids": [rep["old_file_id"]]})

        # (`extra` kind was already populated by merging Vocal Takes (Duplicate) in Stage 7;
        #  `problem` kind was already populated by discarded_scratch_take.opus in Stage 11!)

    # ------------------------------------------------------------------
    # Stage 13: Playlists, Share Links & Stale Staged Cover
    # ------------------------------------------------------------------
    def seed_13_playlists_shares_staged_cover(self) -> None:
        print("[13/13] Playlists, share links & stale staged cover...", flush=True)
        existing_pl = {p["name"]: p for p in self.api.get("/api/playlists")}
        trashed_pl = {p["name"]: p for p in self.api.get("/api/playlists?trash=true")}

        t_lanterns = self.tracks["Lanterns Over Harbor"]
        t_reprise = self.tracks["Saltwater Reprise"]
        t_afterglow = self.tracks["Harbor Afterglow"]
        t_amber = self.tracks["Amber Pier"]
        t_sig = self.tracks["Signal Drift"]
        t_vault = self.tracks["Vault Tape 01 (Harbor Outtake)"]
        t_admins = self.tracks["Studio Master 99 (Admins Only)"]

        # 1. Public curated playlist with history (add, reorder, remove)
        if "Harbor Night Drive" not in existing_pl:
            pl_id = self.api.post(
                "/api/playlists",
                {
                    "name": "Harbor Night Drive",
                    "description": "Late-night dream pop and ambient selections from the showcase library.",
                    "public": True,
                    "tracks": [t_lanterns, t_reprise, t_afterglow, t_amber, t_sig],
                },
            )["id"]
            detail = self.api.get(f"/api/playlists/{pl_id}")
            eids = [e["id"] for e in detail["entries"]]
            # Reorder (swap first two) and remove last entry to populate playlist log
            self.api.put(f"/api/playlists/{pl_id}/order", {"entries": [eids[1], eids[0], eids[2], eids[3], eids[4]]})
            self.api.delete(f"/api/playlists/{pl_id}/entries", {"entries": [eids[4]]})

        # 2. Private playlist with restricted tracks
        if "Vault Listening Queue" not in existing_pl:
            self.api.post(
                "/api/playlists",
                {
                    "name": "Vault Listening Queue",
                    "description": "Private review queue containing vault-restricted and admins-only tracks.",
                    "public": False,
                    "tracks": [t_vault, t_admins, t_lanterns],
                },
            )

        # 3. Smart rule-based playlist
        if "Dream Pop & Shoegaze (No Demos)" not in existing_pl:
            self.api.post(
                "/api/playlists",
                {
                    "name": "Dream Pop & Shoegaze (No Demos)",
                    "description": "Automatic playlist matching Dream Pop and Shoegaze tracks, excluding demos.",
                    "public": True,
                    "rules": [
                        {"query": "genre:Dream Pop", "exclude": False},
                        {"query": "genre:Shoegaze", "exclude": False},
                        {"query": "status:demo", "exclude": True},
                    ],
                    "sort": "year desc",
                },
            )

        # 4. Hybrid playlist (manual entries + rule)
        if "Velvet Choir Essentials" not in existing_pl:
            self.api.post(
                "/api/playlists",
                {
                    "name": "Velvet Choir Essentials",
                    "description": "Pinned hand-picked highlights combined with all released Velvet Choir tracks.",
                    "public": True,
                    "tracks": [t_lanterns, t_amber, t_sig],
                    "rules": [{"query": "artist:Velvet Choir status:released", "exclude": False}],
                    "sort": "year desc",
                },
            )

        # 5. Trashed playlist
        if "Old Draft Mix" not in trashed_pl and "Old Draft Mix" not in existing_pl:
            pl_id = self.api.post(
                "/api/playlists",
                {
                    "name": "Old Draft Mix",
                    "description": "Superseded test mix moved to playlist trash.",
                    "public": False,
                    "tracks": [t_reprise, t_afterglow],
                },
            )["id"]
            self.api.delete(f"/api/playlists/{pl_id}")

        # ---- 3 Share links ----
        existing_shares = self.api.get("/api/shares")
        has_admin_transcoded = any(
            s.get("created_by") == self.admin_user and s.get("track_id") == t_lanterns and not s.get("original")
            for s in existing_shares
        )
        if not has_admin_transcoded:
            self.api.post("/api/shares", {"track_id": t_lanterns, "original": False, "kbps": 128})

        has_admin_album_expiring = any(
            s.get("created_by") == self.admin_user and s.get("album_id") == self.albums["Saltwater Sessions"] and s.get("original")
            for s in existing_shares
        )
        if not has_admin_album_expiring:
            expires = (dt.datetime.now(dt.timezone.utc) + dt.timedelta(days=30)).isoformat().replace("+00:00", "Z")
            self.api.post(
                "/api/shares",
                {"album_id": self.albums["Saltwater Sessions"], "original": True, "expires_at": expires},
            )

        has_editor_share = any(s.get("created_by") == "editor" and s.get("track_id") == t_sig for s in existing_shares)
        if not has_editor_share:
            editor_client = AcetateClient(self.api.base_url, user_agent="Acetate Demo Seeder (Editor)")
            ed_token, _ = editor_client.login("editor", "editoreditor")
            editor_client.token = ed_token
            try:
                editor_client.post("/api/shares", {"track_id": t_sig, "original": False})
            finally:
                editor_client.logout()

        # ---- 1 Stale staged cover (backdated 3 days via SQL case #5) ----
        has_stale_staged = self.db.scalar(
            f"SELECT blob_sha256 FROM staged_covers WHERE user_id = {sql_quote(self.admin_id)}::uuid "
            f"AND staged_at < now() - interval '1 day' LIMIT 1"
        )
        if not has_stale_staged:
            stale_img = self.media.render_image(909, size=500, fmt="png", label="Abandoned Staged Cover")
            staged = self.api.multipart("/api/covers/staged", [("file", "abandoned_staged.png", stale_img, "image/png")])
            # SQL CASE 5/5: backdate unused staged cover 3 days so `staged-covers` health check reports a Note finding
            self.db.exec(
                f"UPDATE staged_covers SET staged_at = now() - interval '3 days' "
                f"WHERE user_id = {sql_quote(self.admin_id)}::uuid AND blob_sha256 = {sql_quote(staged['blob_sha256'])};"
            )


def print_summary(db: PsqlHelper) -> None:
    print("\n=== Seeded Database Summary ===", flush=True)
    counts = [
        ("tracks (active)", "SELECT count(*) FROM tracks WHERE merged_into IS NULL"),
        ("tracks (merged)", "SELECT count(*) FROM tracks WHERE merged_into IS NOT NULL"),
        ("tracks (restricted)", "SELECT count(*) FROM tracks WHERE merged_into IS NULL AND is_restricted"),
        ("albums (active)", "SELECT count(*) FROM albums WHERE merged_into IS NULL"),
        ("artists (active)", "SELECT count(*) FROM artists WHERE merged_into IS NULL"),
        ("groupings", "SELECT count(*) FROM groupings"),
        ("extras (non-lost active)", "SELECT count(*) FROM extras WHERE kind <> 'lost_song' AND hidden_at IS NULL AND merged_into IS NULL AND trashed_at IS NULL"),
        ("lost_songs (accepted)", "SELECT count(*) FROM extras WHERE kind = 'lost_song' AND hidden_at IS NULL AND lost ->> 'status' IN ('lost', 'snippet')"),
        ("lost_songs (proposed)", "SELECT count(*) FROM extras WHERE kind = 'lost_song' AND hidden_at IS NULL AND lost ->> 'status' = 'proposed'"),
        ("review_flags (open)", "SELECT count(*) FROM review_flags WHERE resolved_at IS NULL"),
        ("proposals (open)", "SELECT count(*) FROM proposals WHERE resolved_at IS NULL"),
        ("proposals (resolved)", "SELECT count(*) FROM proposals WHERE resolved_at IS NOT NULL"),
        ("cover_duplicates (open)", "SELECT count(*) FROM cover_duplicates WHERE resolved_at IS NULL"),
        ("cover_prints", "SELECT count(*) FROM cover_prints"),
        ("ingest_problems (open)", "SELECT count(*) FROM ingest_problems WHERE resolved_at IS NULL"),
        ("playlists (active)", "SELECT count(*) FROM playlists WHERE trashed_at IS NULL"),
        ("playlists (trashed)", "SELECT count(*) FROM playlists WHERE trashed_at IS NOT NULL"),
        ("shares (active)", "SELECT count(*) FROM shares WHERE revoked_at IS NULL"),
        ("users", "SELECT count(*) FROM users"),
        ("groups", "SELECT count(*) FROM groups"),
        ("sessions (admin)", "SELECT count(*) FROM sessions s JOIN users u ON u.id = s.user_id WHERE u.username = 'admin'"),
        ("staged_covers (stale >1d)", "SELECT count(*) FROM staged_covers WHERE staged_at < now() - interval '1 day'"),
    ]
    for label, sql in counts:
        print(f"  {label:<28} {db.scalar(sql)}")

    print("\nOpen review_flags by kind:", flush=True)
    for kind, cnt in db.rows("SELECT kind, count(*) FROM review_flags WHERE resolved_at IS NULL GROUP BY kind ORDER BY kind"):
        print(f"  {kind:<28} {cnt}")

    print("\nProposals by kind (open / resolved):", flush=True)
    for kind, op, res in db.rows(
        "SELECT kind, count(*) FILTER (WHERE resolved_at IS NULL), count(*) FILTER (WHERE resolved_at IS NOT NULL) "
        "FROM proposals GROUP BY kind ORDER BY kind"
    ):
        print(f"  {kind:<28} open={op} resolved={res}")


def main() -> None:
    parser = argparse.ArgumentParser(description="Additive, idempotent demo database seeder for Acetate.")
    parser.add_argument("--database-url", default=os.environ.get("DATABASE_URL"), help="Loopback Postgres URL for a *_dev|*_test|*_scratch DB")
    parser.add_argument("--data-dir", default=os.environ.get("ACETATE_DATA_DIR"), help="Blob store directory (required unless --server is set)")
    parser.add_argument("--server", default=None, help="Existing loopback Acetate server URL (if omitted, starts ephemeral server)")
    parser.add_argument("--admin-user", default=os.environ.get("ACETATE_DEV_ADMIN", "admin"))
    parser.add_argument("--admin-password", default=os.environ.get("ACETATE_DEV_PASSWORD", "adminadmin"))
    args = parser.parse_args()

    if not args.database_url:
        raise SystemExit("ERROR: --database-url (or DATABASE_URL) is required")
    db_user, _host, _port, db_name = parse_and_validate_db_url(args.database_url)
    data_dir = Path(args.data_dir).resolve() if args.data_dir else None

    db = PsqlHelper(db_user, db_name)
    with ManagedServer(args.database_url, data_dir, args.server) as base_url:
        api = AcetateClient(base_url, user_agent="Acetate Demo Seeder")
        token, _ = api.login(args.admin_user, args.admin_password)
        api.token = token
        try:
            with tempfile.TemporaryDirectory(prefix="acetate-demo-seed-") as tmp:
                media = MediaFactory(Path(tmp))
                seeder = DemoSeeder(api, db, media, args.admin_user, args.admin_password)
                seeder.run()
        finally:
            api.logout()

    print_summary(db)


if __name__ == "__main__":
    main()
