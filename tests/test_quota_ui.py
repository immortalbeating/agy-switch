"""Render the real frontend with isolated account fixtures and virtual input."""
import copy
from datetime import datetime, timedelta, timezone
import json
from pathlib import Path
import tempfile
import unittest
from urllib.parse import urlsplit

from playwright.sync_api import sync_playwright


def bucket(window, pct):
    return {"window": window, "pct": pct,
            "reset": (datetime.now(timezone.utc) + timedelta(hours=2)).isoformat()}


def shared_groups():
    return [
        {"name": "Gemini Models", "buckets": [bucket("week", 99.8), bucket("5h", 100)]},
        {"name": "Claude and GPT models", "buckets": [bucket("week", 100), bucket("5h", 42)]},
    ]


def three_groups():
    groups = shared_groups()
    groups.insert(1, {"name": "Gemini 4 Argon", "buckets": [bucket("week", 68.4)]})
    return groups


class QuotaUITests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.artifacts = tempfile.TemporaryDirectory(prefix="agy-quota-ui-")
        cls.html = (Path(__file__).resolve().parents[1] / "web/index.html").read_text(encoding="utf-8")
        cls.playwright = sync_playwright().start()
        cls.browser = cls.playwright.chromium.launch(headless=True, args=["--enable-gpu"])

    @classmethod
    def tearDownClass(cls):
        cls.browser.close()
        cls.playwright.stop()
        cls.artifacts.cleanup()

    def setUp(self):
        self.contexts = []
        self.order_requests = []
        self.order_failure = False
        self.prefs_requests = []
        self.prefs_failure = False

    def tearDown(self):
        for context in self.contexts:
            context.close()

    def open_ui(self, groups, width=360, theme="light", lang="zh", error="", quota_extra=None,
                prefs_extra=None):
        context = self.browser.new_context(
            viewport={"width": width, "height": 850}, device_scale_factor=2,
            color_scheme=theme, reduced_motion="reduce", timezone_id="Asia/Shanghai")
        self.contexts.append(context)
        context.add_init_script(
            "localStorage.setItem('agy.theme', " + json.dumps(theme) + ");"
            "localStorage.setItem('agy.lang', " + json.dumps(lang) + ");")
        account = {"id": "fixture-account", "label": "示例账号", "email": "demo@example.invalid",
                   "current": True, "notch": "#4c8bd9", "plan_type": "Pro",
                   "quota": {"tier": "Pro", "fetched_at": datetime.now(timezone.utc).isoformat(),
                             "groups": copy.deepcopy(groups), "error": error}}
        account["quota"].update(quota_extra or {})
        payload = {"accounts": [account], "current_id": "fixture-account", "live_email": None,
                   "ide_email": None, "creds_email": None, "ide_running": False,
                   "ide_path": "", "creds_path": ""}
        prefs = {"theme": theme, "lang": lang, "close_to_tray": True}
        prefs.update(prefs_extra or {})

        def route(request):
            path = urlsplit(request.request.url).path
            if path == "/":
                request.fulfill(status=200, content_type="text/html", body=self.html)
            elif path == "/api/state":
                request.fulfill(json=payload)
            elif path == "/api/prefs":
                if request.request.method == "POST":
                    values = request.request.post_data_json
                    self.prefs_requests.append(values)
                    if self.prefs_failure:
                        request.fulfill(status=500, json={"error": "fixture save failed"})
                    else:
                        prefs.update(values)
                        request.fulfill(json={"ok": True})
                else:
                    request.fulfill(json=prefs)
            elif path == "/api/quota":
                account_id = request.request.post_data_json["id"]
                request.fulfill(json=next(item for item in payload["accounts"] if item["id"] == account_id))
            elif path == "/api/switch":
                account_id = request.request.post_data_json["id"]
                payload["current_id"] = account_id
                for item in payload["accounts"]:
                    item["current"] = item["id"] == account_id
                request.fulfill(json={"ok": True, "restart_needed": False})
            elif path == "/api/accounts/order":
                ids = request.request.post_data_json["ids"]
                self.order_requests.append(ids)
                if self.order_failure:
                    request.fulfill(status=500, json={"error": "fixture save failed"})
                else:
                    live = [a["id"] for a in payload["accounts"]]
                    order = []
                    for account_id in ids + payload.get("account_order", []) + live:
                        if account_id in live and account_id not in order:
                            order.append(account_id)
                    payload["account_order"] = order
                    request.fulfill(json={"account_order": order})
            elif path in ("/api/rename", "/api/export", "/api/delete"):
                data = request.request.post_data_json
                if path == "/api/rename":
                    next(item for item in payload["accounts"] if item["id"] == data["id"])["label"] = data["label"]
                elif path == "/api/delete":
                    payload["accounts"] = [item for item in payload["accounts"] if item["id"] != data["id"]]
                request.fulfill(json={"ok": True, "content": "{}"})
            else:
                request.fulfill(status=404, json={"error": "Unexpected fixture request"})

        context.route("**/*", route)
        page = context.new_page()
        errors = []
        page.on("pageerror", lambda error: errors.append(str(error)))
        page.goto("http://agy-switch.test/", wait_until="load")
        page.locator(".acc").wait_for()
        self.assertEqual(errors, [])
        return page, payload

    def test_official_login_adds_profile_and_polls_request_id(self):
        page, payload = self.open_ui(shared_groups())
        payload["quota_profiles_supported"] = True
        page.evaluate("loadState()")
        page.wait_for_function("state.data.quota_profiles_supported === true")
        requests = []
        def start(route):
            requests.append(route.request.post_data_json)
            route.fulfill(json={"status": "pending", "request_id": "request-1"})
        def complete(route):
            requests.append(route.request.post_data_json)
            account = copy.deepcopy(payload["accounts"][0])
            account.update(id="new-account", quota_authorized=True, current=False)
            payload["accounts"].append(account)
            route.fulfill(json={"status": "verification_required", "account": account})
        page.route("**/api/quota/authorize", start)
        page.route("**/api/quota/auth_status", complete)
        self.assertEqual(page.locator("#btnOauth").inner_text(), "官方登录")
        page.evaluate("officialLogin(); officialLogin()")
        page.wait_for_function("state.data.accounts.some(a => a.id === 'new-account')", timeout=7000)
        self.assertEqual(requests, [{"add": True}, {"id": "request-1"}])
        self.assertIn("验证", page.locator("#toast").inner_text())

    def test_manual_refresh_reports_reused_cache(self):
        page, payload = self.open_ui(shared_groups())
        account = copy.deepcopy(payload["accounts"][0])
        account["reused"] = True
        page.route("**/api/quota", lambda route: route.fulfill(json=account))
        page.evaluate("refreshOne('fixture-account')")
        page.locator("#toast").filter(has_text="刚刚已同步").wait_for()

    def test_official_login_with_failed_quota_can_retry_from_card(self):
        page, payload = self.open_ui([], quota_extra={"fetched_at": None, "tier": ""})
        payload["quota_profiles_supported"] = True
        account = payload["accounts"][0]
        page.evaluate("loadState()")
        page.route("**/api/quota/authorize", lambda r: r.fulfill(json={"status": "pending", "request_id": "add-1"}))
        def complete(route):
            account.update(quota_authorized=True)
            account["quota"].update(error="timeout", error_code="QUOTA_RETRY_REQUIRED", checked_at_ms=100)
            route.fulfill(json={"status": "authorized", "account": account})
        page.route("**/api/quota/auth_status", complete)
        page.evaluate("officialLogin()")
        self.assertIn("已保存登录", page.locator("#toast").inner_text())
        self.assertTrue(page.locator(".q-error").is_visible())
        account["quota"].update(error="", error_code="", groups=shared_groups(), checked_at_ms=200)
        page.locator(".acc-refresh").click()
        page.locator(".quota-table").wait_for(timeout=4000)
        self.assertTrue(page.evaluate("state.data.accounts[0].quota_authorized"))

    def test_desktop_quota_update_renders_before_next_state_poll(self):
        page, payload = self.open_ui(shared_groups())
        page.add_init_script("""
            window.__TAURI__ = {event: {listen(name, handler, options) {
                if (name === 'agy-quota-updated' && options.target === 'main') {
                    window.fixtureQuotaUpdate = handler;
                }
                return Promise.resolve(() => {});
            }}};
        """)
        page.reload()
        page.locator(".acc").wait_for()
        account = payload["accounts"][0]
        quota = dict(account["quota"], fetched_at="2099-01-01T00:00:00Z", groups=three_groups())
        page.evaluate("payload => window.fixtureQuotaUpdate({payload})", {"id": account["id"], "quota": quota})
        page.get_by_text("Gemini 4 Argon", exact=True).wait_for(timeout=2000)
        page.evaluate("payload => window.fixtureQuotaUpdate({payload})", {"id": account["id"], "quota": account["quota"]})
        self.assertEqual(page.evaluate("state.data.accounts[0].quota.fetched_at"), quota["fetched_at"])
        self.assertEqual(page.evaluate("state.data.accounts[0].label"), account["label"])

    def test_quota_settings_follow_desktop_capability(self):
        prefs = {"quota_inactive_refresh_hours": 12, "cli_quota_refresh_min": 5}
        page, payload = self.open_ui(shared_groups(), lang="en", prefs_extra=prefs)
        page.locator("#btnSettings").click()
        self.assertTrue(page.locator("#inactiveQuotaSetting").is_hidden())
        page.get_by_role("button", name="Done", exact=True).click()
        payload["quota_profiles_supported"] = True
        page.reload()
        page.locator("#btnSettings").click()
        field = page.get_by_role("combobox", name="Refresh other accounts")
        self.assertEqual(field.input_value(), "12")
        self.assertIn("other authorized accounts", page.locator("#inactiveQuotaHelp").inner_text())
        field.select_option("24")
        page.locator("#toast").filter(has_text="Settings saved").wait_for()
        self.assertEqual(self.prefs_requests[-1], {"quota_inactive_refresh_hours": 24})
        self.assertTrue(page.locator("#qr5").evaluate("el => el.classList.contains('on')"))
        page.locator("#qrOff").click()
        page.wait_for_function("document.querySelector('#qrOff').classList.contains('on')")
        self.assertEqual(self.prefs_requests[-1], {"cli_quota_refresh_min": 0})

    def test_authorization_menu_and_success_reuses_returned_quota(self):
        page, payload = self.open_ui(shared_groups(), lang="en")
        self.assertEqual(page.locator('[data-action="authorize-quota"]').count(), 0)
        payload["quota_profiles_supported"] = True
        page.reload()
        requests = []
        account = copy.deepcopy(payload["accounts"][0])
        account.update(quota_authorized=True, label="stale label", current=False)
        account["quota"]["fetched_at"] = "2099-01-01T00:00:00Z"
        account["quota"]["groups"] = three_groups()
        def authorize(route):
            requests.append(("start", route.request.post_data_json))
            route.fulfill(json={"status": "pending"})
        def status(route):
            requests.append(("status", route.request.post_data_json))
            route.fulfill(json={"status": "authorized", "account": account})
        def refresh(route):
            requests.append(("refresh", route.request.post_data_json))
            route.fulfill(json=account)
        page.route("**/api/quota/authorize", authorize)
        page.route("**/api/quota/auth_status", status)
        page.route("**/api/quota", refresh)
        page.locator(".acc-menu-toggle").click()
        self.assertEqual(page.get_by_role("menuitem", name="Authorize quota access").count(), 1)
        page.get_by_role("menuitem", name="Authorize quota access").click()
        guide = page.locator("#toast.auth-guide")
        guide.filter(has_text="Open the link from the terminal in your browser").wait_for()
        self.assertIn("authorization code or the full redirect URL back into the terminal and press Enter", guide.inner_text())
        self.assertGreater(guide.evaluate("node => node.clientWidth"), 230)
        self.assertTrue(guide.evaluate("node => node.scrollWidth <= node.clientWidth"))
        page.evaluate("authorizeQuota('fixture-account')")
        page.wait_for_function("state.data.accounts[0].quota_authorized === true", timeout=7000)
        page.wait_for_function("!quotaAuthorizing.has('fixture-account')", timeout=7000)
        self.assertEqual(page.locator("#toast.auth-guide").count(), 0)
        self.assertEqual([kind for kind, _ in requests], ["start", "status"])
        self.assertTrue(all(data == {"id": "fixture-account"} for _, data in requests))
        self.assertEqual(page.evaluate("state.data.accounts[0].quota.groups"), account["quota"]["groups"])
        self.assertEqual(page.evaluate("state.data.accounts[0].label"), "示例账号")
        self.assertTrue(page.evaluate("state.data.accounts[0].current"))
        page.locator(".acc-menu-toggle").click()
        self.assertEqual(page.get_by_role("menuitem", name="Reauthorize quota access").count(), 1)

    def test_authorization_error_and_deleted_account_do_not_refresh(self):
        page, payload = self.open_ui(shared_groups(), lang="en")
        payload["quota_profiles_supported"] = True
        page.reload()
        page.route("**/api/quota/authorize", lambda route: route.fulfill(status=400, json={"error": "authorization failed"}))
        page.locator(".acc-menu-toggle").click()
        page.get_by_role("menuitem", name="Authorize quota access").click()
        page.locator("#toast").filter(has_text="authorization failed").wait_for()
        page.unroute("**/api/quota/authorize")
        pending = []
        page.route("**/api/quota/authorize", lambda route: pending.append(route))
        page.locator(".acc-menu-toggle").click()
        page.get_by_role("menuitem", name="Authorize quota access").click()
        page.wait_for_function("quotaAuthorizing.has('fixture-account')")
        page.evaluate("state.data.accounts = []")
        pending[0].fulfill(json={"status": "pending"})
        page.wait_for_function("!quotaAuthorizing.has('fixture-account')")
        self.assertEqual(page.locator(".acc").count(), 0)

    def test_refresh_rejects_other_account_without_overwriting_its_quota(self):
        page, payload = self.open_ui(shared_groups(), lang="en")
        other = copy.deepcopy(payload["accounts"][0])
        other.update(id="other", label="Other", current=False)
        other["quota"]["groups"] = three_groups()
        payload["accounts"].append(other)
        page.reload()
        requests = []
        def reject(route):
            requests.append(route.request.post_data_json)
            route.fulfill(status=400, json={"error": "Only the logged-in account can be refreshed"})
        page.route("**/api/quota", reject)
        page.locator('[data-account-id="other"] .acc-refresh').click()
        page.locator("#toast").filter(has_text="Only the logged-in account").wait_for()
        self.assertEqual(requests, [{"id": "other"}])
        self.assertEqual(page.evaluate("state.data.accounts.find(a => a.id === 'other').quota.groups.length"), 3)
        self.assertEqual(page.evaluate("state.data.accounts.find(a => a.id === 'fixture-account').quota.groups.length"), 2)

    def test_refresh_all_reports_skipped_accounts(self):
        page, payload = self.open_ui(shared_groups(), lang="en")
        page.route("**/api/refresh_all", lambda route: route.fulfill(json={"accounts": [payload["accounts"][0]], "quota_refresh": {"updated_count": 1, "skipped_count": 1, "failed_count": 2}}))
        page.locator("#btnRefreshAll").click()
        page.locator("#toast").filter(has_text="Updated 1, skipped 1, failed 2").wait_for()

    def test_batch_merges_multiple_accounts_without_replacing_card_fields(self):
        page, payload = self.open_ui(shared_groups())
        other = copy.deepcopy(payload["accounts"][0])
        other.update(id="other", label="Other", current=False)
        payload["accounts"].append(other)
        page.reload()
        updates = copy.deepcopy(payload["accounts"])
        for account in updates:
            account.update(label="stale", current=False)
            account["quota"]["fetched_at"] = "2099-01-01T00:00:00Z"
            account["quota"]["groups"] = three_groups()
        page.route("**/api/refresh_all", lambda route: route.fulfill(json={"accounts": updates, "quota_refresh": {"updated_count": 2, "skipped_count": 0, "failed_count": 0}}))
        page.locator("#btnRefreshAll").click()
        page.wait_for_function("!document.querySelector('#btnRefreshAll').disabled")
        accounts = page.evaluate("state.data.accounts")
        self.assertEqual([a["label"] for a in accounts], ["示例账号", "Other"])
        self.assertEqual([a["current"] for a in accounts], [True, False])
        self.assertEqual([len(a["quota"]["groups"]) for a in accounts], [3, 3])

    def test_busy_single_refresh_waits_then_reuses_original_timestamp(self):
        page, payload = self.open_ui(shared_groups(), lang="en")
        original = payload["accounts"][0]["quota"]["fetched_at"]
        updated = copy.deepcopy(payload["accounts"][0])
        updated["quota"]["fetched_at"] = "2099-01-01T00:00:00Z"
        updated["quota"]["groups"] = three_groups()
        requests = []
        def respond(route):
            requests.append(route.request.post_data_json)
            if len(requests) == 1:
                route.fulfill(status=409, json={"error": "busy", "code": "quota_busy"})
            else:
                route.fulfill(json=updated)
        page.route("**/api/quota", respond)
        page.locator(".acc-refresh").click()
        page.locator("#toast").filter(has_text="Waiting for the previous quota check").wait_for()
        self.assertTrue(page.locator(".acc-refresh").is_disabled())
        page.wait_for_function("!document.querySelector('.acc-refresh').disabled", timeout=7000)
        self.assertEqual(requests, [{"id": "fixture-account"}, {"id": "fixture-account", "after": original}])
        self.assertEqual(page.evaluate("state.data.accounts[0].quota.groups.length"), 3)

    def test_busy_batch_sends_snapshot_map_and_other_errors_do_not_retry(self):
        page, payload = self.open_ui(shared_groups(), lang="en")
        original = payload["accounts"][0]["quota"]["fetched_at"]
        requests = []
        def batch(route):
            requests.append(route.request.post_data_json)
            if len(requests) == 1:
                route.fulfill(status=409, json={"error": "busy", "code": "quota_busy"})
            else:
                route.fulfill(json={"accounts": payload["accounts"], "quota_refresh": {"updated_count": 1, "skipped_count": 0, "failed_count": 0}})
        page.route("**/api/refresh_all", batch)
        page.locator("#btnRefreshAll").click()
        page.locator("#toast").filter(has_text="Waiting for the previous quota check").wait_for()
        self.assertTrue(page.locator("#btnRefreshAll").is_disabled())
        page.wait_for_function("!document.querySelector('#btnRefreshAll').disabled", timeout=7000)
        self.assertEqual(requests, [{}, {"after": {"fixture-account": original}}])
        failures = []
        def fail(route):
            failures.append(route.request.post_data_json)
            route.fulfill(status=400, json={"error": "not authorized", "code": "other"})
        page.route("**/api/quota", fail)
        page.locator(".acc-refresh").click()
        page.locator("#toast").filter(has_text="not authorized").wait_for()
        page.wait_for_function("!document.querySelector('.acc-refresh').disabled")
        self.assertEqual(failures, [{"id": "fixture-account"}])

    def test_deleted_account_stops_busy_retry(self):
        page, _ = self.open_ui(shared_groups(), lang="en")
        requests = []
        def busy(route):
            requests.append(route.request.post_data_json)
            route.fulfill(status=409, json={"error": "busy", "code": "quota_busy"})
        page.route("**/api/quota", busy)
        page.locator(".acc-refresh").click()
        page.locator("#toast").filter(has_text="Waiting for the previous quota check").wait_for()
        page.evaluate("state.data.accounts = []")
        page.wait_for_function("!quotaRefreshing.has('fixture-account')", timeout=7000)
        self.assertEqual(len(requests), 1)

    def test_delayed_quota_responses_preserve_newer_state_and_quota(self):
        page, payload = self.open_ui(shared_groups())
        old = copy.deepcopy(payload["accounts"][0])
        old["quota"]["fetched_at"] = "2026-01-01T00:00:00Z"
        newer = copy.deepcopy(old)
        newer["quota"]["fetched_at"] = "2026-12-01T00:00:00Z"
        newer["quota"]["groups"] = three_groups()
        pending = []
        page.route("**/api/quota", lambda route: pending.append(route))
        with page.expect_request("**/api/quota"):
            page.locator(".acc-refresh").click()
        page.wait_for_function("state.data.accounts.length === 1")
        page.evaluate("""newer => {
            state.data.accounts[0].label = 'New label';
            state.data.accounts[0].current = false;
            state.data.accounts[0].quota = newer.quota;
        }""", newer)
        pending[0].fulfill(json=old)
        page.locator("#toast").filter(has_text="额度已更新").wait_for()
        account = page.evaluate("state.data.accounts[0]")
        self.assertEqual(account["label"], "New label")
        self.assertFalse(account["current"])
        self.assertEqual(account["quota"]["groups"], newer["quota"]["groups"])

        # A stale normal state poll also must not roll the quota back.
        payload["accounts"][0] = old
        page.evaluate("loadState()")
        page.wait_for_function("state.data.accounts[0].label !== 'New label'")
        self.assertEqual(page.evaluate("state.data.accounts[0].quota.groups.length"), 3)

    def test_delayed_batch_response_only_merges_its_quota(self):
        page, payload = self.open_ui(shared_groups())
        account = copy.deepcopy(payload["accounts"][0])
        account["quota"]["fetched_at"] = "2099-01-01T00:00:00Z"
        account["quota"]["groups"] = three_groups()
        pending = []
        page.route("**/api/refresh_all", lambda route: pending.append(route))
        with page.expect_request("**/api/refresh_all"):
            page.locator("#btnRefreshAll").click()
        page.evaluate("""() => {
            state.data.accounts[0].label = 'Changed';
            state.data.accounts[0].current = false;
        }""")
        pending[0].fulfill(json={"accounts": [account], "quota_refresh": {"updated_count": 1, "skipped_count": 0, "failed_count": 0}})
        page.wait_for_function("!document.querySelector('#btnRefreshAll').disabled")
        result = page.evaluate("state.data.accounts[0]")
        self.assertEqual(result["label"], "Changed")
        self.assertFalse(result["current"])
        self.assertEqual(result["quota"]["groups"], account["quota"]["groups"])

    def test_shared_pools_render_as_rows_and_time_windows_as_columns(self):
        page, _ = self.open_ui(shared_groups())
        self.assertEqual(page.locator(".quota-table thead th").all_text_contents(), ["模型组", "5小时", "本周"])
        self.assertEqual(page.locator(".quota-table tbody .qtitle").all_text_contents(), ["Gemini", "Claude / GPT"])
        self.assertEqual(page.locator(".quota-table tbody tr").count(), 2)

    def test_weekly_only_argon_is_an_ordinary_row_with_a_blank_five_hour_cell(self):
        page, _ = self.open_ui(three_groups())
        argon = page.locator(".quota-table tbody tr").nth(1)
        self.assertEqual(argon.locator("th").inner_text(), "Gemini 4 Argon")
        missing = argon.locator("td").nth(0)
        self.assertEqual(missing.inner_text(), "")
        self.assertEqual(missing.locator("*").count(), 0)
        self.assertEqual(argon.locator("td").nth(1).locator(".qpct").inner_text(), "68.4%")
        visible = page.locator(".quota-grid").inner_text()
        for text in ("未返回", "独立周额度", "无此时段额度"):
            self.assertNotIn(text, visible)
        self.assertEqual(argon.locator('.qsummary').count(), 1)
        self.assertEqual(argon.locator('.qreset').count(), 1)

    def test_real_zero_stays_empty_and_near_full_is_not_rounded_to_full(self):
        groups = [{"name": "Gemini Models", "buckets": [bucket("5h", 0), bucket("week", 99.999)]}]
        page, _ = self.open_ui(groups)
        self.assertEqual(page.locator(".qpct").all_text_contents(), ["0%", "99.9%"])
        self.assertEqual(page.locator(".qfill").first.evaluate("e => e.style.width"), "0%")
        self.assertEqual(page.locator("[role=progressbar]").first.get_attribute("aria-valuenow"), "0")

    def test_only_reported_windows_are_present_and_unknown_names_are_preserved(self):
        name = "Gemini Future <preview>"
        page, _ = self.open_ui([{"name": name, "buckets": [bucket("weekly", 72.5)]}], lang="en")
        self.assertEqual(page.locator(".quota-table thead th").all_text_contents(), ["Model group", "Weekly"])
        self.assertEqual(page.locator(".qtitle").inner_text(), name)
        self.assertEqual(page.locator(".qtitle preview").count(), 0)
        self.assertEqual(page.locator(".qmissing").count(), 0)

    def test_empty_and_error_states_do_not_invent_full_or_empty_quota_values(self):
        page, _ = self.open_ui([{"name": "Unknown", "buckets": [bucket("week", None)]}])
        self.assertEqual(page.locator(".q-empty").count(), 1)
        self.assertEqual(page.locator(".qbar").count(), 0)
        page, _ = self.open_ui([], error="<quota unavailable>")
        self.assertIn("<quota unavailable>", page.locator(".q-error").inner_text())
        self.assertEqual(page.locator(".q-error quota").count(), 0)

    def test_refresh_can_add_a_third_group_without_a_second_gemini_label(self):
        page, payload = self.open_ui(shared_groups())
        payload["accounts"][0]["quota"]["groups"] = three_groups()
        page.locator(".acc-refresh").click()
        page.wait_for_function("document.querySelectorAll('.quota-table tbody tr').length === 3")
        self.assertEqual(page.locator(".quota-table tbody .qtitle").all_text_contents(),
                         ["Gemini", "Gemini 4 Argon", "Claude / GPT"])

    def test_switch_does_not_claim_success_if_the_active_login_is_still_different(self):
        page, payload = self.open_ui(shared_groups())
        target = dict(copy.deepcopy(payload["accounts"][0]), id="next", email="next@example.invalid", current=False)
        payload["accounts"].append(target)
        page.reload()
        page.route("**/api/switch", lambda route: route.fulfill(json={"ok": True, "restart_needed": True}))
        page.on("dialog", lambda dialog: dialog.accept())
        page.locator('[data-account-id="next"] .btn-switch').click()
        page.locator("#toast.err").filter(has_text="当前登录与目标账号不一致").wait_for(timeout=4000)
        self.assertEqual(page.locator(".acc.current").get_attribute("data-account-id"), "fixture-account")

    def test_switch_moves_the_current_account_to_the_top_in_stable_order(self):
        page, payload = self.open_ui(three_groups())
        template = payload["accounts"][0]
        labels = ["账号甲", "账号乙", "账号丙", "账号丁", "账号戊"]
        payload["accounts"] = [dict(copy.deepcopy(template), id=str(i), label=label, current=i == 2)
                               for i, label in enumerate(labels)]
        payload["current_id"] = "2"
        page.reload()
        names = page.locator("#list .acc-name")
        names.first.wait_for()
        self.assertEqual(names.all_text_contents(), [labels[i] for i in (2, 0, 1, 3, 4)])
        page.on("dialog", lambda dialog: dialog.accept())
        page.locator("#list .acc").filter(has_text=labels[4]).locator(".btn-switch").click()
        page.locator("#list .acc.current .acc-name").filter(has_text=labels[4]).wait_for()
        self.assertEqual(names.all_text_contents(), [labels[i] for i in (4, 0, 1, 2, 3)])
        self.assertEqual(page.evaluate("state.data.accounts.map(a => a.id)"), [str(i) for i in range(5)])
        self.assertLess(page.evaluate("window.scrollY"), 1)


    def test_compact_cards_preserve_expansion_across_poll_and_switch(self):
        page, payload = self.open_ui(three_groups())
        template = payload["accounts"][0]
        payload["accounts"] = [dict(copy.deepcopy(template), id=str(i), label=f"Account {i}", current=i == 1)
                               for i in range(3)]
        payload["current_id"] = "1"
        page.reload()
        cards = page.locator("#list .acc")
        self.assertEqual(cards.evaluate_all("es => es.map(e => e.dataset.accountId)"), ["1", "0", "2"])
        self.assertEqual(cards.evaluate_all("es => es.map(e => e.dataset.expanded)"), ["true", "false", "false"])
        current = page.locator('.acc[data-account-id="1"]')
        other = page.locator('.acc[data-account-id="0"]')
        current.locator('.acc-expand').click()
        other.locator('.acc-expand').click()
        page.evaluate("loadState()")
        page.wait_for_function("document.querySelector('[data-account-id=\"0\"]').dataset.expanded === 'true'")
        self.assertEqual(current.get_attribute("data-expanded"), "false")
        self.assertTrue(other.locator('.acc-details').is_visible())
        self.assertTrue(current.locator('.acc-details').is_hidden())
        page.on("dialog", lambda dialog: dialog.accept())
        page.locator('.acc[data-account-id="2"] .btn-switch').click()
        page.wait_for_function("document.querySelector('#list .acc').dataset.accountId === '2'")
        self.assertEqual(page.locator('#list .acc').first.get_attribute('data-expanded'), 'true')
        self.assertEqual(page.locator('.acc[data-account-id="1"]').get_attribute('data-expanded'), 'false')
        self.assertEqual(page.locator('.acc[data-account-id="0"]').get_attribute('data-expanded'), 'true')
        self.assertEqual(page.evaluate("state.data.accounts.map(a => a.id)"), ["0", "1", "2"])

    def prepare_order_accounts(self, page, payload, order=None):
        template = payload["accounts"][0]
        payload["accounts"] = [dict(copy.deepcopy(template), id=str(i), label=f"Account {i}",
                                   email=f"account{i}@example.invalid", current=i == 2)
                               for i in range(5)]
        payload["current_id"] = "2"
        if order is not None:
            payload["account_order"] = order
        page.reload()
        page.locator('.acc[data-account-id="4"]').wait_for()

    def card_order(self, page):
        return page.locator('#list .acc').evaluate_all('es => es.map(e => e.dataset.accountId)')

    def order_handle(self, page, account_id):
        return page.locator(f'.acc[data-account-id="{account_id}"] .avatar-handle')

    def test_approved_card_style_and_stable_account_marks(self):
        for theme in ("light", "dark"):
            with self.subTest(theme=theme):
                page, payload = self.open_ui(three_groups(), theme=theme)
                style = page.locator('.quota-table').evaluate('''table => ({
                    background: getComputedStyle(table.querySelector('thead th')).backgroundColor,
                    card: getComputedStyle(table.closest('.acc')).backgroundColor,
                    headerLine: getComputedStyle(table.querySelector('thead th')).borderBottomColor,
                    groupLine: getComputedStyle(table.querySelector('tbody tr + tr')).borderTopColor,
                    weekly: [...table.querySelectorAll('.qfill.week')].map(e => getComputedStyle(e).backgroundColor),
                    fiveHour: getComputedStyle(table.querySelector('.qfill:not(.week)')).backgroundColor
                })''')
                self.assertNotEqual(style['background'], style['card'])
                self.assertNotEqual(style['headerLine'], style['groupLine'])
                self.assertEqual(len(set(style['weekly'])), 1)
                self.assertNotEqual(style['weekly'][0], style['fiveHour'])
                self.prepare_order_accounts(page, payload)
                marks = page.locator('.acc-avatar').evaluate_all('es => es.map(e => e.innerHTML)')
                self.assertEqual(len(set(marks)), 5)
                self.assertEqual(page.locator('.acc-avatar').all_text_contents(), [''] * 5)
                mark = page.locator('[data-account-id="4"] .acc-avatar').inner_html()
                payload['accounts'][4]['label'] = 'Renamed account'
                page.evaluate('loadState()')
                page.get_by_text('Renamed account', exact=True).wait_for()
                self.assertEqual(page.locator('[data-account-id="4"] .acc-avatar').inner_html(), mark)

    def test_move_first_leaves_active_pinned_and_preserves_other_cards(self):
        page, payload = self.open_ui(shared_groups(), width=360)
        payload["quota_profiles_supported"] = True
        self.prepare_order_accounts(page, payload, ["3", "0", "2", "4", "1"])
        page.set_viewport_size({"width": 360, "height": 565})
        self.assertEqual(page.locator('.acc.current [data-action="move-first"]').count(), 0)
        card = page.locator('[data-account-id="1"]')
        card.locator(".acc-menu-toggle").click()
        action = card.locator('[data-action="move-first"]')
        self.assertEqual(action.inner_text(), "移至最前")
        action.click()
        page.wait_for_function("state.data.account_order.join() === '1,3,2,0,4' && !ui.orderSaving")
        self.assertEqual(self.card_order(page), ["2", "1", "3", "0", "4"])
        self.assertEqual(payload["current_id"], "2")
        self.assertEqual(len(self.order_requests), 1)
        self.assertGreaterEqual(card.bounding_box()["y"], page.locator(".header-wrap").bounding_box()["height"] - 1)
        page.reload()
        card.wait_for()
        self.assertEqual(self.card_order(page), ["2", "1", "3", "0", "4"])
        card.locator(".acc-menu-toggle").click()
        self.assertTrue(action.is_disabled())

    def test_move_first_without_active_and_failed_save(self):
        page, payload = self.open_ui([], theme="dark", lang="en")
        self.prepare_order_accounts(page, payload)
        payload["current_id"] = None
        for account in payload["accounts"]:
            account["current"] = False
        page.reload()
        card = page.locator('[data-account-id="4"]')
        self.order_failure = True
        card.locator(".acc-menu-toggle").click()
        card.get_by_role("menuitem", name="Move to top").click()
        page.locator("#toast.err").wait_for()
        self.assertEqual(self.card_order(page), ["0", "1", "2", "3", "4"])
        self.order_failure = False
        card.locator(".acc-menu-toggle").click()
        card.get_by_role("menuitem", name="Move to top").click()
        page.wait_for_function("state.data.account_order?.[0] === '4' && !ui.orderSaving")
        self.assertEqual(self.card_order(page), ["4", "0", "1", "2", "3"])

    def test_custom_order_survives_reload_and_switch_without_reordering_store(self):
        page, payload = self.open_ui(three_groups())
        self.prepare_order_accounts(page, payload, ['3', '2', '0', '4', '1'])
        self.assertEqual(self.card_order(page), ['2', '3', '0', '4', '1'])
        card = page.locator('[data-account-id="1"]')
        card.locator('.acc-menu-toggle').click()
        card.locator('[data-action="move-up"]').click()
        page.wait_for_function("state.data.account_order.join() === '3,2,0,1,4'")
        self.assertEqual(self.card_order(page), ['2', '3', '0', '1', '4'])
        self.assertEqual(page.evaluate('document.activeElement.dataset.focusKey'), 'account-menu-1-toggle')
        page.reload()
        page.locator('[data-account-id="4"]').wait_for()
        self.assertEqual(self.card_order(page), ['2', '3', '0', '1', '4'])
        page.on('dialog', lambda dialog: dialog.accept())
        page.locator('[data-account-id="0"] .btn-switch').click()
        page.wait_for_function("document.querySelector('#list .acc').dataset.accountId === '0'")
        self.assertEqual(self.card_order(page), ['0', '3', '2', '1', '4'])
        self.assertEqual(payload['account_order'], ['3', '2', '0', '1', '4'])
        self.assertEqual([a['id'] for a in payload['accounts']], list('01234'))

    def test_drag_sort_and_active_pin(self):
        page, payload = self.open_ui(three_groups(), width=520)
        self.prepare_order_accounts(page, payload)
        self.assertEqual(page.locator('.acc.current [draggable="true"]').count(), 0)
        self.assertEqual(page.locator('.order-handle').count(), 0)
        source = self.order_handle(page, '4')
        source.drag_to(page.locator('[data-account-id="0"]'), target_position={"x": 80, "y": 5})
        page.wait_for_function("state.data.account_order?.join() === '4,0,2,1,3'")
        self.assertEqual(self.card_order(page), ['2', '4', '0', '1', '3'])
        self.assertEqual(page.locator('.dragging,.drop-before,.drop-after').count(), 0)
        writes = len(self.order_requests)
        self.order_handle(page, '4').drag_to(page.locator('.acc.current'))
        self.assertEqual(len(self.order_requests), writes)
        self.assertEqual(self.card_order(page), ['2', '4', '0', '1', '3'])

    def test_avatar_can_drop_on_the_line_between_cards(self):
        page, payload = self.open_ui(shared_groups(), width=520)
        self.prepare_order_accounts(page, payload)
        target = page.locator('[data-account-id="1"]')
        height = target.bounding_box()['height']
        self.order_handle(page, '0').drag_to(target, target_position={"x": 80, "y": height + 4}, force=True)
        page.wait_for_function("state.data.account_order?.join() === '1,0,2,3,4' && !ui.orderSaving")
        self.assertEqual(self.card_order(page), ['2', '1', '0', '3', '4'])
        self.assertEqual(page.locator('.dragging,.drop-before,.drop-after,.order-preview').count(), 0)

    def test_sort_keyboard_bounds_and_failed_save(self):
        page, payload = self.open_ui(three_groups())
        self.prepare_order_accounts(page, payload)
        first = page.locator('[data-account-id="0"]')
        first.locator('.acc-menu-toggle').click()
        self.assertTrue(first.locator('[data-action="move-up"]').is_disabled())
        page.keyboard.press('Escape')
        grip = self.order_handle(page, '0')
        grip.focus()
        page.keyboard.press('Alt+ArrowUp')
        self.assertEqual(self.order_requests, [])
        page.keyboard.press('Alt+ArrowDown')
        page.wait_for_function("state.data.account_order?.join() === '1,0,2,3,4' && !ui.orderSaving")
        self.assertEqual(page.evaluate('document.activeElement.dataset.focusKey'), 'order-0')
        page.keyboard.press('Alt+ArrowDown')
        page.wait_for_function("state.data.account_order?.join() === '1,3,2,0,4' && !ui.orderSaving")
        self.order_failure = True
        page.keyboard.press('Alt+ArrowDown')
        page.wait_for_function("!ui.orderSaving && document.querySelector('#toast').textContent.includes('fixture save failed')")
        self.assertEqual(self.card_order(page), ['2', '1', '3', '0', '4'])
        self.assertEqual(payload['account_order'], ['1', '3', '2', '0', '4'])
        self.assertEqual(page.locator('.avatar-handle[aria-disabled="true"]').count(), 0)

    def test_stale_poll_cannot_overwrite_a_completed_reorder(self):
        page, payload = self.open_ui(three_groups())
        self.prepare_order_accounts(page, payload)
        held = []
        snapshot = copy.deepcopy(payload)
        page.route('**/api/state', lambda request: held.append(request))
        with page.expect_request('**/api/state'):
            page.evaluate('() => { window.oldPollDone = false; loadState().then(() => window.oldPollDone = true); }')
        card = page.locator('[data-account-id="4"]')
        card.locator('.acc-menu-toggle').click()
        card.locator('[data-action="move-up"]').click()
        page.wait_for_function("state.data.account_order?.join() === '0,1,2,4,3' && !ui.orderSaving")
        self.assertEqual(len(held), 1)
        held[0].fulfill(json=snapshot)
        page.wait_for_function('window.oldPollDone')
        self.assertEqual(self.card_order(page), ['2', '0', '1', '4', '3'])

    def test_stale_preferences_keep_new_accounts_visible(self):
        page, payload = self.open_ui(three_groups())
        self.prepare_order_accounts(page, payload, ['deleted', '2', '2', '4'])
        self.assertEqual(self.card_order(page), ['2', '4', '0', '1', '3'])
        payload['accounts'] = [a for a in payload['accounts'] if a['id'] != '4']
        payload['accounts'].append(dict(copy.deepcopy(payload['accounts'][0]), id='new', label='New account', current=False))
        page.evaluate('loadState()')
        page.locator('[data-account-id="new"]').wait_for()
        self.assertEqual(self.card_order(page), ['2', '0', '1', '3', 'new'])

    def test_refresh_all_old_snapshot_does_not_restore_previous_order(self):
        page, payload = self.open_ui(three_groups())
        self.prepare_order_accounts(page, payload)
        held = []
        snapshot = copy.deepcopy(payload)
        page.route('**/api/refresh_all', lambda request: held.append(request))
        with page.expect_request('**/api/refresh_all'):
            page.locator('#btnRefreshAll').click()
        card = page.locator('[data-account-id="4"]')
        card.locator('.acc-menu-toggle').click()
        card.locator('[data-action="move-up"]').click()
        page.wait_for_function("state.data.account_order?.join() === '0,1,2,4,3' && !ui.orderSaving")
        held[0].fulfill(json={"accounts": [snapshot["accounts"][0]], "quota_refresh": {"updated_count": 1, "skipped_count": 4, "failed_count": 0}})
        page.wait_for_function("!document.querySelector('#btnRefreshAll').disabled")
        self.assertEqual(self.card_order(page), ['2', '0', '1', '4', '3'])
        self.assertEqual(payload['account_order'], ['0', '1', '2', '4', '3'])

    def test_avatar_grab_area_removes_gutter_and_preserves_compact_card(self):
        for width in (320, 360, 520):
            with self.subTest(width=width):
                page, payload = self.open_ui(shared_groups(), width=width)
                self.prepare_order_accounts(page, payload)
                account = payload['accounts'][0]
                account['label'] = account['email']
                page.reload()
                card = page.locator('[data-account-id="0"]')
                card.wait_for()
                self.assertEqual(card.locator('.order-handle').count(), 0)
                self.assertEqual(card.locator('.acc-ghost-actions button:visible').count(), 2)
                handle = self.order_handle(page, '0').bounding_box()
                bounds = card.bounding_box()
                row = card.locator('..').bounding_box()
                self.assertAlmostEqual(row['x'], bounds['x'], delta=1)
                self.assertAlmostEqual(row['width'], bounds['width'], delta=1)
                self.assertGreater(handle['x'], bounds['x'])
                self.assertLess(handle['x'] + handle['width'], bounds['x'] + bounds['width'])
                self.assertEqual(card.locator('.acc-avatar').count(), 1)
                self.assertLessEqual(bounds['height'], 114)
                self.assertLessEqual(card.evaluate('e => e.scrollWidth - e.clientWidth'), 1)
                spacing = card.evaluate('''e => {
                    const sub = e.querySelector('.acc-subline').getBoundingClientRect();
                    const footer = e.querySelector('.acc-footer').getBoundingClientRect();
                    return {gap: footer.top - sub.bottom, bottom: e.getBoundingClientRect().bottom - footer.bottom};
                }''')
                self.assertLessEqual(spacing['gap'], 1)
                self.assertLessEqual(spacing['bottom'], 10)
                card.locator('.acc-expand').click()
                overflow = card.locator('.quota-table td:not(.qmissing)').evaluate_all('''cells => cells.some(e => {
                    const time = e.querySelector('.qreset').getBoundingClientRect();
                    const pct = e.querySelector('.qpct').getBoundingClientRect();
                    return time.right + 3 > pct.left || pct.right > e.getBoundingClientRect().right + 1;
                })''')
                self.assertFalse(overflow)

    def test_avatar_hint_and_keyboard_focus_keep_the_geometric_mark(self):
        for theme, lang in [('light', 'zh'), ('dark', 'en')]:
            with self.subTest(theme=theme, lang=lang):
                page, payload = self.open_ui(shared_groups(), width=320, theme=theme, lang=lang)
                self.prepare_order_accounts(page, payload)
                avatar = self.order_handle(page, '0')
                hint = page.locator('[data-account-id="0"] .avatar-hint')
                geometry = avatar.inner_html()
                original = avatar.bounding_box()
                self.assertFalse(hint.is_visible())
                avatar.hover()
                hint.wait_for(state='visible')
                self.assertEqual(avatar.inner_html(), geometry)
                self.assertEqual(avatar.bounding_box(), original)
                self.assertEqual(avatar.evaluate('e => getComputedStyle(e).cursor'), 'grab')
                self.assertEqual(avatar.get_attribute('aria-describedby'), hint.get_attribute('id'))
                self.assertEqual(avatar.get_attribute('aria-keyshortcuts'), 'Alt+ArrowUp Alt+ArrowDown')
                hint_bounds = hint.bounding_box()
                self.assertGreaterEqual(hint_bounds['x'], 0)
                self.assertLessEqual(hint_bounds['x'] + hint_bounds['width'], 320)
                page.keyboard.press('Escape')
                hint.wait_for(state='hidden')
                page.mouse.move(310, 0)
                page.keyboard.press('Tab')
                avatar.focus()
                hint.wait_for(state='visible')
                self.assertEqual(page.locator('.acc.current .avatar-handle').count(), 0)
                self.assertEqual(page.locator('.acc.current .acc-avatar').get_attribute('draggable'), None)
                page.set_viewport_size({'width': 320, 'height': 520})
                page.evaluate('''() => {
                    const avatar = document.querySelector('[data-account-id="0"] .avatar-handle');
                    const header = document.querySelector('.header-wrap').getBoundingClientRect();
                    window.scrollBy(0, avatar.getBoundingClientRect().top - header.bottom - 4);
                }''')
                page.wait_for_function("document.querySelector('[data-account-id=\"0\"] .avatar-grab-wrap').classList.contains('hint-below')")
                self.assertGreater(hint.bounding_box()['y'], avatar.bounding_box()['y'])

    def test_avatar_drag_previews_the_whole_card_and_cancel_cleans_up(self):
        page, payload = self.open_ui(shared_groups(), width=520)
        self.prepare_order_accounts(page, payload)
        page.evaluate('''() => {
            const original = DataTransfer.prototype.setDragImage;
            DataTransfer.prototype.setDragImage = function(element, x, y) {
                window.dragPreviewCheck = {
                    wholeCard: element.classList.contains('acc'),
                    name: element.querySelector('.acc-name')?.textContent,
                    summary: element.querySelector('.quota-summary')?.textContent,
                    width: element.getBoundingClientRect().width,
                    duplicateIds: element.querySelectorAll('[id]').length,
                    hidden: element.getAttribute('aria-hidden'), inert: element.inert, x, y
                };
                return original.call(this, element, x, y);
            };
        }''')
        avatar = self.order_handle(page, '1')
        avatar.scroll_into_view_if_needed()
        source = avatar.bounding_box()
        target = page.locator('[data-account-id="0"]').bounding_box()
        width = page.locator('[data-account-id="1"]').bounding_box()['width']
        page.mouse.move(source['x'] + 10, source['y'] + 10)
        page.mouse.down()
        page.mouse.move(source['x'] + 10, source['y'] + 24, steps=5)
        page.mouse.move(target['x'] + 80, target['y'] + 5, steps=10)
        # Chromium needs a second move at the destination to dispatch dragover.
        page.mouse.move(target['x'] + 81, target['y'] + 6)
        page.wait_for_function("ui.dragId === '1' && document.querySelector('.drop-before')")
        preview = page.evaluate('window.dragPreviewCheck')
        self.assertTrue(preview['wholeCard'])
        self.assertEqual(preview['name'], 'Account 1')
        self.assertIn('Gemini', preview['summary'])
        self.assertEqual(preview['width'], width)
        self.assertEqual(preview['duplicateIds'], 0)
        self.assertEqual(preview['hidden'], 'true')
        self.assertTrue(preview['inert'])
        self.assertGreater(preview['x'], 0)
        self.assertGreater(preview['y'], 0)
        line_color = page.locator('.drop-before').evaluate("e => getComputedStyle(e, '::before').backgroundColor")
        brand_color = page.evaluate("getComputedStyle(document.documentElement).getPropertyValue('--brand').trim()")
        self.assertEqual(line_color, 'rgb(37, 99, 235)')
        self.assertEqual(brand_color, '#2563eb')
        page.keyboard.press('Escape')
        page.mouse.up()
        page.wait_for_function('!ui.dragId && !ui.dragPreview')
        self.assertEqual(page.locator('.dragging,.drop-before,.drop-after,.order-preview').count(), 0)
        self.assertEqual(self.order_requests, [])
        self.assertEqual(self.card_order(page), ['2', '0', '1', '3', '4'])

    def test_account_marks_have_different_main_shapes_and_header_has_visible_gray(self):
        page, _ = self.open_ui(three_groups())
        result = page.evaluate('''() => {
            const root = document.createElement('div');
            root.innerHTML = Array.from({length: 64}, (_, i) => accountMark('sample-' + i)).join('');
            const families = [...new Set([...root.querySelectorAll('svg')].map(e => e.dataset.markFamily))];
            const shapes = [...new Set([...root.querySelectorAll('svg')].map(e => e.innerHTML))];
            return {families: families.length, shapes: shapes.length,
                    header: getComputedStyle(document.querySelector('.quota-table thead th')).backgroundColor};
        }''')
        self.assertEqual(result['families'], 16)
        self.assertEqual(result['shapes'], 16)
        self.assertEqual(result['header'], 'rgb(233, 237, 242)')

    def test_oauth_poll_old_snapshot_does_not_restore_previous_order(self):
        page, payload = self.open_ui(three_groups())
        self.prepare_order_accounts(page, payload)
        held = []
        snapshot = copy.deepcopy(payload)
        page.route('**/api/state', lambda request: held.append(request))
        page.route('**/api/oauth_start', lambda request: request.fulfill(json={'auth_url': 'https://example.invalid/fixture-oauth'}))
        page.evaluate('''() => {
            window.__TAURI__ = {opener: {openUrl: async () => {}}};
            window.setInterval = fn => { window.fixtureOAuthTick = fn; return 123456; };
        }''')
        page.locator('#btnAddMenu').click()
        page.locator('#btnOauth').click()
        page.wait_for_function('typeof window.fixtureOAuthTick === "function"')
        with page.expect_request('**/api/state'):
            page.evaluate('() => { window.oauthTickDone = false; window.fixtureOAuthTick().then(() => window.oauthTickDone = true); }')
        card = page.locator('[data-account-id="4"]')
        card.locator('.acc-menu-toggle').click()
        card.locator('[data-action="move-up"]').click()
        page.wait_for_function("state.data.account_order?.join() === '0,1,2,4,3' && !ui.orderSaving")
        held[0].fulfill(json=snapshot)
        page.wait_for_function('window.oauthTickDone')
        self.assertEqual(self.card_order(page), ['2', '0', '1', '4', '3'])
        self.assertEqual(payload['account_order'], ['0', '1', '2', '4', '3'])

    def test_collapsed_summary_uses_real_pools_and_expands(self):
        groups = [{"name": "Carbon", "buckets": [bucket("5h", 17)]},
                  {"name": "Unknown Pool", "buckets": [bucket("week", 31)]},
                  {"name": "Gemini 4 Argon", "buckets": [bucket("week", 68)]},
                  {"name": "Extra Pool", "buckets": [bucket("week", 42)]}]
        page, _ = self.open_ui(groups)
        card = page.locator('.acc')
        card.locator('.acc-expand').click()
        items = card.locator('.quota-summary > .quota-summary-item')
        self.assertEqual(items.count(), 3)
        for item, name, pct in zip(items.all(), ['Carbon', 'Unknown Pool', 'Argon'], ['17%', '31%', '68%']):
            self.assertIn(name, item.inner_text())
            self.assertIn(pct, item.inner_text())
        more = card.locator('.quota-more')
        self.assertIn('+1', more.inner_text())
        self.assertTrue(card.locator('.acc-details').is_hidden())
        more.click()
        self.assertTrue(card.locator('.acc-details').is_visible())
        self.assertEqual(card.locator('.quota-table tbody tr').first.locator('.qmissing').count(), 1)

    def test_menu_actions_closure_and_poll_focus(self):
        page, payload = self.open_ui(shared_groups())
        card = page.locator('.acc')
        toggle = card.locator('.acc-menu-toggle')
        toggle.click()
        menu = card.locator('.action-menu')
        self.assertTrue(menu.is_visible())
        self.assertEqual(menu.locator('.menu-item').count(), 4)
        menu.locator('[data-action="refresh"]').focus()
        page.evaluate('loadState()')
        page.wait_for_function("document.activeElement?.dataset.focusKey === 'refresh-fixture-account'")
        page.keyboard.press('Escape')
        self.assertTrue(menu.is_hidden())
        self.assertEqual(page.evaluate('document.activeElement.dataset.focusKey'), 'account-menu-fixture-account-toggle')
        toggle.click()
        page.locator('.acc-name').click()
        self.assertTrue(menu.is_hidden())
        toggle.click()
        with page.expect_response(lambda response: '/api/quota' in response.url) as refresh:
            menu.locator('[data-action="refresh"]').click()
        self.assertEqual(refresh.value.request.post_data_json, {"id": "fixture-account", "force_plan": True})
        self.assertTrue(menu.is_hidden())
        page.on('dialog', lambda dialog: dialog.accept('Renamed' if dialog.type == 'prompt' else None))
        toggle.click()
        menu.locator('[data-action="rename"]').click()
        page.wait_for_function("state.data.accounts[0].label === 'Renamed'")
        with page.expect_download() as download:
            toggle.click()
            menu.locator('[data-action="export"]').click()
        self.assertTrue(download.value.suggested_filename.endswith('.json'))
        toggle.click()
        menu.locator('[data-action="delete"]').click()
        page.wait_for_function("state.data.accounts.length === 0")
        self.assertEqual(payload['accounts'], [])

    def test_add_and_import_dialog_cancel_restores_menu_focus(self):
        for action in ('#btnAdd', '#btnImport'):
            with self.subTest(action=action):
                page, _ = self.open_ui(shared_groups())
                page.locator('#btnAddMenu').click()
                page.locator(action).click()
                dialog = page.locator('#dlgAdd' if action == '#btnAdd' else '#dlgImport')
                self.assertTrue(dialog.is_visible())
                page.keyboard.press('Escape')
                self.assertEqual(page.evaluate('document.activeElement.id'), 'btnAddMenu')

    def test_demo_screenshots(self):
        output = Path(__file__).resolve().parents[1] / '.ref' / 'account-polish-v1.3.1'
        output.mkdir(parents=True, exist_ok=True)
        groups = [{"name": "Carbon", "buckets": [bucket("5h", 17)]},
                  {"name": "Unknown Pool", "buckets": [bucket("week", 31)]},
                  {"name": "Gemini 4 Argon", "buckets": [bucket("week", 68)]},
                  {"name": "Extra Pool", "buckets": [bucket("week", 42)]}]
        for width in (320, 360, 520):
            for theme in ('light', 'dark'):
                page, payload = self.open_ui(groups, width=width, theme=theme)
                template = payload['accounts'][0]
                payload['accounts'] = [dict(copy.deepcopy(template), id=str(i), label=f'演示账号 {i + 1}',
                                            email=f'demo{i + 1}@example.invalid', current=i == 1) for i in range(3)]
                payload['current_id'] = '1'
                page.reload()
                page.locator('#list .acc').first.wait_for()
                page.screenshot(path=str(output / f'demo-{width}-{theme}.png'), full_page=True)
        (output / 'metadata.json').write_text(json.dumps({"fixtures": "synthetic example.invalid accounts; no real authentication", "widths": [320, 360, 520], "themes": ["light", "dark"], "browser": "headless Chromium --enable-gpu"}, ensure_ascii=False, indent=2), encoding='utf-8')

    def test_email_as_display_name_is_not_duplicated(self):
        page, payload = self.open_ui(shared_groups(), width=320)
        email = 'a-very-long-account-address-that-needs-ellipsis@example.invalid'
        payload['accounts'][0].update(label=email, email=email)
        page.reload()
        card = page.locator('.acc')
        self.assertIn(email, card.locator('.acc-name').get_attribute('title'))
        self.assertEqual(card.locator('.acc-email').count(), 0)
        self.assertEqual(card.inner_text().count(email), 1)

    def test_full_sync_time_is_inline_and_does_not_block_avatar_drag(self):
        for width, theme, lang in [(320, "light", "zh"), (360, "dark", "en"), (520, "light", "zh")]:
            with self.subTest(width=width, theme=theme, lang=lang):
                page, payload = self.open_ui(shared_groups(), width=width, theme=theme, lang=lang,
                    quota_extra={"fetched_at": "2026-11-03T08:30:45Z"})
                email = "a-very-long-account-address-that-needs-ellipsis@example.invalid"
                payload["accounts"][0]["email"] = email
                page.reload()
                address = page.locator(".acc-email")
                address.wait_for()
                self.assertEqual(address.get_attribute("title"), email)
                if width <= 360:
                    self.assertTrue(address.evaluate("e => e.scrollWidth > e.clientWidth"))
                sync = page.locator(".acc-sync")
                self.assertIn("2026-11-03 16:30:45", sync.locator("time").inner_text())
                self.assertIsNone(sync.get_attribute('tabindex'))
                self.assertIsNone(sync.get_attribute('title'))
                self.assertEqual(sync.get_by_role('tooltip', include_hidden=True).count(), 0)
                self.assertTrue(sync.evaluate("""e => {
                    const time = e.querySelector('time').getBoundingClientRect();
                    const actions = e.parentElement.querySelector('.acc-refresh').getBoundingClientRect();
                    return time.right < actions.left;
                }"""))
                sync.hover()
                self.assertEqual(page.locator('.acc-sync-detail').count(), 0)
                self.assertLessEqual(sync.evaluate('e => e.scrollWidth - e.clientWidth'), 1)
                self.prepare_order_accounts(page, payload)
                card = page.locator('[data-account-id="0"]')
                card.locator('.acc-sync').hover()
                avatar = self.order_handle(page, '0')
                self.assertTrue(avatar.evaluate('''e => {
                    const r = e.getBoundingClientRect();
                    return e.contains(document.elementFromPoint(r.x + r.width / 2, r.y + r.height / 2));
                }'''))
                target = page.locator('[data-account-id="1"]')
                avatar.drag_to(target, target_position={'x': 80, 'y': target.bounding_box()['height'] - 5})
                page.wait_for_function("state.data.account_order?.join() === '1,0,2,3,4' && !ui.orderSaving")
                self.assertEqual(self.card_order(page), ['2', '1', '0', '3', '4'])
                self.assertEqual(page.locator('.dragging,.drop-before,.drop-after').count(), 0)

    def test_missing_live_plan_does_not_restore_old_ultra_badge(self):
        page, payload = self.open_ui(shared_groups(), quota_extra={"tier": "Google AI Ultra"})
        account = payload["accounts"][0]
        account["plan_type"] = "ultra-tier"
        page.reload()
        page.locator(".tier-ultra").wait_for()
        account["quota"].update(tier="", fetched_at="2099-01-01T00:00:00Z")
        page.locator(".acc-refresh").click()
        page.locator(".tier-badge").wait_for(state="detached")
        self.assertEqual(page.locator(".qbar").count(), 4)
        account["quota"].update(tier="Google AI Pro", fetched_at="2099-01-02T00:00:00Z")
        page.locator(".acc-refresh").click()
        page.locator(".tier-pro").wait_for()

    def test_inactive_team_login_binds_without_a_percentage(self):
        page, payload = self.open_ui([], quota_extra={"tier": "", "fetched_at": None})
        payload.update(quota_profiles_supported=True, current_id=None)
        account = payload["accounts"][0]
        account.update(current=False, quota_authorized=False)
        page.reload()
        page.locator(".acc").wait_for()
        def completed(route):
            account.update(quota_authorized=True)
            account["quota"].update(summary_kind="team", checked_at_ms=100,
                                    fetched_at="2026-12-21T01:00:00Z")
            route.fulfill(json={"status": "authorized", "account": account})
        page.route("**/api/quota/authorize", lambda route: route.fulfill(json={"status": "pending"}))
        page.route("**/api/quota/auth_status", completed)
        page.locator(".acc-menu-toggle").click()
        page.locator('[data-action="authorize-quota"]').click()
        page.locator(".quota-summary").filter(has_text="Gemini 团队额度").wait_for(timeout=7500)
        self.assertTrue(page.evaluate("state.data.accounts[0].quota_authorized"))
        self.assertEqual(page.locator("#toast").inner_text(), "额度查询已授权")
        page.reload()
        page.on("dialog", lambda dialog: dialog.accept())
        page.locator(".btn-switch").click()
        page.locator(".acc.current .q-info").wait_for(timeout=5000)
        self.assertEqual(page.locator(".q-error, .q-empty, [role=progressbar]").count(), 0)

    def test_team_summary_and_return_to_percentage_quota(self):
        page, payload = self.open_ui([], width=320, quota_extra={
            "summary_kind": "unspecified", "tier": "Gemini Team Standard"})
        self.assertEqual(page.locator(".tier-badge").inner_text(), "TEAM")
        self.assertIn("Gemini 团队额度", page.locator(".q-info").inner_text())
        self.assertEqual(page.locator(".q-empty, .q-error, [role=progressbar]").count(), 0)
        page.locator(".acc-expand").click()
        self.assertEqual(page.locator(".quota-summary").inner_text(), "Gemini 团队额度")
        payload["accounts"][0]["quota"].update(groups=shared_groups(), summary_kind=None,
            tier="Google AI Pro", fetched_at="2099-01-01T00:00:00Z")
        page.locator(".acc-refresh").click()
        page.locator(".tier-pro").wait_for()
        self.assertIn("99.8%", page.locator(".quota-summary").inner_text())
        self.assertEqual(page.locator(".q-info").count(), 0)

    def test_official_team_notices_have_no_fake_meters(self):
        for lang, theme in [("zh", "light"), ("en", "dark")]:
            page, _ = self.open_ui([], width=320, lang=lang, theme=theme, quota_extra={
                "tier": "Gemini Teams Standard", "summary_kind": "unspecified",
                "notices": ["gemini_quota", "third_party_payg", "unknown"]})
            self.assertEqual(page.locator(".tier-badge").inner_text(), "TEAM")
            self.assertEqual(page.locator(".q-info-row").count(), 2)
            self.assertIn("按量计费" if lang == "zh" else "Billed separately", page.locator(".q-info").inner_text())
            self.assertEqual(page.locator("[role=progressbar]").count(), 0)
            self.assertFalse(page.locator(".q-info").evaluate("e => e.scrollWidth > e.clientWidth"))

    def test_summary_does_not_infer_team_from_empty_groups(self):
        page, _ = self.open_ui([], width=320, lang="en", theme="dark",
            quota_extra={"summary_kind": "unspecified", "tier": ""})
        self.assertIn("Synced", page.locator(".q-info").inner_text())
        self.assertEqual(page.locator(".tier-badge").count(), 0)
        self.assertEqual(page.evaluate("quotaInfoLabel({summary_kind:'team'})"), "Gemini Teams Quota")
        self.assertEqual(page.evaluate("quotaInfoLabel({summary_kind:'starter'})"), "Antigravity Starter Quota")
        self.assertEqual(page.evaluate("quotaInfoLabel({summary_kind:'workspace'})"), "Workspace AI Credits")
        self.assertEqual(page.evaluate("quotaInfoLabel({groups:[]})"), "")

    def test_new_inactive_account_shows_verification_then_refreshes_without_login(self):
        page, payload = self.open_ui([], quota_extra={"fetched_at": None})
        payload.update(quota_profiles_supported=True, current_id=None)
        account = payload["accounts"][0]
        account.update(current=False, quota_authorized=False)
        page.reload()
        page.locator(".acc").wait_for()
        self.assertFalse(page.locator(".acc-details").is_visible())
        link = "https://accounts.google.com/signin/continue?fixture=1"
        pending = copy.deepcopy(account)
        pending["quota_authorized"] = True
        pending["quota"].update(error="verification", error_code="VALIDATION_REQUIRED",
                                http_status=403, validation_url=link, checked_at_ms=100)
        page.route("**/api/quota/authorize", lambda route: route.fulfill(json={"status": "pending"}))
        page.route("**/api/quota/auth_status", lambda route: route.fulfill(json={
            "status": "verification_required", "account": pending}))
        page.locator(".acc-menu-toggle").click()
        page.locator('[data-action="authorize-quota"]').click()
        page.locator(".q-verify").wait_for(timeout=7000)
        self.assertEqual(page.locator(".q-verify").get_attribute("href"), link)
        self.assertFalse(page.locator(".acc-expand").is_visible())
        self.assertTrue(page.evaluate("state.data.accounts[0].quota_authorized"))
        self.assertEqual(page.locator("#toast").inner_text(), "需要验证账号")
        page.evaluate("loadState()")
        self.assertTrue(page.locator(".q-verify").is_visible())
        account.update(quota_authorized=True)
        account["quota"].update(groups=shared_groups(), fetched_at="2026-12-17T10:00:00Z", checked_at_ms=200)
        page.locator(".acc-refresh").click()
        page.locator(".quota-summary-item").first.wait_for()
        self.assertEqual(page.locator(".q-verify").count(), 0)
        page.evaluate("old => { if (mergeAccountQuota(old)) render(); }", pending)
        self.assertEqual(page.locator(".q-verify").count(), 0)
        self.assertEqual(page.locator(".quota-summary-item").count(), 2)

    def test_verification_opens_only_the_official_link_and_refresh_can_recover(self):
        url = "https://accounts.google.com/v3/signin/continue?fixture=1&continue=https%3A%2F%2Fdevelopers.google.com%2F"
        for theme, lang in [("light", "zh"), ("dark", "en")]:
            with self.subTest(theme=theme, lang=lang):
                page, payload = self.open_ui([], theme=theme, lang=lang, error="verification needed", quota_extra={
                    "http_status": 403, "error_code": "VALIDATION_REQUIRED", "validation_url": url})
                # Intercept the native opener; no real browser or account is opened.
                page.evaluate("window.openedUrls = []; window.__TAURI__ = {opener:{openUrl: async url => window.openedUrls.push(url)}}")
                link = page.locator(".q-verify")
                self.assertIn("验证账号" if lang == "zh" else "Verify account", link.inner_text())
                link.click()
                self.assertEqual(page.evaluate("window.openedUrls"), [url])
                self.assertNotIn("gemini-cli", page.locator(".q-error").inner_text())
                self.assertEqual(page.locator(".qbar").count(), 0)
                self.assertFalse(page.locator(".q-error").evaluate("e => e.scrollWidth > e.clientWidth"))
                payload["accounts"][0]["quota"] = {"error": "", "groups": shared_groups(), "fetched_at": "2099-01-01T00:00:00Z"}
                page.locator(".acc-refresh").click()
                page.locator(".q-error").wait_for(state="hidden")
                self.assertEqual(page.locator(".q-error").count(), 0)
                self.assertEqual(page.locator(".qbar").count(), 4)

    def test_verification_without_a_safe_url_shows_manual_recovery(self):
        for url in ["", "javascript:alert(1)", "https://accounts.google.com.evil.invalid/",
                    "https://user@accounts.google.com/", "https://accounts.google.com:444/"]:
            with self.subTest(url=url):
                page, _ = self.open_ui([], error="verification needed", quota_extra={
                    "http_status": 403, "error_code": "VALIDATION_REQUIRED", "validation_url": url})
                self.assertEqual(page.locator(".q-verify").count(), 0)
                self.assertIn("官方 Antigravity", page.locator(".q-error").inner_text())

    def test_layout_in_both_themes_and_languages_at_small_window_sizes(self):
        for width, theme, lang in [(360, "light", "zh"), (410, "dark", "zh"), (360, "light", "en")]:
            with self.subTest(width=width, theme=theme, lang=lang):
                groups = three_groups()
                # Exercise both tomorrow's longest Chinese time and a later short date.
                groups[0]['buckets'][0]['reset'] = (datetime.now(timezone.utc) + timedelta(days=3)).isoformat()
                groups[0]['buckets'][1]['reset'] = (datetime.now(timezone.utc) + timedelta(days=1)).isoformat()
                page, _ = self.open_ui(groups, width=width, theme=theme, lang=lang)
                overflow = page.locator(".quota-grid").evaluate("""root => ({
                    grid: root.scrollWidth > root.clientWidth + 1,
                    text: [...root.querySelectorAll('.qtitle,.qpct,.qreset')]
                        .filter(e => e.scrollWidth > e.clientWidth + 1).map(e => e.textContent)
                })""")
                self.assertEqual(overflow, {"grid": False, "text": []})
                geometry = page.locator(".quota-table td:not(.qmissing)").evaluate_all("""cells => cells.map(cell => {
                    const time = cell.querySelector('.qreset').getBoundingClientRect();
                    const pct = cell.querySelector('.qpct').getBoundingClientRect();
                    const bar = cell.querySelector('.qbar').getBoundingClientRect();
                    const bounds = cell.getBoundingClientRect();
                    return {sameLine: Math.abs((time.y + time.height / 2) - (pct.y + pct.height / 2)) < 1,
                        separate: time.right + 3 <= pct.left, inside: pct.right <= bounds.right + 1,
                        barBelow: bar.top >= Math.max(time.bottom, pct.bottom)};
                })""")
                for cell in geometry:
                    self.assertEqual(cell, {"sameLine": True, "separate": True, "inside": True, "barBelow": True})
                output = Path(self.artifacts.name)
                page.locator('.acc').screenshot(path=str(output / f"quota-inline-time-{width}-{theme}-{lang}.png"))


if __name__ == "__main__":
    unittest.main()
