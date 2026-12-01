// Install Playwright and WebKit, then run from the repository root:
// PLAYWRIGHT_BROWSERS_PATH=/path/to/browsers NODE_PATH=/path/to/node_modules cargo test -p hisyocode-server phone_webkit_smoke -- --ignored --nocapture
// Optionally set HISYOCODE_WEBKIT_SCREENSHOTS to save screenshots and
// HISYOCODE_WEBKIT_BIND to a local private IP to test an insecure HTTP origin.
const assert = require("node:assert/strict");
const path = require("node:path");
const { devices, webkit } = require("playwright");
const { tokens: { colors } } = require("../../../design-system.config.json");

const [normalQr, slowQr] = process.argv.slice(2);
const screenshots = process.env.HISYOCODE_WEBKIT_SCREENSHOTS;
const shimmerScreenshots = process.env.HISYOCODE_SHIMMER_SCREENSHOTS;

async function observe(page, name, run) {
  const errors = [];
  page.on("pageerror", error => errors.push(error.message));
  page.on("console", message => {
    if (message.type() === "error") console.log(name, "console:", message.text());
  });
  try {
    await run();
    assert.deepEqual(errors, []);
    console.log(name, "passed");
  } catch (error) {
    console.error(name, await page.locator("main").evaluate(main => ({
      title: document.title,
      height: main.offsetHeight,
      states: ["startup-progress", "pair", "thread-list", "conversation", "error"].map(id => {
        const node = document.getElementById(id);
        return [id, node.hidden, node.getBoundingClientRect().height, id === "error" ? node.textContent : ""];
      }),
    })), errors);
    throw error;
  }
}

function screenshot(page, name) {
  if (screenshots) return page.screenshot({ path: path.join(screenshots, `connbar-${name}.png`), caret: "initial" });
}

async function screenshotBoth(page, name) {
  for (const colorScheme of ["dark", "light"]) {
    await page.emulateMedia({ colorScheme });
    if (name === "connected") {
      const rgb = colors[colorScheme].success.slice(1).match(/../g).map(channel => parseInt(channel, 16));
      assert.equal(await page.locator("#connection").evaluate(node => getComputedStyle(node).color),
        `rgb(${rgb.join(", ")})`);
    }
    await screenshot(page, `${colorScheme}-${name}`);
  }
  await page.emulateMedia({ colorScheme: "dark" });
}

