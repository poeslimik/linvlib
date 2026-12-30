#!/usr/bin/env python3
"""Local-only deploy console for linvlib (build / upload / restart).

Usage (Windows):
  Double-click start.bat
  # or: copy config.example.json config.json, edit, then python server.py
"""

from __future__ import annotations

import json
import os
import re
import shutil
import subprocess
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from urllib.parse import parse_qs, urlparse

HERE = Path(__file__).resolve().parent
CONFIG_PATH = HERE / "config.json"
UPLOAD_DIR = HERE / "_uploads"
LOG_LOCK = threading.Lock()
LOG_LINES: list[str] = []
JOB_LOCK = threading.Lock()
JOB_RUNNING = False
MAX_DB_UPLOAD_BYTES = 200 * 1024 * 1024  # 200 MiB


def load_config() -> dict:
    if not CONFIG_PATH.exists():
        example = HERE / "config.example.json"
        raise SystemExit(
            f"Missing {CONFIG_PATH.name}. Copy {example.name} → config.json and edit it."
        )
    with CONFIG_PATH.open(encoding="utf-8") as f:
        cfg = json.load(f)
    required = ["repo_dir", "ssh_key", "ssh_host", "ssh_user", "remote_dir", "service_name"]
    for key in required:
        if not cfg.get(key):
            raise SystemExit(f"config.json missing `{key}`")
    cfg.setdefault("wsl_distro", "Ubuntu")
    cfg.setdefault("bind", "127.0.0.1")
    cfg.setdefault("port", 8765)
    return cfg


CFG = load_config()
LOCAL_HOSTS = {"127.0.0.1", "localhost", "::1"}


def sh_quote(value: str) -> str:
    """Quote a string for a remote POSIX shell."""
    return "'" + value.replace("'", "'\"'\"'") + "'"


def shell_remote_path(path: str) -> str:
    """Quote a remote path. A leading ~ is expanded by the remote shell."""
    path = path.replace("\\", "/")
    if path == "~":
        return '"$HOME"'
    if path.startswith("~/"):
        rest = path[2:].lstrip("/")
        if not rest:
            return '"$HOME"'
        return '"$HOME"/' + sh_quote(rest)
    return sh_quote(path)


def request_host(headers) -> str:
    raw = (headers.get("Host") or "").strip()
    if raw.startswith("["):
        end = raw.find("]")
        return raw[1:end].lower() if end > 1 else ""
    if raw.count(":") == 1:
        return raw.split(":", 1)[0].lower()
    return raw.lower()


def origin_allowed(headers) -> bool:
    fetch_site = (headers.get("Sec-Fetch-Site") or "").strip().lower()
    if fetch_site in ("cross-site", "same-site"):
        return False
    origin = headers.get("Origin")
    if not origin:
        return True
    parsed = urlparse(origin)
    host = (parsed.hostname or "").lower()
    if parsed.scheme not in ("http", "https") or host not in LOCAL_HOSTS:
        return False
    port = parsed.port
    if port is None:
        port = 443 if parsed.scheme == "https" else 80
    return port == int(CFG.get("port") or 8765)


def log(msg: str) -> None:
    line = f"[{time.strftime('%H:%M:%S')}] {msg}"
    with LOG_LOCK:
        LOG_LINES.append(line)
        del LOG_LINES[:-400]
    print(line, flush=True)


def win_to_wsl(path: str) -> str:
    p = Path(path).resolve()
    drive = p.drive.rstrip(":").lower()
    rest = str(p).replace("\\", "/")
    if ":" in rest:
        rest = rest.split(":", 1)[1]
    return f"/mnt/{drive}{rest}"


def run(cmd: list[str], cwd: str | None = None, timeout: int | None = None) -> int:
    log("$ " + " ".join(cmd))
    try:
        proc = subprocess.Popen(
            cmd,
            cwd=cwd,
            stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
            text=True,
            encoding="utf-8",
            errors="replace",
        )
        assert proc.stdout is not None
        for line in proc.stdout:
            log(line.rstrip())
        return proc.wait(timeout=timeout)
    except Exception as exc:  # noqa: BLE001
        log(f"ERROR: {exc}")
        return 1


# Host keys this GUI is willing to pin. Certificate types are rejected so a
# CA line cannot widen trust beyond the literal server key.
_HOST_KEY_TYPES = {
    "ssh-ed25519",
    "ssh-rsa",
    "ssh-dss",
    "ecdsa-sha2-nistp256",
    "ecdsa-sha2-nistp384",
    "ecdsa-sha2-nistp521",
    "sk-ssh-ed25519@openssh.com",
    "sk-ecdsa-sha2-nistp256@openssh.com",
}
_BASE64_KEY = re.compile(r"^[A-Za-z0-9+/]+={0,3}$")
# OpenSSH hashed known_hosts: |1|base64-salt|base64-hash
_HASHED_HOST = re.compile(r"^\|1\|[A-Za-z0-9+/]+=*\|[A-Za-z0-9+/]+=*$")
_BAD_HOST_CHARS = set(" \t\r\n*?![](),'\"\\@")


def pinned_known_hosts_file() -> Path:
    """File that already contains the production server host key.

    Relative paths are resolved next to this script, not the process cwd,
    because start.bat and `python server.py` are not always launched from
    the same directory.
    """
    raw = str(CFG.get("known_hosts") or "").strip()
    if not raw:
        return HERE / "known_hosts"
    path = Path(raw).expanduser()
    if not path.is_absolute():
        path = HERE / path
    return path


def ssh_config_path(path: Path) -> str:
    """Format a path as one ssh_config token.

    OpenSSH splits unquoted option values on whitespace. Backslashes are
    turned into forward slashes so a Windows path is not eaten as escapes.
    """
    text = str(path).replace("\\", "/")
    if any(ord(ch) < 32 for ch in text):
        raise ValueError(f"ssh path contains control characters: {path}")
    if any(ch in text for ch in ' \t"'):
        return '"' + text.replace('"', r"\"") + '"'
    return text


