const assert = require("node:assert/strict");
const fs = require("node:fs");
const http = require("node:http");
const path = require("node:path");
const { devices, webkit } = require("playwright");

const [generated] = process.argv.slice(2);
if (!generated) throw new Error("Usage: node webkit-composer.cjs <generated-assets>");
const source = path.join(__dirname, "../webapp");
const location = { type: "local" };
const project = { id: "studio", name: "hisyocode", cwd: "/workspace/hisyocode", location };
const thread = { provider: "codex", threadId: "thread-1", key: "codex/thread-1", title: "会話", agent: "Codex",
  subtitle: "hisyocode", location, status: "completed", statusLabel: "完了", depth: 0 };
const otherThread = { ...thread, threadId: "thread-2", key: "codex/thread-2", title: "別の会話" };
const sidebar = { sections: [{ id: "threads", name: "スレッド", threads: [thread, otherThread] }], projects: [project] };
const projectSidebar = { projects: [project], sections: [
  { id: "agent-project:release", name: "Release", threads: [] },
  { id: "agent-project:release/coordinator", group: "agent-project:release", name: "調整役", threads: [
    { ...thread, title: "メイン", childrenOpen: true },
    { ...otherThread, title: "任せた仕事", provider: "claude", depth: 1, childrenOpen: false },
    { ...thread, threadId: "thread-3", key: "codex/thread-3", title: "孫の仕事", depth: 2 },
  ] },
] };
let projectView = false;
let projectCoordinator = null;
const starts = [];
const agents = [
  { id: "codex", images: true, permissions: ["Supervised", "AutoEdits", "Auto"], defaultPermission: "Supervised",
    defaults: { model: "gpt-default", effort: "medium" } },
  { id: "claude", images: true, permissions: ["Supervised", "AutoEdits", "Auto"], defaultPermission: "Supervised",
    defaults: { model: "claude-default", effort: "low" }, permissionLabels: { AutoEdits: "編集は自動" } },
  { id: "cursor", images: true, permissions: ["Supervised", "FullAccess"], defaultPermission: "Supervised",
    defaults: { model: "grok-4.7[context=256k,reasoning_effort=high,fast=true]" } },
];
const models = { revision: 1, entries: [
  { provider: "codex", location, models: [
    { id: "gpt-default", name: "GPT Default", efforts: ["low", "medium", "high"] },
    { id: "gpt-fast", name: "GPT Fast", efforts: ["low", "high"] },
  ] },
  { provider: "claude", location, models: [
    { id: "claude-default", name: "Claude Default", efforts: ["low", "medium"] },
    { id: "claude-opus", name: "Claude Opus", efforts: ["low", "medium", "high"] },
  ] },
  { provider: "cursor", location, models: [
    { id: "grok-4.7", name: "Grok 4.7", efforts: ["low", "high"], defaultEffort: "high", options: [
      { id: "context", name: "Context", default: "256k", choices: [{ value: "256k", name: "256K" }, { value: "500k", name: "500K" }] },
      { id: "fast", name: "Fast", default: "true", choices: [{ value: "false", name: "Off" }, { value: "true", name: "Fast" }] },
    ] },
  ] },
] };
const settings = { categories: [], projects: [project], computerName: "Studio", version: "0.9.7" };
let supportsImages = true;
let threadStatus = "completed";
let canSend = true;
let canInterrupt = false;
let canSendNow = false;
let started = 0;
const sends = [];
let listReads = 0;
const detail = id => ({
  thread: { ...(id === otherThread.threadId ? otherThread : thread), status: threadStatus },
  turns: [{ index: 0, items: [{ kind: "assistant", text: "応答" }] }],
  approvals: [], totalTurns: 1, queue: [], canSend, canInterrupt,
  canSendNow, preferSteer: true, supportsImages, model: "GPT Default",
});

