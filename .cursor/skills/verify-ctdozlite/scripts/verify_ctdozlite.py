#!/usr/bin/env python3
"""End-to-end verification harness for the compiled `ctdozlite` binary."""

from __future__ import annotations

import argparse
import http.client
import json
import os
import pathlib
import secrets
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import time
from typing import Any


def pick_loopback_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as sock:
        sock.bind(("127.0.0.1", 0))
        return int(sock.getsockname()[1])


def is_pid_alive(pid: int) -> bool:
    if pid <= 0:
        return False
    if os.name == "nt":
        res = subprocess.run(
            ["tasklist", "/FI", f"PID eq {pid}", "/FO", "CSV", "/NH"],
            capture_output=True,
            text=True,
            check=False,
        )
        return f'"{pid}"' in res.stdout
    try:
        os.kill(pid, 0)
        return True
    except OSError:
        return False


def terminate_pid(pid: int) -> None:
    if not is_pid_alive(pid):
        return
    if os.name == "nt":
        subprocess.run(
            ["taskkill", "/PID", str(pid), "/T", "/F"],
            capture_output=True,
            text=True,
            check=False,
        )
    else:
        os.kill(pid, signal.SIGTERM)
        for _ in range(25):
            if not is_pid_alive(pid):
                return
            time.sleep(0.1)
        os.kill(pid, signal.SIGKILL)


def http_json(
    port: int,
    method: str,
    path: str,
    token: str | None = None,
    payload: dict[str, Any] | None = None,
    timeout: float = 5.0,
) -> tuple[int, dict[str, Any]]:
    conn = http.client.HTTPConnection("127.0.0.1", port, timeout=timeout)
    headers: dict[str, str] = {}
    body_bytes: bytes | None = None
    if token is not None:
        headers["Authorization"] = f"Bearer {token}"
    if payload is not None:
        body_bytes = json.dumps(payload).encode("utf-8")
        headers["Content-Type"] = "application/json"
        headers["Content-Length"] = str(len(body_bytes))
    try:
        conn.request(method, path, body=body_bytes, headers=headers)
        resp = conn.getresponse()
        raw = resp.read().decode("utf-8", errors="replace")
        parsed = json.loads(raw) if raw.strip() else {}
        return resp.status, parsed
    finally:
        conn.close()


def state_path(evidence_dir: pathlib.Path) -> pathlib.Path:
    return evidence_dir / "instance.json"


def load_state(evidence_dir: pathlib.Path) -> dict[str, Any]:
    path = state_path(evidence_dir)
    if not path.exists():
        raise RuntimeError(f"Missing {path}; run `launch` first.")
    return json.loads(path.read_text(encoding="utf-8"))


def write_json(path: pathlib.Path, data: Any) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(json.dumps(data, indent=2, ensure_ascii=False) + "\n", encoding="utf-8")


