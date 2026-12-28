// Run with cargo test -p hisyocode-server phone_send_webkit -- --ignored --nocapture
// A prompt appears and the composer clears at once, however long the PC takes to accept it.
const assert = require("node:assert/strict");
const { devices, webkit } = require("playwright");

async function main() {
  const browser = await webkit.launch();
  try {
    const page = await browser.newPage({ ...devices["iPhone 13"], colorScheme: "dark", serviceWorkers: "block" });
    page.setDefaultTimeout(8000);
    const errors = [];
    page.on("pageerror", error => errors.push(error.message));
    await page.routeWebSocket("**/phone", socket => socket.close());

    const messages = ["続けて"];
    const sends = [];
    let queue = [];
    let releaseHistory;
    let history = new Promise(resolve => { releaseHistory = resolve; });
    let statusReads = 0;
    let refreshing = false;
    let historyReads = 0;
    let answer = async () => ({ body: { queued: false } });
    await page.route("**/phone", async route => {
      const { id, method, body } = route.request().postDataJSON();
      if (method === "phone.status") statusReads++;
      if (method === "phone.detail" && body.before == null) {
        historyReads++;
        await history;
      }
      if (method === "phone.send") {
        sends.push({ id: body.sendId, text: body.parts[0].text });
        const reply = await answer(body);
        if (!reply) return route.abort();
        return route.fulfill({ json: { id, ...reply } });
      }
      // The conversation below changes without the server knowing, so always ask for the full reply.
      const response = await route.fetch({ postData: { id, method, body: { ...body, known: undefined } } });
      const result = await response.json();
      delete result.body?.etag;
      if (method === "phone.detail") {
        result.body.turns = body.before === 0 ? [] : messages.map((text, index) => ({ index, items: [{ kind: "user", text }, { kind: "assistant", text: `返信 ${index}` }] }));
        result.body.thread.status = refreshing ? "running" : "completed";
        result.body.thread.statusLabel = refreshing ? "実行中" : "完了";
        result.body.totalTurns = messages.length;
        result.body.queue = queue;
        result.body.canSend = true;
      }
      return route.fulfill({ response, json: result });
    });

    await page.goto(process.argv[2]);
    await page.locator("a.thread").first().click();

    const prompt = page.locator("#prompt");
    const outbox = page.locator("#outbox .message.user");
    const press = async text => {
      await prompt.fill(text);
      return page.evaluate(() => {
        const started = performance.now();
        document.querySelector("#send").click();
        return { ms: performance.now() - started, left: document.querySelector("#prompt").textContent,
          shown: [...document.querySelectorAll("#outbox .message.user p")].map(node => node.textContent) };
      });
    };
    const until = async check => {
      for (let n = 0; n < 200 && !check(); n += 1) await page.waitForTimeout(25);
      assert.ok(check());
    };

    // A cold open can send while the first history page takes longer than the normal RPC timeout.
    await page.getByText("会話を読み込み中", { exact: true }).waitFor();
    await page.waitForTimeout(10100);
    assert.ok(statusReads > 0);
    assert.equal(historyReads, 1);
    assert.equal(await page.locator("#connection").isVisible(), false);
    await press("履歴を待たずに送る");
    await until(() => sends.length === 1);
    assert.equal(sends[0].text, "履歴を待たずに送る");
    messages.push(sends[0].text);
    releaseHistory();
    await page.getByText("返信 0").waitFor();
    await outbox.waitFor({ state: "detached" });
    sends.length = 0;

    // A cached conversation becomes interactive again before its history refresh finishes.
    history = new Promise(resolve => { releaseHistory = resolve; });
    statusReads = 0;
    refreshing = true;
    await page.reload();
    await page.getByText("返信 0").waitFor();
    await until(() => statusReads > 0);
    await page.locator('#thread-status[data-status="running"]', { hasText: '実行中' }).waitFor();
    await page.getByText("返信 0").waitFor();
    await page.waitForFunction(() => !document.querySelector("#compose").inert);
    await prompt.fill("書きかけ");
    releaseHistory();
    await prompt.fill("");

    // The PC is slow. An older message with the same text must not hide the new one.
    let release;
    const gate = new Promise(resolve => { release = resolve; });
    answer = async () => { await gate; return { body: { queued: false } }; };
    const first = await press("続けて");
    assert.equal(first.left, "");
    assert.deepEqual(first.shown, ["続けて"]);
    assert.ok(first.ms < 100, `took ${first.ms} ms`);
    const second = await press("次も");
    assert.deepEqual(second.shown, ["続けて", "次も"]);
    await page.waitForTimeout(1500);
    assert.equal(await outbox.count(), 2);
    assert.equal(sends.length, 1, "the second prompt waits for the first");
    if (process.env.HISYOCODE_SEND_SCREENSHOT) await page.screenshot({ path: process.env.HISYOCODE_SEND_SCREENSHOT });
    release();
    await until(() => sends.length === 2);
    assert.equal(sends[1].text, "次も");
    messages.push("続けて");
    await page.getByText("返信 2").waitFor();
    assert.deepEqual(await outbox.locator("p").allTextContents(), ["次も"]);
    queue = [{ id: sends[1].id, text: "次も", images: 0, error: null }];
    await page.locator("#queue .queued").waitFor();
    assert.equal(await outbox.count(), 0);
    queue = [];

    // A lost connection retries with the same ID.
    let failures = 2;
    answer = async () => failures-- > 0 ? null : { body: { queued: false } };
    sends.length = 0;
    await press("届くまで");
    await until(() => sends.length === 3);
    assert.equal(new Set(sends.map(send => send.id)).size, 1);
    messages.push("届くまで");
    await outbox.waitFor({ state: "detached" });
    assert.equal(await page.getByText("届くまで", { exact: true }).count(), 1);

    // A refusal keeps the text.
    answer = async () => ({ error: "このスレッドに送れません" });
    await press("戻す文");
    await page.locator("#outbox .status-error").waitFor();
    await prompt.fill("書きかけ");
    await page.locator("#outbox").getByRole("button", { name: "入力欄に戻す" }).click();
    assert.equal(await outbox.count(), 0);
    assert.equal(await prompt.evaluate(node => node.textContent), "書きかけ\n\n戻す文");
    assert.deepEqual(errors, []);
    console.log(`WebKit send passed (shown in ${first.ms.toFixed(1)} ms while the PC had not answered)`);
  } finally {
    await browser.close();
  }
}

main().catch(error => { console.error(error); process.exitCode = 1; });
