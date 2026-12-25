// Run with Playwright WebKit installed:
// NODE_PATH=/path/to/node_modules cargo test -p hisyocode phone_sidebar_webkit -- --ignored --nocapture
const assert = require("node:assert/strict");
const path = require("node:path");
const { devices, webkit } = require("playwright");

const [qr, desktopJson, ungroupedJson] = process.argv.slice(2);
const pins = ["claude/h-pinned-first", "codex/h-pinned-second"];
const desktop = JSON.parse(desktopJson);
const ungrouped = JSON.parse(ungroupedJson);
const screenshots = process.env.HISYOCODE_WEBKIT_SCREENSHOTS;
const chat = '[data-thread="codex/h-main"]';
const origin = new URL(qr).origin;

function screenshot(page, name) {
  if (screenshots) return page.screenshot({ path: path.join(screenshots, `nolabel-${name}.png`), caret: "initial" });
}

function spawnScreenshot(page, name) {
  if (screenshots) return page.screenshot({ path: path.join(screenshots, `spawn-${name}.png`), caret: "initial" });
}

function rows(page) {
  return page.locator("#list [data-section]").evaluateAll(sections => sections.map(section => [
    section.dataset.section,
    section.dataset.group || null,
    section.querySelector(".section-name, h2:not(:has(button)), h3:not(:has(button))")?.textContent || "",
    Array.from(section.querySelectorAll("[data-thread]"), row => row.dataset.thread),
  ]));
}

// Playwright の待ちと往復を含めないよう、一覧の行を配置した時刻と描いた時刻をページの中で記録する。
// GPU の無い環境では影と文字の描画だけで 1 秒前後かかるので、時間の判定には配置した時刻を使う。
function recordListPaint(selector) {
  window.listReady = new Promise(resolve => {
    new MutationObserver((_, observer) => {
      if (!document.querySelector(selector)?.offsetParent) return;
      observer.disconnect();
      resolve(performance.now());
    }).observe(document, { childList: true, subtree: true, attributes: true });
  });
  window.listPainted = new Promise(resolve => {
    const tick = () => document.querySelector(selector)?.offsetParent
      ? requestAnimationFrame(() => resolve(performance.now()))
      : requestAnimationFrame(tick);
    requestAnimationFrame(tick);
  });
}

async function listTime(page) {
  return page.evaluate(async () => {
    const ready = await window.listReady;
    const painted = await window.listPainted;
    const paired = performance.getEntriesByName(location.origin + "/pair").at(-1);
    return { ready: Math.round(ready), navigation: Math.round(painted), paired: paired ? Math.round(painted - paired.responseEnd) : null };
  });
}

async function archivePreview(page) {
  await page.goto(qr);
  await page.locator('[data-thread="claude/h-running"]').click();
  await page.locator("#thread-menu").click();
  await page.locator("#archive").click();
  const confirm = page.locator("#archive-confirm[open]");
  await confirm.waitFor();
  assert.match(await confirm.locator("#archive-warnings").textContent(), /作業中/);
  await confirm.getByRole("button", { name: "キャンセル" }).click();
  await confirm.waitFor({ state: "detached" });
  assert.equal(await page.locator("#thread-settings[open]").count(), 1);

  const failCheck = route => route.request().postDataJSON()?.method === "phone.archiveStatus"
    ? route.abort("timedout") : route.continue();
  await page.route("**/phone", failCheck);
  await page.locator("#archive").click();
  await confirm.waitFor();
  assert.match(await confirm.locator("#archive-warnings").textContent(), /状態を確認できませんでした/);
  assert.equal(await confirm.getByRole("button", { name: "アーカイブする" }).isEnabled(), true);
  await confirm.getByRole("button", { name: "キャンセル" }).click();
  await confirm.waitFor({ state: "detached" });
  await page.unroute("**/phone", failCheck);

  const archiveReply = page.waitForResponse(response =>
    response.request().postDataJSON()?.method === "phone.archive");
  const visibilityDuringCheck = async route => {
    const { method } = route.request().postDataJSON();
    if (method === "phone.archiveStatus") {
      await page.evaluate(() => document.dispatchEvent(new Event("visibilitychange")));
    }
    await route.continue();
  };
  await page.route("**/phone", visibilityDuringCheck);
  await page.locator("#archive").click();
  await confirm.waitFor();
  await page.evaluate(() => document.dispatchEvent(new Event("visibilitychange")));
  await confirm.getByRole("button", { name: "アーカイブする" }).click();
  const archived = await archiveReply;
  assert.equal(archived.request().postDataJSON().body.key, "claude/h-running");
  assert.equal((await archived.json()).error, null);
  await page.locator("#thread-settings[open]").waitFor({ state: "detached" });
  await page.locator('[data-thread="codex/h-pinned-second"]').waitFor();
  await page.unroute("**/phone", visibilityDuringCheck);
}