def cmd_launch(binary: pathlib.Path, evidence_dir: pathlib.Path, data_dir: pathlib.Path | None) -> dict[str, Any]:
    if not binary.is_file():
        raise RuntimeError(f"Binary not found: {binary}")
    evidence_dir.mkdir(parents=True, exist_ok=True)
    if data_dir is None:
        data_dir = pathlib.Path(tempfile.mkdtemp(prefix="ctdozlite-verify-data-"))
    else:
        data_dir.mkdir(parents=True, exist_ok=True)

    port = pick_loopback_port()
    token = secrets.token_hex(24)
    log_path = evidence_dir / "server.log"

    env = os.environ.copy()
    env["CTDOZLITE_API_TOKEN"] = token
    # Ensure child never prompts or resolves an interactive credential from parent env
    env.pop("CTDOZLITE_API_PORT", None)

    cmd = [
        str(binary),
        "--data-dir",
        str(data_dir),
        "--api-port",
        str(port),
        "--api-only",
    ]
    with log_path.open("w", encoding="utf-8") as log_file:
        proc = subprocess.Popen(
            cmd,
            cwd=str(data_dir),
            env=env,
            stdin=subprocess.DEVNULL,
            stdout=log_file,
            stderr=subprocess.STDOUT,
            text=True,
        )

    deadline = time.monotonic() + 15.0
    ready_payload: dict[str, Any] | None = None
    last_err = ""
    while time.monotonic() < deadline:
        if proc.poll() is not None:
            raise RuntimeError(
                f"ctdozlite exited prematurely with {proc.returncode}; see {log_path}"
            )
        try:
            status, body = http_json(port, "GET", "/health", token=token, timeout=1.0)
            if status == 200 and body.get("app") == "ctdozlite" and body.get("ok") is True:
                ready_payload = body
                break
        except Exception as exc:  # noqa: BLE001
            last_err = str(exc)
        time.sleep(0.15)

    if ready_payload is None:
        terminate_pid(proc.pid)
        raise RuntimeError(f"Timed out waiting for /health on 127.0.0.1:{port}: {last_err}")

    info = {
        "pid": proc.pid,
        "port": port,
        "token": token,
        "binary": str(binary),
        "data_dir": str(data_dir),
        "evidence_dir": str(evidence_dir),
        "log_path": str(log_path),
        "started_at": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
        "ready_health": ready_payload,
    }
    write_json(state_path(evidence_dir), info)
    return info


def cmd_doctor(evidence_dir: pathlib.Path) -> dict[str, Any]:
    info = load_state(evidence_dir)
    pid = int(info["pid"])
    port = int(info["port"])
    token = str(info["token"])

    if not is_pid_alive(pid):
        raise RuntimeError(f"Recorded PID {pid} is not running.")

    unauth_status, unauth_body = http_json(port, "GET", "/health", token=None)
    if unauth_status != 401:
        raise RuntimeError(f"Expected 401 without Bearer token, got {unauth_status}: {unauth_body}")

    health_status, health_body = http_json(port, "GET", "/health", token=token)
    if health_status != 200 or health_body.get("app") != "ctdozlite":
        raise RuntimeError(f"Doctor /health check failed ({health_status}): {health_body}")

    status_code, status_body = http_json(port, "GET", "/api/v1/status", token=token)
    if status_status_bad := (status_code != 200 or status_body.get("ok") is not True):
        raise RuntimeError(f"Doctor /api/v1/status check failed ({status_code}): {status_body}")

    report = {
        "pid": pid,
        "pid_alive": True,
        "port": port,
        "unauthenticated_health": {"status": unauth_status, "body": unauth_body},
        "health": {"status": health_status, "body": health_body},
        "api_status": {"status": status_code, "body": status_body},
    }
    write_json(evidence_dir / "doctor.json", report)
    return report


def cmd_drive_cli(evidence_dir: pathlib.Path) -> dict[str, Any]:
    info = load_state(evidence_dir)
    binary = pathlib.Path(info["binary"])
    with tempfile.TemporaryDirectory(prefix="ctdozlite-cli-dir-") as tmp_dir:
        tmp_path = pathlib.Path(tmp_dir)
        ver_res = subprocess.run(
            [str(binary), "--version"],
            cwd=str(tmp_path),
            capture_output=True,
            text=True,
            check=False,
        )
        if ver_res.returncode != 0 or not ver_res.stdout.strip().startswith("ctdozlite v"):
            raise RuntimeError(f"--version failed: rc={ver_res.returncode} out={ver_res.stdout!r}")

        dir_res = subprocess.run(
            [str(binary), "--data-dir", str(tmp_path), "--print-data-dir"],
            cwd=str(tmp_path),
            capture_output=True,
            text=True,
            check=False,
        )
        if dir_res.returncode != 0:
            raise RuntimeError(f"--print-data-dir failed: rc={dir_res.returncode} err={dir_res.stderr!r}")
        printed = pathlib.Path(dir_res.stdout.strip().splitlines()[-1]).resolve()
        if printed != tmp_path.resolve():
            raise RuntimeError(f"--print-data-dir mismatch: got {printed}, expected {tmp_path.resolve()}")

        # Verify --api-port --api-only fails closed without CTDOZLITE_API_TOKEN
        no_tok_env = os.environ.copy()
        no_tok_env.pop("CTDOZLITE_API_TOKEN", None)
        no_tok_port = pick_loopback_port()
        fail_res = subprocess.run(
            [str(binary), "--data-dir", str(tmp_path), "--api-port", str(no_tok_port), "--api-only"],
            cwd=str(tmp_path),
            env=no_tok_env,
            capture_output=True,
            text=True,
            timeout=10,
            check=False,
        )
        if fail_res.returncode == 0:
            raise RuntimeError("Expected --api-port --api-only without CTDOZLITE_API_TOKEN to fail closed.")

    proof = {
        "version": {"returncode": ver_res.returncode, "stdout": ver_res.stdout.strip()},
        "print_data_dir": {"returncode": dir_res.returncode, "resolved_matches": True},
        "missing_token_fail_closed": {
            "returncode": fail_res.returncode,
            "stderr": fail_res.stderr.strip(),
        },
    }
    write_json(evidence_dir / "cli_proof.json", proof)
    return proof


