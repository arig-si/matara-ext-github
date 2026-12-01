"""Offline Station setup tests. Pass the path to a built github-station-login."""

import datetime
import json
import os
from pathlib import Path
import queue
import signal
import stat
import subprocess
import sys
import tempfile
import threading
import time
import unittest
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer


HELPER = Path(sys.argv.pop(1)).resolve()
EMAIL = "12345678+example-app[bot]@users.noreply.github.com"
ENDPOINT = "/work_items/test-item/extensions/si.arig.matara.github/token"
REFUSAL_TYPE = "text/vnd.matara.github-station-refusal; charset=utf-8"


def mint(token, lifetime):
    def issue():
        expires = datetime.datetime.now(datetime.timezone.utc) + datetime.timedelta(seconds=lifetime)
        return 200, {"token": token, "expires_at": expires.isoformat(), "commit_email": EMAIL}

    return issue


class StationLogin(unittest.TestCase):
    def setUp(self):
        self.home = Path(self.enterContext(tempfile.TemporaryDirectory()))
        self.exports = self.home / "setup-env"
        self.exports.touch()
        self.responses = queue.Queue()
        self.requests = queue.Queue()
        self.setup_groups = []
        self.addCleanup(self.kill_setups)
        self.addCleanup(self.release_blocked_request)
        self.release = threading.Event()
        station = self

        class Handler(BaseHTTPRequestHandler):
            def do_POST(self):
                station.requests.put((self.path, self.headers.get("Authorization")))
                try:
                    response = station.responses.get_nowait()
                    status, body, *content_type = response() if callable(response) else response
                    if status == "block":
                        station.release.wait(10)
                        status = 503
                except queue.Empty:
                    status, body, content_type = 500, {}, []
                self.send_response(status)
                if content_type:
                    self.send_header("Content-Type", content_type[0])
                self.end_headers()
                try:
                    self.wfile.write((body if isinstance(body, str) else json.dumps(body)).encode())
                except BrokenPipeError:
                    pass

            def log_message(self, *_):
                pass

        server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.addCleanup(server.server_close)
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        self.addCleanup(server.shutdown)
        self.assertTrue(Path("/usr/bin/gh").is_file(), "stock gh is required at /usr/bin/gh")
        self.tools = self.home / "bin"
        self.tools.mkdir()
        (self.tools / "github-station-login").symlink_to(HELPER)
        self.env = {
            "HOME": str(self.home),
            "PATH": f"{self.tools}:{os.environ['PATH']}",
            "GIT_CONFIG_NOSYSTEM": "1",
            "GIT_TERMINAL_PROMPT": "0",
            "MATARA_ENV_FILE": str(self.exports),
            "MATARA_URL": f"http://127.0.0.1:{server.server_port}",
            "MATARA_WORK_ITEM_ID": "test-item",
            "MATARA_TOKEN": "fixture-bearer",
            "MATARA_RUN": "9",
            "MATARA_FLOOR_NAME": " GitHub Example! ",
            "MATARA_REVISION": "7",
            "MATARA_STATION_NAME": "build",
            "GH_TOKEN": "unused-override",
            "GITHUB_TOKEN": "another-unused-override",
        }

    def release_blocked_request(self):
        self.release.set()

    def kill_setups(self):
        for pgid in self.setup_groups:
            try:
                os.killpg(pgid, signal.SIGKILL)
            except ProcessLookupError:
                pass

    def launch(self, setup="github-station-login"):
        process = subprocess.Popen(
            ["/bin/sh", "-s"], stdin=subprocess.PIPE, stdout=subprocess.PIPE,
            stderr=subprocess.PIPE, env=self.env, cwd=self.home, start_new_session=True,
        )
        self.setup_groups.append(process.pid)
        process.stdin.write((setup + "\n").encode())
        process.stdin.close()
        process.stdin = None
        return process

    def setup(self, script="github-station-login"):
        process = self.launch(script)
        stdout, stderr = process.communicate(timeout=5)
        self.assertEqual(process.returncode, 0, (stdout, stderr))
        return {**self.env, **dict(line.split("=", 1) for line in self.exports.read_text().splitlines())}

    def run_tool(self, env, *args, stdin=None):
        return subprocess.check_output(args, text=True, input=stdin, env=env, cwd=self.home).strip()

    def assert_request(self, timeout=5):
        self.assertEqual(self.requests.get(timeout=timeout), (ENDPOINT, "Bearer fixture-bearer"))

    def test_offline_login_identity_and_no_duplicate_renewer(self):
        self.responses.put(mint("first-test-token", 3600))
        shadow = self.tools / "gh"
        shadow.write_text("#!/bin/sh\nexit 73\n")
        shadow.chmod(0o755)
        env = self.setup()
        self.assert_request()
        self.assertEqual(env["GH_TOKEN"], "")
        self.assertEqual(env["GITHUB_TOKEN"], "")
        self.assertEqual(env["GH_HOST"], "github.com")
        config = Path(env["GH_CONFIG_DIR"])
        self.assertEqual(stat.S_IMODE(config.stat().st_mode), 0o700)
        self.assertEqual(stat.S_IMODE((config / "hosts.yml").stat().st_mode), 0o600)
        self.assertEqual(self.run_tool(env, "/usr/bin/gh", "config", "get", "git_protocol", "--host", "github.com"), "https")
        self.assertEqual(self.run_tool(env, "/usr/bin/gh", "auth", "token"), "first-test-token")
        credentials = self.run_tool(env, "git", "credential", "fill", stdin="protocol=https\nhost=github.com\n\n")
        self.assertIn("password=first-test-token", credentials)
        self.assertEqual(self.run_tool(env, "git", "config", "--global", "user.name"), "github-example-r7-build")
        self.run_tool(env, "git", "init", "-q")
        self.run_tool(env, "git", "commit", "--allow-empty", "-s", "-m", "Setup identity")
        commit = self.run_tool(env, "git", "log", "-1", "--format=%an%n%ae%n%B")
        self.assertEqual(commit.splitlines()[:2], ["github-example-r7-build", EMAIL])
        self.assertIn(f"Signed-off-by: github-example-r7-build <{EMAIL}>", commit)
        override = self.setup('github-station-login --commit-name "Custom Name"')
        self.assertEqual(override["GH_CONFIG_DIR"], env["GH_CONFIG_DIR"])
        self.assertEqual(override["GIT_AUTHOR_NAME"], "Custom Name")
        self.assertEqual(override["GIT_COMMITTER_EMAIL"], EMAIL)
        self.assertEqual(self.run_tool(override, "git", "config", "--global", "user.name"), "Custom Name")
        self.assertTrue(self.requests.empty())
        with self.assertRaises(ProcessLookupError):
            os.killpg(self.setup_groups[-1], 0)
        self.env["MATARA_RUN"] = "10"
        self.responses.put(mint("next-run-token", 3600))
        next_run = self.setup()
        self.assert_request()
        self.assertNotEqual(next_run["GH_CONFIG_DIR"], env["GH_CONFIG_DIR"])
        self.assertEqual(self.run_tool(next_run, "/usr/bin/gh", "auth", "token"), "next-run-token")

    def test_refresh_retries_without_replacing_valid_login_and_stops_on_rejection(self):
        initial = mint("first-test-token", 900)()
        self.responses.put(initial)
        self.responses.put((503, {"do not log": "sensitive error body"}))
        self.responses.put((200, {**initial[1], "token": "stale-test-token"}))
        env = self.setup()
        self.assert_request()
        self.assert_request()
        hosts = Path(env["GH_CONFIG_DIR"]) / "hosts.yml"
        inode = hosts.stat().st_ino
        self.assertEqual(self.run_tool(env, "/usr/bin/gh", "auth", "token"), "first-test-token")
        def next_credential():
            self.release.wait(5)
            return mint("next-test-token", 902)()

        self.responses.put(next_credential)
        self.responses.put((401, {}))
        self.assert_request(timeout=15)
        self.assert_request(timeout=15)
        self.assertEqual(self.run_tool(env, "/usr/bin/gh", "auth", "token"), "first-test-token")
        self.release.set()
        self.assert_request()
        self.assertEqual(self.run_tool(env, "/usr/bin/gh", "auth", "token"), "next-test-token")
        self.assertNotEqual(hosts.stat().st_ino, inode)
        credentials = self.run_tool(env, "git", "credential", "fill", stdin="protocol=https\nhost=github.com\n\n")
        self.assertIn("password=next-test-token", credentials)
        self.assert_group_stopped()

    def test_reports_ended_work_item_to_the_renewer(self):
        self.responses.put(mint("first-test-token", 900))
        self.responses.put((409, {"errors": {"detail": "The Work Item ended. No request was sent."}}))
        self.setup()
        self.assert_request()
        self.assert_request()
        self.assert_group_stopped()

    def test_setup_prints_a_service_refusal_verbatim(self):
        for status, reason in [
            (409, "Install the GitHub App and give it access to Outside/Project."),
            (409, "The GitHub App installation covering Outside/Project needs write access to contents."),
            (400, "The Matara Station data header is missing or invalid."),
        ]:
            with self.subTest(status=status, reason=reason):
                self.responses.put((status, reason, REFUSAL_TYPE))
                process = self.launch()
                stdout, stderr = process.communicate(timeout=5)
                self.assertEqual(process.returncode, 1)
                self.assertEqual(stdout, b"")
                self.assertEqual(stderr.decode(), f"github-station-login: {reason}\n")
                self.assert_request()
        self.assertEqual(self.exports.read_text(), "")

    def test_setup_keeps_unexpected_error_bodies_private(self):
        for status, body, content_type in [
            (409, "fixture-token fixture-key", "text/plain; charset=utf-8"),
            (409, "unexpected\nfixture-token fixture-key", REFUSAL_TYPE),
            (502, "fixture-token fixture-key", REFUSAL_TYPE),
        ]:
            with self.subTest(status=status, content_type=content_type):
                self.responses.put((status, body, content_type))
                process = self.launch()
                stdout, stderr = process.communicate(timeout=5)
                self.assertEqual(process.returncode, 1)
                self.assertIn(f"HTTP {status}".encode(), stderr)
                for secret in [b"fixture-token", b"fixture-key", b"fixture-bearer"]:
                    self.assertNotIn(secret, stdout + stderr)
                self.assert_request()

    def assert_group_stopped(self):
        # The worker is orphaned after setup. A subreaper may retain it as a zombie.
        deadline = time.monotonic() + 5
        while time.monotonic() < deadline:
            listing = self.run_tool(self.env, "ps", "-eo", "pgid=,stat=")
            if not any(group == str(self.setup_groups[0]) and not state.startswith("Z")
                       for group, state in (line.split() for line in listing.splitlines())):
                break
            time.sleep(0.05)
        else:
            self.fail("renewal worker survived termination of the Work Item")

    def test_initial_failure_and_group_interruption_preclude_successful_setup(self):
        self.responses.put((503, {"do not log": "sensitive error body"}))
        process = self.launch()
        stdout, stderr = process.communicate(timeout=5)
        self.assertNotEqual(process.returncode, 0)
        self.assertIn(b"HTTP 503", stderr)
        self.assertNotIn(b"sensitive error body", stdout + stderr)
        self.assertNotIn(b"fixture-bearer", stdout + stderr)
        self.assert_request()
        self.responses.put(("block", {}))
        process = self.launch()
        self.assert_request()
        os.killpg(process.pid, signal.SIGKILL)
        process.communicate(timeout=5)
        self.assertNotEqual(process.returncode, 0)
        self.assertEqual(self.exports.read_text(), "")
        self.assertFalse(list(self.home.rglob("hosts.yml")))


if __name__ == "__main__":
    unittest.main()
