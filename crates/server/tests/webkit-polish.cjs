// Run with the generated asset directory, screenshot directory, and "before" or "after".
// Pass the matching webapp source directory as a fourth argument when capturing a different revision.
const assert = require("node:assert/strict");
const fs = require("node:fs");
const http = require("node:http");
const path = require("node:path");
const { devices, webkit } = require("playwright");

const [generated, output, phase, source = path.join(__dirname, "../webapp")] = process.argv.slice(2);
const after = phase === "after";
const location = { type: "local" };
const project = { id: "studio", name: "hisyocode", cwd: "/workspace/hisyocode", location };
const rows = [
  ["codex", "review", "スマホの一覧とチャット画面を整える", "hisyocode · webpolish", "running", "実行中", "2:38"],
  ["claude", "release", "次のリリースに入れる修正を確認", "hisyocode · main", "completed", "完了"],
  ["opencode", "permission", "表示の切り替えと権限の確認", "hisyocode · sidebar", "waitingApproval", "要対応"],
  ["cursor", "copy", "会話ビューのコピー操作を確認", "hisyocode · fix/copy", "completed", "完了"],
  ["devin", "docs", "インストール手順の確認と見直し", "hisyocode · docs", "failed", "失敗"],
  ["grok", "notes", "コードレビューで出た指摘を整理する", "hisyocode · notes", "completed", "完了"],
].map(([provider, threadId, title, subtitle, status, statusLabel, elapsed], index) => ({
  provider, threadId, key: provider + "/" + threadId, title, agent: provider, subtitle, location,
  status, statusLabel, elapsed, unread: index === 1 || index === 2, depth: index === 3 ? 1 : 0,
  statusHint: index === 2 ? "承認 1" : undefined,
}));
const sidebar = {
  sections: [
    { id: "working", name: "実行中", threads: rows.slice(0, 1) },
    { id: "workspace", name: "ワークスペース", threads: [] },
    { id: "studio", group: "workspace", name: "hisyocode", unreadCount: 2, threads: rows },
    { id: "other", name: "その他", threads: [...rows.slice(1), ...rows.slice(1)].map((row, index) => ({
      ...row, key: row.key + "-other-" + index, threadId: row.threadId + "-other-" + index,
    })) },
  ],
  projects: [project],
};
const review = [
  "### 実装を確認しました",
  "一覧と会話を開き、スクロールしても操作に戻れることを確認しました。",
  "1. 長いスレッド名を一覧で確認",
  "2. 作業ログとコードを開く",
  "",
  "| 項目 | ダーク | ライト |",
  "| --- | --- | --- |",
  "| 一覧 | 確認 | 確認 |",
  "| 会話 | 確認 | 確認 |",
  "",
  "```js",
  "const viewport = window.visualViewport;",
  "const bottom = viewport.offsetTop + viewport.height; // visible viewport bottom in CSS pixels",
  "const fits = composer.getBoundingClientRect().bottom <= bottom;",
  "```",
].join("\n");
const item = (kind, text, detail) => ({ kind, text, detail });
const turns = [
  { index: 0, items: [
    item("user", "変更点と確認した内容をまとめてください。"),
    item("work", "一覧と会話をそれぞれ WebKit で確認します。"),
    item("command", "npm run check", "checks passed"),
    item("assistant", review),
  ] },
];
const models = { revision: 1, entries: [{ provider: "codex", location, models: [
  { id: "gpt-6", name: "GPT-6", isDefault: true, efforts: ["medium", "high"] },
] }] };
const toggle = (id, name, value) => ({ id, name, kind: "toggle", value });
const settings = {
  categories: [
    { id: "general", name: "一般", groups: [
      { name: "機能", rows: [
        toggle("working", "実行中の見出し", true),
        toggle("autotitle", "タイトルを自動で付ける", true),
        toggle("autocomplete", "自動完了", false),
      ] },
      { name: "表示", rows: [
        toggle("plugins", "サイドバーにプラグインを出す", true),
        { id: "position", name: "プラグインの位置", kind: "select", value: "top", choices: [
          { value: "top", label: "上" }, { value: "bottom", label: "下" },
        ] },
      ] },
    ] },
    ...[["providers", "プロバイダー"], ["plugins", "プラグイン"], ["permissions", "権限"], ["project", "フォルダ"]]
      .map(([id, name]) => ({ id, name, groups: [] })),
  ],
  projects: [project], computerName: "Studio", version: "0.9.7",
};