def _usable_host_key(key_type: str, key_b64: str) -> bool:
    return (
        key_type in _HOST_KEY_TYPES
        and _BASE64_KEY.fullmatch(key_b64) is not None
        and len(key_b64) >= 32
    )


def _pin_how(host: str) -> str:
    return (
        f"From the server console (not over SSH), run "
        f"`cat /etc/ssh/ssh_host_ed25519_key.pub` and save one line: "
        f"'{host} ssh-ed25519 AAAA...'. "
        "Do not fill this file with ssh-keyscan; a network attacker can "
        "supply that result."
    )


def _hashed_known_host_error(path: Path, host: str) -> str | None:
    if not shutil.which("ssh-keygen"):
        return (
            "ssh-keygen is required to check hashed known_hosts entries, "
            "and it was not found on PATH"
        )
    try:
        proc = subprocess.run(
            ["ssh-keygen", "-F", host, "-f", str(path)],
            stdin=subprocess.DEVNULL,
            capture_output=True,
            text=True,
            timeout=20,
            check=False,
        )
    except (OSError, subprocess.TimeoutExpired) as exc:
        return f"ssh-keygen failed while checking {path}: {exc}"
    if proc.returncode == 0 and proc.stdout.strip():
        return None
    return f"{path} has no host key for {host}. " + _pin_how(host)


def host_key_pin_error() -> str | None:
    """Return an error when the production host key is not exclusively pinned.

    The pin file must already contain an exact host key for ssh_host.
    Wildcard patterns and certificate authorities are rejected because
    OpenSSH would treat them as additional trusted keys.
    """
    host = str(CFG.get("ssh_host") or "").strip()
    if not host or host.startswith("-") or any(ch in host for ch in _BAD_HOST_CHARS):
        return "config ssh_host must be one literal host name or IP, with no patterns"
    raw_setting = str(CFG.get("known_hosts") or "")
    if any(ch in raw_setting for ch in "\r\n\x00"):
        return "config known_hosts path contains a control character"
    path = pinned_known_hosts_file()
    if not path.is_file():
        return f"pinned known_hosts file is missing: {path}. " + _pin_how(host)
    try:
        text = path.read_text(encoding="utf-8-sig", errors="strict")
    except OSError as exc:
        return f"cannot read pinned known_hosts {path}: {exc}"
    except UnicodeError:
        return f"pinned known_hosts must be UTF-8: {path}"

    saw_exact = False
    saw_hashed = False
    for lineno, raw in enumerate(text.splitlines(), 1):
        line = raw.strip()
        if not line or line.startswith("#"):
            continue
        parts = line.split()
        if parts[0].startswith("@"):
            return (
                f"{path}:{lineno}: {parts[0]} is not allowed. "
                "Pin the server host key itself; certificate authorities "
                "and revocation markers are not accepted."
            )
        if len(parts) < 3:
            return f"{path}:{lineno}: expected '<host> <key-type> <base64-key>'"
        hosts_field, key_type, key_b64 = parts[0], parts[1], parts[2]
        if any(ch in hosts_field for ch in "*?!"):
            return (
                f"{path}:{lineno}: wildcard or negation patterns are not allowed. "
                f"Use an exact line for {host}."
            )
        if not _usable_host_key(key_type, key_b64):
            return f"{path}:{lineno}: not a usable SSH host key"
        if hosts_field.startswith("|1|"):
            if _HASHED_HOST.fullmatch(hosts_field) is None:
                return f"{path}:{lineno}: malformed hashed host entry"
            saw_hashed = True
            continue
        names = hosts_field.split(",")
        if host in names or f"[{host}]:22" in names:
            saw_exact = True
    if saw_exact:
        return None
    if saw_hashed:
        return _hashed_known_host_error(path, host)
    return f"{path} has no host key for {host}. " + _pin_how(host)


def ensure_host_key_pinned() -> bool:
    err = host_key_pin_error()
    if err:
        log("ERROR: " + err)
        return False
    return True


def ssh_transport_opts() -> list[str]:
    """Options shared by ssh and scp.

    Trust only the pinned known_hosts file. Remembering a first-seen key
    would let an on-path attacker terminate a session that copies the
    production .env and database.
    """
    known_hosts = ssh_config_path(pinned_known_hosts_file())
    nowhere = ssh_config_path(Path(os.devnull))
    return [
        "-o",
        "BatchMode=yes",
        "-o",
        "ConnectTimeout=20",
        "-o",
        "StrictHostKeyChecking=yes",
        "-o",
        f"UserKnownHostsFile={known_hosts}",
        "-o",
        f"GlobalKnownHostsFile={nowhere}",
    ]


def ssh_base() -> list[str]:
    return [
        "ssh",
        "-i",
        CFG["ssh_key"],
        "-n",
        "-T",
        *ssh_transport_opts(),
        "-o",
        "ServerAliveInterval=10",
        "-o",
        "ServerAliveCountMax=3",
        "-o",
        "GSSAPIAuthentication=no",
        f"{CFG['ssh_user']}@{CFG['ssh_host']}",
    ]


def scp_base() -> list[str]:
    return [
        "scp",
        "-i",
        CFG["ssh_key"],
        *ssh_transport_opts(),
        "-o",
        "GSSAPIAuthentication=no",
    ]


def remote(cmd: str) -> int:
    if not ensure_host_key_pinned():
        return 1
    return run(ssh_base() + [cmd])


def run_scp(args: list[str]) -> int:
    if not ensure_host_key_pinned():
        return 1
    return run(scp_base() + args)


def do_build() -> int:
    repo = CFG["repo_dir"]
    wsl_repo = win_to_wsl(repo)
    distro = CFG.get("wsl_distro") or "Ubuntu"
    script = (
        'source "$HOME/.cargo/env" 2>/dev/null; '
        f"cd {sh_quote(wsl_repo)} && cargo build --release && "
        "file target/release/linvlib && ls -lh target/release/linvlib"
    )
    return run(["wsl", "-d", distro, "--", "bash", "-lc", script])