const server = http.createServer((request, response) => {
  const url = new URL(request.url, "http://localhost");
  if (url.pathname === "/" || url.pathname.startsWith("/webapp/")) {
    const name = url.pathname === "/" ? "index.html" : path.basename(url.pathname);
    const built = path.join(generated, name);
    const mime = { ".html": "text/html", ".css": "text/css", ".js": "text/javascript", ".png": "image/png" };
    response.setHeader("Content-Type", mime[path.extname(name)] || "application/json");
    return fs.createReadStream(fs.existsSync(built) ? built : path.join(source, name)).on("error", () => response.end()).pipe(response);
  }
  if (url.pathname === "/pair") {
    response.setHeader("Content-Type", "application/json");
    return response.end(JSON.stringify({ deviceId: "fixture" }));
  }
  if (request.method !== "POST") {
    response.writeHead(404).end();
    return;
  }
  let data = "";
  request.on("data", chunk => { data += chunk; });
  request.on("end", () => {
    response.setHeader("Content-Type", "application/json");
    if (url.pathname === "/fixture") {
      const fixture = JSON.parse(data);
      if (typeof fixture.supportsImages === "boolean") supportsImages = fixture.supportsImages;
      if (typeof fixture.projectView === "boolean") projectView = fixture.projectView;
      if (fixture.projectCoordinator !== undefined) projectCoordinator = fixture.projectCoordinator;
      if (fixture.threadStatus) threadStatus = fixture.threadStatus;
      if (typeof fixture.canSend === "boolean") canSend = fixture.canSend;
      if (typeof fixture.canInterrupt === "boolean") canInterrupt = fixture.canInterrupt;
      if (typeof fixture.canSendNow === "boolean") canSendNow = fixture.canSendNow;
      return response.end(JSON.stringify({ ok: true }));
    }
    const { id, method, body: params } = JSON.parse(data);
    let body = {};
    switch (method) {
      case "phone.list": listReads++; body = projectView ? projectSidebar : sidebar; break;
      case "phone.detail": body = detail(params.threadId); break;
      case "phone.settings": body = settings; break;
      case "phone.notifications": body = { registered: false, filters: {} }; break;
      case "phone.options": body = agents; break;
      case "agent.models": body = models; break;
      case "phone.project": body = { id: "release", name: "Release", coordinator: projectCoordinator,
        folder: { cwd: project.cwd, location }, tasks: [] }; break;
      case "phone.start": started++; starts.push(params); body = { threadId: `new-${started}` }; break;
      case "phone.send": sends.push(params); break;
      default: body = {};
    }
    response.end(JSON.stringify({ id, body }));
  });
});

async function paste(prompt, { text, html, images = 0 } = {}) {
  await prompt.evaluate((node, { text, html, images }) => {
    const transfer = new DataTransfer();
    if (text !== undefined) transfer.setData("text/plain", text);
    if (html !== undefined) transfer.setData("text/html", html);
    for (let index = 0; index < images; index++) {
      transfer.items.add(new File([new Uint8Array([137, 80, 78, 71])], `貼り付け${index}.png`, { type: "image/png" }));
    }
    node.dispatchEvent(new ClipboardEvent("paste", { clipboardData: transfer, bubbles: true, cancelable: true }));
  }, { text, html, images });
}