async function checkContrast(page) {
  for (const [selector, minimum, property = "color"] of [
    ["#search", 4.5],
    [".thread-title", 4.5],
    [".thread-subtitle", 4.5],
    [".thread .state", 4.5],
    [".thread .elapsed", 4.5],
    [".approval-title", 4.5],
    [".approval", 3, "borderTopColor"],
    [".message.user", 4.5],
    [".speaker", 4.5],
    [".code-block pre", 4.5],
    [".settings-row select", 4.5],
  ]) {
    const contrasts = await page.locator(selector).evaluateAll((nodes, property) => {
      const canvas = document.createElement("canvas");
      canvas.width = canvas.height = 1;
      const ctx = canvas.getContext("2d", { willReadFrequently: true });
      const luminance = ([r, g, b]) => [r, g, b]
        .map(value => value / 255)
        .map(value => value <= .04045 ? value / 12.92 : ((value + .055) / 1.055) ** 2.4)
        .reduce((sum, value, i) => sum + value * [.2126, .7152, .0722][i], 0);
      return nodes.filter(node => node.getClientRects().length).map(node => {
        const surfaces = [];
        for (let ancestor = node; ancestor; ancestor = ancestor.parentElement) {
          surfaces.unshift(getComputedStyle(ancestor).backgroundColor);
        }
        ctx.clearRect(0, 0, 1, 1);
        for (const surface of surfaces) {
          ctx.fillStyle = surface;
          ctx.fillRect(0, 0, 1, 1);
        }
        const background = luminance(ctx.getImageData(0, 0, 1, 1).data);
        ctx.fillStyle = getComputedStyle(node)[property];
        ctx.fillRect(0, 0, 1, 1);
        const foreground = luminance(ctx.getImageData(0, 0, 1, 1).data);
        return (Math.max(foreground, background) + .05) / (Math.min(foreground, background) + .05);
      });
    }, property);
    for (const contrast of contrasts) {
      assert.ok(contrast >= minimum, `${selector} ${property}: ${contrast.toFixed(2)} < ${minimum}`);
    }
  }
}

async function motionFrames(page, shot, selector, name, property) {
  const locator = page.locator(selector);
  await page.waitForFunction(selector => document.querySelector(selector)?.getAnimations().some(animation =>
    animation.effect.getTiming().iterations === 1), selector);
  const duration = await locator.evaluate(node => {
    const animations = node.getAnimations().filter(animation => animation.effect.getTiming().iterations === 1);
    for (const animation of animations) animation.pause();
    return Math.max(...animations.map(animation => animation.effect.getTiming().duration));
  });
  const samples = new Set();
  for (const time of [0, Math.round(duration / 3), duration]) {
    const value = await locator.evaluate((node, { time, property }) => {
      for (const animation of node.getAnimations()) {
        if (animation.playState === "paused") animation.currentTime = time;
      }
      return getComputedStyle(node).getPropertyValue(property);
    }, { time, property });
    samples.add(value);
    await shot(`motion-${name}-${String(time).padStart(3, "0")}ms`);
  }
  assert.equal(samples.size, 3, `${name} ${property} did not animate: ${[...samples]}`);
  await locator.evaluate(node => {
    for (const animation of node.getAnimations()) {
      if (animation.playState === "paused") animation.finish();
    }
  });
}

