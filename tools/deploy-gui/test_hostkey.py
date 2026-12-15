#!/usr/bin/env python3
"""Host-key pin tests for the deploy GUI SSH/SCP client.

Run from anywhere:

    python tools/deploy-gui/test_hostkey.py
"""

from __future__ import annotations

import getpass
import os
import shutil
import socket
import stat
import subprocess
import tempfile
import time
import unittest
from pathlib import Path

import server


HOST = "203.0.113.10"
FAKE_KEY = (
    "AAAAC3NzaC1lZDI1NTE5AAAAIDmb7VDA9KCzTsUNIRcw8NEkaRKFFMfgtyWzo5aYaZG5"
)


def _pub_parts(path: Path) -> tuple[str, str]:
    kind, key = path.read_text(encoding="utf-8").split()[:2]
    return kind, key


def _line(host: str, pub: Path) -> str:
    kind, key = _pub_parts(pub)
    return f"{host} {kind} {key}\n"


class PinFileTests(unittest.TestCase):
    def setUp(self) -> None:
        self.tmp = Path(tempfile.mkdtemp())
        self.kh = self.tmp / "known_hosts"
        server.CFG = {
            "ssh_host": HOST,
            "ssh_user": "ubuntu",
            "ssh_key": str(self.tmp / "id"),
            "known_hosts": str(self.kh),
        }

    def tearDown(self) -> None:
        shutil.rmtree(self.tmp, ignore_errors=True)

    def test_missing_file_is_an_error(self) -> None:
        err = server.host_key_pin_error()
        self.assertIsNotNone(err)
        assert err is not None
        self.assertIn(str(self.kh), err)
        self.assertIn("ssh-keyscan", err)

    def test_exact_key_is_accepted(self) -> None:
        self.kh.write_text(f"{HOST} ssh-ed25519 {FAKE_KEY}\n", encoding="utf-8")
        self.assertIsNone(server.host_key_pin_error())

    def test_bracket_port_22_matches(self) -> None:
        self.kh.write_text(f"[{HOST}]:22 ssh-ed25519 {FAKE_KEY}\n", encoding="utf-8")
        self.assertIsNone(server.host_key_pin_error())

    def test_other_host_is_rejected(self) -> None:
        self.kh.write_text(f"203.0.113.11 ssh-ed25519 {FAKE_KEY}\n", encoding="utf-8")
        err = server.host_key_pin_error()
        self.assertIsNotNone(err)
        assert err is not None
        self.assertIn(HOST, err)

    def test_wildcard_is_rejected_even_with_an_exact_line(self) -> None:
        self.kh.write_text(
            f"* ssh-ed25519 {FAKE_KEY}\n{HOST} ssh-ed25519 {FAKE_KEY}\n",
            encoding="utf-8",
        )
        err = server.host_key_pin_error()
        self.assertIsNotNone(err)
        assert err is not None
        self.assertIn("wildcard", err)

    def test_hashed_looking_wildcard_is_rejected(self) -> None:
        self.kh.write_text(f"|1|* ssh-ed25519 {FAKE_KEY}\n", encoding="utf-8")
        err = server.host_key_pin_error()
        self.assertIsNotNone(err)
        assert err is not None
        self.assertIn("wildcard", err)

    def test_cert_authority_is_rejected(self) -> None:
        self.kh.write_text(
            f"@cert-authority {HOST} ssh-ed25519 {FAKE_KEY}\n",
            encoding="utf-8",
        )
        err = server.host_key_pin_error()
        self.assertIsNotNone(err)
        assert err is not None
        self.assertIn("@cert-authority", err)

    def test_pattern_host_in_config_is_rejected(self) -> None:
        server.CFG["ssh_host"] = "*"
        self.kh.write_text(f"* ssh-ed25519 {FAKE_KEY}\n", encoding="utf-8")
        self.assertIsNotNone(server.host_key_pin_error())

    def test_newline_in_known_hosts_setting_is_rejected(self) -> None:
        server.CFG["known_hosts"] = "known_hosts\nStrictHostKeyChecking=no"
        err = server.host_key_pin_error()
        self.assertIsNotNone(err)
        assert err is not None
        self.assertIn("control character", err)

    def test_relative_path_is_next_to_the_script(self) -> None:
        server.CFG["known_hosts"] = "known_hosts"
        self.assertEqual(server.pinned_known_hosts_file(), server.HERE / "known_hosts")

    def test_empty_setting_uses_the_default_file(self) -> None:
        server.CFG["known_hosts"] = ""
        self.assertEqual(server.pinned_known_hosts_file(), server.HERE / "known_hosts")

    def test_source_does_not_trust_first_seen_keys(self) -> None:
        text = Path(server.__file__).read_text(encoding="utf-8")
        self.assertNotIn("accept-new", text)
        self.assertIn("StrictHostKeyChecking=yes", text)