// Edited replies start from the whole body and drop its etag, so later reads get a whole body too.
function fullReply(route) {
  const frame = route.request().postDataJSON();
  delete frame.body.known;
  return route.fetch({ postData: JSON.stringify(frame) });
}

async function refreshMenuPins(page) {
  await page.locator('[data-thread="codex/h-pinned-second"]').click();
  const reorder = async route => {
    if (route.request().postDataJSON()?.method !== "phone.list") return route.continue();
    const response = await fullReply(route);
    const reply = await response.json();
    delete reply.body.etag;
    const pinSection = reply.body.sections.find(section => section.id.endsWith("/pinned"));
    const threads = pinSection.threads.filter(thread => pins.includes(thread.key));
    assert.equal(threads.length, pins.length);
    for (const thread of threads) thread.pin = 1 - thread.pin;
    pinSection.threads.sort((a, b) => a.pin - b.pin);
    reply.body.sections.push({ id: "closed", name: "返答あり", unreadCount: 2, threads: [] });
    await route.fulfill({ response, json: reply });
  };
  await page.route("**/phone", reorder);
  await page.locator("#thread-menu").click();
  await page.locator("#thread-settings[open]").waitFor();
  assert.equal(await page.locator("#thread-pin").textContent(), "ピン解除");
  await page.locator("#thread-pin-up:disabled").waitFor();
  assert.equal(await page.locator("#thread-pin-down").isEnabled(), true);
  await page.locator("#thread-settings [data-close]").click();
  await page.locator("#back").click();
  const badge = page.locator('[data-section="closed"] .unread-count');
  await badge.waitFor();
  assert.equal(await badge.textContent(), "2");
  // A reply can still be on its way while the badge is already shown.
  await page.unrouteAll({ behavior: "wait" });
}

async function queueSidebarEdits(page) {
  const done = [];
  const blocked = [];
  let disconnected = true;
  await page.route("**/phone", async route => {
    const { id, method, body } = route.request().postDataJSON();
    if (method !== "phone.pinThread" && (method !== "phone.read" || typeof body.unread !== "boolean")) {
      await route.continue();
      return;
    }
    if (disconnected) {
      blocked.push([method, body.pin?.action ?? body.unread]);
      await route.fulfill({ status: 502, contentType: "text/html", body: "<h1>Bad Gateway</h1>" });
      return;
    }
    done.push({ method, body });
    if (done.length === 1) {
      await route.fulfill({ json: { id, error: "corrupt threads file" } });
    } else {
      await route.continue();
    }
  });

  await page.locator('[data-thread="codex/h-pinned-second"]').click();
  await page.locator("#thread-menu").click();
  await page.locator("#thread-pin-up").click();
  await page.locator("#connection").waitFor();
  await page.locator("#thread-menu").click();
  await page.locator("#thread-pin-up:disabled").waitFor();
  await page.locator("#thread-read").click();
  await page.locator("#thread-menu").click();
  await page.locator("#thread-pin").click();
  assert.deepEqual(done, []);
  assert.ok(blocked.length > 0);
  assert.ok(blocked.every(([method, action]) => method === "phone.pinThread" && action === "relative"));

  const last = page.waitForResponse(response => {
    const frame = response.request().postDataJSON();
    return response.url() === origin + "/phone" && frame?.method === "phone.pinThread" && frame.body.pin.action === "unpin";
  });
  disconnected = false;
  await page.evaluate(() => window.dispatchEvent(new Event("online")));
  await page.waitForFunction(() => document.querySelector("#error").textContent.includes("corrupt threads file"));
  assert.equal((await (await last).json()).error, null);
  assert.deepEqual(done.map(({ method, body }) => [method, body.key, body.pin?.action ?? body.unread]), [
    ["phone.pinThread", pins[1], "relative"],
    ["phone.read", pins[1], true],
    ["phone.pinThread", pins[1], "unpin"],
  ]);
  assert.equal(done[0].body.pin.target, pins[0]);
}