async function run() {
  const browser = await webkit.launch();
  const server = http.createServer((request, response) => {
    const url = new URL(request.url, "http://localhost");
    if (url.pathname === "/" || url.pathname.startsWith("/webapp/")) {
      const name = url.pathname === "/" ? "index.html" : path.basename(url.pathname);
      const dir = ["index.html", "app.css", "manifest.webmanifest"].includes(name) ? generated : source;
      const mime = { ".html": "text/html", ".css": "text/css", ".js": "text/javascript", ".png": "image/png" };
      response.setHeader("Content-Type", mime[path.extname(name)] || "application/json");
      return fs.createReadStream(path.join(dir, name)).on("error", () => response.end()).pipe(response);
    }
    response.setHeader("Content-Type", "application/json");
    if (url.pathname === "/pair") return response.end(JSON.stringify({ deviceId: "fixture" }));
    let data = "";
    request.on("data", chunk => { data += chunk; });
    request.on("end", () => {
      const { id, method, body } = JSON.parse(data);
      let result;
      switch (method) {
        case "phone.list": result = sidebar; break;
        case "phone.detail": {
          const thread = sidebar.sections.flatMap(section => section.threads).find(row => row.key === body.key);
          const approvals = thread.status === "waitingApproval" ? [
            { id: "patch", kind: "approval", detail: "crates/server/webapp/app.css\nヘッダーと送信欄の表示を確認", buttons: true, questions: [] },
          ] : [];
          result = {
            thread, turns, approvals, totalTurns: turns.length, queue: [],
            canSend: true, canInterrupt: thread.status === "running", canSendNow: false,
            supportsImages: true, model: "GPT-6 · High",
          };
          break;
        }
        case "phone.settings": result = settings; break;
        case "phone.notifications": result = { registered: false, filters: {} }; break;
        case "phone.options": result = [{
          id: "codex", images: true, permissions: ["Supervised", "AutoEdits"],
          permissionLabels: { Supervised: "毎回確認", AutoEdits: "編集は自動" },
        }]; break;
        case "agent.models": result = models; break;
        default: result = {};
      }
      response.end(JSON.stringify({ id, body: result }));
    });
  });
  await new Promise(resolve => server.listen(0, "127.0.0.1", resolve));
  const origin = "http://127.0.0.1:" + server.address().port;
  try {
    for (const colorScheme of ["dark", "light"]) {
      const options = {
        ...devices["iPhone 13"], viewport: { width: 390, height: 844 }, colorScheme,
        serviceWorkers: "block", reducedMotion: "reduce",
      };
      const screenshot = (page, name) => page.screenshot({ path: path.join(output, `dsG-${phase}-${name}-${colorScheme}.png`), scale: "css" });
      // Capture the static page without making screenshot wait on a blocked script.
      const firstPaint = await browser.newPage({ ...options, javaScriptEnabled: false });
      await firstPaint.goto(origin);
      if (after) await firstPaint.locator("#startup-progress").waitFor();
      await screenshot(firstPaint, "first-paint");
      await firstPaint.close();

      const page = await browser.newPage(options);
      page.setDefaultTimeout(6000);
      const errors = [];
      page.on("pageerror", error => errors.push(error.message));
      await page.routeWebSocket("**/phone", socket => socket.close());
      const shot = name => screenshot(page, name);
      let release, connecting = true, unauthorized = false, empty = false, detailStatus;
      const connected = page.getByText("接続しました", { exact: true });
      const firstList = new Promise(resolve => { release = resolve; });
      await page.route("**/phone", async route => {
        if (unauthorized) return route.fulfill({ status: 401, json: {} });
        if (empty) {
          const { id } = route.request().postDataJSON();
          return route.fulfill({ json: { id, body: { sections: [], projects: [project] } } });
        }
        if (detailStatus && route.request().postDataJSON().method === "phone.detail") {
          const response = await route.fetch();
          const result = await response.json();
          result.body.thread.status = detailStatus;
          result.body.thread.statusLabel = "失敗";
          return route.fulfill({ response, json: result });
        }
        if (connecting) await firstList;
        return route.continue();
      });
      await page.goto(origin + "/#k=fixture-invite-for-webkit", { waitUntil: "commit" });
      const connection = after ? page.locator("#startup-label") : page.getByText("接続中…", { exact: true });
      await connection.waitFor();
      if (after) {
        const spinner = page.locator("#startup-progress .spinner");
        const animation = () => spinner.evaluate(node => getComputedStyle(node).animationName);
        assert.equal(await animation(), "none");
        await page.emulateMedia({ reducedMotion: "no-preference" });
        assert.equal(await animation(), "spin");
        await page.emulateMedia({ reducedMotion: "reduce" });
      }
      await shot("connecting");
      if (after) await page.emulateMedia({ reducedMotion: "no-preference" });
      connecting = false;
      release();
      await connected.waitFor();
      if (after) {
        await motionFrames(page, shot, "#connection", "toast", "opacity");
        await page.emulateMedia({ reducedMotion: "reduce" });
      }
      await shot("connected");
      await connected.waitFor({ state: "hidden" });
      await shot("list");
      if (after) {
        await checkContrast(page);
        const heights = await page.locator(".thread, .project-toggle, #new-thread").evaluateAll(nodes =>
          nodes.map(node => node.getBoundingClientRect().height));
        assert.ok(heights.every(height => height >= 44));
        assert.equal(await page.locator('[data-thread="codex/review"]').count(), 1);
        assert.equal(await page.locator('[data-section="workspace"]').count(), 0);
        const aligned = await page.locator('[data-section="studio"] .thread').evaluateAll(links => links
          .filter(link => link.style.getPropertyValue("--depth") === "0")
          .map(link => ["title", "logo"].map((_, index) => link.querySelector(index ? ".provider-mark" : ".thread-title").offsetLeft)));
        assert.ok(aligned.every(row => String(row) === String(aligned[0])));
        assert.deepEqual(await page.locator(".topbar").evaluate(node => {
          const style = getComputedStyle(node);
          return [style.backgroundColor, style.borderBottomWidth, style.backdropFilter];
        }), await page.evaluate(() => {
          const probe = document.createElement("span");
          probe.style.color = "var(--bg-rail)";
          document.body.append(probe);
          const color = getComputedStyle(probe).color;
          probe.remove();
          return [color, "1px", "none"];
        }));
      }
      await page.locator("#thread-list").evaluate(node => { node.scrollTop = 152; });
      if (after) await page.waitForFunction(() => Number(getComputedStyle(document.querySelector("#title")).opacity) > .95);
      await shot("list-compact");
      await page.locator("#thread-list").evaluate(node => { node.scrollTop = 0; });
      if (after) {
        await page.emulateMedia({ reducedMotion: "no-preference" });
        await page.locator('[data-section="studio"] .project-toggle').evaluate(node => node.click());
        await motionFrames(page, shot, '[data-section="studio"] .thread-group-shell', "group-close", "grid-template-rows");
        await page.locator('[data-section="studio"] .project-toggle').evaluate(node => node.click());
        await motionFrames(page, shot, '[data-section="studio"] .thread-group-shell', "group-open", "grid-template-rows");
        await page.emulateMedia({ reducedMotion: "reduce" });
      }

      if (after) {
        await page.emulateMedia({ reducedMotion: "no-preference" });
        await page.locator('[data-thread="codex/review"]').first().evaluate(node => node.click());
        await motionFrames(page, shot, "#conversation", "conversation", "translate");
        await page.emulateMedia({ reducedMotion: "reduce" });
      } else await page.locator('[data-thread="codex/review"]').first().click();
      await page.getByRole("heading", { name: "実装を確認しました" }).waitFor();
      const transcript = page.locator("#transcript");
      const top = () => transcript.evaluate(node => { node.scrollTop = 0; });
      await top();
      await shot("work-closed");
      if (after) {
        const bubble = transcript.locator(".message.user");
        const menu = bubble.locator(".message-actions summary");
        const box = await bubble.boundingBox();
        const target = await menu.boundingBox();
        console.log(colorScheme, { bubbleHeight: box.height, menuWidth: target.width, menuHeight: target.height });
        assert.ok(target.x >= 0 && target.x + target.width <= box.x + 1);
        assert.ok(target.width >= 44 && target.height >= 44);
        await menu.click();
        turns[0].items.push(item("assistant", "追加の返信"));
        await transcript.getByText("追加の返信").waitFor();
        assert.ok(await bubble.locator(".message-actions").evaluate(node => node.open));
        await menu.click();
        turns[0].items.pop();
        await transcript.getByText("追加の返信").waitFor({ state: "detached" });
        await top();
        await page.emulateMedia({ reducedMotion: "no-preference" });
        const activity = page.locator("#activity-label");
        await activity.scrollIntoViewIfNeeded();
        await page.waitForFunction(() => getComputedStyle(document.querySelector("#activity-label")).animationName === "text-shimmer");
        const values = new Set();
        for (const time of [0, 450, 900]) {
          values.add(await activity.evaluate((node, time) => {
            const shimmer = node.getAnimations()[0];
            shimmer.pause();
            shimmer.currentTime = time;
            return getComputedStyle(node).backgroundPosition;
          }, time));
          await shot(`motion-shimmer-${time}ms`);
        }
        assert.equal(values.size, 3);
        await top();
        await page.emulateMedia({ reducedMotion: "reduce" });
      }
      await transcript.locator(".work > summary").click();
      await top();
      await shot("work-open");
      if (after) {
        const step = transcript.getByText("コマンドを実行", { exact: true });
        await step.click();
        await transcript.getByText("npm run check", { exact: true }).waitFor();
        await shot("work-step");
      }
      await transcript.locator(".work > summary").click();
      await transcript.locator(".code-block").scrollIntoViewIfNeeded();
      await shot("code");
      if (after) {
        await checkContrast(page);
        assert.ok(await transcript.locator(".code-block pre").evaluate(node => {
          node.scrollLeft = 40;
          return node.scrollLeft > 0 && document.documentElement.scrollWidth === 390;
        }));
        await transcript.getByRole("button", { name: "コピー", exact: true }).click();
        await transcript.getByRole("button", { name: "コピーしました", exact: true }).waitFor();
      }
      await page.locator("#back").click();
      await page.locator('[data-thread="opencode/permission"]').first().click();
      await page.getByRole("button", { name: "許可", exact: true }).waitFor();
      await shot("approval");
      if (after) {
        await checkContrast(page);
        assert.equal(await page.locator("#thread-status").textContent(), "要対応");
        const approval = page.locator(".approval");
        assert.equal(await approval.evaluate(node => getComputedStyle(node).backgroundColor),
          await page.evaluate(() => {
            const probe = document.createElement("span");
            probe.style.color = "var(--card)";
            document.body.append(probe);
            const color = getComputedStyle(probe).color;
            probe.remove();
            return color;
          }));
      }
      await page.locator("#back").click();
      await page.locator('[data-thread="claude/release"]').first().click();
      if (after) {
        await page.locator("#thread-status").getByText("完了", { exact: true }).waitFor();
        await page.emulateMedia({ reducedMotion: "no-preference" });
        detailStatus = "failed";
        await page.evaluate(() => document.dispatchEvent(new Event("visibilitychange")));
        await motionFrames(page, shot, "#thread-status .state-dot", "status", "background-color");
        detailStatus = undefined;
        await page.emulateMedia({ reducedMotion: "reduce" });
        await page.evaluate(() => document.dispatchEvent(new Event("visibilitychange")));
        await page.locator("#thread-status").getByText("完了", { exact: true }).waitFor();
      }
      await page.locator("#prompt").fill("一覧の余白を確認しました。");
      await page.locator("#prompt").focus();
      await page.evaluate(() => {
        Object.defineProperty(visualViewport, "height", { configurable: true, value: 526 });
        visualViewport.dispatchEvent(new Event("resize"));
      });
      if (after) assert.ok(await page.locator("body").evaluate(node => node.hasAttribute("data-keyboard")));
      assert.ok(await page.locator("#compose").evaluate(node => node.getBoundingClientRect().bottom <= visualViewport.height + 1));
      await shot("composer-keyboard");
      await page.locator("#prompt").blur();
      await page.evaluate(() => {
        delete visualViewport.height;
        visualViewport.dispatchEvent(new Event("resize"));
      });
      await page.locator("#back").click();
      await page.getByRole("button", { name: "新規スレッド" }).click();
      await page.locator("#model-name").locator("option", { hasText: "GPT-6" }).waitFor({ state: "attached" });
      await page.locator("#initial-prompt").fill("次の変更を確認してください。");
      await page.locator("#initial-prompt").blur();
      await shot("new");
      if (after) {
        assert.equal(await page.locator("#permission option").first().textContent(), "毎回確認");
        assert.equal(await page.locator("#launch-model-button").textContent(), "GPT-6");
        await page.emulateMedia({ reducedMotion: "no-preference" });
        await page.locator("#launch-model-button").evaluate(node => node.click());
        await motionFrames(page, shot, "#launch-model", "sheet-open", "translate");
        await page.emulateMedia({ reducedMotion: "reduce" });
        await page.locator("#launch-model").waitFor();
        await page.locator("#model-name").selectOption("gpt-6");
        await page.locator("#effort").selectOption("high");
        await shot("new-model");
        await page.locator("#launch-model [data-close]").click();
        assert.match(await page.locator("#launch-model-button").getAttribute("aria-label"), /high/);
      }
      await page.locator("#model [data-close]").click();
      await page.getByRole("button", { name: "設定", exact: true }).click();
      await page.getByRole("switch", { name: "実行中の見出し" }).waitFor();
      await shot("settings");
      if (after) {
        await checkContrast(page);
        assert.equal(await page.getByRole("heading", { name: "一般", exact: true }).count(), 0);
        const back = page.locator("#settings-back");
        assert.equal(await back.evaluate(node => node.matches(":focus-visible")), false);
        await page.keyboard.press("Tab");
        assert.ok(await page.evaluate(() => getComputedStyle(document.activeElement).outlineWidth !== "0px"));
      }
      if (after) {
        await page.emulateMedia({ reducedMotion: "no-preference" });
        await page.getByRole("button", { name: "この端末", exact: true }).evaluate(node => node.click());
        await motionFrames(page, shot, ".tab-underline", "tab", "translate");
        await page.emulateMedia({ reducedMotion: "reduce" });
      } else await page.getByRole("button", { name: "この端末", exact: true }).click();
      await shot("settings-device");
      await page.locator("#settings-back").click();
      await page.locator("#settings").waitFor({ state: "hidden" });
      empty = true;
      await page.evaluate(() => localStorage.clear());
      await page.goto(origin + "/");
      await page.locator("#thread-list").waitFor();
      await connected.waitFor({ state: "hidden" });
      assert.equal(await page.locator("#list").innerText(), "");
      assert.equal(await page.locator("#settings").isVisible(), false);
      if (after) {
        await page.getByText("スレッドはまだありません", { exact: true }).waitFor();
        await page.locator("#empty-new-thread").waitFor();
        assert.equal(await page.locator("#search").isVisible(), false);
      }
      await shot("empty");
      if (after) {
        await page.emulateMedia({ reducedMotion: "no-preference" });
        await page.waitForFunction(() => document.getAnimations().length === 0);
        await page.emulateMedia({ reducedMotion: "reduce" });
      }
      unauthorized = true;
      await page.evaluate(() => localStorage.clear());
      await page.goto(origin + "/");
      await page.getByRole("heading", { name: "PC をつなぐ" }).waitFor();
      await shot("pair");
      await page.locator("#pair-link").fill("https://example.invalid/");
      await page.getByRole("button", { name: "つなぐ", exact: true }).click();
      await page.getByText(after ? "PC につながりません。共有 URL と PC の接続サーバーを確認してください" : "共有 URL を確認", { exact: true }).waitFor();
      await shot("pair-error");
      assert.deepEqual(errors, []);
      await page.close();
      console.log(`${phase} ${colorScheme}: static captures passed`);
    }
  } finally {
    await browser.close();
    server.close();
  }
}

run().catch(error => { console.error(error); process.exitCode = 1; });
