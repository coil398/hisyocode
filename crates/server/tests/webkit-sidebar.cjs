// Run with Playwright WebKit installed:
// NODE_PATH=/path/to/node_modules cargo test -p hisyocode phone_sidebar_webkit -- --ignored --nocapture
const assert = require("node:assert/strict");
const path = require("node:path");
const { devices, webkit } = require("playwright");

const [qr, desktopJson, ungroupedJson] = process.argv.slice(2);
const desktop = JSON.parse(desktopJson);
const ungrouped = JSON.parse(ungroupedJson);
const screenshots = process.env.HISYOCODE_WEBKIT_SCREENSHOTS;
const chat = '[data-thread="codex/h-main"]';
const origin = new URL(qr).origin;

function screenshot(page, name) {
  if (screenshots) return page.screenshot({ path: path.join(screenshots, `nolabel-${name}.png`), caret: "initial" });
}

function rows(page) {
  return page.locator("#list [data-section]").evaluateAll(sections => sections.map(section => [
    section.dataset.section,
    section.dataset.group || null,
    section.querySelector("h2, h3")?.textContent.replace(/^›/, "") || "",
    Array.from(section.querySelectorAll("[data-thread]"), row => row.dataset.thread),
  ]));
}

async function listTime(page) {
  return page.evaluate(async () => {
    await new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve)));
    const now = performance.now();
    const paired = performance.getEntriesByName(location.origin + "/pair").at(-1);
    return { navigation: Math.round(now), paired: paired ? Math.round(now - paired.responseEnd) : null };
  });
}

async function main() {
  const browser = await webkit.launch({ headless: true });
  try {
    const context = await browser.newContext({
      ...devices["iPhone 13"], viewport: { width: 390, height: 844 }, colorScheme: "dark",
    });
    const page = await context.newPage();
    page.setDefaultTimeout(8000);
    const errors = [];
    page.on("pageerror", error => errors.push(error.message));

    for (const theme of ["dark", "light"]) {
      await page.emulateMedia({ colorScheme: theme });
      let pairedAt = 0;
      let firstListAt = 0;
      const record = response => {
        if (response.url() === origin + "/pair" && response.ok()) pairedAt = Date.now();
        if (response.url() === origin + "/phone" && response.ok() &&
            response.request().postDataJSON()?.method === "phone.list" && !firstListAt) firstListAt = Date.now();
      };
      page.on("response", record);
      if (theme === "light") await page.evaluate(() => localStorage.clear());
      await page.goto(theme === "dark" ? qr : origin);
      await page.locator(chat).waitFor();
      const time = await listTime(page);
      console.log(`${theme} navigation_to_list_paint_ms=${time.navigation} ` +
        `pair_to_list_paint_ms=${time.paired ?? "already-paired"} ` +
        `pair_to_list_response_ms=${pairedAt ? firstListAt - pairedAt : "already-paired"}`);
      const navigationWithinBudget = time.paired != null && time.navigation <= 1000;
      assert.deepEqual(await rows(page), desktop);
      assert.equal(await page.locator(chat + " .thread-title").textContent(), "リリース手順");
      assert.equal(await page.locator(chat + " .unread-badge").textContent(), "未読");
      assert.equal(await page.locator('[data-thread="claude/h-running"] .elapsed').textContent(), "0:12");
      assert.equal(await page.locator('[data-thread="codex/h-approval"] .state').textContent(), "要対応");
      assert.equal(await page.locator('[data-thread="codex/h-approval"] .status-hint').textContent(), "承認 1");
      assert.equal(await page.getByText("外部の生ログ").count(), 0);
      await screenshot(page, `${theme}-list`);

      const detailStart = Date.now();
      await page.locator(chat).click();
      await page.getByText("リリース手順を確認します（27）", { exact: true }).waitFor();
      await listTime(page);
      console.log(`${theme} click_to_cached_history_paint_ms=${Date.now() - detailStart}`);
      const firstMessage = page.locator("#turns .message").first();
      await firstMessage.waitFor();
      assert.equal(await page.locator("#turns .speaker").count(), 0);
      const messageMenu = firstMessage.locator(".message-actions");
      await messageMenu.locator("summary").click();
      await messageMenu.getByRole("button", { name: "引用" }).waitFor();
      await screenshot(page, `${theme}-mobile-menu`);
      await messageMenu.getByRole("button", { name: "引用" }).click();
      assert.match(await page.locator("#prompt").inputValue(), /^> /);
      assert.equal(await messageMenu.evaluate(node => node.open), false);
      await page.locator("#prompt").fill("");
      await page.mouse.move(2, 2);
      await screenshot(page, `${theme}-thread`);
      page.off("response", record);
      await page.locator("#back").click();
      await page.locator(chat).waitFor();
      if (theme === "dark") assert.ok(navigationWithinBudget, "QR to list exceeds 1 second");
    }

    console.log("ungroup");
    await page.locator('[data-section="workspace:1"]').waitFor({ state: "detached" });
    assert.deepEqual(await rows(page), ungrouped);
    assert.deepEqual(errors, []);
  } finally {
    await browser.close();
  }
}

main().catch(error => {
  console.error(error);
  process.exitCode = 1;
});
