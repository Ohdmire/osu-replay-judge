#!/usr/bin/env python3
"""Manage the persistent C# osu!lazer replay-judge harness daemon.

Starts `TestSceneReplayJudgeHarness.RunDaemon` once in Release mode over a
Unix domain socket so subsequent verification runs pay zero `dotnet test` /
osu!Framework cold-start overhead.

Usage:
    ./harness_daemon.py start
    ./harness_daemon.py status
    ./harness_daemon.py run <manifest.json>
    ./harness_daemon.py stop
"""

from __future__ import annotations

import argparse
import json
import os
import socket
import subprocess
import sys
import time
from pathlib import Path

DEFAULT_SOCK = "/tmp/osu-judge-harness.sock"
DEFAULT_LOG = "/tmp/osu-judge-harness.log"
DEFAULT_OSU_REPO = os.path.expanduser("~/文档/GitHub/osu")


def resolve_dotnet() -> str:
    env_bin = os.environ.get("DOTNET_BIN")
    if env_bin:
        return env_bin
    for candidate in ("/usr/bin/dotnet", "/usr/share/dotnet/dotnet"):
        if os.path.isfile(candidate) and os.access(candidate, os.X_OK):
            return candidate
    fallback = os.path.expanduser("~/.dotnet/dotnet")
    if os.path.isfile(fallback) and os.access(fallback, os.X_OK):
        return fallback
    return "dotnet"


def send_request(sock_path: str, payload: dict, timeout_s: float = 600.0) -> dict:
    with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as s:
        s.settimeout(timeout_s)
        s.connect(sock_path)
        s.sendall((json.dumps(payload, ensure_ascii=False) + "\n").encode("utf-8"))
        chunks: list[bytes] = []
        while True:
            chunk = s.recv(4096)
            if not chunk:
                break
            chunks.append(chunk)
            if b"\n" in chunk:
                break
    raw = b"".join(chunks).decode("utf-8", errors="replace").strip()
    if not raw:
        raise RuntimeError("empty response from harness daemon")
    return json.loads(raw.splitlines()[0])


def is_daemon_alive(sock_path: str, timeout_s: float = 1.5) -> bool:
    if not os.path.exists(sock_path):
        return False
    try:
        resp = send_request(sock_path, {"cmd": "ping"}, timeout_s=timeout_s)
        return bool(resp.get("ok") and resp.get("pong"))
    except OSError:
        return False
    except Exception:
        return False


def csproj_and_dll(osu_repo: str) -> tuple[Path, Path, Path]:
    repo = Path(osu_repo)
    csproj = repo / "osu.Game.Rulesets.Osu.Tests" / "osu.Game.Rulesets.Osu.Tests.csproj"
    harness_cs = repo / "osu.Game.Rulesets.Osu.Tests" / "TestSceneReplayJudgeHarness.cs"
    dll = (
        repo
        / "osu.Game.Rulesets.Osu.Tests"
        / "bin"
        / "Release"
        / "net10.0"
        / "osu.Game.Rulesets.Osu.Tests.dll"
    )
    return csproj, harness_cs, dll


def ensure_release_built(osu_repo: str) -> None:
    csproj, harness_cs, dll = csproj_and_dll(osu_repo)
    if not csproj.is_file():
        raise FileNotFoundError(f"missing osu test csproj: {csproj}")
    needs_build = (not dll.is_file()) or (
        harness_cs.is_file() and harness_cs.stat().st_mtime > dll.stat().st_mtime
    )
    if not needs_build:
        return
    dotnet = resolve_dotnet()
    env = dict(os.environ, DOTNET_CLI_TELEMETRY_OPTOUT="1")
    print(f"building Release harness: {csproj}", file=sys.stderr, flush=True)
    subprocess.run(
        [dotnet, "build", str(csproj), "-c", "Release", "--nologo"],
        env=env,
        check=True,
    )


