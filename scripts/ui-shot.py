#!/usr/bin/env python3
"""CLI helper for driving Acetate's debug-build UI screenshot & control harness.

Always isolates client state under ACETATE_ROOT (default: ./demo-client) and refuses
non-loopback server URLs so agents cannot accidentally connect to a production instance.

Examples:
    scripts/ui-shot.py start --login --size 1440x900 --hidden
    scripts/ui-shot.py state
    scripts/ui-shot.py list review_chips
    scripts/ui-shot.py go review
    scripts/ui-shot.py review --chip fix_later --select 0
    scripts/ui-shot.py inspect --clickable --limit 30
    scripts/ui-shot.py click-text "Bulk"
    scripts/ui-shot.py wait-idle
    scripts/ui-shot.py shot /tmp/review.png
    scripts/ui-shot.py stop
"""

import argparse
import json
import os
import signal
import socket
import subprocess
import sys
import time
import urllib.error
import urllib.parse
import urllib.request
from pathlib import Path

REPO = Path(__file__).resolve().parent.parent
DEFAULT_SERVER = "http://127.0.0.1:3000"
DEFAULT_ROOT = REPO / "demo-client"
DEFAULT_USER = "admin"
DEFAULT_PASSWORD = "adminadmin"
LOOPBACK_HOSTS = {"127.0.0.1", "localhost", "::1"}


def check_local_server(url: str) -> str:
    parsed = urllib.parse.urlparse(url)
    if parsed.scheme not in ("http", "https") or not parsed.hostname:
        sys.exit(f"error: invalid server URL: {url}")
    if parsed.hostname.lower() not in LOOPBACK_HOSTS:
        sys.exit(
            f"error: refusing non-local server '{parsed.hostname}' "
            f"(only loopback hosts {sorted(LOOPBACK_HOSTS)} are allowed)"
        )
    return url.rstrip("/")


def socket_path_from_args(args: argparse.Namespace) -> Path:
    if getattr(args, "socket", None):
        return Path(args.socket)
    env = os.environ.get("ACETATE_CONTROL")
    if env:
        return Path(env)
    return Path(getattr(args, "root", None) or DEFAULT_ROOT) / "control.sock"


def timeout_for_cmd(payload: dict) -> float:
    cmd_ms = payload.get("timeout_ms")
    if cmd_ms is None:
        cmd_ms = payload.get("ms")
    if isinstance(cmd_ms, (int, float)) and cmd_ms > 0:
        return max(45.0, (cmd_ms / 1000.0) + 15.0)
    return 45.0


def recv_line(sock: socket.socket) -> bytes:
    buf = b""
    while b"\n" not in buf:
        chunk = sock.recv(65536)
        if not chunk:
            break
        buf += chunk
    return buf


def send_cmd(sock_path: Path, payload: dict, timeout: float | None = None) -> dict:
    if not sock_path.exists():
        sys.exit(
            f"error: control socket not found at {sock_path}\n"
            f"start the debug app first with: scripts/ui-shot.py start"
        )
    eff_timeout = timeout if timeout is not None else timeout_for_cmd(payload)
    data = (json.dumps(payload) + "\n").encode("utf-8")
    with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as s:
        s.settimeout(eff_timeout)
        s.connect(str(sock_path))
        s.sendall(data)
        buf = recv_line(s)
    if not buf:
        sys.exit("error: empty response from app")
    resp = json.loads(buf.decode("utf-8").splitlines()[0])
    if not resp.get("ok", False):
        print(json.dumps(resp, indent=2), file=sys.stderr)
        sys.exit(1)
    return resp