def do_upload(parts: list[str], stop_first: bool) -> int:
    repo = Path(CFG["repo_dir"])
    remote_dir = CFG["remote_dir"]
    target = f"{CFG['ssh_user']}@{CFG['ssh_host']}"

    service = sh_quote(CFG["service_name"])
    remote_root = CFG["remote_dir"].rstrip("/")
    if stop_first and "binary" in parts:
        if remote(f"sudo systemctl stop {service}") != 0:
            log("warn: stop failed (continuing)")

    if "binary" in parts:
        src = repo / "target" / "release" / "linvlib"
        if not src.exists():
            log(f"missing binary: {src}")
            return 1
        code = run_scp([str(src), f"{target}:{remote_dir}/linvlib"])
        if code != 0:
            return code
        if remote(f"chmod +x {shell_remote_path(remote_root + '/linvlib')}") != 0:
            return 1

    if "static" in parts:
        src = repo / "static"
        code = run_scp(["-r", str(src), f"{target}:{remote_dir}/"])
        if code != 0:
            return code

    if "title_rules" in parts:
        src = repo / "config" / "title_rules.toml"
        if not src.exists():
            log(f"missing: {src}")
            return 1
        remote(f"mkdir -p {shell_remote_path(remote_root + '/config')}")
        code = run_scp([str(src), f"{target}:{remote_dir}/config/title_rules.toml"])
        if code != 0:
            return code

    return 0


def do_restart() -> int:
    return remote(f"sudo systemctl restart {sh_quote(CFG['service_name'])}")


def do_status() -> int:
    service = sh_quote(CFG["service_name"])
    remote_root = shell_remote_path(CFG["remote_dir"].rstrip("/"))
    return remote(
        f"sudo systemctl status {service} --no-pager -l | head -n 40; "
        f"echo '---'; date; "
        f"ls -lh {remote_root}/linvlib {remote_root}/linvlib.db 2>/dev/null; "
        f"ls -lh {remote_root}/backups 2>/dev/null | tail -n 8"
    )


def do_logs() -> int:
    return remote(
        f"sudo journalctl -u {sh_quote(CFG['service_name'])} -n 80 --no-pager"
    )


def do_backup_now() -> int:
    # Prefer admin API later; for now invoke sqlite VACUUM via remote if app running is fine —
    # call a tiny remote script using sqlite3 .backup without stopping.
    remote_root = shell_remote_path(CFG["remote_dir"].rstrip("/"))
    return remote(
        f"cd {remote_root} && mkdir -p backups && "
        f"stamp=$(TZ=Asia/Seoul date +%Y%m%d-%H%M%S) && "
        f"sqlite3 linvlib.db \".backup 'backups/linvlib-$stamp.db'\" && "
        f"ls -lh backups/linvlib-$stamp.db"
    )


def as_linvlib_db(src: Path) -> tuple[Path, Path | None]:
    """Return a file named linvlib.db.

    Windows scp keeps the source basename and ignores a different remote
    filename, so the uploaded file must already be called linvlib.db.
    The second value is a temp directory to delete afterwards, if one was made.
    """
    if src.name == "linvlib.db":
        return src, None
    dest_dir = UPLOAD_DIR / f"rename-{time.time_ns()}"
    dest_dir.mkdir(parents=True, exist_ok=True)
    dest = dest_dir / "linvlib.db"
    shutil.copyfile(src, dest)
    return dest, dest_dir


def do_upload_db(local_path: str, backup_first: bool, restart: bool) -> int:
    """Replace remote linvlib.db with a local SQLite file."""
    src = Path(local_path)
    if not src.is_file():
        log(f"missing db file: {src}")
        return 1
    if src.suffix.lower() != ".db":
        log("refusing upload: only .db files are allowed")
        return 1
    size = src.stat().st_size
    if size <= 0 or size > MAX_DB_UPLOAD_BYTES:
        log(f"refusing upload: size {size} bytes (limit {MAX_DB_UPLOAD_BYTES})")
        return 1

    remote_dir = CFG["remote_dir"]
    target = f"{CFG['ssh_user']}@{CFG['ssh_host']}"
    service = CFG["service_name"]
    upload_src, temp_dir = as_linvlib_db(src)
    if temp_dir is not None:
        log(f"rename {src.name} → linvlib.db")

    try:
        if backup_first:
            log("remote backup before replace…")
            if do_backup_now() != 0:
                log("backup failed — aborting db upload")
                return 1

        log(f"stop {service}")
        if remote(f"sudo systemctl stop {sh_quote(service)}") != 0:
            log("warn: stop failed (continuing)")

        # Drop WAL/SHM so the replaced main db is authoritative.
        remote(
            "rm -f "
            + shell_remote_path(remote_dir.rstrip("/") + "/linvlib.db-wal")
            + " "
            + shell_remote_path(remote_dir.rstrip("/") + "/linvlib.db-shm")
        )

        log(f"upload {src.name} ({size} bytes) → {remote_dir}/linvlib.db")
        code = run_scp([str(upload_src), f"{target}:{remote_dir}/linvlib.db"])
        if code != 0:
            log("upload failed — attempting restart anyway")
            if restart:
                do_restart()
            return code

        remote(f"ls -lh {shell_remote_path(remote_dir.rstrip('/') + '/linvlib.db')}")

        if restart:
            log(f"start {service}")
            if do_restart() != 0:
                return 1
        else:
            log("restart skipped — start the service manually when ready")
        return 0
    finally:
        if temp_dir is not None:
            shutil.rmtree(temp_dir, ignore_errors=True)


def remote_capture(cmd: str, timeout: int = 45) -> tuple[int, str, str]:
    """Run remote command; return (code, stdout, stderr). Does not log stdout."""
    pin_err = host_key_pin_error()
    if pin_err:
        log("ERROR: " + pin_err)
        return 1, "", pin_err
    full = ssh_base() + [cmd]
    try:
        proc = subprocess.run(
            full,
            stdin=subprocess.DEVNULL,
            capture_output=True,
            text=True,
            encoding="utf-8",
            errors="replace",
            timeout=timeout,
            check=False,
        )
        return proc.returncode, proc.stdout or "", proc.stderr or ""
    except Exception as exc:  # noqa: BLE001
        return 1, "", str(exc)


