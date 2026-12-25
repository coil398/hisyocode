// Run with cargo test -p hisyocode-server phone_webkit_long_thread -- --ignored --nocapture
// See webkit-smoke.cjs for the Playwright setup. HISYOCODE_WEBKIT_SCREENSHOTS saves screenshots.
const assert = require("node:assert/strict");
const { execFileSync } = require("node:child_process");
const fs = require("node:fs");
const { request: forward } = require("node:http");
const { createServer } = require("node:https");
const os = require("node:os");
const path = require("node:path");
const { devices, webkit } = require("playwright");

const [qr, https] = process.argv.slice(2);
const http = new URL(qr).origin;
const screenshots = process.env.HISYOCODE_WEBKIT_SCREENSHOTS;
const shot = (page, name) => screenshots && page.screenshot({ path: path.join(screenshots, `long-${name}.png`) });

// Terminates TLS and forwards to the same listener, as Tailscale Serve does.
function serveHttps() {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "hisyocode-tls-"));
  const [key, cert] = ["key.pem", "cert.pem"].map(name => path.join(dir, name));
  try {
    execFileSync("openssl", ["req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "1",
      "-subj", "/CN=localhost", "-keyout", key, "-out", cert], { stdio: "ignore" });
    const proxy = createServer({ key: fs.readFileSync(key), cert: fs.readFileSync(cert) }, (request, response) => {
      request.pipe(forward(http + request.url, { method: request.method, headers: request.headers }, reply => {
        response.writeHead(reply.statusCode, reply.headers);
        reply.pipe(response);
      }));
    });
    return new Promise(resolve => proxy.listen(new URL(https).port, "localhost", () => resolve(proxy)));
  } finally {
    fs.rmSync(dir, { recursive: true });
  }
}