async function main() {
  await new Promise(resolve => server.listen(0, "127.0.0.1", resolve));
  const origin = `http://127.0.0.1:${server.address().port}`;
  const browser = await webkit.launch();
  try {
    const page = await browser.newPage({ ...devices["iPhone 13"], viewport: { width: 390, height: 844 }, serviceWorkers: "block" });
    page.setDefaultTimeout(8000);
    await page.routeWebSocket("**/phone", socket => socket.close());
    const chosen = () => page.evaluate(() => Object.fromEntries(["provider", "model", "effort"].map(name =>
      [name, document.querySelector(`#launch-model [data-${name}][aria-checked=true]`)?.dataset[name] ?? null])));
    const errors = [];
    page.on("pageerror", error => errors.push(error.message));
    await page.goto(`${origin}/#k=fixture-invite-for-webkit`);
    await page.getByText("会話", { exact: true }).first().waitFor();
    assert.equal(listReads, 1, "opening the initial list should only request it once");
    await page.getByRole("button", { name: "設定", exact: true }).click();
    await page.getByRole("button", { name: "この端末", exact: true }).click();
    assert.equal(await page.getByRole("switch", { name: "Shift+Enter で送信", exact: true }).count(), 0);
    await page.getByRole("button", { name: "戻る", exact: true }).click();
    await page.locator("#settings").waitFor({ state: "hidden" });
    await page.getByText("会話", { exact: true }).first().click();
    await page.locator("#prompt").waitFor();
    assert.equal(await page.evaluate(() => matchMedia("(hover: none) and (pointer: coarse)").matches), true);

    const prompt = page.locator("#prompt");
    assert.equal(await prompt.getAttribute("contenteditable"), "true");
    const emptyHeight = await prompt.evaluate(node => node.offsetHeight);
    await prompt.fill("一行目");
    await page.keyboard.press("Enter");
    assert.match(await prompt.innerText(), /^一行目\n+$/);
    await page.keyboard.insertText("二行目");
    assert.equal(await prompt.innerText(), "一行目\n二行目");
    assert.ok(await prompt.evaluate(node => node.offsetHeight) > emptyHeight);
    assert.equal(sends.length, 0);

    await page.locator("#back").click();
    await page.getByText("別の会話", { exact: true }).first().click();
    await prompt.waitFor();
    assert.equal(await prompt.innerText(), "");
    await page.locator("#back").click();
    await page.getByText("会話", { exact: true }).first().click();
    await prompt.waitFor();
    assert.equal(await prompt.innerText(), "一行目\n二行目");

    await prompt.fill("");
    await paste(prompt, { html: "<b>太字</b>", text: "太字" });
    assert.equal(await prompt.locator("b").count(), 0);
    assert.equal(await prompt.innerText(), "太字");
    const dropAllowed = await prompt.evaluate(node => {
      const transfer = new DataTransfer();
      transfer.setData("text/html", "<b>ドロップ</b>");
      return node.dispatchEvent(new DragEvent("drop", { dataTransfer: transfer, bubbles: true, cancelable: true }));
    });
    assert.equal(dropAllowed, false);
    assert.equal(await prompt.innerText(), "太字");
    await prompt.fill("");
    await paste(prompt, { images: 1 });
    assert.equal(await page.locator("#photos").evaluate(node => node.files.length), 1);
    assert.equal(await prompt.textContent(), "");
    assert.equal(await prompt.locator("img").count(), 0);
    const transcript = page.locator("#transcript");
    const gap = () => transcript.evaluate(node => node.scrollHeight - node.clientHeight - node.scrollTop);
    const turns = page.locator("#turns");
    await turns.evaluate(node => { node.style.minHeight = "1600px"; });
    await page.waitForFunction(() => {
      const node = document.getElementById("transcript");
      return node.scrollHeight - node.clientHeight - node.scrollTop <= 1;
    });
    await transcript.evaluate(node => { node.scrollTop = 120; });
    await page.locator("#latest").waitFor();
    for (const width of [932, 390]) {
      await page.setViewportSize({ width, height: width > 900 ? 430 : 844 });
      await page.locator("#thread-list").waitFor({ state: width > 900 ? "visible" : "hidden" });
      assert.equal(await page.locator("#photos").evaluate(node => node.files.length), 1);
      assert.equal(await transcript.evaluate(node => node.scrollTop), 120);
    }
    await turns.evaluate(node => { node.style.minHeight = "1900px"; });
    await page.locator("#latest").click();
    assert.ok(await gap() <= 1);
    // A scroll from the jump can arrive after the viewport shrinks, before ResizeObserver.
    await transcript.evaluate(node => {
      Object.defineProperty(visualViewport, "height", { configurable: true, value: 420 });
      visualViewport.dispatchEvent(new Event("resize"));
      node.dispatchEvent(new Event("scroll"));
    });
    assert.ok(await gap() <= 1, "viewport resize lost the latest message");
    await page.evaluate(() => {
      delete visualViewport.height;
      visualViewport.dispatchEvent(new Event("resize"));
    });
    await turns.evaluate(node => { node.style.minHeight = ""; });
    await paste(prompt, { images: 4, html: "<b>画像の説明</b>", text: "画像の説明" });
    assert.equal(await page.locator("#photos").evaluate(node => node.files.length), 4);
    assert.equal(await prompt.innerHTML(), "画像の説明");
    await page.locator("#error").getByText("写真は 4 枚まで", { exact: true }).waitFor();

    await page.evaluate(async () => fetch("/fixture", { method: "POST", body: JSON.stringify({ supportsImages: false }) }));
    await page.reload();
    await page.getByText("会話", { exact: true }).first().click();
    await page.locator("#prompt").waitFor();
    await page.locator("#photo-button").waitFor({ state: "hidden" });
    await paste(prompt, { images: 1 });
    assert.equal(await page.locator("#photos").evaluate(node => node.files.length), 0);
    await page.locator("#error").getByText("写真は送れません", { exact: true }).waitFor();

    await page.evaluate(async () => fetch("/fixture", { method: "POST", body: JSON.stringify({ supportsImages: true }) }));
    await page.locator("#back").click();
    await page.locator("#new-thread").click();
    await page.locator("#model").waitFor({ state: "visible" });
    const initial = page.locator("#initial-prompt");
    assert.equal(await initial.getAttribute("contenteditable"), "true");
    await page.locator("#initial-photo-button").waitFor();
    await paste(initial, { images: 1, html: "<b>新規の画像</b>", text: "新規の画像" });
    assert.equal(await initial.innerHTML(), "新規の画像");
    assert.equal(await page.locator("#initial-photos").evaluate(node => node.files.length), 1);
    await page.locator("#model [data-close]").click();
    await page.locator("#new-thread").click();
    await page.locator("#launch-model-button").click();
    await page.locator("#provider-options").waitFor();
    await page.locator('[data-provider="claude"]').click();
    await page.locator('[data-model="claude-opus"]').click();
    await page.locator('[data-effort="high"]').click();
    await page.locator("#launch-model").waitFor({ state: "hidden" });
    await page.locator("#permission").selectOption("AutoEdits");
    assert.equal(await page.locator("#permission-label .pick-value").textContent(), "編集は自動");
    await page.locator("#initial-prompt").fill("開始");
    await page.locator("#model-submit").click();
    await page.waitForFunction(() => location.hash.includes("new-1"));
    await page.locator("#back").click();
    await page.locator("#new-thread").click();
    await page.locator("#launch-model-button").click();
    await page.locator("#provider-options").waitFor();
    assert.deepEqual(await chosen(), { provider: "claude", model: "claude-opus", effort: "high" });
    assert.equal(await page.locator("#permission").inputValue(), "AutoEdits");
    await page.locator("#launch-model [data-close]").click();
    await page.locator("#model [data-close]").click();
    await page.locator("#new-thread").click();
    await page.locator("#launch-model-button").click();
    await page.locator('[data-provider="claude"]').click();
    await page.locator('[data-model=""]').click();
    await page.locator("#launch-model").waitFor({ state: "hidden" });
    await page.locator("#permission").selectOption("Auto");
    await page.locator("#initial-prompt").fill("既定で開始");
    await page.locator("#model-submit").click();
    await page.waitForFunction(() => location.hash.includes("new-2"));
    const saved = await page.evaluate(() => JSON.parse(localStorage.getItem("hisyocode-phone-launch")));
    assert.deepEqual(saved.agents.claude, { model: "", effort: "", permissionMode: "Auto" });
    await page.locator("#back").click();
    await page.locator("#new-thread").click();
    await page.locator("#launch-model-button").click();
    assert.deepEqual(await chosen(), { provider: "claude", model: "", effort: null });
    assert.equal(await page.locator("#permission").inputValue(), "Auto");

    await page.locator('[data-provider="cursor"]').click();
    assert.deepEqual(await chosen(), { provider: "cursor", model: "grok-4.7", effort: "" });
    await page.locator('[data-option="context=500k"]').click();
    await page.locator('[data-option="fast=false"]').click();
    await page.locator('[data-effort="low"]').click();
    const optionState = () => page.locator("[data-option][aria-checked=true]").evaluateAll(nodes => nodes.map(node => node.dataset.option));
    assert.deepEqual(await optionState(), ["context=500k", "fast=false"]);
    if (process.env.SHOT) await page.screenshot({ path: process.env.SHOT });
    await page.locator("#launch-model [data-close]").click();
    await page.locator("#initial-prompt").fill("Cursor で開始");
    await page.locator("#model-submit").click();
    await page.waitForFunction(() => location.hash.includes("new-3"));
    assert.equal(starts.at(-1).model, "grok-4.7[context=500k,fast=false]");
    assert.equal(starts.at(-1).effort, "low");
    await page.locator("#back").click();
    await page.locator("#new-thread").click();
    await page.locator("#launch-model-button").click();
    assert.deepEqual(await chosen(), { provider: "cursor", model: "grok-4.7", effort: "low" });
    assert.deepEqual(await optionState(), ["context=500k", "fast=false"]);

    await page.locator("#launch-model [data-close]").click();
    await page.locator("#model [data-close]").click();
    await page.evaluate(async () => fetch("/fixture", { method: "POST", body: JSON.stringify({
      threadStatus: "running", canInterrupt: true, canSendNow: true,
    }) }));
    await page.reload();
    await page.getByText("会話", { exact: true }).first().click();
    await prompt.waitFor();
    await page.locator("#interrupt").waitFor({ state: "visible" });
    assert.equal(await page.locator("#send").isVisible(), false);
    await prompt.fill("実行中に送る");
    await page.locator("#send").waitFor({ state: "visible" });
    assert.equal(await page.locator("#interrupt").isVisible(), false);
    assert.equal(await page.locator("#compose button").allTextContents().then(texts =>
      texts.some(text => ["今すぐ送る", "キュー"].includes(text.trim()))), false);
    await page.locator("#send").click();
    await page.waitForFunction(() => document.querySelector("#prompt").innerText === "");
    assert.deepEqual(sends.map(send => send.now), [true]);

    await page.evaluate(async () => fetch("/fixture", { method: "POST", body: JSON.stringify({
      threadStatus: "completed", canInterrupt: false, canSendNow: false,
    }) }));
    await page.reload();
    await page.getByText("会話", { exact: true }).first().click();
    await prompt.waitFor();
    await prompt.press("Enter");
    await page.keyboard.insertText("待機中に送る");
    await page.keyboard.press("Enter");
    await page.keyboard.insertText("二行目");
    await page.keyboard.press("Enter");
    await page.locator("#send").click();
    await page.waitForFunction(() => document.querySelector("#prompt").innerText === "");
    assert.deepEqual(sends.map(send => send.now), [true, false]);
    assert.deepEqual(sends[1].parts, [{ type: "text", text: "\n待機中に送る\n二行目\n" }]);

    await prompt.fill("送れない下書き");
    await page.evaluate(async () => {
      await fetch("/fixture", { method: "POST", body: JSON.stringify({
        threadStatus: "running", canSend: false, canInterrupt: true,
      }) });
      document.dispatchEvent(new Event("visibilitychange"));
    });
    await prompt.waitFor({ state: "hidden" });
    assert.equal(await page.locator("#send").isVisible(), false);
    assert.deepEqual(errors, []);

    await page.evaluate(() => fetch("/fixture", { method: "POST", body: JSON.stringify({
      threadStatus: "completed", canSend: true, canInterrupt: false,
    }) }));
    const desktop = await browser.newPage({ serviceWorkers: "block" });
    await desktop.routeWebSocket("**/phone", socket => socket.close());
    await desktop.goto(`${origin}/#k=fixture-invite-for-webkit`);
    await desktop.getByText("会話", { exact: true }).first().click();
    const desktopPrompt = desktop.locator("#prompt");
    await desktopPrompt.fill("キーボード");
    const composing = await desktopPrompt.evaluate(node =>
      node.dispatchEvent(new KeyboardEvent("keydown", { key: "Enter", isComposing: true, cancelable: true })));
    assert.equal(composing, true);
    await desktop.keyboard.press("Shift+Enter");
    await desktop.keyboard.press("ControlOrMeta+b");
    await desktop.keyboard.insertText("二行目");
    assert.equal(await desktopPrompt.innerText(), "キーボード\n二行目");
    assert.equal(await desktopPrompt.locator("b, strong, [style]").count(), 0);
    assert.equal(sends.length, 2);
    await desktop.keyboard.press("Enter");
    await desktop.waitForFunction(() => document.querySelector("#prompt").innerText === "");
    assert.deepEqual(sends[2].parts, [{ type: "text", text: "キーボード\n二行目" }]);

    const fixture = values => desktop.evaluate(values => fetch("/fixture", { method: "POST", body: JSON.stringify(values) }), values);
    await fixture({ projectView: true });
    const projects = await browser.newPage({ ...devices["iPhone 13"], serviceWorkers: "block" });
    projects.setDefaultTimeout(8000);
    await projects.routeWebSocket("**/phone", socket => socket.close());
    await projects.goto(`${origin}/#k=fixture-invite-for-webkit`);
    const row = key => projects.locator(`#list [data-thread="${key}"]`);
    await row("codex/thread-2").waitFor();
    const left = key => row(key).locator(".provider-mark").evaluate(node => node.getBoundingClientRect().left);
    assert.ok(await left("codex/thread-2") > await left("codex/thread-1"));
    assert.equal(await row("codex/thread-3").count(), 0);
    await projects.getByRole("button", { name: "子スレッドを開く", exact: true }).click();
    await row("codex/thread-3").waitFor();
    await projects.getByRole("button", { name: "子スレッドを閉じる", exact: true }).first().click();
    assert.deepEqual(await projects.locator("#list [data-thread]").evaluateAll(rows => rows.map(row => row.dataset.thread)), ["codex/thread-1"]);
    const launchProject = async (title, change) => {
      const heading = projects.locator('[data-section="agent-project:release"]');
      await heading.getByRole("button", { name: "新規スレッド", exact: true }).click();
      await projects.locator("#model-submit:not([disabled])").waitFor();
      assert.equal(await projects.locator("#model-title").textContent(), title);
      await change?.();
      await projects.locator("#initial-prompt").fill("依頼");
      await projects.locator("#model-submit").click();
      await projects.locator("#model").waitFor({ state: "hidden" });
      await projects.locator("#back").click();
      return starts.at(-1);
    };
    assert.partialDeepStrictEqual(await launchProject("Release・調整役"), { project: "release", coordinator: true });
    assert.partialDeepStrictEqual(await launchProject("Release・調整役", async () => {
      await projects.locator("#role").selectOption("ordinary");
      assert.equal(await projects.locator("#model-title").textContent(), "Release · 新規スレッド");
    }), { project: "release", coordinator: false });
    await fixture({ projectCoordinator: "codex/thread-1" });
    assert.partialDeepStrictEqual(await launchProject("Release · 新規スレッド", async () => {
      assert.equal(await projects.locator("#role-label").isVisible(), false);
    }), { project: "release", coordinator: false });
    console.log("WebKit composer passed (iPhone 13, running/waiting sends, multiline drafts, plain text/image paste, launch selection memory)");
  } finally {
    await browser.close();
    await new Promise(resolve => server.close(resolve));
  }
}

main().catch(error => { console.error(error); process.exitCode = 1; });