def local_env_path() -> Path:
    return Path(CFG["repo_dir"]) / ".env"


def remote_env_path() -> str:
    return f"{CFG['remote_dir'].rstrip('/')}/.env"


MAX_ENV_BYTES = 256 * 1024


def read_env_file(target: str) -> tuple[dict | None, str | None]:
    if target == "local":
        path = local_env_path()
        if not path.is_file():
            return {
                "target": "local",
                "path": str(path),
                "exists": False,
                "content": "",
            }, None
        raw = path.read_bytes()
        if len(raw) > MAX_ENV_BYTES:
            return None, "env file too large"
        return {
            "target": "local",
            "path": str(path),
            "exists": True,
            "content": raw.decode("utf-8", errors="replace"),
        }, None

    if target == "remote":
        path = remote_env_path()
        quoted = shell_remote_path(path)
        code, out, err = remote_capture(
            f"if [ -f {quoted} ]; then cat {quoted}; else echo '__LINVLIB_ENV_MISSING__'; fi"
        )
        if code != 0:
            return None, (err or out or f"ssh exit {code}").strip() or "ssh failed"
        if out.strip() == "__LINVLIB_ENV_MISSING__":
            return {
                "target": "remote",
                "path": path,
                "exists": False,
                "content": "",
            }, None
        if out.startswith("__LINVLIB_ENV_MISSING__\n"):
            # unlikely; treat as missing only when exact
            pass
        data = out.encode("utf-8", errors="replace")
        if len(data) > MAX_ENV_BYTES:
            return None, "env file too large"
        return {
            "target": "remote",
            "path": path,
            "exists": True,
            "content": out,
        }, None

    return None, "target must be local or remote"


def write_env_file(target: str, content: str, restart: bool = False) -> str | None:
    """Write .env. Returns error message or None on success."""
    if len(content.encode("utf-8")) > MAX_ENV_BYTES:
        return "env content too large"
    # Normalize to LF for Linux; keep as-is for Windows local (LF is fine too).
    text = content.replace("\r\n", "\n").replace("\r", "\n")
    if not text.endswith("\n") and text:
        text += "\n"

    if target == "local":
        path = local_env_path()
        try:
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text(text, encoding="utf-8", newline="\n")
        except OSError as exc:
            return str(exc)
        log(f"saved local .env ({len(text)} bytes) → {path}")
        return None

    if target == "remote":
        with JOB_LOCK:
            if JOB_RUNNING:
                return "another job is running"
        remote_path = remote_env_path()
        UPLOAD_DIR.mkdir(parents=True, exist_ok=True)
        tmp = UPLOAD_DIR / f"env_{int(time.time())}.env"
        try:
            tmp.write_text(text, encoding="utf-8", newline="\n")
            target_host = f"{CFG['ssh_user']}@{CFG['ssh_host']}"
            log(f"upload .env ({len(text)} bytes) → {remote_path}")
            code = run_scp([str(tmp), f"{target_host}:{remote_path}"])
            if code != 0:
                return "scp failed"
            if restart:
                log(f"restart {CFG['service_name']} after .env save")
                if do_restart() != 0:
                    return "saved but restart failed"
        except OSError as exc:
            return str(exc)
        finally:
            try:
                tmp.unlink(missing_ok=True)
            except OSError:
                pass
        log("remote .env saved")
        return None

    return "target must be local or remote"


def run_job(action: str, payload: dict) -> None:
    global JOB_RUNNING
    with JOB_LOCK:
        if JOB_RUNNING:
            log("busy: another job is running")
            return
        JOB_RUNNING = True
    try:
        log(f"=== start: {action} ===")
        code = 0
        if action == "build":
            code = do_build()
        elif action == "upload":
            parts = payload.get("parts") or []
            code = do_upload(parts, stop_first=bool(payload.get("stop_first", True)))
        elif action == "restart":
            code = do_restart()
        elif action == "deploy":
            parts = payload.get("parts") or []
            if payload.get("build"):
                code = do_build()
            if code == 0 and parts:
                code = do_upload(parts, stop_first=bool(payload.get("stop_first", True)))
            if code == 0 and payload.get("restart", True):
                needs_restart = "binary" in parts or "title_rules" in parts or payload.get("force_restart")
                if needs_restart or payload.get("restart"):
                    code = do_restart()
        elif action == "status":
            code = do_status()
        elif action == "logs":
            code = do_logs()
        elif action == "backup_remote":
            code = do_backup_now()
        elif action == "upload_db":
            local_path = payload.get("local_path") or ""
            code = do_upload_db(
                local_path,
                backup_first=bool(payload.get("backup_first", True)),
                restart=bool(payload.get("restart", True)),
            )
            # Clean staged upload after job (best-effort).
            try:
                p = Path(local_path)
                resolved = p.resolve()
                if UPLOAD_DIR in resolved.parents:
                    if p.is_file():
                        p.unlink(missing_ok=True)
                    parent = resolved.parent
                    if parent != UPLOAD_DIR and parent.parent == UPLOAD_DIR:
                        parent.rmdir()
            except OSError:
                pass
        elif action == "ssh_test":
            code = remote("echo ok && hostname && uname -a")
        else:
            log(f"unknown action: {action}")
            code = 1
        log(f"=== done: {action} (exit {code}) ===")
    finally:
        with JOB_LOCK:
            JOB_RUNNING = False


