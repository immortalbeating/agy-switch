"""Offline tests for historical account quota and unavailable refresh routes."""
import importlib.util
import json
import os
from pathlib import Path
import tempfile
import threading
import unittest
from http.client import HTTPConnection
from unittest import mock


class AccountQuotaTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.home = tempfile.TemporaryDirectory()
        spec = importlib.util.spec_from_file_location("agy_api_test", Path(__file__).resolve().parents[1] / "agy_switch.py")
        cls.app = importlib.util.module_from_spec(spec)
        with mock.patch.dict(os.environ, {"USERPROFILE": cls.home.name, "HOME": cls.home.name, "AGY_OAUTH_CONFIG": ""}), mock.patch.object(Path, "home", return_value=Path(cls.home.name)):
            spec.loader.exec_module(cls.app)

    @classmethod
    def tearDownClass(cls):
        cls.home.cleanup()

    def test_legacy_numbered_title_and_explicit_label(self):
        store = {"accounts": []}
        creds = {"email": "team@example.invalid"}
        acc = self.app.upsert_account(store, creds)
        self.assertEqual(acc["label"], creds["email"])
        acc["label"] = "账号 10"
        acc.pop("custom_label")
        self.assertEqual(self.app.account_view(acc, "")["label"], creds["email"])
        self.assertEqual(acc["label"], "账号 10")
        self.app.upsert_account(store, creds, "账号 10")
        self.assertEqual(self.app.account_view(acc, "")["label"], "账号 10")

    def test_account_view_preserves_safe_diagnostics_without_credentials(self):
        url = "https://accounts.google.com/v3/signin/continue?x=1"
        acc = {"id": "test", "creds": {"access_token": "private-token"}, "private": "private-value", "quota": {"tier": "Pro", "error_code": "VALIDATION_REQUIRED", "http_status": 403, "validation_url": url}}
        view = self.app.account_view(acc, "test")
        self.assertEqual((view["quota"]["error_code"], view["quota"]["http_status"], view["quota"]["validation_url"]), ("VALIDATION_REQUIRED", 403, url))
        self.assertEqual(view["quota"]["tier"], "Pro")
        self.assertNotIn("private-token", json.dumps(view))
        for status, code, candidate in ((403, "PERMISSION_DENIED", url), (401, "VALIDATION_REQUIRED", url), (403, "VALIDATION_REQUIRED", "https://evil.test/")):
            acc["quota"].update(http_status=status, error_code=code, validation_url=candidate)
            self.assertEqual(self.app.account_view(acc, "test")["quota"]["validation_url"], "")
        for invalid in ("http://accounts.google.com/", "https://accounts.google.com.evil.test/", "https://user@accounts.google.com/", "https://accounts.google.com:444/", "https://accounts.google.com:bad/"):
            self.assertEqual(self.app._safe_validation_url(invalid), "")

    def test_archived_cli_plan_requires_explicit_report(self):
        account = {"id": "test", "plan_type": "ultra-tier",
                   "quota": {"source": "official_cli", "tier": "Google AI Ultra"}}
        self.assertEqual(self.app.account_view(account, "")["quota"]["tier"], "")
        account["quota"]["reported_tier"] = "Google AI Pro"
        self.assertEqual(self.app.account_view(account, "")["quota"]["tier"], "Google AI Pro")

    def test_refresh_routes_preserve_history_without_starting_process(self):
        app = self.app
        historical = {"fetched_at": "past", "models": [{"id": "old", "pct": 13}],
                      "groups": [{"name": "Gemini", "buckets": [{"window": "week", "pct": 35}]}]}
        store = {"version": 1, "current_id": "one", "accounts": [{"id": "one", "email": "test@example.test", "creds": {"refresh_token": "secret"}, "quota": historical}]}
        original = json.loads(json.dumps(store))
        with mock.patch.object(app, "load_store", return_value=store), mock.patch.object(app, "save_store") as save, mock.patch.object(app, "live_email", return_value="test@example.test"), mock.patch.object(app, "ide_running", return_value=False), mock.patch.object(app, "find_ide_exe", return_value=None), mock.patch.object(app, "load_prefs", return_value={}), mock.patch.object(app.subprocess, "run") as run, mock.patch.object(app.subprocess, "Popen") as popen:
            server = app.ThreadingHTTPServer(("127.0.0.1", 0), app.Handler)
            thread = threading.Thread(target=server.serve_forever, daemon=True)
            thread.start()
            try:
                conn = HTTPConnection("127.0.0.1", server.server_port)
                for method, path in (("GET", "/api/quota?id=one"), ("POST", "/api/quota"), ("POST", "/api/refresh_all")):
                    with self.subTest(method=method, path=path):
                        conn.request(method, path, body="{}" if method == "POST" else None)
                        response = conn.getresponse()
                        self.assertEqual(response.status, 409)
                        self.assertIn("Windows 桌面版", json.loads(response.read())["error"])
                conn.request("POST", "/api/cli-quota/refresh", body="{}")
                response = conn.getresponse()
                self.assertEqual(response.status, 404)
                response.read()
                conn.request("GET", "/api/state")
                response = conn.getresponse()
                state = json.loads(response.read())
                self.assertNotIn("cli_quota", state)
                self.assertEqual(state["accounts"][0]["quota"]["groups"], historical["groups"])
                self.assertEqual(state["accounts"][0]["quota"]["models"], historical["models"])
                self.assertNotIn("secret", json.dumps(state))
                self.assertEqual(store, original)
                save.assert_not_called()
                run.assert_not_called()
                popen.assert_not_called()
                conn.close()
            finally:
                server.shutdown()
                server.server_close()
                thread.join()


if __name__ == "__main__":
    unittest.main()