class CommandShapeTests(unittest.TestCase):
    def setUp(self) -> None:
        self.tmp = Path(tempfile.mkdtemp())
        self.bin_dir = self.tmp / "bin"
        self.bin_dir.mkdir()
        self.ssh_argv = self.tmp / "ssh-argv"
        self.scp_argv = self.tmp / "scp-argv"
        self._write_fake("ssh", self.ssh_argv)
        self._write_fake("scp", self.scp_argv)
        self.old_path = os.environ.get("PATH", "")
        os.environ["PATH"] = str(self.bin_dir) + os.pathsep + self.old_path
        self.kh = self.tmp / "known_hosts"
        self.kh.write_text(f"{HOST} ssh-ed25519 {FAKE_KEY}\n", encoding="utf-8")
        server.CFG = {
            "ssh_host": HOST,
            "ssh_user": "ubuntu",
            "ssh_key": str(self.tmp / "id"),
            "known_hosts": str(self.kh),
        }
        self.logs: list[str] = []
        self.old_log = server.log
        server.log = self.logs.append  # type: ignore[assignment]

    def tearDown(self) -> None:
        os.environ["PATH"] = self.old_path
        server.log = self.old_log
        shutil.rmtree(self.tmp, ignore_errors=True)

    def _write_fake(self, name: str, dest: Path) -> None:
        script = self.bin_dir / name
        script.write_text(
            "#!/bin/sh\n"
            f'printf "%s\\n" "$@" > "{dest}"\n'
            "exit 0\n",
            encoding="utf-8",
        )
        script.chmod(script.stat().st_mode | stat.S_IEXEC)

    def test_ssh_and_scp_pin_the_known_hosts_file(self) -> None:
        self.assertEqual(server.remote("echo ok"), 0)
        ssh_args = self.ssh_argv.read_text(encoding="utf-8").splitlines()
        self.assertIn("StrictHostKeyChecking=yes", ssh_args)
        self.assertNotIn("StrictHostKeyChecking=accept-new", ssh_args)
        self.assertFalse(any("accept-new" in arg for arg in ssh_args))
        self.assertIn(f"UserKnownHostsFile={self.kh}", ssh_args)
        self.assertIn(f"GlobalKnownHostsFile={os.devnull}", ssh_args)
        self.assertIn("BatchMode=yes", ssh_args)
        self.assertIn(f"ubuntu@{HOST}", ssh_args)
        self.assertEqual(ssh_args[-1], "echo ok")

        self.assertEqual(server.run_scp(["local", f"ubuntu@{HOST}:/tmp/x"]), 0)
        scp_args = self.scp_argv.read_text(encoding="utf-8").splitlines()
        self.assertIn("StrictHostKeyChecking=yes", scp_args)
        self.assertIn(f"UserKnownHostsFile={self.kh}", scp_args)
        self.assertIn(f"GlobalKnownHostsFile={os.devnull}", scp_args)
        self.assertNotIn("ServerAliveInterval=10", scp_args)
        self.assertIn("ServerAliveInterval=10", ssh_args)

    def test_unpinned_host_does_not_run_ssh(self) -> None:
        self.kh.unlink()
        self.assertEqual(server.remote("echo ok"), 1)
        self.assertFalse(self.ssh_argv.exists())
        code, _out, err = server.remote_capture("echo ok")
        self.assertEqual(code, 1)
        self.assertIn("missing", err)
        self.assertFalse(self.ssh_argv.exists())
        self.assertEqual(server.run_scp(["a", "b"]), 1)
        self.assertFalse(self.scp_argv.exists())

    def test_paths_with_spaces_are_quoted_for_ssh_config(self) -> None:
        spaced = self.tmp / "dir with space" / "known hosts"
        self.assertEqual(
            server.ssh_config_path(spaced),
            f'"{spaced.as_posix()}"',
        )