async function main() {
  let proxy;
  const browser = await webkit.launch();
  try {
    const context = await browser.newContext({ ...devices["iPhone 13"], serviceWorkers: "block", colorScheme: "dark", ignoreHTTPSErrors: true });
    const page = await context.newPage();
    page.setDefaultTimeout(8000);
    const errors = [];
    page.on("pageerror", error => errors.push(error.message));
    let online = true;
    const details = [];
    await page.routeWebSocket("**/phone", socket => socket.close());
    await page.route(http + "/phone", async route => {
      if (!online) return route.abort();
      const { method } = route.request().postDataJSON();
      const response = await route.fetch();
      if (method === "phone.detail") details.push((await response.body()).length);
      return route.fulfill({ response });
    });

    // Without a reachable HTTPS address the page stays usable over HTTP.
    await page.goto(qr);
    const asleep = page.locator("a.thread", { hasText: "Asleep" });
    await asleep.waitFor();
    assert.equal(new URL(page.url()).origin, http);
    assert.equal(await asleep.locator(".thread-trailing").textContent(), "スリープ 47 分");
    assert.match(await page.locator("a.thread", { hasText: "Unopened" }).locator(".thread-trailing").textContent(), /^\d+:\d\d:\d\d$/);
    await page.getByText("接続しました", { exact: true }).waitFor({ state: "hidden" });
    await shot(page, "list");

    // A turn with thousands of items opens at its end.
    await asleep.click();
    await page.getByText("reply 02999", { exact: true }).waitFor();
    assert.ok(details[0] < 260_000, `page was ${details[0]} bytes`);
    const progress = await page.locator("#phone-progress").textContent();
    assert.ok(progress.startsWith("スリープ 47 分"), progress);
    assert.ok(!/\d+:\d\d/.test(progress), progress);
    await shot(page, "opened");
    const parts = await page.locator("#turns > .turn").count();
    assert.equal(await page.getByRole("button", { name: "前の会話を表示" }).count(), 0);
    // Scrolling up loads more on its own, and what the reader was looking at stays put.
    const position = () => page.evaluate(() => {
      const top = document.querySelector("#transcript").getBoundingClientRect().top;
      window.reading ??= [...document.querySelectorAll("#turns .message")].find(node => node.getBoundingClientRect().top >= top);
      return window.reading.isConnected ? window.reading.getBoundingClientRect().top : null;
    });
    await page.locator("#transcript").evaluate(node => { node.scrollTop = 300; });
    const reading = await position();
    await page.waitForFunction(count => document.querySelectorAll("#turns > .turn").length > count, parts);
    await page.waitForTimeout(500);
    assert.ok(Math.abs(await position() - reading) <= 1, `moved from ${reading} to ${await position()}`);
    const ahead = await page.locator("#transcript").evaluate(node => [node.scrollTop / node.clientHeight, document.querySelectorAll("#turns > .turn").length]);
    console.log(`loaded ahead: ${ahead[0].toFixed(1)} screens, ${parts} to ${ahead[1]} parts`);
    assert.ok(ahead[0] >= 2 && await page.locator("#older").evaluate(node => !node.hidden), "only nearby pages load");
    // Reaching the start leaves nothing to load.
    for (let n = 0; n < 200 && await page.locator("#older").isVisible(); n += 1) {
      await page.locator("#transcript").evaluate(node => { node.scrollTop = 0; });
      await page.waitForTimeout(150);
    }
    assert.equal(await page.locator("#older").isVisible(), false);
    await page.getByText("reply 00000", { exact: true }).waitFor();
    const replies = await page.locator("#turns .message").evaluateAll(nodes =>
      nodes.map(node => Number(/reply (\d+)/.exec(node.textContent)?.[1])).filter(Number.isFinite));
    assert.ok(replies.every((n, i) => !i || n === replies[i - 1] + 1), "parts join without gaps or repeats");
    // A live update keeps the older parts.
    const loaded = await page.locator("#turns > .turn").count();
    const seen = details.length;
    while (details.length < seen + 2) await page.waitForTimeout(100);
    assert.equal(await page.locator("#turns > .turn").count(), loaded);

    // Opened conversations stay readable while the PC is unreachable.
    online = false;
    await page.locator("#back").click();
    // The notice takes 4 seconds, and leaving a page of 3000 replies is slow on a busy machine.
    await page.getByText("PC と切断中", { exact: true }).waitFor({ timeout: 30000 });
    await asleep.click();
    await page.getByText("reply 02999", { exact: true }).waitFor();
    await shot(page, "offline-saved");
    await page.locator("#back").click();
    await page.locator("a.thread", { hasText: "Unopened" }).click();
    await page.getByText("PC と切断中のため、会話を表示できません", { exact: true }).waitFor();
    assert.equal(await page.getByText("読み込み中", { exact: true }).locator("visible=true").count(), 0);
    await page.evaluate(() => Promise.all(document.getAnimations().filter(animation =>
      animation.effect.getTiming().iterations !== Infinity).map(animation => animation.finished.catch(() => {}))));
    const notice = await page.locator("#connection").boundingBox();
    const text = await page.locator("#turns > .empty-page").evaluate(node => {
      const range = document.createRange();
      range.selectNodeContents(node);
      const { top, left, right } = range.getBoundingClientRect();
      return { top, left, right: innerWidth - right };
    });
    assert.ok(text.top >= notice.y + notice.height, "the connection notice does not cover the message");
    assert.ok(Math.abs(text.left - text.right) < 2 && text.left > 0, JSON.stringify(text));
    await shot(page, "offline-unopened");

    // Reconnect from the button, then recover without one.
    online = true;
    await page.getByRole("button", { name: "つなぎ直す" }).click();
    await page.getByText("short reply", { exact: true }).waitFor();
    await page.locator("#reconnect").waitFor({ state: "hidden" });
    online = false;
    await page.getByText("PC と切断中", { exact: true }).waitFor();
    await page.getByText("short reply", { exact: true }).waitFor();
    online = true;
    await page.getByText("接続しました", { exact: true }).waitFor();

    // Once HTTPS is reachable, the paired page moves and keeps its route.
    const thread = new URL(page.url()).hash;
    proxy = await serveHttps();
    await page.reload();
    await page.waitForURL(url => url.origin === https);
    await page.getByText("short reply", { exact: true }).waitFor();
    assert.equal(new URL(page.url()).hash, thread);
    const cookie = (await context.cookies(https)).find(cookie => cookie.name === "hisyocode_web");
    assert.ok(cookie.secure && cookie.httpOnly);
    await shot(page, "https");

    // An old HTTP bookmark leads to the paired HTTPS page without another QR.
    await page.goto(http + "/");
    await page.waitForURL(url => url.origin === https);
    await page.locator("a.thread", { hasText: "Asleep" }).waitFor();
    assert.deepEqual(errors, []);
  } finally {
    await browser.close();
    proxy?.close();
  }
}

main().catch(error => { console.error(error); process.exitCode = 1; });
