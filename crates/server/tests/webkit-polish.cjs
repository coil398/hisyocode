// Run with the generated asset directory and a screenshot directory. Both color schemes run at once.
const assert = require("node:assert/strict");
const fs = require("node:fs");
const http = require("node:http");
const path = require("node:path");
const { devices, webkit } = require("playwright");

const [generated, output] = process.argv.slice(2);
if (!generated || !output) throw new Error("Usage: node webkit-polish.cjs <generated-assets> <screenshots>");
const source = path.join(__dirname, "../webapp");
fs.mkdirSync(output, { recursive: true });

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
    [".heading h1", 4.5],
    ["#context", 4.5],
    ["#search", 4.5],
    [".thread-title", 4.5],
    [".thread-subtitle", 4.5],
    [".thread-trailing", 4.5],
    [".project-toggle", 4.5],
    [".project-count", 4.5],
    ["button:not(:disabled, .round-button, .pill, .thread-title)", 4.5],
    [".line-button", 4.5],
    [".approval-title", 4.5],
    [".approval", 3, "borderTopColor"],
    [".bubble", 4.5],
    [".assistant :is(th, td, code, a)", 4.5],
    [".code-block pre", 4.5],
    [".code-bar", 4.5],
    [".settings-group h3", 4.5],
    [".settings-row label", 4.5],
    [".pick-value", 4.5],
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