def _free_port() -> int:
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        return int(sock.getsockname()[1])


class OpenSSHEndToEndTests(unittest.TestCase):
    """Prove the options this GUI passes actually stop a first-seen host key."""

    def setUp(self) -> None:
        if not Path("/usr/sbin/sshd").exists() or not shutil.which("ssh"):
            self.skipTest("ssh client and sshd are required")
        self.tmp = Path(tempfile.mkdtemp())
        self.addCleanup(lambda: shutil.rmtree(self.tmp, ignore_errors=True))
        self.procs: list[subprocess.Popen[bytes]] = []
        self.addCleanup(self._stop)
        for name in ("host", "attacker", "user"):
            subprocess.run(
                [
                    "ssh-keygen",
                    "-t",
                    "ed25519",
                    "-f",
                    str(self.tmp / name),
                    "-N",
                    "",
                    "-q",
                ],
                check=True,
            )
        self.real_port = _free_port()
        self.attacker_port = _free_port()
        self._start_sshd(self.real_port, self.tmp / "host", "real")
        self._start_sshd(self.attacker_port, self.tmp / "attacker", "attacker")
        self.kh = self.tmp / "dir with space" / "known_hosts"
        self.kh.parent.mkdir()
        self.kh.write_text(_line("127.0.0.1", self.tmp / "host.pub"), encoding="utf-8")
        server.CFG = {
            "ssh_host": "127.0.0.1",
            "ssh_user": getpass.getuser(),
            "ssh_key": str(self.tmp / "user"),
            "known_hosts": str(self.kh),
        }

    def _stop(self) -> None:
        for proc in self.procs:
            if proc.poll() is None:
                proc.terminate()
                try:
                    proc.wait(timeout=3)
                except subprocess.TimeoutExpired:
                    proc.kill()

    def _start_sshd(self, port: int, host_key: Path, label: str) -> None:
        cfg = self.tmp / f"sshd-{label}.conf"
        log_path = self.tmp / f"sshd-{label}.log"
        cfg.write_text(
            "\n".join(
                [
                    f"Port {port}",
                    "ListenAddress 127.0.0.1",
                    f"HostKey {host_key}",
                    f"AuthorizedKeysFile {self.tmp / 'user.pub'}",
                    "PasswordAuthentication no",
                    "KbdInteractiveAuthentication no",
                    "UsePAM no",
                    "PubkeyAuthentication yes",
                    "StrictModes no",
                    "PrintMotd no",
                    "",
                ]
            ),
            encoding="utf-8",
        )
        log_f = log_path.open("wb", buffering=0)
        proc = subprocess.Popen(
            ["/usr/sbin/sshd", "-f", str(cfg), "-D", "-e"],
            stdout=log_f,
            stderr=subprocess.STDOUT,
        )
        self.procs.append(proc)
        self._wait_port(port, proc, log_path)

    def _wait_port(self, port: int, proc: subprocess.Popen[bytes], log_path: Path) -> None:
        for _ in range(50):
            if proc.poll() is not None:
                detail = log_path.read_text(encoding="utf-8", errors="replace")
                self.fail(f"sshd exited\n{detail}")
            with socket.socket() as sock:
                sock.settimeout(0.2)
                if sock.connect_ex(("127.0.0.1", port)) == 0:
                    return
            time.sleep(0.05)
        detail = log_path.read_text(encoding="utf-8", errors="replace")
        self.fail(f"sshd did not listen on {port}\n{detail}")

    def _run(self, port: int) -> subprocess.CompletedProcess[str]:
        argv = server.ssh_base()
        dest = argv[-1]
        cmd = argv[:-1] + ["-p", str(port), "-o", "IdentitiesOnly=yes", dest, "true"]
        return subprocess.run(
            cmd,
            stdin=subprocess.DEVNULL,
            capture_output=True,
            text=True,
            timeout=15,
            check=False,
        )

    def test_pinned_server_works_and_unpinned_server_does_not(self) -> None:
        self.assertIsNone(server.host_key_pin_error())
        good = self._run(self.real_port)
        self.assertEqual(good.returncode, 0, good.stderr)
        bad = self._run(self.attacker_port)
        self.assertNotEqual(bad.returncode, 0)
        self.assertIn("Host key verification failed", bad.stderr)
        # The failed attempt must not have appended a new key.
        text = self.kh.read_text(encoding="utf-8")
        attacker_pub = (self.tmp / "attacker.pub").read_text(encoding="utf-8").split()[1]
        self.assertNotIn(attacker_pub, text)

    def test_global_known_hosts_cannot_authorize_a_different_key(self) -> None:
        attacker_kh = self.tmp / "attacker_hosts"
        attacker_kh.write_text(_line("127.0.0.1", self.tmp / "attacker.pub"), encoding="utf-8")
        user = getpass.getuser()
        control = subprocess.run(
            [
                "ssh",
                "-i",
                str(self.tmp / "user"),
                "-o",
                "IdentitiesOnly=yes",
                "-o",
                "BatchMode=yes",
                "-o",
                "StrictHostKeyChecking=yes",
                "-o",
                f"UserKnownHostsFile={server.ssh_config_path(self.kh)}",
                "-o",
                f"GlobalKnownHostsFile={server.ssh_config_path(attacker_kh)}",
                "-p",
                str(self.attacker_port),
                "-n",
                "-T",
                f"{user}@127.0.0.1",
                "true",
            ],
            stdin=subprocess.DEVNULL,
            capture_output=True,
            text=True,
            timeout=15,
            check=False,
        )
        self.assertEqual(
            control.returncode,
            0,
            "control setup failed; cannot show why the global file must be ignored\n"
            + control.stderr,
        )
        refused = self._run(self.attacker_port)
        self.assertNotEqual(refused.returncode, 0, refused.stderr)
        self.assertIn("Host key verification failed", refused.stderr)

    def test_empty_pin_file_is_refused_before_trusting_the_server(self) -> None:
        self.kh.write_text("", encoding="utf-8")
        self.assertIsNotNone(server.host_key_pin_error())
        refused = self._run(self.real_port)
        self.assertNotEqual(refused.returncode, 0)
        self.assertIn("Host key verification failed", refused.stderr)

    def test_hashed_pin_is_accepted(self) -> None:
        subprocess.run(
            ["ssh-keygen", "-H", "-f", str(self.kh)],
            check=True,
            capture_output=True,
            text=True,
        )
        self.assertIsNone(server.host_key_pin_error())
        good = self._run(self.real_port)
        self.assertEqual(good.returncode, 0, good.stderr)

    def test_quoted_known_hosts_path_is_what_ssh_uses(self) -> None:
        opt = next(
            part
            for part in server.ssh_transport_opts()
            if part.startswith("UserKnownHostsFile=")
        )
        shown = subprocess.run(
            ["ssh", "-G", "-F", "/dev/null", "-o", opt, "127.0.0.1"],
            capture_output=True,
            text=True,
            check=True,
        ).stdout
        found = [
            line.split(" ", 1)[1]
            for line in shown.splitlines()
            if line.startswith("userknownhostsfile ")
        ]
        self.assertEqual(found, [str(self.kh)])


if __name__ == "__main__":
    unittest.main()