def login_local_root(server: str, root: Path, user: str, password: str) -> None:
    """Logs in against the local demo/dev server and writes session.json into root."""
    server = check_local_server(server)
    req = urllib.request.Request(
        f"{server}/api/auth/login",
        data=json.dumps({"username": user, "password": password}).encode("utf-8"),
        headers={"Content-Type": "application/json"},
        method="POST",
    )
    try:
        with urllib.request.urlopen(req, timeout=10) as resp:
            body = json.loads(resp.read().decode("utf-8"))
    except urllib.error.HTTPError as err:
        detail = err.read().decode("utf-8", errors="replace")
        sys.exit(f"error: login failed ({err.code}): {detail}")
    except urllib.error.URLError as err:
        sys.exit(
            f"error: could not reach local server at {server}: {err.reason}\n"
            f"make sure the demo server is running (see scripts/reset-demo-db.sh)"
        )
    token = body.get("token")
    if not token:
        sys.exit(f"error: login response did not include a token: {body}")
    root.mkdir(parents=True, exist_ok=True)
    session = {"server": server, "token": token, "username": body.get("username", user)}
    (root / "session.json").write_text(json.dumps(session, indent=2) + "\n")


def find_binary(explicit: str | None = None) -> Path:
    candidates: list[Path] = []
    if explicit:
        candidates.append(Path(explicit).expanduser())
    env_bin = os.environ.get("ACETATE_BIN")
    if env_bin:
        candidates.append(Path(env_bin).expanduser())
    cargo_target = os.environ.get("CARGO_TARGET_DIR")
    if cargo_target:
        candidates.append(Path(cargo_target).expanduser() / "debug" / "acetate-desktop")
    candidates.append(REPO / "clients" / "target" / "debug" / "acetate-desktop")
    candidates.append(REPO / "target" / "debug" / "acetate-desktop")

    for candidate in candidates:
        if candidate.is_file():
            return candidate
    tried = "\n  ".join(str(c) for c in candidates)
    sys.exit(
        f"error: debug binary not found; checked:\n  {tried}\n"
        f"build it first with: cargo build --manifest-path clients/desktop/Cargo.toml"
    )


def cmd_start(args: argparse.Namespace) -> None:
    server = check_local_server(args.server)
    root = Path(args.root).resolve()
    root.mkdir(parents=True, exist_ok=True)
    sock_path = socket_path_from_args(args).resolve()
    pid_file = root / "ui-shot.pid"
    log_file = root / "ui-shot.log"

    # Reject pointing at the default user root.
    default_roots = {
        (Path.home() / ".local" / "share" / "allinen.acetate.desktop").resolve(),
        (Path.home() / ".local" / "share" / "dev.acetate.desktop").resolve(),
    }
    if root in default_roots:
        sys.exit(f"error: refusing to use real Acetate root {root}")

    if args.login or not (root / "session.json").exists():
        login_local_root(server, root, args.user, args.password)
    else:
        # Still verify the existing session.json points at a local server!
        try:
            sess = json.loads((root / "session.json").read_text())
            check_local_server(sess.get("server", ""))
        except Exception as err:
            sys.exit(f"error: invalid session.json in {root}: {err}")

    if sock_path.exists():
        # Try pinging an existing instance.
        try:
            resp = send_cmd(sock_path, {"cmd": "state"}, timeout=2.0)
            print(json.dumps({"ok": True, "already_running": True, "socket": str(sock_path), "state": resp}, indent=2))
            return
        except (SystemExit, OSError):
            sock_path.unlink(missing_ok=True)

    binary = find_binary(args.bin)
    env = os.environ.copy()
    env["ACETATE_ROOT"] = str(root)
    env["ACETATE_CONTROL"] = str(sock_path)
    if args.size:
        env["ACETATE_WINDOW_SIZE"] = args.size
    if args.hidden:
        env["ACETATE_HIDDEN"] = "1"
    if args.wayland:
        env["ACETATE_WAYLAND"] = "1"

    with open(log_file, "ab") as log_fh:
        proc = subprocess.Popen(
            [str(binary)],
            env=env,
            stdout=log_fh,
            stderr=log_fh,
            start_new_session=True,
        )
    pid_file.write_text(f"{proc.pid}\n")

    deadline = time.monotonic() + 20.0
    while time.monotonic() < deadline:
        if proc.poll() is not None:
            sys.exit(f"error: acetate-desktop exited early with code {proc.returncode}; see {log_file}")
        if sock_path.exists():
            break
        time.sleep(0.1)
    else:
        sys.exit(f"error: timed out waiting for control socket at {sock_path}; see {log_file}")

    if args.wait_ready:
        send_cmd(sock_path, {"cmd": "ready", "timeout_ms": 30000})
    if args.theme:
        send_cmd(sock_path, {"cmd": "theme", "name": args.theme})
    if args.edit:
        send_cmd(sock_path, {"cmd": "edit", "on": True})
    state = send_cmd(sock_path, {"cmd": "state"})
    print(json.dumps({"ok": True, "pid": proc.pid, "root": str(root), "socket": str(sock_path), "log": str(log_file), "state": state}, indent=2))


