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
const sidebar = { sections: [{ id: "threads", name: "スレッド", threads: [thread] }], projects: [project] };
const agents = [
  { id: "codex", images: true, permissions: ["Supervised", "AutoEdits", "Auto"], defaultPermission: "Supervised",
    defaults: { model: "gpt-default", effort: "medium" } },
  { id: "claude", images: true, permissions: ["Supervised", "AutoEdits", "Auto"], defaultPermission: "Supervised",
    defaults: { model: "claude-default", effort: "low" } },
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
] };
const settings = { categories: [], projects: [project], computerName: "Studio", version: "0.9.7" };
let supportsImages = true;
let started = 0;
let sent = 0;
const detail = () => ({
  thread: { ...thread }, turns: [{ index: 0, items: [{ kind: "assistant", text: "会話" }] }],
  approvals: [], totalTurns: 1, queue: [], canSend: true, canInterrupt: false,
  canSendNow: false, supportsImages, model: "GPT Default",
});

const server = http.createServer((request, response) => {
  const url = new URL(request.url, "http://localhost");
  if (url.pathname === "/" || url.pathname.startsWith("/webapp/")) {
    const name = url.pathname === "/" ? "index.html" : path.basename(url.pathname);
    const dir = ["index.html", "app.css", "manifest.webmanifest"].includes(name) ? generated : source;
    const mime = { ".html": "text/html", ".css": "text/css", ".js": "text/javascript", ".png": "image/png" };
    response.setHeader("Content-Type", mime[path.extname(name)] || "application/json");
    return fs.createReadStream(path.join(dir, name)).on("error", () => response.end()).pipe(response);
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
      supportsImages = JSON.parse(data).supportsImages;
      return response.end(JSON.stringify({ ok: true }));
    }
    const { id, method } = JSON.parse(data);
    let body = {};
    switch (method) {
      case "phone.list": body = sidebar; break;
      case "phone.detail": body = detail(); break;
      case "phone.settings": body = settings; break;
      case "phone.options": body = agents; break;
      case "agent.models": body = models; break;
      case "phone.start": started++; body = { threadId: `new-${started}` }; break;
      case "phone.send": sent++; body = {}; break;
      default: body = {};
    }
    response.end(JSON.stringify({ id, body }));
  });
});