INDEX_HTML = r"""<!DOCTYPE html>
<html lang="ko">
<head>
  <meta charset="UTF-8" />
  <meta name="viewport" content="width=device-width, initial-scale=1" />
  <title>linvlib 배포 콘솔</title>
  <link rel="icon" href="/favicon.svg" type="image/svg+xml" />
  <link rel="icon" href="/favicon.png" type="image/png" sizes="32x32" />
  <style>
    :root {
      --bg: #eef2f5;
      --ink: #1c2430;
      --muted: #5c6b7a;
      --line: #c5d0db;
      --panel: #fff;
      --accent: #1f7a74;
      --danger: #b33b3b;
    }
    * { box-sizing: border-box; }
    html, body { height: 100%; }
    body {
      margin: 0;
      font-family: "Segoe UI", "Noto Sans KR", sans-serif;
      color: var(--ink);
      background: var(--bg);
      overflow: hidden;
    }
    .wrap {
      max-width: 920px; height: 100%; margin: 0 auto;
      padding: 1.25rem 1rem 1rem;
      display: flex; flex-direction: column; min-height: 0;
    }
    .main-scroll { flex: 1; min-height: 0; overflow: auto; padding-right: 0.15rem; }
    h1 { margin: 0 0 0.35rem; font-size: 1.45rem; }
    .lead { margin: 0 0 1rem; color: var(--muted); font-size: 0.95rem; }
    .banner {
      background: #fff8e8; border: 1px solid #e6d3a0; color: #6a5520;
      border-radius: 10px; padding: 0.7rem 0.9rem; margin-bottom: 1rem; font-size: 0.9rem;
    }
    .panel {
      background: var(--panel); border: 1px solid var(--line); border-radius: 12px;
      padding: 1rem; margin-bottom: 0.85rem;
    }
    .panel h2 { margin: 0 0 0.75rem; font-size: 1.05rem; }
    .checks { display: flex; flex-wrap: wrap; gap: 0.75rem 1.25rem; margin-bottom: 0.85rem; }
    label { display: inline-flex; align-items: center; gap: 0.4rem; cursor: pointer; }
    .row { display: flex; flex-wrap: wrap; gap: 0.45rem; }
    button {
      border: 1px solid var(--line); background: #f7fafb; color: var(--ink);
      border-radius: 8px; padding: 0.5rem 0.85rem; font: inherit; cursor: pointer;
    }
    button:hover { border-color: var(--accent); }
    button.primary { background: var(--accent); color: #fff; border-color: var(--accent); }
    button.danger { background: #fff; color: var(--danger); border-color: #e0b0b0; }
    button:disabled { opacity: 0.55; cursor: wait; }
    .log-panel {
      flex: 0 0 auto; display: flex; flex-direction: column;
      height: min(42vh, 420px); min-height: 160px; margin-bottom: 0;
      overflow: hidden;
    }
    .log-panel h2 { flex: 0 0 auto; }
    #log {
      flex: 1; min-height: 0; width: 100%; margin: 0; overflow: auto;
      font-family: Consolas, monospace; font-size: 0.82rem; line-height: 1.45;
      background: #15202b; color: #d7e2ec; border-radius: 10px;
      border: 1px solid #0f1720; padding: 0.75rem; white-space: pre-wrap;
      overflow-wrap: anywhere;
    }
    .meta { color: var(--muted); font-size: 0.85rem; margin-top: 0.5rem; }
    .tabs { display: flex; gap: 0.35rem; margin-bottom: 0.65rem; }
    .tabs button.is-active { background: var(--accent); color: #fff; border-color: var(--accent); }
    #env-editor {
      width: 100%; height: 320px; resize: vertical; font-family: Consolas, "Courier New", monospace;
      font-size: 0.88rem; line-height: 1.45; border: 1px solid var(--line); border-radius: 10px;
      padding: 0.75rem; background: #fbfcfd; color: var(--ink); tab-size: 2;
    }
    #env-editor:focus { outline: 2px solid rgba(31,122,116,0.35); border-color: var(--accent); }
    .env-path { font-family: Consolas, monospace; font-size: 0.82rem; color: var(--muted); margin: 0 0 0.55rem; word-break: break-all; }
    .env-status { min-height: 1.2em; font-size: 0.85rem; color: var(--muted); margin: 0.45rem 0 0; }
    .env-status.is-ok { color: var(--accent); }
    .env-status.is-err { color: var(--danger); }
  </style>
</head>
<body>
  <div class="wrap">
    <div class="main-scroll">
    <div class="banner">로컬(127.0.0.1) 전용입니다. SSH 키·서버 IP는 <code>config.json</code>에서 읽습니다. 프로덕션 앱과 무관한 PC 도구입니다.</div>
    <h1>linvlib 배포 콘솔</h1>
    <p class="lead">빌드 · 선택 업로드 · 재시작을 버튼으로 실행합니다.</p>

    <section class="panel">
      <h2>배포 대상</h2>
      <div class="checks">
        <label><input type="checkbox" id="part-binary" checked /> 빌드&amp;바이너리</label>
        <label><input type="checkbox" id="part-static" checked /> static</label>
        <label><input type="checkbox" id="part-rules" /> 제목 규칙</label>
        <label><input type="checkbox" id="opt-build" checked /> 업로드 전 WSL 빌드</label>
        <label><input type="checkbox" id="opt-restart" checked /> 업로드 후 재시작</label>
        <label><input type="checkbox" id="opt-stop" checked /> 바이너리 업로드 전 stop</label>
      </div>
      <div class="row">
        <button class="primary" id="btn-deploy">선택 항목 배포</button>
        <button id="btn-build">빌드만</button>
        <button id="btn-upload">업로드만</button>
        <button id="btn-restart">재시작만</button>
      </div>
    </section>

    <section class="panel">
      <h2>서버 유틸</h2>
      <div class="row">
        <button id="btn-ssh">SSH 연결 테스트</button>
        <button id="btn-status">상태 보기</button>
        <button id="btn-logs">로그 (최근 80줄)</button>
        <button id="btn-backup">원격 즉시 백업</button>
        <button class="danger" id="btn-clear">로그 지우기</button>
      </div>
      <p class="meta" id="cfg-meta">설정 로딩…</p>
    </section>

    <section class="panel">
      <h2>데이터베이스 업로드</h2>
      <p class="meta" style="margin-top:0">로컬 <code>.db</code>를 원래 이름과 관계없이 서버 <code>linvlib.db</code>로 바꿔 교체합니다. 기본으로 원격 백업 → stop → 업로드 → WAL 정리 → 재시작 순입니다.</p>
      <div class="row" style="align-items:center; margin:0.75rem 0;">
        <input type="file" id="db-file" accept=".db,application/x-sqlite3,application/octet-stream" />
      </div>
      <div class="checks">
        <label><input type="checkbox" id="db-backup" checked /> 교체 전 원격 백업</label>
        <label><input type="checkbox" id="db-restart" checked /> 업로드 후 재시작</label>
      </div>
      <div class="row">
        <button class="danger" id="btn-db-upload">DB 업로드·교체</button>
      </div>
    </section>

    <section class="panel">
      <h2>.env 편집</h2>
      <p class="meta" style="margin-top:0">로컬 저장소 또는 서버의 <code>.env</code>를 메모장처럼 고칩니다. 내용은 로그에 찍지 않습니다. 서버 반영 후엔 재시작이 필요합니다.</p>
      <div class="tabs" role="tablist">
        <button type="button" class="is-active" id="env-tab-local" data-env-target="local">로컬</button>
        <button type="button" id="env-tab-remote" data-env-target="remote">서버</button>
      </div>
      <p class="env-path" id="env-path">—</p>
      <textarea id="env-editor" spellcheck="false" wrap="off" placeholder="불러오는 중…"></textarea>
      <div class="checks" style="margin-top:0.65rem">
        <label><input type="checkbox" id="env-restart" /> 저장 후 서비스 재시작 (서버만)</label>
      </div>
      <div class="row">
        <button type="button" id="btn-env-reload">다시 불러오기</button>
        <button type="button" class="primary" id="btn-env-save">저장</button>
      </div>
      <p class="env-status" id="env-status"></p>
    </section>

    </div>
    <section class="panel log-panel">
      <h2>실행 로그</h2>
      <pre id="log"></pre>
    </section>
  </div>
  <script>
    const logEl = document.getElementById("log");
    let busy = false;

    function parts() {
      const out = [];
      if (document.getElementById("part-binary").checked) out.push("binary");
      if (document.getElementById("part-static").checked) out.push("static");
      if (document.getElementById("part-rules").checked) out.push("title_rules");
      return out;
    }

    async function refreshLog() {
      const res = await fetch("/api/log");
      const data = await res.json();
      logEl.textContent = (data.lines || []).join("\n");
      logEl.scrollTop = logEl.scrollHeight;
      busy = !!data.busy;
      document.querySelectorAll("button").forEach((b) => {
        if (b.id !== "btn-clear") b.disabled = busy;
      });
    }

    async function post(action, payload = {}) {
      await fetch("/api/run", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ action, ...payload }),
      });
      await refreshLog();
    }

    document.getElementById("btn-deploy").onclick = () =>
      post("deploy", {
        parts: parts(),
        build: document.getElementById("opt-build").checked,
        restart: document.getElementById("opt-restart").checked,
        stop_first: document.getElementById("opt-stop").checked,
      });
    document.getElementById("btn-build").onclick = () => post("build");
    document.getElementById("btn-upload").onclick = () =>
      post("upload", { parts: parts(), stop_first: document.getElementById("opt-stop").checked });
    document.getElementById("btn-restart").onclick = () => post("restart");
    document.getElementById("btn-ssh").onclick = () => post("ssh_test");
    document.getElementById("btn-status").onclick = () => post("status");
    document.getElementById("btn-logs").onclick = () => post("logs");
    document.getElementById("btn-backup").onclick = () => post("backup_remote");
    document.getElementById("btn-db-upload").onclick = async () => {
      const input = document.getElementById("db-file");
      if (!input.files || !input.files[0]) {
        alert("업로드할 .db 파일을 선택하세요.");
        return;
      }
      const file = input.files[0];
      if (!/\.db$/i.test(file.name)) {
        alert(".db 파일만 업로드할 수 있습니다.");
        return;
      }
      if (!confirm(`${file.name} (${Math.round(file.size/1024)} KB)를 서버 linvlib.db로 바꿔 교체할까요?`)) return;
      const fd = new FormData();
      fd.append("file", file, file.name);
      fd.append("backup_first", document.getElementById("db-backup").checked ? "1" : "0");
      fd.append("restart", document.getElementById("db-restart").checked ? "1" : "0");
      await fetch("/api/upload-db", { method: "POST", body: fd });
      await refreshLog();
    };
    document.getElementById("btn-clear").onclick = async () => {
      await fetch("/api/log", { method: "DELETE" });
      await refreshLog();
    };

    let envTarget = "local";
    let envDirty = false;
    const envEditor = document.getElementById("env-editor");
    const envStatus = document.getElementById("env-status");
    const envPath = document.getElementById("env-path");

    function setEnvStatus(msg, kind) {
      envStatus.textContent = msg || "";
      envStatus.className = "env-status" + (kind ? ` is-${kind}` : "");
    }

    function setEnvTarget(target) {
      envTarget = target;
      document.getElementById("env-tab-local").classList.toggle("is-active", target === "local");
      document.getElementById("env-tab-remote").classList.toggle("is-active", target === "remote");
      document.getElementById("env-restart").disabled = target !== "remote";
      if (target !== "remote") document.getElementById("env-restart").checked = false;
    }

    async function loadEnv(force) {
      if (envDirty && !force) {
        if (!confirm("저장하지 않은 변경이 있습니다. 다시 불러올까요?")) return;
      }
      setEnvStatus("불러오는 중…");
      envEditor.disabled = true;
      try {
        const res = await fetch(`/api/env?target=${encodeURIComponent(envTarget)}`);
        const data = await res.json();
        if (!res.ok) throw new Error(data.error || "불러오기 실패");
        envEditor.value = data.content || "";
        envDirty = false;
        envPath.textContent = data.path + (data.exists ? "" : " (없음 — 저장 시 생성)");
        setEnvStatus(data.exists ? "불러왔습니다" : "파일이 없어 빈 편집기로 열었습니다", "ok");
      } catch (ex) {
        setEnvStatus(ex.message || String(ex), "err");
      } finally {
        envEditor.disabled = false;
      }
    }

    async function saveEnv() {
      const restart = envTarget === "remote" && document.getElementById("env-restart").checked;
      if (envTarget === "remote" && !confirm(restart
        ? "서버 .env를 저장한 뒤 서비스를 재시작할까요?"
        : "서버 .env를 저장할까요? (재시작 전까지 미반영일 수 있음)")) {
        return;
      }
      setEnvStatus("저장 중…");
      try {
        const res = await fetch("/api/env", {
          method: "PUT",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify({
            target: envTarget,
            content: envEditor.value,
            restart,
          }),
        });
        const data = await res.json();
        if (!res.ok) throw new Error(data.error || "저장 실패");
        envDirty = false;
        envPath.textContent = data.path || envPath.textContent;
        setEnvStatus(restart ? "저장·재시작했습니다" : "저장했습니다", "ok");
        await refreshLog();
      } catch (ex) {
        setEnvStatus(ex.message || String(ex), "err");
      }
    }

    envEditor.addEventListener("input", () => {
      envDirty = true;
      setEnvStatus("수정됨 — 저장하지 않음");
    });
    document.getElementById("env-tab-local").onclick = async () => {
      if (envTarget === "local") return;
      if (envDirty && !confirm("저장하지 않은 변경이 있습니다. 로컬로 이동할까요?")) return;
      setEnvTarget("local");
      envDirty = false;
      await loadEnv(true);
    };
    document.getElementById("env-tab-remote").onclick = async () => {
      if (envTarget === "remote") return;
      if (envDirty && !confirm("저장하지 않은 변경이 있습니다. 서버로 이동할까요?")) return;
      setEnvTarget("remote");
      envDirty = false;
      await loadEnv(true);
    };
    document.getElementById("btn-env-reload").onclick = () => loadEnv(false);
    document.getElementById("btn-env-save").onclick = () => saveEnv();

    fetch("/api/config").then((r) => r.json()).then((c) => {
      document.getElementById("cfg-meta").textContent =
        `${c.ssh_user}@${c.ssh_host} · ${c.remote_dir} · service=${c.service_name} · repo=${c.repo_dir}`;
    });
    setInterval(refreshLog, 1000);
    refreshLog();
    setEnvTarget("local");
    loadEnv(true);
  </script>
</body>
</html>
"""