def cmd_drive_autoreply(evidence_dir: pathlib.Path) -> dict[str, Any]:
    info = load_state(evidence_dir)
    port = int(info["port"])
    token = str(info["token"])
    data_dir = pathlib.Path(info["data_dir"])

    expected_rules = [
        {
            "id": "verify-rule-1",
            "keyword": "ping",
            "match_mode": "exact",
            "reply_text": "pong từ kiểm chứng tự động",
            "enabled": True,
            "scope": "direct",
        }
    ]
    post_code, post_body = http_json(
        port,
        "POST",
        "/api/v1/autoreply",
        token=token,
        payload={"rules": expected_rules},
    )
    if post_code != 200 or post_body.get("ok") is not True:
        raise RuntimeError(f"POST /api/v1/autoreply failed ({post_code}): {post_body}")

    get_code, get_body = http_json(port, "GET", "/api/v1/autoreply", token=token)
    if get_code != 200 or get_body.get("rules") != expected_rules:
        raise RuntimeError(f"GET /api/v1/autoreply mismatch ({get_code}): {get_body}")

    disk_path = data_dir / "autoreply_rules.json"
    if not disk_path.is_file():
        raise RuntimeError(f"Expected {disk_path} to exist on disk after POST /api/v1/autoreply.")
    disk_rules = json.loads(disk_path.read_text(encoding="utf-8"))
    if disk_rules != expected_rules:
        raise RuntimeError(f"On-disk autoreply_rules.json mismatch: {disk_rules}")

    proof = {
        "post_status": post_code,
        "post_body": post_body,
        "get_status": get_code,
        "get_body": get_body,
        "disk_file": str(disk_path),
        "disk_rules": disk_rules,
    }
    write_json(evidence_dir / "autoreply_proof.json", proof)
    return proof


