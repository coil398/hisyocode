// Run with cargo test -p hisyocode-server phone_live_updates_webkit -- --ignored --nocapture
// Live updates must change only what is new. Rebuilt nodes restart their animation and blank their images.
const assert = require("node:assert/strict");
const { devices, webkit } = require("playwright");

const png = Buffer.from("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==", "base64");
const item = (kind, text, detail) => ({ kind, text, detail });
const image = { id: "a".repeat(64), label: "画面", name: "screen.png" };

async function main() {
  const browser = await webkit.launch();
  try {
    const page = await browser.newPage({ ...devices["iPhone 13"], colorScheme: "dark", serviceWorkers: "block" });
    page.setDefaultTimeout(8000);
    const errors = [];
    page.on("pageerror", error => errors.push(error.message));
    await page.routeWebSocket("**/phone", socket => socket.close());

    let step = 0;
    let growing = "tools";
    let busy = 0;
    let broken = false;
    const command = n => item("command", `cat ${n}`, `output ${n}`);
    const turn = () => {
      const items = [item("user", "確認してください"), item("assistant", "先に調べます。")];
      const count = growing === "tools" ? 3 + step : 3;
      for (let n = 0; n < count; n += 1) items.push(command(n));
      items.push({ kind: "toolImages", text: "", images: [image] });
      if (growing === "text") {
        items.push(item("assistant", ["### 結果", "最初の段落", "```js\nconst fixed = true;\n```", "続き " + "文".repeat(step)].join("\n\n")));
      }
      return {
        index: 0, items, work_logs: { 2: `${count} 件の作業` },
        work_log_times: { 2: { startedAt: Date.now() - 60_000 } },
        activity: { text: "テストを実行中" },
      };
    };
    await page.route("**/phone/thumbnail/*", route => route.fulfill({ contentType: "image/png", body: png }));
    await page.route("**/phone", async route => {
      const frame = route.request().postDataJSON();
      const { method } = frame;
      if (method === "phone.detail" && (busy || broken)) {
        if (busy) busy -= 1;
        return route.fulfill({ json: { id: frame.id, error: broken ? "会話が見つかりません" : "PC が応答しませんでした" } });
      }
      // Every reply here is new, so never ask whether the last one still holds.
      delete frame.body.known;
      const response = await route.fetch({ postData: frame });
      const result = await response.json();
      if (method === "phone.detail") {
        step += 1;
        result.body.turns = [turn()];
        result.body.totalTurns = 1;
        result.body.thread.status = "running";
      }
      if (method === "phone.list") {
        step += 1;
        const threads = result.body.sections ? result.body.sections.flatMap(section => section.threads) : result.body.flatMap(project => project.threads);
        threads.forEach((thread, index) => {
          thread.status = index ? "completed" : "running";
          thread.elapsed = `2:${String(step % 60).padStart(2, "0")}`;
        });
      }
      return route.fulfill({ response, json: result });
    });

    // Marks the nodes on screen and reports how many are gone, and whether the motion ran without a restart.
    const watch = async (selectors, next) => {
      await page.evaluate(selectors => {
        const marked = window.marked = selectors.map(selector => [selector, document.querySelector(selector)]);
        for (const [selector, node] of marked) if (!node) throw new Error(`missing ${selector}`);
        window.restarts = 0;
        let last = 0;
        const frame = () => {
          const node = document.querySelector(window.moving);
          const time = node?.getAnimations({ subtree: true })[0]?.currentTime;
          if (time == null || time < last) window.restarts += 1;
          last = time ?? 0;
          window.frame = requestAnimationFrame(frame);
        };
        frame();
      }, selectors);
      const from = step;
      while (step < from + 5) await page.waitForTimeout(50);
      await next?.();
      return page.evaluate(() => {
        cancelAnimationFrame(window.frame);
        return { replaced: window.marked.filter(([, node]) => !node.isConnected).map(([selector]) => selector), restarts: window.restarts };
      });
    };
    const moving = async selector => {
      await page.evaluate(selector => { window.moving = selector; }, selector);
      await page.waitForFunction(selector => document.querySelector(selector)?.getAnimations({ subtree: true }).length, selector);
    };
    const results = {};

    await page.goto(process.argv[2]);
    await page.locator("a.thread .elapsed").first().waitFor();
    await page.getByText("接続しました", { exact: true }).waitFor({ state: "hidden" });
    await moving("a.thread .elapsed");
    const before = await page.locator("a.thread .elapsed").first().textContent();
    results.list = await watch(["a.thread", "a.thread .elapsed", "a.thread .provider-mark"]);
    assert.notEqual(await page.locator("a.thread .elapsed").first().textContent(), before);

    await page.locator("a.thread").first().click();
    await moving(".work-current");
    results.header = await watch([".work", ".work-current", ".image-gallery img"]);
    // Opening the work scrolls its header away, where it does not move.
    await page.locator(".work > summary").click();
    await page.locator(".work-entry > summary").first().click();
    const tools = await watch([".work", ".work-entry[open]", ".image-gallery img"]);
    results.tools = { ...tools, restarts: 0 };
    assert.ok(await page.locator(".work-entry").count() > 7, "new work is added");
    assert.equal(await page.locator(".work > summary .work-label").first().textContent(),
      `${await page.locator(".work-entry").count()} 件の作業`);

    growing = "text";
    await page.getByText("最初の段落", { exact: true }).waitFor();
    await page.locator(".work > summary").click();
    await page.locator("#activity-label").scrollIntoViewIfNeeded();
    await moving("#activity-label");
    results.text = await watch([".message.assistant h4", ".message.assistant .code-block", ".image-gallery img"]);
    const reply = page.locator(".message.assistant").last();
    assert.match(await reply.innerText(), /続き 文文/);
    assert.equal(await reply.locator(".message-actions").count(), 1);
    // The actions quote the whole text it now has.
    await reply.getByRole("button", { name: "引用", includeHidden: true }).evaluate(node => node.click());
    assert.match(await page.locator("#prompt").innerText(), /続き 文文/);

    // A PC that is briefly busy keeps the conversation without a message, and updates continue.
    busy = 3;
    const shown = await page.locator("#turns").innerText();
    while (busy) {
      assert.equal(await page.locator("#error").isVisible(), false);
      assert.ok((await page.locator("#turns").innerText()).startsWith(shown.slice(0, 20)));
      await page.waitForTimeout(50);
    }
    const resumed = step;
    while (step < resumed + 2) await page.waitForTimeout(50);
    assert.equal(await page.locator("#error").isVisible(), false);
    // Any other refresh error is shown, and goes away with the next reply.
    broken = true;
    await page.locator("#error").getByText("会話が見つかりません").waitFor();
    broken = false;
    await page.locator("#error").waitFor({ state: "hidden" });

    console.log(JSON.stringify(results));
    for (const [name, result] of Object.entries(results)) {
      assert.deepEqual(result, { replaced: [], restarts: 0 }, name);
    }
    assert.deepEqual(errors, []);
  } finally {
    await browser.close();
  }
}

main().catch(error => { console.error(error); process.exitCode = 1; });