// Watching starts before the action, so a busy machine cannot miss a short transition.
async function motionFrames(page, shot, selector, name, property, start) {
  const locator = page.locator(selector);
  const paused = page.evaluate(selector => new Promise(resolve => {
    const poll = () => {
      const animations = (document.querySelector(selector)?.getAnimations() || [])
        .filter(animation => animation.effect.getTiming().iterations === 1);
      if (!animations.length) return requestAnimationFrame(poll);
      for (const animation of animations) animation.pause();
      resolve(Math.max(...animations.map(animation => animation.effect.getTiming().duration)));
    };
    poll();
  }), selector);
  await start();
  const duration = await Promise.race([paused, new Promise((_, reject) =>
    setTimeout(() => reject(new Error(`${name} did not animate`)), 6000))]);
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

async function checkTargets(page) {
  const small = await page.evaluate(() => Array.from(document.querySelectorAll("button, a, select, summary, input"))
    .filter(node => node.checkVisibility({ opacityProperty: true }) && !node.closest(".sr-only, .file-link, dialog:not([open])"))
    .filter(node => !document.querySelector("dialog[open]") || node.closest("dialog[open]"))
    .map(node => [node.id || node.className || node.textContent, node.getBoundingClientRect()])
    .filter(([, box]) => box.width < 44 || box.height < 44)
    .map(([name, box]) => `${name} ${box.width}x${box.height}`));
  assert.deepEqual(small, [], "touch targets below 44px");
}

const color = (page, name) => page.evaluate(name => {
  const probe = document.createElement("span");
  probe.style.color = `var(${name})`;
  document.body.append(probe);
  const { color } = getComputedStyle(probe);
  probe.remove();
  return color;
}, name);

function serve(request, response, turns) {
  const url = new URL(request.url, "http://localhost");
  if (url.pathname === "/" || url.pathname.startsWith("/webapp/")) {
    const name = url.pathname === "/" ? "index.html" : path.basename(url.pathname);
    const built = path.join(generated, name);
    const mime = { ".html": "text/html", ".css": "text/css", ".js": "text/javascript", ".png": "image/png" };
    response.setHeader("Content-Type", mime[path.extname(name)] || "application/json");
    return fs.createReadStream(fs.existsSync(built) ? built : path.join(source, name))
      .on("error", () => response.end()).pipe(response);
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
          { id: "patch", kind: "approval", detail: "crates/server/webapp/css/base.css\nヘッダーと送信欄の表示を確認", buttons: true, questions: [] },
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
}

async function run(browser, colorScheme) {
  // Each scheme edits its own turns.
  const live = structuredClone(turns);
  const server = http.createServer((request, response) => serve(request, response, live));
  await new Promise(resolve => server.listen(0, "127.0.0.1", resolve));
  const origin = "http://127.0.0.1:" + server.address().port;
  const options = {
    ...devices["iPhone 13"], viewport: { width: 390, height: 844 }, colorScheme,
    serviceWorkers: "block", reducedMotion: "reduce",
  };
  const screenshot = (page, name) => page.screenshot({ path: path.join(output, `${name}-${colorScheme}.png`), scale: "css" });
  try {
    // Capture the static page without making screenshot wait on a blocked script.
    const firstPaint = await browser.newPage({ ...options, javaScriptEnabled: false });
    await firstPaint.goto(origin);
    await firstPaint.locator("#startup-progress").waitFor();
    await screenshot(firstPaint, "first-paint");
    await firstPaint.close();

    const page = await browser.newPage(options);
    page.setDefaultTimeout(6000);
    const errors = [];
    page.on("pageerror", error => errors.push(error.message));
    await page.routeWebSocket("**/phone", socket => socket.close());
    const shot = name => screenshot(page, name);
    const moving = async action => {
      await page.emulateMedia({ reducedMotion: "no-preference" });
      await action();
      await page.emulateMedia({ reducedMotion: "reduce" });
    };
    const press = locator => locator.evaluate(node => node.click());
    const refresh = () => page.evaluate(() => document.dispatchEvent(new Event("visibilitychange")));
    let release, connecting = true, offline = false, unauthorized = false, empty = false, detailStatus;
    const firstList = new Promise(resolve => { release = resolve; });
    await page.route("**/phone", async route => {
      if (offline) return route.abort();
      if (unauthorized) return route.fulfill({ status: 401, json: {} });
      const { id, method } = route.request().postDataJSON();
      if (empty) return route.fulfill({ json: { id, body: { sections: [], projects: [project] } } });
      if (detailStatus && method === "phone.detail") {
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
    await page.locator("#startup-label").waitFor();
    const spin = () => page.locator("#startup-progress .spinner").evaluate(node => getComputedStyle(node).animationName);
    assert.equal(await spin(), "none");
    await moving(async () => assert.equal(await spin(), "spin"));
    await shot("connecting");
    connecting = false;
    release();
    await page.locator(".thread").first().waitFor();
    assert.equal(await page.locator("#connection").isVisible(), false, "a normal start reports nothing");

    await shot("list");
    await checkContrast(page);
    await checkTargets(page);
    assert.equal(await page.locator('[data-thread="codex/review"]').count(), 1);
    assert.equal(await page.locator('[data-section="workspace"]').count(), 0);
    const aligned = await page.locator('[data-section="studio"] .thread:not([data-child])').evaluateAll(links => links
      .map(link => [".thread-title", ".provider-mark"].map(part => link.querySelector(part).offsetLeft)));
    assert.ok(aligned.every(row => String(row) === String(aligned[0])));
    const trailing = await page.locator(".thread-trailing").evaluateAll(nodes =>
      nodes.map(node => Math.round(node.getBoundingClientRect().right)));
    assert.equal(new Set(trailing).size, 1, "times and states share the right edge");
    assert.equal(await page.locator(".topbar").evaluate(node => getComputedStyle(node).backgroundColor), await color(page, "--bg-rail"));
    await page.locator("#thread-list").evaluate(node => { node.scrollTop = 260; });
    await page.waitForFunction(() => document.body.hasAttribute("data-list-scrolled"));
    assert.ok(await page.evaluate(() => {
      const top = document.getElementById("thread-list").getBoundingClientRect().top;
      return [...document.querySelectorAll(".project-heading")].some(node => Math.abs(node.getBoundingClientRect().top - top) < 1);
    }), "a heading stays above its rows");
    await shot("list-scrolled");
    await page.locator("#thread-list").evaluate(node => { node.scrollTop = 0; });
    const group = '[data-section="studio"] .thread-group-shell';
    const toggle = page.locator('[data-section="studio"] .project-toggle');
    await moving(async () => {
      await motionFrames(page, shot, group, "group-close", "grid-template-rows", () => press(toggle));
      await motionFrames(page, shot, group, "group-open", "grid-template-rows", () => press(toggle));
      await motionFrames(page, shot, "#conversation", "conversation", "translate",
        () => press(page.locator('[data-thread="codex/review"]').first()));
    });

    await page.getByRole("heading", { name: "実装を確認しました" }).waitFor();
    const transcript = page.locator("#transcript");
    const top = () => transcript.evaluate(node => { node.scrollTop = 0; });
    await top();
    await shot("work-closed");
    await checkTargets(page);
    const message = transcript.locator(".message.user").first();
    const actions = message.locator(".message-actions");
    assert.equal(await actions.evaluate(node => getComputedStyle(node).opacity), "0");
    await message.locator(".bubble").click();
    assert.equal(await actions.evaluate(node => getComputedStyle(node).opacity), "1");
    for (const name of ["コピー", "引用", "新しいスレッド"]) {
      const box = await actions.getByRole("button", { name, exact: true }).boundingBox();
      assert.ok(box.width >= 44 && box.height >= 44 && box.x + box.width <= 390, name);
    }
    await shot("message-actions");
    live[0].items.push(item("assistant", "追加の返信"));
    await transcript.getByText("追加の返信").waitFor();
    assert.ok(await message.evaluate(node => node.hasAttribute("data-open")), "a live update keeps the actions open");
    await message.locator(".bubble").click();
    assert.equal(await message.evaluate(node => node.hasAttribute("data-open")), false);
    await actions.getByRole("button", { name: "コピー", exact: true }).focus();
    assert.equal(await actions.evaluate(node => getComputedStyle(node).opacity), "1", "the keyboard reaches the actions");
    await page.evaluate(() => document.activeElement.blur());
    live[0].items.pop();
    await transcript.getByText("追加の返信").waitFor({ state: "detached" });
    await top();
    await moving(async () => {
      const activity = page.locator("#activity-label");
      await activity.scrollIntoViewIfNeeded();
      await page.waitForFunction(() => getComputedStyle(document.querySelector("#activity-label")).animationName === "text-shimmer");
      const values = new Set();
      for (const time of [0, 450, 900]) {
        values.add(await activity.evaluate((node, time) => {
          const shimmer = node.getAnimations().find(animation => animation.animationName === "text-shimmer");
          shimmer.pause();
          shimmer.currentTime = time;
          return getComputedStyle(node).backgroundPosition;
        }, time));
      }
      assert.equal(values.size, 3);
      await top();
    });
    await transcript.locator(".work > summary").click();
    await transcript.getByText("コマンドを実行", { exact: true }).click();
    await transcript.getByText("npm run check", { exact: true }).waitFor();
    await top();
    await shot("work-step");
    await transcript.locator(".work > summary").click();
    await transcript.locator(".code-block").scrollIntoViewIfNeeded();
    await shot("code");
    await checkContrast(page);
    const code = transcript.locator(".code-block .scroll-x");
    const thumb = () => code.locator(".scroll-x-bar i").evaluate(node => {
      const { left, width, height } = node.getBoundingClientRect();
      return { left, width, height };
    });
    const before = await thumb();
    assert.ok(before.width >= 24 && before.height >= 3, "wide code shows its own bar");
    await code.locator("pre").evaluate(node => { node.scrollLeft = 40; });
    await page.waitForFunction(left => document.querySelector(".code-block .scroll-x-bar i").getBoundingClientRect().left > left, before.left);
    assert.equal(await page.evaluate(() => document.documentElement.scrollWidth), 390);
    await transcript.locator(".code-block").getByRole("button", { name: "コピー", exact: true }).click();
    await transcript.locator(".code-block").getByRole("button", { name: "コピーしました", exact: true }).waitFor();

    offline = true;
    await refresh();
    const strip = page.locator("#connection");
    await strip.getByText("PC と切断中", { exact: true }).waitFor();
    const [stripBox, bodyBox] = [await strip.boundingBox(), await page.locator("#conversation").boundingBox()];
    assert.ok(stripBox.y + stripBox.height <= bodyBox.y + 1, "the strip never covers the page");
    await shot("disconnected");
    offline = false;
    await refresh();
    await strip.getByText("接続しました", { exact: true }).waitFor();
    await strip.waitFor({ state: "hidden" });

    await page.locator("#back").click();
    await page.locator('[data-thread="opencode/permission"]').first().click();
    await page.getByRole("button", { name: "許可", exact: true }).waitFor();
    await shot("approval");
    await checkContrast(page);
    await checkTargets(page);
    assert.equal(await page.locator("#thread-status").textContent(), "要対応");
    assert.equal(await page.locator(".approval").evaluate(node => getComputedStyle(node).backgroundColor), await color(page, "--card"));
    await page.locator("#back").click();
    await page.locator('[data-thread="claude/release"]').first().click();
    await page.locator("#thread-status").getByText("完了", { exact: true }).waitFor();
    await moving(async () => {
      detailStatus = "failed";
      await motionFrames(page, shot, "#thread-status .state-dot", "status", "background-color", refresh);
      detailStatus = undefined;
    });
    await refresh();
    await page.locator("#thread-status").getByText("完了", { exact: true }).waitFor();

    const composer = page.locator("#compose");
    const height = () => composer.evaluate(node => node.getBoundingClientRect().height);
    const folded = await height();
    assert.ok(folded <= 48, "the empty composer is one line");
    await page.locator("#prompt").fill("一覧の余白を確認しました。");
    await page.locator("#prompt").focus();
    assert.ok(await height() > folded);
    await page.evaluate(() => {
      Object.defineProperty(visualViewport, "height", { configurable: true, value: 526 });
      visualViewport.dispatchEvent(new Event("resize"));
    });
    assert.ok(await page.locator("body").evaluate(node => node.hasAttribute("data-keyboard")));
    assert.ok(await composer.evaluate(node => node.getBoundingClientRect().bottom <= visualViewport.height + 1));
    await shot("composer-keyboard");
    await checkTargets(page);
    await page.locator("#prompt").fill("");
    await page.locator("#prompt").blur();
    await page.waitForFunction(() => !document.querySelector("#compose").hasAttribute("data-open"));
    assert.equal(await height(), folded);
    await page.evaluate(() => {
      delete visualViewport.height;
      visualViewport.dispatchEvent(new Event("resize"));
    });

    await page.locator("#thread-menu").click();
    await page.locator("#thread-settings").getByRole("button", { name: "名前の変更", exact: true }).waitFor();
    await shot("thread-menu");
    await checkContrast(page);
    await checkTargets(page);
    await page.locator("#thread-settings [data-close]").click();

    await page.locator("#back").click();
    await page.getByRole("button", { name: "新規スレッド" }).click();
    await page.locator("#launch-model-button").getByText("GPT-6", { exact: true }).waitFor();
    await page.locator("#initial-prompt").fill("次の変更を確認してください。");
    await page.locator("#initial-prompt").blur();
    await shot("new");
    await checkContrast(page);
    await checkTargets(page);
    assert.equal(await page.locator("#permission-label .pick-value").textContent(), "毎回確認");
    await moving(() => motionFrames(page, shot, "#launch-model", "sheet-open", "translate",
      () => press(page.locator("#launch-model-button"))));
    await page.locator('[data-model="gpt-6"]').click();
    await shot("new-model");
    await checkTargets(page);
    await page.locator('[data-effort="high"]').click();
    await page.locator("#launch-model").waitFor({ state: "hidden" });
    assert.match(await page.locator("#launch-model-button").getAttribute("aria-label"), /high/);
    await page.locator("#model [data-close]").click();

    await page.getByRole("button", { name: "設定", exact: true }).click();
    await page.getByRole("switch", { name: "実行中の見出し" }).waitFor();
    await shot("settings");
    await checkContrast(page);
    await checkTargets(page);
    assert.equal(await page.getByRole("heading", { name: "一般", exact: true }).count(), 0);
    assert.equal(await page.locator("#settings-back").evaluate(node => node.matches(":focus-visible")), false);
    await page.keyboard.press("Tab");
    assert.ok(await page.evaluate(() => getComputedStyle(document.activeElement).outlineWidth !== "0px"));
    await moving(() => motionFrames(page, shot, ".tab-underline", "tab", "translate",
      () => press(page.getByRole("button", { name: "この端末", exact: true }))));
    await shot("settings-device");
    await checkTargets(page);
    await page.locator("#settings-back").click();
    await page.locator("#settings").waitFor({ state: "hidden" });

    empty = true;
    await page.evaluate(() => localStorage.clear());
    await page.goto(origin + "/");
    await page.getByText("スレッドはまだありません", { exact: true }).waitFor();
    await page.locator("#empty-new-thread").waitFor();
    assert.equal(await page.locator("#list").innerText(), "");
    assert.equal(await page.locator("#settings").isVisible(), false);
    assert.equal(await page.locator("#search").isVisible(), false);
    await shot("empty");
    await moving(() => page.waitForFunction(() => document.getAnimations().length === 0));
    unauthorized = true;
    await page.evaluate(() => localStorage.clear());
    await page.goto(origin + "/");
    await page.getByRole("heading", { name: "PC をつなぐ" }).waitFor();
    await shot("pair");
    await page.locator("#pair-link").fill("https://example.invalid/");
    await page.getByRole("button", { name: "つなぐ", exact: true }).click();
    await page.getByText("PC につながりません。共有 URL と PC の接続サーバーを確認してください", { exact: true }).waitFor();
    await shot("pair-error");
    assert.deepEqual(errors, []);
    await page.close();
    console.log(`WebKit polish passed (${colorScheme})`);
  } finally {
    server.close();
  }
}

async function main() {
  const browser = await webkit.launch();
  try {
    await Promise.all(["dark", "light"].map(scheme => run(browser, scheme)));
  } finally {
    await browser.close();
  }
}

main().catch(error => { console.error(error); process.exitCode = 1; });