def _multipart_boundary(content_type: str) -> bytes | None:
    m = re.search(r"boundary=([^;]+)", content_type or "", flags=re.I)
    if not m:
        return None
    b = m.group(1).strip().strip('"')
    return b.encode("ascii", errors="ignore")


def save_multipart_db_upload(headers, body: bytes) -> tuple[Path | None, dict, str | None]:
    """Parse multipart form; return (saved_path, options, error)."""
    boundary = _multipart_boundary(headers.get("Content-Type", ""))
    if not boundary:
        return None, {}, "multipart boundary missing"

    opts: dict = {"backup_first": True, "restart": True}
    file_bytes: bytes | None = None
    filename = "upload.db"

    for part in body.split(b"--" + boundary):
        if not part or part in (b"--\r\n", b"--", b"--\r\n--"):
            continue
        if part.startswith(b"--"):
            continue
        if part[:2] == b"\r\n":
            part = part[2:]
        if part.endswith(b"\r\n"):
            part = part[:-2]
        if b"\r\n\r\n" not in part:
            continue
        head, data = part.split(b"\r\n\r\n", 1)
        if data.endswith(b"\r\n"):
            data = data[:-2]
        head_s = head.decode("utf-8", errors="replace")
        name_m = re.search(r'name="([^"]+)"', head_s)
        if not name_m:
            continue
        name = name_m.group(1)
        if name == "file":
            fn_m = re.search(r'filename="([^"]*)"', head_s)
            if fn_m and fn_m.group(1):
                filename = Path(fn_m.group(1)).name
            file_bytes = data
        elif name == "backup_first":
            opts["backup_first"] = data.decode("utf-8", errors="replace").strip() in (
                "1",
                "true",
                "yes",
                "on",
            )
        elif name == "restart":
            opts["restart"] = data.decode("utf-8", errors="replace").strip() in (
                "1",
                "true",
                "yes",
                "on",
            )

    if file_bytes is None:
        return None, opts, "file field missing"
    if not filename.lower().endswith(".db"):
        return None, opts, "only .db files allowed"
    if len(file_bytes) > MAX_DB_UPLOAD_BYTES:
        return None, opts, "file too large"
    # SQLite magic
    if not file_bytes.startswith(b"SQLite format 3\x00"):
        return None, opts, "not a SQLite database file"

    UPLOAD_DIR.mkdir(parents=True, exist_ok=True)
    # Always stage as linvlib.db. scp on Windows uploads the source basename.
    dest_dir = UPLOAD_DIR / str(time.time_ns())
    dest_dir.mkdir(parents=True, exist_ok=True)
    dest = dest_dir / "linvlib.db"
    dest.write_bytes(file_bytes)
    opts["source_name"] = filename
    return dest, opts, None