async function main() {
  await new Promise(resolve => server.listen(0, "127.0.0.1", resolve));
  const origin = `http://127.0.0.1:${server.address().port}`;
  const browser = await webkit.launch();
  try {
    const page = await browser.newPage({ ...devices["iPhone 13"], viewport: { width: 390, height: 844 }, serviceWorkers: "block" });
    page.setDefaultTimeout(8000);
    await page.routeWebSocket("**/phone", socket => socket.close());
    const errors = [];
    page.on("pageerror", error => errors.push(error.message));
    await page.goto(`${origin}/#k=fixture-invite-for-webkit`);
    await page.getByText("会話", { exact: true }).first().waitFor();
    await page.getByText("会話", { exact: true }).first().click();
    await page.locator("#prompt").waitFor();
    assert.equal(await page.evaluate(() => matchMedia("(hover: none) and (pointer: coarse)").matches), true);

    await page.getByRole("button", { name: "設定", exact: true }).click();
    await page.getByRole("button", { name: "この端末", exact: true }).click();
    assert.equal(await page.getByRole("switch", { name: "Shift+Enter で送信", exact: true }).count(), 0);
    await page.getByRole("button", { name: "戻る", exact: true }).click();

    const prompt = page.locator("#prompt");
    await prompt.fill("一行目");
    await prompt.focus();
    await page.keyboard.press("Enter");
    assert.equal(await prompt.inputValue(), "一行目\n");
    assert.equal(sent, 0);

    await page.evaluate(() => {
      const transfer = new DataTransfer();
      transfer.items.add(new File([new Uint8Array([137, 80, 78, 71])], "貼り付け.png", { type: "image/png" }));
      document.querySelector("#prompt").dispatchEvent(new ClipboardEvent("paste", { clipboardData: transfer, bubbles: true, cancelable: true }));
    });
    assert.equal(await page.locator("#photos").evaluate(node => node.files.length), 1);
    await page.evaluate(() => {
      const transfer = new DataTransfer();
      for (let index = 0; index < 4; index++) {
        transfer.items.add(new File([new Uint8Array([137, 80, 78, 71])], `追加${index}.png`, { type: "image/png" }));
      }
      document.querySelector("#prompt").dispatchEvent(new ClipboardEvent("paste", { clipboardData: transfer, bubbles: true, cancelable: true }));
    });
    assert.equal(await page.locator("#photos").evaluate(node => node.files.length), 4);
    await page.locator("#error").getByText("写真は 4 枚まで", { exact: true }).waitFor();

    await page.evaluate(async () => fetch("/fixture", { method: "POST", body: JSON.stringify({ supportsImages: false }) }));
    await page.reload();
    await page.getByText("会話", { exact: true }).first().click();
    await page.locator("#prompt").waitFor();
    await page.locator("#photo-button").waitFor({ state: "hidden" });
    await page.evaluate(() => {
      const transfer = new DataTransfer();
      transfer.items.add(new File([new Uint8Array([137, 80, 78, 71])], "貼り付け.png", { type: "image/png" }));
      document.querySelector("#prompt").dispatchEvent(new ClipboardEvent("paste", { clipboardData: transfer, bubbles: true, cancelable: true }));
    });
    assert.equal(await page.locator("#photos").evaluate(node => node.files.length), 0);
    await page.locator("#error").getByText("写真は送れない", { exact: true }).waitFor();

    await page.evaluate(async () => fetch("/fixture", { method: "POST", body: JSON.stringify({ supportsImages: true }) }));
    await page.locator("#back").click();
    await page.locator("#new-thread").click();
    await page.locator("#model").waitFor({ state: "visible" });
    await page.locator("#launch-model-button").click();
    await page.locator("#provider-label").waitFor({ state: "visible" });
    await page.locator("#provider").selectOption("claude");
    await page.locator("#model-name").selectOption("claude-opus");
    await page.locator("#effort").selectOption("high");
    await page.locator("#permission").selectOption("AutoEdits");
    await page.locator("#launch-model [data-close]").click();
    await page.locator("#initial-prompt").fill("開始");
    await page.locator("#model-submit").click();
    await page.waitForFunction(() => location.hash.includes("new-1"));
    await page.locator("#back").click();
    await page.locator("#new-thread").click();
    await page.locator("#launch-model-button").click();
    await page.locator("#provider-label").waitFor({ state: "visible" });
    assert.equal(await page.locator("#provider").inputValue(), "claude");
    assert.equal(await page.locator("#model-name").inputValue(), "claude-opus");
    assert.equal(await page.locator("#effort").inputValue(), "high");
    assert.equal(await page.locator("#permission").inputValue(), "AutoEdits");
    await page.locator("#launch-model [data-close]").click();
    await page.locator("#model .model-close").click();
    await page.locator("#new-thread").click();
    await page.locator("#launch-model-button").click();
    await page.locator("#provider").selectOption("claude");
    await page.locator("#model-name").selectOption("");
    await page.locator("#permission").selectOption("Auto");
    await page.locator("#launch-model [data-close]").click();
    await page.locator("#initial-prompt").fill("既定で開始");
    await page.locator("#model-submit").click();
    await page.waitForFunction(() => location.hash.includes("new-2"));
    const saved = await page.evaluate(() => JSON.parse(localStorage.getItem("hisyocode-phone-launch")));
    assert.deepEqual(saved.agents.claude, { model: "", effort: "", permissionMode: "Auto" });
    await page.locator("#back").click();
    await page.locator("#new-thread").click();
    await page.locator("#launch-model-button").click();
    assert.equal(await page.locator("#provider").inputValue(), "claude");
    assert.equal(await page.locator("#model-name").inputValue(), "");
    assert.equal(await page.locator("#effort").inputValue(), "");
    assert.equal(await page.locator("#permission").inputValue(), "Auto");
    assert.deepEqual(errors, []);
    console.log("WebKit composer passed (iPhone 13, Enter, image paste, launch selection memory)");
  } finally {
    await browser.close();
    await new Promise(resolve => server.close(resolve));
  }
}

main().catch(error => { console.error(error); process.exitCode = 1; });