def cmd_stop(args: argparse.Namespace) -> None:
    root = Path(args.root).resolve()
    sock_path = socket_path_from_args(args).resolve()
    pid_file = root / "ui-shot.pid"

    if sock_path.exists():
        try:
            send_cmd(sock_path, {"cmd": "quit"}, timeout=5.0)
        except (SystemExit, OSError):
            pass

    if pid_file.exists():
        try:
            pid = int(pid_file.read_text().strip())
            deadline = time.monotonic() + 5.0
            while time.monotonic() < deadline:
                try:
                    os.kill(pid, 0)
                    time.sleep(0.1)
                except ProcessLookupError:
                    break
            else:
                os.kill(pid, signal.SIGTERM)
        except (ValueError, ProcessLookupError, PermissionError):
            pass
        pid_file.unlink(missing_ok=True)
    sock_path.unlink(missing_ok=True)
    print(json.dumps({"ok": True}))


def cmd_batch(args: argparse.Namespace) -> None:
    sock_path = socket_path_from_args(args)
    if not sock_path.exists():
        sys.exit(
            f"error: control socket not found at {sock_path}\n"
            f"start the debug app first with: scripts/ui-shot.py start"
        )
    if args.file and args.file != "-":
        raw = Path(args.file).read_text(encoding="utf-8")
    else:
        raw = sys.stdin.read()
    stripped = raw.strip()
    if not stripped:
        print("[]")
        return
    if stripped.startswith("["):
        cmds = json.loads(stripped)
        if not isinstance(cmds, list):
            sys.exit("error: expected JSON array or JSONL objects")
    else:
        cmds = [json.loads(line) for line in stripped.splitlines() if line.strip()]

    results = []
    failed = False
    with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as s:
        s.connect(str(sock_path))
        buf = b""
        for idx, cmd in enumerate(cmds):
            if not isinstance(cmd, dict):
                sys.exit(f"error: batch item {idx} is not a JSON object")
            if cmd.get("cmd") == "shot" and isinstance(cmd.get("path"), str):
                cmd = dict(cmd)
                cmd["path"] = str(Path(cmd["path"]).resolve())
            s.settimeout(timeout_for_cmd(cmd))
            s.sendall((json.dumps(cmd) + "\n").encode("utf-8"))
            while b"\n" not in buf:
                chunk = s.recv(65536)
                if not chunk:
                    sys.exit(f"error: app closed connection on batch item {idx}")
                buf += chunk
            line, buf = buf.split(b"\n", 1)
            resp = json.loads(line.decode("utf-8"))
            results.append(resp)
            if not resp.get("ok", False):
                failed = True
                if not args.continue_on_error:
                    break
    print(json.dumps(results, indent=2))
    if failed:
        sys.exit(1)


def parse_bool_toggle(val: str | None) -> bool | None:
    if val is None:
        return None
    return val.lower() in ("on", "true", "1", "open", "yes")


def compact(d: dict) -> dict:
    return {k: v for k, v in d.items() if v is not None}