async function main() {
  const browser = await webkit.launch();
  try {
    // Route failures at the browser boundary while testing the live connection.
    const options = {
      ...devices["iPhone 13"], viewport: { width: 390, height: 844 }, colorScheme: "dark",
      serviceWorkers: "block",
    };
    const context = await browser.newContext(options);
    const page = await context.newPage();
    page.setDefaultTimeout(8000);
    await observe(page, "first pair and reload", async () => {
      let pairRequests = 0;
      let serverAvailable = true;
      let pageSocket;
      await page.routeWebSocket("**/phone", socket => {
        if (!serverAvailable) return socket.close();
        pageSocket = socket;
        socket.connectToServer();
      });
      page.on("request", request => { if (new URL(request.url()).pathname === "/pair") pairRequests++; });
      const paired = page.waitForResponse(response => new URL(response.url()).pathname === "/pair");
      await page.goto(normalQr);
      await page.getByText("接続中…", { exact: true }).waitFor();
      assert.equal((await paired).status(), 200);
      await page.getByText("Web thread", { exact: true }).waitFor();
      await page.getByText("接続しました", { exact: true }).waitFor();
      await screenshotBoth(page, "connected");
      await page.getByText("接続しました", { exact: true }).waitFor({ state: "hidden" });
      await screenshotBoth(page, "hidden");
      serverAvailable = false;
      await page.route("**/phone", route => serverAvailable ? route.continue() : route.abort());
      await pageSocket?.close();
      await page.evaluate(() => document.dispatchEvent(new Event("visibilitychange")));
      await page.getByText("接続中…", { exact: true }).waitFor();
      await screenshotBoth(page, "reconnecting");
      await page.getByText("PC と切断中", { exact: true }).waitFor({ timeout: 5000 });
      await screenshotBoth(page, "disconnected");
      serverAvailable = true;
      await page.evaluate(() => document.dispatchEvent(new Event("visibilitychange")));
      await page.getByText("Web thread", { exact: true }).waitFor();
      await page.getByText("接続しました", { exact: true }).waitFor();
      await screenshotBoth(page, "restored");
      await page.getByText("接続しました", { exact: true }).waitFor({ state: "hidden" });
      assert.equal(new URL(page.url()).hash, "");
      const cookie = (await context.cookies()).find(cookie => cookie.name === "hisyocode_web");
      assert.ok(cookie?.httpOnly);
      assert.equal(cookie.sameSite, "Strict");
      assert.equal(cookie.secure, false);
      await screenshot(page, "first-pair");

      const reloaded = page.waitForResponse(response => new URL(response.url()).pathname === "/phone" &&
        response.request().postDataJSON()?.method === "phone.list");
      await page.evaluate(() => localStorage.clear());
      await page.reload();
      assert.equal((await reloaded).status(), 200);
      await page.getByText("Web thread", { exact: true }).waitFor();
      assert.equal(pairRequests, 1);
      await screenshot(page, "reload");
    });
    const cookies = await context.cookies();
    await context.close();

    const slow = await browser.newPage(options);
    slow.setDefaultTimeout(8000);
    await observe(slow, "slow list", async () => {
      const firstList = slow.waitForResponse(response => new URL(response.url()).pathname === "/phone" &&
        response.request().postDataJSON()?.method === "phone.list");
      await slow.goto(slowQr);
      assert.equal((await (await firstList).json()).error, "スレッド一覧を読み込み中");
      await slow.locator("#startup-progress").waitFor();
      const loading = slow.getByText("スレッド一覧を読み込み中…", { exact: true });
      await loading.waitFor();
      assert.equal(await loading.evaluate(node => getComputedStyle(node).animationName), "text-shimmer");
      assert.equal(await loading.evaluate(node => getComputedStyle(node).backgroundClip), "text");
      await screenshot(slow, "slow-loading");
      if (shimmerScreenshots) {
        const positions = [];
        for (let frame = 1; frame <= 3; frame++) {
          await slow.waitForTimeout(300);
          await loading.waitFor();
          positions.push(await loading.evaluate(node => getComputedStyle(node).backgroundPosition));
          await slow.screenshot({ path: path.join(shimmerScreenshots, `shimmer-mobile-loading-${frame}.png`), scale: "css" });
        }
        assert.equal(new Set(positions).size, 3, `shimmer stopped moving: ${positions.join(", ")}`);
      }
      await slow.emulateMedia({ reducedMotion: "reduce" });
      assert.equal(await loading.evaluate(node => getComputedStyle(node).animationName), "none");
      await slow.emulateMedia({ reducedMotion: "no-preference" });
      await slow.getByText("Scanned thread", { exact: true }).waitFor();
      await slow.locator("#startup-progress").waitFor({ state: "hidden" });
      await screenshot(slow, "slow-list");
    });
    await slow.close();

    const rejected = await browser.newPage(options);
    rejected.setDefaultTimeout(8000);
    await observe(rejected, "used QR", async () => {
      const reply = rejected.waitForResponse(response => new URL(response.url()).pathname === "/pair");
      await rejected.goto(normalQr);
      assert.equal((await reply).status(), 401);
      await rejected.getByRole("heading", { name: "PC をつなぐ" }).waitFor();
      await rejected.getByText("PC で新しい QR を出す", { exact: true }).waitFor();
      await screenshot(rejected, "pair-failure");
    });
    await rejected.close();

    const viewport = await browser.newPage(options);
    viewport.setDefaultTimeout(8000);
    await observe(viewport, "zero visual viewport", async () => {
      await viewport.addInitScript(() => Object.defineProperty(window.visualViewport, "height", { value: 0 }));
      await viewport.goto(new URL("/", normalQr).href);
      await viewport.getByRole("heading", { name: "PC をつなぐ" }).waitFor();
      assert.ok(await viewport.locator("#pair-link").evaluate(node => {
        const { x, y, width, height } = node.getBoundingClientRect();
        return document.elementFromPoint(x + width / 2, y + height / 2) === node;
      }));
    });
    await viewport.close();

    const failedList = await browser.newPage({ ...options, storageState: { cookies, origins: [] } });
    failedList.setDefaultTimeout(8000);
    await observe(failedList, "connection lost during startup", async () => {
      let reads = 0;
      await failedList.routeWebSocket("**/phone", socket => socket.close());
      await failedList.route("**/phone", route => {
        if (++reads === 1) {
          const { id } = route.request().postDataJSON();
          return route.fulfill({ json: { id, error: "スレッド一覧を読み込み中" } });
        }
        return route.abort();
      });
      await failedList.goto(new URL("/", normalQr).href);
      await failedList.getByRole("heading", { name: "PC をつなぐ" }).waitFor();
      await failedList.getByText("PC に接続できません", { exact: true }).waitFor();
      await failedList.locator("#startup-progress").waitFor({ state: "hidden" });
      assert.equal(reads, 2);
    });
    await failedList.close();

    const brokenModule = await browser.newPage(options);
    brokenModule.setDefaultTimeout(8000);
    await observe(brokenModule, "missing module", async () => {
      await brokenModule.route("**/webapp/markdown.js", route => route.abort());
      await brokenModule.goto(new URL("/", normalQr).href);
      await brokenModule.getByRole("heading", { name: "PC をつなぐ" }).waitFor();
      await brokenModule.getByText("ウェブアプリを読み込めません。再読み込みしてください。", { exact: true }).waitFor();
      await brokenModule.locator("#startup-progress").waitFor({ state: "hidden" });
    });
    await brokenModule.close();

    const brokenStartup = await browser.newPage(options);
    brokenStartup.setDefaultTimeout(8000);
    await observe(brokenStartup, "missing startup script", async () => {
      await brokenStartup.route("**/webapp/startup.js", route => route.abort());
      await brokenStartup.goto(new URL("/", normalQr).href);
      await brokenStartup.getByRole("heading", { name: "PC をつなぐ" }).waitFor();
      await brokenStartup.getByText("読み込みが止まったら、再読み込みしてください。", { exact: true }).waitFor();
    });
  } finally {
    await browser.close();
  }
}

main().catch(error => {
  console.error(error);
  process.exitCode = 1;
});
