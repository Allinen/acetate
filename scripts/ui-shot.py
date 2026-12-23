#!/usr/bin/env python3
"""CLI helper for driving Acetate's debug-build UI screenshot & control harness.

Always isolates client state under ACETATE_ROOT (default: ./demo-client) and refuses
non-loopback server URLs so agents cannot accidentally connect to a production instance.

Examples:
    scripts/ui-shot.py start --login
    scripts/ui-shot.py state
    scripts/ui-shot.py list artists
    scripts/ui-shot.py go artist:0
    scripts/ui-shot.py shot /tmp/artist.png
    scripts/ui-shot.py resize 1000 680
    scripts/ui-shot.py theme light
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


def send_cmd(sock_path: Path, payload: dict, timeout: float = 40.0) -> dict:
    if not sock_path.exists():
        sys.exit(
            f"error: control socket not found at {sock_path}\n"
            f"start the debug app first with: scripts/ui-shot.py start"
        )
    data = (json.dumps(payload) + "\n").encode("utf-8")
    with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as s:
        s.settimeout(timeout)
        s.connect(str(sock_path))
        s.sendall(data)
        buf = b""
        while b"\n" not in buf:
            chunk = s.recv(65536)
            if not chunk:
                break
            buf += chunk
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


def find_binary() -> Path:
    candidate = REPO / "target" / "debug" / "acetate-desktop"
    if candidate.exists():
        return candidate
    sys.exit(
        f"error: debug binary not found at {candidate}\n"
        f"build it first with: cargo build -p acetate-desktop"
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
        except SystemExit:
            sock_path.unlink(missing_ok=True)

    binary = find_binary()
    env = os.environ.copy()
    env["ACETATE_ROOT"] = str(root)
    env["ACETATE_CONTROL"] = str(sock_path)

    log_fh = open(log_file, "ab")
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
        send_cmd(sock_path, {"cmd": "ready", "timeout_ms": 30000}, timeout=35.0)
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


def parse_bool_toggle(val: str | None) -> bool | None:
    if val is None:
        return None
    return val.lower() in ("on", "true", "1", "open", "yes")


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
    sp.add_argument("--no-wait", dest="wait_ready", action="store_false", help="don't wait for catalog to load")
    sp.set_defaults(func=cmd_start)

    sp = sub.add_parser("stop", help="close the running debug instance")
    sp.set_defaults(func=cmd_stop)

    sp = sub.add_parser("state", help="print current UI state")
    sp.set_defaults(func=lambda a: print(json.dumps(send_cmd(socket_path_from_args(a), {"cmd": "state"}), indent=2)))

    sp = sub.add_parser("list", help="list catalog items (albums, artists, tracks, playlists, groupings, extras)")
    sp.add_argument("kind", choices=["albums", "artists", "tracks", "playlists", "groupings", "extras"])
    sp.add_argument("query", nargs="?", default="")
    sp.add_argument("--limit", type=int, default=20)
    sp.set_defaults(func=lambda a: print(json.dumps(send_cmd(socket_path_from_args(a), {"cmd": "list", "kind": a.kind, "query": a.query, "limit": a.limit}), indent=2)))

    sp = sub.add_parser("go", help="navigate to a page (name, entity:uuid, entity:index, or entity:query)")
    sp.add_argument("page")
    sp.add_argument("--wait-ms", type=int)
    sp.set_defaults(func=lambda a: print(json.dumps(send_cmd(socket_path_from_args(a), {k: v for k, v in {"cmd": "go", "page": a.page, "wait_ms": a.wait_ms}.items() if v is not None}), indent=2)))

    sp = sub.add_parser("shot", help="save a PNG screenshot of the app window")
    sp.add_argument("path")
    sp.set_defaults(func=lambda a: print(json.dumps(send_cmd(socket_path_from_args(a), {"cmd": "shot", "path": str(Path(a.path).resolve())}), indent=2)))

    sp = sub.add_parser("tab", help="switch Settings tab")
    sp.add_argument("name")
    sp.set_defaults(func=lambda a: print(json.dumps(send_cmd(socket_path_from_args(a), {"cmd": "tab", "name": a.name}), indent=2)))

    sp = sub.add_parser("edit", help="set or toggle edit mode")
    sp.add_argument("state", nargs="?", choices=["on", "off"])
    sp.set_defaults(func=lambda a: print(json.dumps(send_cmd(socket_path_from_args(a), {k: v for k, v in {"cmd": "edit", "on": parse_bool_toggle(a.state)}.items() if v is not None}), indent=2)))

    sp = sub.add_parser("keys", help="set or toggle keyboard help overlay")
    sp.add_argument("state", nargs="?", choices=["on", "off"])
    sp.set_defaults(func=lambda a: print(json.dumps(send_cmd(socket_path_from_args(a), {k: v for k, v in {"cmd": "keys", "open": parse_bool_toggle(a.state)}.items() if v is not None}), indent=2)))

    sp = sub.add_parser("palette", help="set or toggle command palette")
    sp.add_argument("state", nargs="?", choices=["on", "off"])
    sp.add_argument("--query")
    sp.set_defaults(func=lambda a: print(json.dumps(send_cmd(socket_path_from_args(a), {k: v for k, v in {"cmd": "palette", "open": parse_bool_toggle(a.state), "query": a.query}.items() if v is not None}), indent=2)))

    sp = sub.add_parser("messages", help="set or toggle messages overlay")
    sp.add_argument("state", nargs="?", choices=["on", "off"])
    sp.set_defaults(func=lambda a: print(json.dumps(send_cmd(socket_path_from_args(a), {k: v for k, v in {"cmd": "messages", "open": parse_bool_toggle(a.state)}.items() if v is not None}), indent=2)))

    sp = sub.add_parser("theme", help="switch color theme")
    sp.add_argument("name")
    sp.set_defaults(func=lambda a: print(json.dumps(send_cmd(socket_path_from_args(a), {"cmd": "theme", "name": a.name}), indent=2)))

    sp = sub.add_parser("resize", help="resize app viewport")
    sp.add_argument("width", type=float)
    sp.add_argument("height", type=float)
    sp.set_defaults(func=lambda a: print(json.dumps(send_cmd(socket_path_from_args(a), {"cmd": "resize", "width": a.width, "height": a.height}), indent=2)))

    sp = sub.add_parser("key", help="inject an egui key event")
    sp.add_argument("key")
    sp.add_argument("--ctrl", action="store_true")
    sp.add_argument("--shift", action="store_true")
    sp.add_argument("--alt", action="store_true")
    sp.set_defaults(func=lambda a: print(json.dumps(send_cmd(socket_path_from_args(a), {"cmd": "key", "key": a.key, "ctrl": a.ctrl, "shift": a.shift, "alt": a.alt}), indent=2)))

    sp = sub.add_parser("type", help="inject text input into egui")
    sp.add_argument("text")
    sp.set_defaults(func=lambda a: print(json.dumps(send_cmd(socket_path_from_args(a), {"cmd": "type", "text": a.text}), indent=2)))

    sp = sub.add_parser("scroll", help="inject mouse wheel scroll")
    sp.add_argument("dy", type=float)
    sp.add_argument("--dx", type=float, default=0.0)
    sp.add_argument("--x", type=float)
    sp.add_argument("--y", type=float)
    sp.set_defaults(func=lambda a: print(json.dumps(send_cmd(socket_path_from_args(a), {k: v for k, v in {"cmd": "scroll", "dx": a.dx, "dy": a.dy, "x": a.x, "y": a.y}.items() if v is not None}), indent=2)))

    sp = sub.add_parser("click", help="inject a pointer click in logical points")
    sp.add_argument("x", type=float)
    sp.add_argument("y", type=float)
    sp.add_argument("--button", choices=["left", "middle", "right"], default="left")
    sp.set_defaults(func=lambda a: print(json.dumps(send_cmd(socket_path_from_args(a), {"cmd": "click", "x": a.x, "y": a.y, "button": a.button}), indent=2)))

    for name in ("back", "forward"):
        sp = sub.add_parser(name, help=f"navigate {name}")
        sp.set_defaults(func=lambda a, n=name: print(json.dumps(send_cmd(socket_path_from_args(a), {"cmd": n}), indent=2)))

    sp = sub.add_parser("ready", help="wait until catalog is loaded")
    sp.add_argument("--timeout-ms", type=int, default=30000)
    sp.set_defaults(func=lambda a: print(json.dumps(send_cmd(socket_path_from_args(a), {"cmd": "ready", "timeout_ms": a.timeout_ms}), indent=2)))

    sp = sub.add_parser("wait", help="wait ms milliseconds")
    sp.add_argument("ms", type=int)
    sp.set_defaults(func=lambda a: print(json.dumps(send_cmd(socket_path_from_args(a), {"cmd": "wait", "ms": a.ms}), indent=2)))

    sp = sub.add_parser("action", help="trigger a common UI action")
    sp.add_argument("name", choices=["refresh", "pause", "next", "previous", "mute", "repeat", "shuffle"])
    sp.set_defaults(func=lambda a: print(json.dumps(send_cmd(socket_path_from_args(a), {"cmd": "action", "name": a.name}), indent=2)))

    sp = sub.add_parser("raw", help="send raw JSON command")
    sp.add_argument("json")
    sp.set_defaults(func=lambda a: print(json.dumps(send_cmd(socket_path_from_args(a), json.loads(a.json)), indent=2)))

    args = p.parse_args()
    args.func(args)


if __name__ == "__main__":
    main()