def cmd_start(args: argparse.Namespace) -> int:
    if is_daemon_alive(args.sock):
        print(f"harness daemon already running at {args.sock}")
        return 0

    if os.path.exists(args.sock):
        try:
            os.unlink(args.sock)
        except OSError:
            pass

    ensure_release_built(args.osu_repo)
    csproj, _, _ = csproj_and_dll(args.osu_repo)
    dotnet = resolve_dotnet()

    env = dict(os.environ)
    env["DOTNET_CLI_TELEMETRY_OPTOUT"] = "1"
    env["OSU_JUDGE_DAEMON_SOCK"] = args.sock
    if args.timing:
        env["HARNESS_TIMING"] = "1"

    log_file = open(args.log, "wb")
    cmd = [
        dotnet,
        "test",
        str(csproj),
        "-c",
        "Release",
        "--no-build",
        "--nologo",
        "--filter",
        "FullyQualifiedName~TestSceneReplayJudgeHarness.RunDaemon",
        "--",
        "NUnit.TestAdapter.DisableAppDomain=true",
    ]
    proc = subprocess.Popen(
        cmd,
        env=env,
        stdin=subprocess.DEVNULL,
        stdout=log_file,
        stderr=subprocess.STDOUT,
        start_new_session=True,
    )
    log_file.close()

    deadline = time.monotonic() + args.timeout
    while time.monotonic() < deadline:
        if is_daemon_alive(args.sock, timeout_s=1.0):
            print(f"harness daemon ready pid={proc.pid} sock={args.sock} log={args.log}")
            return 0
        rc = proc.poll()
        if rc is not None:
            tail = ""
            try:
                tail = Path(args.log).read_text(errors="replace")[-1500:]
            except OSError:
                pass
            print(f"harness daemon exited early rc={rc}\n{tail}", file=sys.stderr)
            return 1
        time.sleep(0.2)

    print(f"timed out waiting {args.timeout:.0f}s for daemon socket {args.sock}; see {args.log}", file=sys.stderr)
    return 1


def cmd_status(args: argparse.Namespace) -> int:
    if is_daemon_alive(args.sock):
        print(f"running ({args.sock})")
        return 0
    print(f"stopped ({args.sock})")
    return 1


def cmd_run(args: argparse.Namespace) -> int:
    manifest = os.path.abspath(args.manifest)
    if not os.path.isfile(manifest):
        print(f"manifest not found: {manifest}", file=sys.stderr)
        return 2
    t0 = time.monotonic()
    resp = send_request(args.sock, {"batch": manifest}, timeout_s=args.timeout)
    wall_ms = (time.monotonic() - t0) * 1000.0
    print(json.dumps({**resp, "client_wall_ms": round(wall_ms, 1)}, ensure_ascii=False))
    return 0 if resp.get("ok") else 1


def cmd_stop(args: argparse.Namespace) -> int:
    if not os.path.exists(args.sock):
        print(f"not running ({args.sock} missing)")
        return 0
    try:
        resp = send_request(args.sock, {"cmd": "shutdown"}, timeout_s=10.0)
        print(json.dumps(resp, ensure_ascii=False))
    except OSError as exc:
        print(f"failed to reach daemon at {args.sock}: {exc}", file=sys.stderr)
        return 1
    deadline = time.monotonic() + 10.0
    while os.path.exists(args.sock) and time.monotonic() < deadline:
        time.sleep(0.05)
    return 0


def main() -> int:
    p = argparse.ArgumentParser(description="Control the persistent C# replay-judge daemon.")
    p.add_argument("--sock", default=os.environ.get("OSU_JUDGE_DAEMON_SOCK", DEFAULT_SOCK))
    p.add_argument("--osu-repo", default=os.environ.get("OSU_REPO", DEFAULT_OSU_REPO))
    p.add_argument("--log", default=os.environ.get("OSU_JUDGE_DAEMON_LOG", DEFAULT_LOG))
    sub = p.add_subparsers(dest="sub", required=True)

    p_start = sub.add_parser("start", help="Start the daemon if not already running")
    p_start.add_argument("--timeout", type=float, default=30.0)
    p_start.add_argument("--timing", action="store_true", help="Enable HARNESS_TIMING")
    p_start.set_defaults(func=cmd_start)

    p_status = sub.add_parser("status", help="Check whether the daemon responds to ping")
    p_status.set_defaults(func=cmd_status)

    p_run = sub.add_parser("run", help="Submit a batch manifest JSON file to the running daemon")
    p_run.add_argument("manifest", help="Path to manifest JSON array")
    p_run.add_argument("--timeout", type=float, default=600.0)
    p_run.set_defaults(func=cmd_run)

    p_stop = sub.add_parser("stop", help="Ask the daemon to shut down cleanly")
    p_stop.set_defaults(func=cmd_stop)

    args = p.parse_args()
    return args.func(args)


if __name__ == "__main__":
    sys.exit(main())
