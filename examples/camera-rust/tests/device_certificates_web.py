"""Browser verification against local, synthetic certificate API responses."""
import argparse
import json
import unittest

from playwright.sync_api import expect, sync_playwright


class DeviceCertificateForm(unittest.TestCase):
    url = ""

    def setUp(self):
        self.playwright = sync_playwright().start()
        self.browser = self.playwright.chromium.launch(headless=True)
        self.page = self.browser.new_page()
        self.saved = {"hub_url": "", "subdomain": "", "token_configured": False,
                      "status": {"state": "idle"}}
        self.posts = []
        self.available = True

        def api(route):
            request = route.request
            if "/api/device-certificates" in request.url:
                if not self.available:
                    route.fulfill(status=404, body="not found")
                    return
                if request.method == "POST":
                    body = request.post_data_json
                    self.posts.append(body)
                    self.saved.update(hub_url=body["hub_url"], subdomain=body["subdomain"])
                    self.saved["token_configured"] = bool(body["hub_url"])
                    self.saved["status"] = {"state": "pending" if body["hub_url"] else "idle"}
                route.fulfill(content_type="application/json", body=json.dumps(self.saved))
            else:
                route.fulfill(content_type="application/json", body="{}")

        self.page.route("**/api/**", api)

    def tearDown(self):
        self.browser.close()
        self.playwright.stop()

    def open_settings(self):
        self.page.goto(self.url)
        self.page.wait_for_load_state("networkidle")
        self.page.get_by_role("tab", name="设置", exact=True).click()

    def test_three_fields_save_without_affecting_media_configuration(self):
        self.open_settings()
        card = self.page.locator("#deviceCertificateCard")
        expect(card).to_be_visible()
        expect(card.locator("input")).to_have_count(3)
        self.page.locator("#certHubUrl").fill("https://hub.example.com:8443")
        self.page.locator("#certToken").fill("synthetic-token")
        self.page.locator("#certSubdomain").fill("camera-01")
        self.page.locator("#certSave").click()
        expect(self.page.locator("#certToken")).to_have_value("")
        self.assertEqual(self.posts, [{
            "hub_url": "https://hub.example.com:8443",
            "token": "synthetic-token", "subdomain": "camera-01",
        }])
        expect(self.page.locator("#cfgStat")).not_to_have_text("有未保存更改")
        expect(self.page.locator("#certToken")).to_have_attribute("type", "password")
        self.page.screenshot(path="/tmp/unified-cert-camera-settings.png", full_page=True)

    def test_reload_hides_token_and_clear_stops_sync(self):
        self.saved.update(hub_url="https://hub.example.com:8443",
                          subdomain="camera-01", token_configured=True)
        self.open_settings()
        expect(self.page.locator("#certToken")).to_have_value("")
        expect(self.page.locator("#certToken")).to_have_attribute(
            "placeholder", "已保存，留空保持原 Token")
        self.page.locator("#certClear").click()
        expect(self.page.locator("#certHubUrl")).to_have_value("")
        self.assertEqual(self.posts, [{"hub_url": "", "token": "", "subdomain": ""}])
        expect(self.page.locator("#certStatus")).to_have_text("尚未配置")

    def test_cpp_without_api_hides_optional_card(self):
        self.available = False
        self.open_settings()
        expect(self.page.locator("#deviceCertificateCard")).to_be_hidden()
        expect(self.page.locator("#cfgSave")).to_be_visible()


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("--url", required=True)
    args, remaining = parser.parse_known_args()
    DeviceCertificateForm.url = args.url
    unittest.main(argv=[__file__, *remaining], verbosity=2)