def cmd_drive_mcp(evidence_dir: pathlib.Path) -> dict[str, Any]:
    info = load_state(evidence_dir)
    port = int(info["port"])
    token = str(info["token"])

    mcp_code, mcp_body = http_json(
        port,
        "POST",
        "/api/v1/mcp",
        token=token,
        payload={"jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {}},
    )
    tools = mcp_body.get("result", {}).get("tools", [])
    tool_names = [t.get("name") for t in tools if isinstance(t, dict)]
    if mcp_code != 200 or "zalo_status" not in tool_names or "zalo_list_threads" not in tool_names:
        raise RuntimeError(f"POST /api/v1/mcp tools/list failed ({mcp_code}): {mcp_body}")

    threads_code, threads_body = http_json(port, "GET", "/api/v1/threads", token=token)
    if threads_code != 200 or threads_body.get("threads") != []:
        raise RuntimeError(f"GET /api/v1/threads on empty session failed ({threads_code}): {threads_body}")

    not_found_code, not_found_body = http_json(port, "GET", "/api/v1/does_not_exist", token=token)
    if not_found_code != 404 or not_found_body.get("ok") is not False:
        raise RuntimeError(f"Expected 404 discovery payload, got {not_found_code}: {not_found_body}")

    proof = {
        "mcp_tools_list": {"status": mcp_code, "tool_names": tool_names, "body": mcp_body},
        "logged_out_threads": {"status": threads_code, "body": threads_body},
        "not_found_discovery": {"status": not_found_code, "body": not_found_body},
    }
    write_json(evidence_dir / "mcp_proof.json", proof)
    return proof


def cmd_cleanup(evidence_dir: pathlib.Path) -> dict[str, Any]:
    path = state_path(evidence_dir)
    if not path.exists():
        return {"cleaned": False, "reason": "no instance.json"}
    info = json.loads(path.read_text(encoding="utf-8"))
    pid = int(info["pid"])
    data_dir = pathlib.Path(info["data_dir"])

    terminate_pid(pid)
    time.sleep(0.2)
    pid_gone = not is_pid_alive(pid)

    if data_dir.exists():
        shutil.rmtree(data_dir)
    data_dir_removed = not data_dir.exists()

    # Keep all proof artifacts in evidence_dir, redact bearer token from instance.json
    info["token"] = "<redacted-after-cleanup>"
    write_json(path, info)

    surviving = sorted(p.name for p in evidence_dir.iterdir() if p.is_file())
    summary = {
        "pid": pid,
        "pid_terminated": pid_gone,
        "data_dir_removed": data_dir_removed,
        "surviving_evidence_files": surviving,
    }
    write_json(evidence_dir / "cleanup.json", summary)
    return summary


def main() -> int:
    parser = argparse.ArgumentParser(description="Drive & verify compiled ctdozlite binary.")
    parser.add_argument(
        "action",
        choices=["all", "launch", "doctor", "drive-cli", "drive-autoreply", "drive-mcp", "cleanup"],
    )
    parser.add_argument("--binary", type=pathlib.Path)
    parser.add_argument("--data-dir", type=pathlib.Path, default=None)
    parser.add_argument("--evidence-dir", type=pathlib.Path, required=True)
    args = parser.parse_args()

    if args.action == "all":
        if args.binary is None:
            raise SystemExit("--binary is required for `all`")
        try:
            info = cmd_launch(args.binary, args.evidence_dir, args.data_dir)
            doc = cmd_doctor(args.evidence_dir)
            cli = cmd_drive_cli(args.evidence_dir)
            ar = cmd_drive_autoreply(args.evidence_dir)
            mcp = cmd_drive_mcp(args.evidence_dir)
        finally:
            clean = cmd_cleanup(args.evidence_dir)
        print(
            json.dumps(
                {
                    "ok": True,
                    "pid": info["pid"],
                    "port": info["port"],
                    "doctor_ok": doc["health"]["status"] == 200,
                    "cli_ok": cli["print_data_dir"]["resolved_matches"],
                    "autoreply_disk_match": ar["disk_rules"] == ar["get_body"]["rules"],
                    "mcp_tools_count": len(mcp["mcp_tools_list"]["tool_names"]),
                    "cleanup": clean,
                },
                indent=2,
            )
        )
        return 0

    if args.action == "launch":
        if args.binary is None:
            raise SystemExit("--binary is required for `launch`")
        print(json.dumps(cmd_launch(args.binary, args.evidence_dir, args.data_dir), indent=2))
    elif args.action == "doctor":
        print(json.dumps(cmd_doctor(args.evidence_dir), indent=2))
    elif args.action == "drive-cli":
        print(json.dumps(cmd_drive_cli(args.evidence_dir), indent=2))
    elif args.action == "drive-autoreply":
        print(json.dumps(cmd_drive_autoreply(args.evidence_dir), indent=2))
    elif args.action == "drive-mcp":
        print(json.dumps(cmd_drive_mcp(args.evidence_dir), indent=2))
    elif args.action == "cleanup":
        print(json.dumps(cmd_cleanup(args.evidence_dir), indent=2))
    return 0


if __name__ == "__main__":
    sys.exit(main())