class Handler(BaseHTTPRequestHandler):
    server_version = "linvlib-deploy-gui/1.0"

    def log_message(self, fmt: str, *args) -> None:  # quieter
        return

    def _guard(self) -> bool:
        if request_host(self.headers) not in LOCAL_HOSTS:
            self._json(403, {"error": "forbidden"})
            return False
        path = urlparse(self.path).path
        if path.startswith("/api/") and not origin_allowed(self.headers):
            self._json(403, {"error": "forbidden"})
            return False
        return True

    def _read_body(self, max_len: int) -> bytes | None:
        try:
            length = int(self.headers.get("Content-Length") or 0)
        except ValueError:
            self._json(400, {"error": "bad content length"})
            return None
        if length < 0 or length > max_len:
            self._json(413, {"error": "payload too large"})
            return None
        return self.rfile.read(length) if length else b""

    def _send(self, code: int, body: bytes, content_type: str) -> None:
        self.send_response(code)
        self.send_header("Content-Type", content_type)
        self.send_header("Content-Length", str(len(body)))
        self.send_header("Cache-Control", "no-store")
        self.send_header("X-Content-Type-Options", "nosniff")
        self.send_header("X-Frame-Options", "DENY")
        self.send_header("Referrer-Policy", "no-referrer")
        self.send_header("Content-Security-Policy", "frame-ancestors 'none'; base-uri 'self'")
        self.end_headers()
        self.wfile.write(body)

    def _json(self, code: int, obj: dict) -> None:
        raw = json.dumps(obj, ensure_ascii=False).encode("utf-8")
        self._send(code, raw, "application/json; charset=utf-8")

    def do_GET(self) -> None:  # noqa: N802
        if not self._guard():
            return
        path = urlparse(self.path).path
        if path in ("/", "/index.html"):
            self._send(200, INDEX_HTML.encode("utf-8"), "text/html; charset=utf-8")
            return
        if path == "/favicon.svg":
            fav = HERE / "favicon.svg"
            if fav.exists():
                self._send(200, fav.read_bytes(), "image/svg+xml")
                return
        if path in ("/favicon.png", "/favicon.ico"):
            fav = HERE / "favicon.png"
            if fav.exists():
                self._send(200, fav.read_bytes(), "image/png")
                return
        if path == "/api/log":
            with LOG_LOCK:
                lines = list(LOG_LINES)
            with JOB_LOCK:
                busy = JOB_RUNNING
            self._json(200, {"lines": lines, "busy": busy})
            return
        if path == "/api/config":
            self._json(
                200,
                {
                    "repo_dir": CFG["repo_dir"],
                    "ssh_host": CFG["ssh_host"],
                    "ssh_user": CFG["ssh_user"],
                    "remote_dir": CFG["remote_dir"],
                    "service_name": CFG["service_name"],
                    "wsl_distro": CFG.get("wsl_distro"),
                },
            )
            return
        if path == "/api/env":
            qs = parse_qs(urlparse(self.path).query)
            target = (qs.get("target") or ["local"])[0]
            data, err = read_env_file(target)
            if err:
                self._json(400, {"error": err})
                return
            self._json(200, data)
            return
        self._json(404, {"error": "not found"})

    def do_PUT(self) -> None:  # noqa: N802
        if not self._guard():
            return
        path = urlparse(self.path).path
        raw = self._read_body(MAX_ENV_BYTES + 4096)
        if raw is None:
            return
        if path != "/api/env":
            self._json(404, {"error": "not found"})
            return
        try:
            payload = json.loads(raw.decode("utf-8") or "{}")
        except json.JSONDecodeError:
            self._json(400, {"error": "invalid json"})
            return
        target = payload.get("target") or "local"
        content = payload.get("content")
        if not isinstance(content, str):
            self._json(400, {"error": "content string required"})
            return
        err = write_env_file(target, content, restart=bool(payload.get("restart")))
        if err:
            self._json(400, {"error": err})
            return
        path_out = str(local_env_path()) if target == "local" else remote_env_path()
        self._json(200, {"ok": True, "target": target, "path": path_out})

    def do_DELETE(self) -> None:  # noqa: N802
        if not self._guard():
            return
        path = urlparse(self.path).path
        if path == "/api/log":
            with LOG_LOCK:
                LOG_LINES.clear()
            self._json(200, {"ok": True})
            return
        self._json(404, {"error": "not found"})

    def do_POST(self) -> None:  # noqa: N802
        if not self._guard():
            return
        path = urlparse(self.path).path
        raw = self._read_body(MAX_DB_UPLOAD_BYTES + (2 * 1024 * 1024))
        if raw is None:
            return

        if path == "/api/upload-db":
            saved, opts, err = save_multipart_db_upload(self.headers, raw)
            if err or saved is None:
                self._json(400, {"error": err or "upload failed"})
                return
            source_name = opts.get("source_name") or saved.name
            log(
                f"staged db upload: {source_name} → linvlib.db "
                f"({saved.stat().st_size} bytes)"
            )
            payload = {
                "local_path": str(saved),
                "backup_first": opts.get("backup_first", True),
                "restart": opts.get("restart", True),
            }
            threading.Thread(
                target=run_job, args=("upload_db", payload), daemon=True
            ).start()
            self._json(202, {"ok": True, "action": "upload_db", "staged": saved.name})
            return

        if path != "/api/run":
            self._json(404, {"error": "not found"})
            return
        try:
            payload = json.loads(raw.decode("utf-8") or "{}")
        except json.JSONDecodeError:
            self._json(400, {"error": "invalid json"})
            return
        action = payload.get("action")
        if not action:
            self._json(400, {"error": "action required"})
            return
        threading.Thread(target=run_job, args=(action, payload), daemon=True).start()
        self._json(202, {"ok": True, "action": action})


def main() -> None:
    global CFG
    CFG = load_config()
    bind = CFG.get("bind") or "127.0.0.1"
    if bind not in ("127.0.0.1", "localhost", "::1"):
        raise SystemExit("Refusing to bind outside localhost. Edit config bind.")
    port = int(CFG.get("port") or 8765)
    if not shutil.which("ssh") or not shutil.which("scp"):
        log("warn: ssh/scp not found on PATH (install OpenSSH client)")
    if ensure_host_key_pinned():
        log(f"SSH host key pinned for {CFG['ssh_host']} ({pinned_known_hosts_file()})")
    if os.name == "nt" and not shutil.which("wsl"):
        log("warn: wsl not found — build will fail until WSL is available")
    UPLOAD_DIR.mkdir(parents=True, exist_ok=True)
    httpd = ThreadingHTTPServer((bind, port), Handler)
    log(f"deploy GUI listening on http://{bind}:{port}")
    log(f"config: {CONFIG_PATH}")
    try:
        httpd.serve_forever()
    except KeyboardInterrupt:
        log("bye")


if __name__ == "__main__":
    main()