async function main() {
  const browser = await webkit.launch({ headless: true });
  try {
    const context = await browser.newContext({
      ...devices["iPhone 13"], viewport: { width: 390, height: 844 }, colorScheme: "dark",
      ...(process.argv.includes("--archive-preview") && { serviceWorkers: "block" }),
    });
    const page = await context.newPage();
    await page.addInitScript(recordListPaint, chat);
    page.setDefaultTimeout(8000);
    const errors = [];
    page.on("pageerror", error => errors.push(error.message));

    if (process.argv.includes("--archive-preview")) {
      await page.routeWebSocket("**/phone", socket => socket.close());
      await archivePreview(page);
      await refreshMenuPins(page);
      await queueSidebarEdits(page);
      console.log("visibilitychange archive, mobile pin refresh, ordered retry after HTML 502: passed");
      assert.deepEqual(errors, []);
      return;
    }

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
      console.log(`${theme} navigation_to_list_ms=${time.ready} navigation_to_list_paint_ms=${time.navigation} ` +
        `pair_to_list_paint_ms=${time.paired ?? "already-paired"} ` +
        `pair_to_list_response_ms=${pairedAt ? firstListAt - pairedAt : "already-paired"}`);
      const navigationWithinBudget = time.paired != null && time.ready <= 500;
      assert.deepEqual(await rows(page), desktop);
      assert.equal(await page.locator(chat + " .thread-title").textContent(), "リリース手順");
      assert.equal(await page.locator(chat + " .unread-badge").textContent(), "未読");
      assert.equal(await page.locator('[data-thread="claude/h-running"] .elapsed').textContent(), "0:12");
      assert.equal(await page.locator('[data-thread="codex/h-approval"] .state').textContent(), "要対応");
      assert.match(await page.locator('[data-thread="claude/h-running"] .thread-subtitle').textContent(), /README\.md/);
      assert.equal(await page.locator('[data-thread="codex/h-approval"] .thread-subtitle').textContent(), "承認 1");
      const long = page.locator('[data-thread="codex/h-pinned-second"]');
      assert.equal(await long.locator(".thread-subtitle").count(), 0);
      assert.match(await long.locator(".thread-trailing").textContent(), /前|たった今/);
      assert.ok(await long.locator(".thread-title").evaluate(label =>
        label.scrollWidth > label.clientWidth &&
        label.getBoundingClientRect().right <= label.nextElementSibling.getBoundingClientRect().left));
      assert.deepEqual(await long.evaluate(row => [".provider-mark", ".thread-title"].map(selector =>
        row.querySelector(selector).getBoundingClientRect().left)),
        await page.locator('[data-thread="claude/h-pinned-first"]').evaluate(row => [".provider-mark", ".thread-title"].map(selector =>
          row.querySelector(selector).getBoundingClientRect().left)));
      assert.equal(await page.getByText("外部の生ログ").count(), 0);
      await screenshot(page, `${theme}-list`);

      const detailStart = Date.now();
      await page.locator(chat).click();
      await page.getByText("リリース手順を確認します（27）", { exact: true }).waitFor();
      await listTime(page);
      console.log(`${theme} click_to_cached_history_paint_ms=${Date.now() - detailStart}`);
      // Older pages load above it, so name the turn instead of taking the first one.
      const firstMessage = page.locator("#turns > .turn", { hasText: "リリース手順を確認します（27）" }).locator(".message").first();
      await firstMessage.waitFor();
      assert.equal(await page.locator("#turns .speaker").count(), 0);
      const messageMenu = firstMessage.locator(".message-actions");
      assert.equal(await messageMenu.evaluate(node => getComputedStyle(node).opacity), "0");
      await firstMessage.locator(".bubble").click();
      await page.waitForFunction(() => {
        const actions = document.querySelector("#turns .message[data-open] > .message-actions");
        return actions && getComputedStyle(actions).opacity === "1";
      });
      await screenshot(page, `${theme}-mobile-menu`);
      await messageMenu.getByRole("button", { name: "引用" }).click();
      assert.match(await page.locator("#prompt").innerText(), /^> /);
      assert.equal(await page.locator("#turns .message[data-open]").count(), 0);
      await page.locator("#prompt").fill("");
      await firstMessage.locator(".bubble").click();
      const spawn = messageMenu.getByRole("button", { name: "新しいスレッド" });
      await spawn.waitFor();
      await spawnScreenshot(page, `mobile-menu-${theme}`);
      await spawn.click();
      await page.locator("#model[open]").waitFor();
      assert.match(await page.locator("#initial-prompt").innerText(), /^> /);
      assert.equal(await page.locator("#model-submit").getAttribute("aria-label"), "開く");
      await page.locator('#model-list [data-model="model"][aria-checked=true]').waitFor({ state: "attached" });
      assert.equal(await page.locator("#provider-options [aria-checked=true]").getAttribute("data-provider"), "codex");
      assert.equal(await page.locator("#permission").inputValue(), "Supervised");
      assert.equal(await page.locator("#project").evaluate(node => node.selectedOptions[0].textContent), "app");
      if (theme === "light") {
        const quote = await page.locator("#initial-prompt").innerText();
        await page.locator("#initial-prompt").fill(`${quote}\n続きを確認してください`);
        await spawnScreenshot(page, `new-thread-setup-${theme}`);
        const source = await page.evaluate(() => location.hash);
        await page.locator("#model-submit").click();
        await page.waitForFunction(source => location.hash !== source, source);
        await page.locator("#compose").waitFor({ state: "visible" });
        await page.locator("#prompt").waitFor({ state: "visible" });
        assert.match(await page.locator("#prompt").innerText(), /^> /);
        assert.match(await page.locator("#prompt").innerText(), /続きを確認してください/);
        await spawnScreenshot(page, `new-thread-${theme}`);
      } else {
        await spawnScreenshot(page, `new-thread-setup-${theme}`);
        await page.locator("#model [data-close]").click();
      }
      await page.mouse.move(2, 2);
      await screenshot(page, `${theme}-thread`);
      page.off("response", record);
      await page.locator("#back").click();
      if (theme === "light") await page.locator("#back").click();
      await page.locator(chat).waitFor();
      if (theme === "dark") {
        const archive = page.locator('[data-section="archive"]');
        const toggle = archive.locator(".project-toggle");
        const archived = archive.locator('[data-thread="codex/h-archive"]');
        assert.equal(await toggle.getAttribute("aria-expanded"), "false");
        await toggle.click();
        await archived.waitFor();
        assert.equal(await toggle.getAttribute("aria-expanded"), "true");
        await screenshot(page, "archive-open");
        await archived.click();
        await page.locator("#conversation").waitFor();
        await page.waitForFunction(() => document.querySelector("#turns .message"));
        assert.equal(await page.locator("#compose").isVisible(), false);
        await page.locator("#back").click();
        await archived.waitFor();
        await toggle.click();
        await archived.waitFor({ state: "hidden" });
        await page.waitForTimeout(1500);
        assert.equal(await toggle.getAttribute("aria-expanded"), "false");
        // Closing and opening again at once stays open, and so does a reload.
        await toggle.click();
        await toggle.click();
        await toggle.click();
        await page.waitForTimeout(1500);
        assert.equal(await toggle.getAttribute("aria-expanded"), "true");
        await page.reload();
        await archived.waitFor();
        await page.waitForTimeout(1500);
        assert.equal(await toggle.getAttribute("aria-expanded"), "true");
        await toggle.click();
      }
      if (theme === "dark") assert.ok(navigationWithinBudget, "QR to list exceeds 0.5 seconds");
    }

    console.log("ungroup");
    await page.locator('[data-section="workspace:1"]').waitFor({ state: "detached" });
    const actual = await rows(page);
    const expectedKeys = new Set(ungrouped.flatMap(row => row[3]));
    assert.deepEqual(actual.map(row => [row[0], row[1], row[2], row[3].filter(key => expectedKeys.has(key))]), ungrouped);
    assert.deepEqual(errors, []);
  } finally {
    await browser.close();
  }
}

main().catch(error => {
  console.error(error);
  process.exitCode = 1;
});