def run_simple(args: argparse.Namespace, payload: dict) -> None:
    print(json.dumps(send_cmd(socket_path_from_args(args), compact(payload)), indent=2))


def main() -> None:
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    p.add_argument("--root", default=str(DEFAULT_ROOT), help=f"isolated ACETATE_ROOT (default: {DEFAULT_ROOT})")
    p.add_argument("--socket", help="override control socket path (default: <root>/control.sock)")
    sub = p.add_subparsers(dest="command", required=True)

    sp = sub.add_parser("start", help="launch debug acetate-desktop against a local server")
    sp.add_argument("--server", default=DEFAULT_SERVER, help=f"local server URL (default: {DEFAULT_SERVER})")
    sp.add_argument("--user", default=DEFAULT_USER, help=f"login username (default: {DEFAULT_USER})")
    sp.add_argument("--password", default=DEFAULT_PASSWORD, help="login password (default: demo admin password)")
    sp.add_argument("--login", action="store_true", help="refresh session.json before starting")
    sp.add_argument("--no-wait", dest="wait_ready", action="store_false", help="don't wait for catalog and account to load")
    sp.add_argument("--size", help="initial viewport size WxH (e.g. 1440x900)")
    sp.add_argument("--theme", help="switch theme right after startup")
    sp.add_argument("--edit", action="store_true", help="enable edit mode right after startup")
    sp.add_argument("--hidden", action="store_true", help="minimize window after initial map (uses RequestPaintWhileHidden)")
    sp.add_argument("--wayland", action="store_true", help="run natively on Wayland (ACETATE_WAYLAND=1)")
    sp.add_argument("--bin", help="explicit path to debug acetate-desktop binary")
    sp.set_defaults(func=cmd_start)

    sp = sub.add_parser("stop", help="close the running debug instance")
    sp.set_defaults(func=cmd_stop)

    sp = sub.add_parser("state", help="print current UI state")
    sp.set_defaults(func=lambda a: run_simple(a, {"cmd": "state"}))

    sp = sub.add_parser(
        "list",
        help="list catalog or UI items (albums, artists, tracks, playlists, groupings, extras, themes, settings_tabs, review_chips, flags)",
    )
    sp.add_argument(
        "kind",
        choices=[
            "albums",
            "artists",
            "tracks",
            "playlists",
            "groupings",
            "extras",
            "themes",
            "settings_tabs",
            "review_chips",
            "flags",
        ],
    )
    sp.add_argument("query", nargs="?", default="")
    sp.add_argument("--limit", type=int, default=20)
    sp.set_defaults(func=lambda a: run_simple(a, {"cmd": "list", "kind": a.kind, "query": a.query, "limit": a.limit}))

    sp = sub.add_parser("go", help="navigate to a page (name, entity:uuid, entity:index, or entity:query)")
    sp.add_argument("page")
    sp.add_argument("--wait-ms", type=int)
    sp.add_argument("--no-wait-idle", dest="wait_idle", action="store_false", default=None)
    sp.set_defaults(func=lambda a: run_simple(a, {"cmd": "go", "page": a.page, "wait_ms": a.wait_ms, "wait_idle": a.wait_idle}))

    sp = sub.add_parser("shot", help="save a PNG screenshot of the app window")
    sp.add_argument("path")
    sp.set_defaults(func=lambda a: run_simple(a, {"cmd": "shot", "path": str(Path(a.path).resolve())}))

    sp = sub.add_parser("tab", help="switch Settings tab or Trash tab")
    sp.add_argument("name")
    sp.add_argument("--kind", help="optional Trash kind filter (all, cover, source, file, extra, problem)")
    sp.add_argument("--wait-ms", type=int)
    sp.add_argument("--no-wait-idle", dest="wait_idle", action="store_false", default=None)
    sp.set_defaults(func=lambda a: run_simple(a, {"cmd": "tab", "name": a.name, "kind": a.kind, "wait_ms": a.wait_ms, "wait_idle": a.wait_idle}))

    sp = sub.add_parser("edit", help="set or toggle edit mode")
    sp.add_argument("state", nargs="?", choices=["on", "off"])
    sp.set_defaults(func=lambda a: run_simple(a, {"cmd": "edit", "on": parse_bool_toggle(a.state)}))

    sp = sub.add_parser("keys", help="set or toggle keyboard help overlay")
    sp.add_argument("state", nargs="?", choices=["on", "off"])
    sp.add_argument("--tab", choices=["keys", "commands"])
    sp.set_defaults(func=lambda a: run_simple(a, {"cmd": "keys", "open": parse_bool_toggle(a.state), "tab": a.tab}))

    sp = sub.add_parser("palette", help="set or toggle command palette")
    sp.add_argument("state", nargs="?", choices=["on", "off"])
    sp.add_argument("--query")
    sp.add_argument("--mode", choices=["search", "add_to", "remove_from", "name"])
    sp.add_argument("--tracks", help="comma-separated track UUIDs for add_to/remove_from")
    sp.add_argument("--playlist", help="playlist UUID for rename mode")
    sp.set_defaults(
        func=lambda a: run_simple(
            a,
            {
                "cmd": "palette",
                "open": parse_bool_toggle(a.state),
                "query": a.query,
                "mode": a.mode,
                "tracks": [t.strip() for t in a.tracks.split(",") if t.strip()] if a.tracks else None,
                "playlist": a.playlist,
            },
        )
    )

    sp = sub.add_parser("messages", help="set or toggle messages overlay")
    sp.add_argument("state", nargs="?", choices=["on", "off"])
    sp.set_defaults(func=lambda a: run_simple(a, {"cmd": "messages", "open": parse_bool_toggle(a.state)}))

    sp = sub.add_parser("theme", help="switch color theme (case-insensitive, supports dark/light aliases)")
    sp.add_argument("name")
    sp.add_argument("--wait-ms", type=int)
    sp.add_argument("--no-wait-idle", dest="wait_idle", action="store_false", default=None)
    sp.set_defaults(func=lambda a: run_simple(a, {"cmd": "theme", "name": a.name, "wait_ms": a.wait_ms, "wait_idle": a.wait_idle}))

    sp = sub.add_parser("resize", help="resize app viewport")
    sp.add_argument("width", type=float)
    sp.add_argument("height", type=float)
    sp.add_argument("--wait-ms", type=int)
    sp.set_defaults(func=lambda a: run_simple(a, {"cmd": "resize", "width": a.width, "height": a.height, "wait_ms": a.wait_ms}))

    sp = sub.add_parser("key", help="inject an egui key event")
    sp.add_argument("key")
    sp.add_argument("--ctrl", action="store_true")
    sp.add_argument("--shift", action="store_true")
    sp.add_argument("--alt", action="store_true")
    sp.add_argument("--wait-ms", type=int)
    sp.set_defaults(func=lambda a: run_simple(a, {"cmd": "key", "key": a.key, "ctrl": a.ctrl, "shift": a.shift, "alt": a.alt, "wait_ms": a.wait_ms}))

    sp = sub.add_parser("type", help="inject text input into egui")
    sp.add_argument("text")
    sp.add_argument("--wait-ms", type=int)
    sp.set_defaults(func=lambda a: run_simple(a, {"cmd": "type", "text": a.text, "wait_ms": a.wait_ms}))

    sp = sub.add_parser("scroll", help="inject mouse wheel scroll")
    sp.add_argument("dy", type=float)
    sp.add_argument("--dx", type=float, default=0.0)
    sp.add_argument("--x", type=float)
    sp.add_argument("--y", type=float)
    sp.add_argument("--target", help="scroll target: modal, main, left, right, sidebar, or visible element text")
    sp.add_argument("--steps", type=int, default=1, help="split scroll across N consecutive frames (default: 1)")
    sp.add_argument("--wait-ms", type=int)
    sp.set_defaults(
        func=lambda a: run_simple(
            a,
            {"cmd": "scroll", "dx": a.dx, "dy": a.dy, "x": a.x, "y": a.y, "target": a.target, "steps": a.steps, "wait_ms": a.wait_ms},
        )
    )

    sp = sub.add_parser("click", help="inject a pointer click in logical points")
    sp.add_argument("x", type=float)
    sp.add_argument("y", type=float)
    sp.add_argument("--button", choices=["left", "middle", "right"], default="left")
    sp.add_argument("--ctrl", action="store_true")
    sp.add_argument("--shift", action="store_true")
    sp.add_argument("--alt", action="store_true")
    sp.add_argument("--wait-ms", type=int)
    sp.set_defaults(
        func=lambda a: run_simple(
            a,
            {"cmd": "click", "x": a.x, "y": a.y, "button": a.button, "ctrl": a.ctrl, "shift": a.shift, "alt": a.alt, "wait_ms": a.wait_ms},
        )
    )

    sp = sub.add_parser("click-text", help="find a visible UI element by text and click it")
    sp.add_argument("text")
    sp.add_argument("--exact", action="store_true")
    sp.add_argument("--index", type=int, default=0)
    sp.add_argument("--modal-only", action="store_true")
    sp.add_argument("--button", choices=["left", "middle", "right"], default="left")
    sp.add_argument("--ctrl", action="store_true")
    sp.add_argument("--shift", action="store_true")
    sp.add_argument("--alt", action="store_true")
    sp.add_argument("--wait-ms", type=int)
    sp.add_argument("--wait-idle", action="store_true", default=None)
    sp.set_defaults(
        func=lambda a: run_simple(
            a,
            {
                "cmd": "click_text",
                "text": a.text,
                "exact": a.exact,
                "index": a.index,
                "modal_only": a.modal_only,
                "button": a.button,
                "ctrl": a.ctrl,
                "shift": a.shift,
                "alt": a.alt,
                "wait_ms": a.wait_ms,
                "wait_idle": a.wait_idle,
            },
        )
    )

    sp = sub.add_parser("hover", help="move and hold the pointer at logical coordinates (x, y)")
    sp.add_argument("x", type=float)
    sp.add_argument("y", type=float)
    sp.add_argument("--wait-ms", type=int)
    sp.set_defaults(func=lambda a: run_simple(a, {"cmd": "hover", "x": a.x, "y": a.y, "wait_ms": a.wait_ms}))

    sp = sub.add_parser("hover-text", help="find a visible UI element by text and hover over it")
    sp.add_argument("text")
    sp.add_argument("--exact", action="store_true")
    sp.add_argument("--index", type=int, default=0)
    sp.add_argument("--modal-only", action="store_true")
    sp.add_argument("--wait-ms", type=int)
    sp.set_defaults(
        func=lambda a: run_simple(
            a,
            {"cmd": "hover", "text": a.text, "exact": a.exact, "index": a.index, "modal_only": a.modal_only, "wait_ms": a.wait_ms},
        )
    )

    sp = sub.add_parser("fill", help="focus an input by placeholder/label/text (or @focused) and type text")
    sp.add_argument("target", help="input hint/label/text, or '@focused' for current focus")
    sp.add_argument("text")
    sp.add_argument("--clear", action="store_true", help="select all and clear before typing")
    sp.add_argument("--enter", action="store_true", help="press Enter after typing")
    sp.add_argument("--index", type=int, default=0)
    sp.add_argument("--modal-only", action="store_true")
    sp.add_argument("--wait-ms", type=int)
    sp.add_argument("--wait-idle", action="store_true", default=None)
    sp.set_defaults(
        func=lambda a: run_simple(
            a,
            {
                "cmd": "fill",
                "target": a.target,
                "text": a.text,
                "clear": a.clear,
                "enter": a.enter,
                "index": a.index,
                "modal_only": a.modal_only,
                "wait_ms": a.wait_ms,
                "wait_idle": a.wait_idle,
            },
        )
    )

    sp = sub.add_parser("inspect", help="inspect visible painted text and AccessKit UI elements")
    sp.add_argument("--filter", default="")
    sp.add_argument("--role", default="")
    sp.add_argument("--clickable", action="store_true")
    sp.add_argument("--modal-only", action="store_true")
    sp.add_argument("--include-occluded", action="store_true")
    sp.add_argument("--limit", type=int, default=200)
    sp.set_defaults(
        func=lambda a: run_simple(
            a,
            {
                "cmd": "inspect",
                "filter": a.filter,
                "role": a.role,
                "clickable": a.clickable,
                "modal_only": a.modal_only,
                "include_occluded": a.include_occluded,
                "limit": a.limit,
            },
        )
    )

    sp = sub.add_parser("wait-idle", help="wait until async work, covers, details, and animations settle")
    sp.add_argument("--timeout-ms", type=int, default=12000)
    sp.add_argument("--no-animations", dest="animations", action="store_false")
    sp.set_defaults(func=lambda a: run_simple(a, {"cmd": "wait_idle", "timeout_ms": a.timeout_ms, "animations": a.animations}))

    sp = sub.add_parser("review", help="configure Review page chip, grouping, filter, selection, fate, or target")
    sp.add_argument("--chip", help="flag kind, everything, not_imported, duplicate_covers, unlinked_extras, or unused")
    sp.add_argument("--group", choices=["folder", "note", "artist", "kind", "none"])
    sp.add_argument("--filter")
    sp.add_argument("--select", help="row index or UUID")
    sp.add_argument("--fate", choices=["new_track", "file_of", "extra"], help="not_imported fate")
    sp.add_argument("--target", choices=["track", "album", "artist", "grouping", "merge", "tracks"], help="unlinked_extras target")
    sp.add_argument("--wait-ms", type=int)
    sp.add_argument("--no-wait-idle", dest="wait_idle", action="store_false", default=None)
    sp.set_defaults(
        func=lambda a: run_simple(
            a,
            {
                "cmd": "review",
                "chip": a.chip,
                "group": a.group,
                "filter": a.filter,
                "select": a.select,
                "fate": a.fate,
                "target": a.target,
                "wait_ms": a.wait_ms,
                "wait_idle": a.wait_idle,
            },
        )
    )

    sp = sub.add_parser("collapse", help="open, close, or toggle a collapsing section by ID or title")
    sp.add_argument("target", help="CollapsingHeader salt/id or title (e.g. review-proposed-lost, review-proposals-from-tools)")
    sp.add_argument("mode", nargs="?", choices=["open", "close", "toggle"], default="toggle")
    sp.set_defaults(func=lambda a: run_simple(a, {"cmd": "collapse", "target": a.target, "mode": a.mode}))

    sp = sub.add_parser("mark", help="mark or clear rows on the active page")
    sp.add_argument("--indices", help="comma-separated row indices (e.g. 0,1)")
    sp.add_argument("--ids", help="comma-separated UUIDs")
    sp.add_argument("--all", action="store_true")
    sp.add_argument("--clear", action="store_true")
    sp.set_defaults(
        func=lambda a: run_simple(
            a,
            {
                "cmd": "mark",
                "indices": [int(x.strip()) for x in a.indices.split(",") if x.strip()] if a.indices else None,
                "ids": [x.strip() for x in a.ids.split(",") if x.strip()] if a.ids else None,
                "all": a.all or None,
                "clear": a.clear or None,
            },
        )
    )

    sp = sub.add_parser("modal", help="open or close a semantic modal/editor overlay")
    sp.add_argument(
        "kind",
        choices=[
            "bulk_edit",
            "merge",
            "album_merge",
            "artist_merge",
            "credited_as",
            "mark_og",
            "review_bulk",
            "to_extra",
            "to_collective",
            "share",
            "original",
            "lyrics_sync",
            "lyrics_calibrate",
            "compare_local",
            "attach_extra",
            "note",
            "close",
        ],
    )
    sp.add_argument("--left", help="left track UUID/index/query for merge")
    sp.add_argument("--right", help="right track UUID/index/query for merge")
    sp.add_argument("--into", help="target album/artist UUID/index/query for album_merge or artist_merge")
    sp.add_argument("--file", help="local audio file path for compare_local")
    sp.add_argument("--title", help="optional title for note")
    sp.add_argument("--wait-ms", type=int)
    sp.add_argument("--no-wait-idle", dest="wait_idle", action="store_false", default=None)
    sp.set_defaults(
        func=lambda a: run_simple(
            a,
            {
                "cmd": "modal",
                "kind": a.kind,
                "left": a.left,
                "right": a.right,
                "into": a.into,
                "file": str(Path(a.file).resolve()) if a.file else None,
                "title": a.title,
                "wait_ms": a.wait_ms,
                "wait_idle": a.wait_idle,
            },
        )
    )

    sp = sub.add_parser("editor", help="write to the active TrackEditor, AlbumCommands, or ArtistCommands commandline")
    sp.add_argument("--line", help="commandline text to write")
    sp.add_argument("--stage", action="store_true", help="press Enter to stage the commandline")
    sp.add_argument("--clear", action="store_true", help="clear existing text and staged chips first")
    sp.add_argument("--wait-ms", type=int)
    sp.add_argument("--no-wait-idle", dest="wait_idle", action="store_false", default=None)
    sp.set_defaults(
        func=lambda a: run_simple(
            a,
            {"cmd": "editor", "line": a.line, "stage": a.stage, "clear": a.clear, "wait_ms": a.wait_ms, "wait_idle": a.wait_idle},
        )
    )

    sp = sub.add_parser("section", help="expand or collapse a section on Artist or Grouping page")
    sp.add_argument("name", help="Artist: releases|tracks|featured|produced|lost_songs|extras|none; Grouping: all_releases|all_extras|none")
    sp.add_argument("--wait-ms", type=int)
    sp.add_argument("--no-wait-idle", dest="wait_idle", action="store_false", default=None)
    sp.set_defaults(func=lambda a: run_simple(a, {"cmd": "section", "name": a.name, "wait_ms": a.wait_ms, "wait_idle": a.wait_idle}))

    sp = sub.add_parser("batch", help="execute a JSON array or JSONL stream of commands over one socket connection")
    sp.add_argument("file", nargs="?", help="JSON/JSONL file path (default: stdin)")
    sp.add_argument("--continue-on-error", action="store_true")
    sp.set_defaults(func=cmd_batch)

    for name in ("back", "forward"):
        sp = sub.add_parser(name, help=f"navigate {name}")
        sp.set_defaults(func=lambda a, n=name: run_simple(a, {"cmd": n}))

    sp = sub.add_parser("ready", help="wait until catalog and account/vocab are loaded")
    sp.add_argument("--timeout-ms", type=int, default=30000)
    sp.set_defaults(func=lambda a: run_simple(a, {"cmd": "ready", "timeout_ms": a.timeout_ms}))

    sp = sub.add_parser("wait", help="wait ms milliseconds")
    sp.add_argument("ms", type=int)
    sp.set_defaults(func=lambda a: run_simple(a, {"cmd": "wait", "ms": a.ms}))

    sp = sub.add_parser("action", help="trigger a common UI action")
    sp.add_argument("name", choices=["refresh", "pause", "next", "previous", "mute", "repeat", "shuffle"])
    sp.set_defaults(func=lambda a: run_simple(a, {"cmd": "action", "name": a.name}))

    sp = sub.add_parser("raw", help="send raw JSON command")
    sp.add_argument("json")
    sp.set_defaults(func=lambda a: run_simple(a, json.loads(a.json)))

    args = p.parse_args()
    args.func(args)


if __name__ == "__main__":
    main()
