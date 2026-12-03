const assert = require("node:assert/strict");
const path = require("node:path");
const { devices, webkit } = require("playwright");

async function main() {
  const browser = await webkit.launch();
  try {
    const page = await browser.newPage({
      ...devices["iPhone 13"], viewport: { width: 390, height: 844 },
      colorScheme: "dark", serviceWorkers: "block",
    });
    page.setDefaultTimeout(10000);
    const errors = [];
    page.on("pageerror", error => errors.push(error.message));
    const shot = name => process.env.HISYOCODE_WEBKIT_SCREENSHOTS && page.screenshot({
      path: path.join(process.env.HISYOCODE_WEBKIT_SCREENSHOTS, `workspace-${name}.png`), scale: "css",
    });
    const dialog = page.locator("#workspace");
    const tab = name => dialog.getByRole("tab", { name, exact: true });
    await page.goto(process.argv[2]);
    await page.getByText("Workspace thread", { exact: true }).click();
    const open = page.getByRole("button", { name: "作業フォルダ", exact: true });
    await open.waitFor();
    assert.equal(await open.evaluate(node => node.getBoundingClientRect().width >= 44), true);

    // File link in the conversation opens the file.
    await page.getByRole("button", { name: "main.rs", exact: true }).click();
    await dialog.getByText("fn main() {}", { exact: false }).waitFor();
    assert.equal(await dialog.locator("#workspace-title").innerText(), "main.rs");
    await shot("file");
    await dialog.getByRole("button", { name: "戻る", exact: true }).click();
    await dialog.getByRole("button", { name: "main.rs", exact: true }).waitFor();
    await dialog.getByRole("button", { name: "..", exact: true }).click();
    await dialog.getByRole("button", { name: "src", exact: true }).waitFor();
    assert.equal(await dialog.getByRole("button", { name: ".git", exact: true }).count(), 0);
    await dialog.getByRole("button", { name: "README.md", exact: true }).click();
    await dialog.getByText("# hello", { exact: false }).waitFor();
    await dialog.getByRole("button", { name: "戻る", exact: true }).click();
    await dialog.getByRole("button", { name: "src", exact: true }).click();
    await dialog.getByRole("button", { name: "..", exact: true }).waitFor();
    await dialog.getByRole("button", { name: "..", exact: true }).click();
    await shot("files");

    // Terminal keeps its output after the dialog is closed and reopened.
    await tab("ターミナル").click();
    const output = dialog.locator(".terminal-output");
    await output.waitFor();
    const command = dialog.getByRole("textbox", { name: "コマンド" });
    await command.fill("echo terminal-$((20+22))");
    await dialog.getByRole("button", { name: "送信", exact: true }).click();
    await page.waitForFunction(() => document.querySelector(".terminal-output").textContent.includes("terminal-42"));
    await shot("terminal");
    await dialog.getByRole("button", { name: "閉じる", exact: true }).click();
    await open.click();
    await tab("ターミナル").click();
    await page.waitForFunction(() => document.querySelector(".terminal-output").textContent.includes("terminal-42"));

    // Changes tab shows the working tree and commits it.
    await tab("変更").click();
    await dialog.getByText("notes.txt", { exact: true }).waitFor();
    await shot("git");
    await dialog.getByRole("button", { name: "コミット", exact: true }).click();
    await dialog.getByText("コミットメッセージを入力してください").waitFor();
    await dialog.getByRole("textbox", { name: "コミットメッセージ" }).fill("メモを追加");
    await dialog.getByRole("button", { name: "コミット", exact: true }).click();
    await dialog.getByText("notes.txt", { exact: true }).waitFor({ state: "detached" });
    assert.deepEqual(errors, []);

    // Files shared from the OS arrive through the cache the service worker fills.
    await page.evaluate(async () => {
      const cache = await caches.open("hisyocode-share");
      await cache.put("/webapp/share/0", new Response("memo body"));
      await cache.put("/webapp/share/meta", Response.json({
        items: [{ path: "/webapp/share/0", name: "memo.md", type: "text/markdown" }], text: "共有のテキスト",
      }));
      location.hash = "#share";
    });
    const sharing = page.locator("#share");
    await sharing.getByText("テキスト、memo.md", { exact: true }).waitFor();
    await sharing.getByRole("button", { name: "Workspace thread" }).click();
    await sharing.waitFor({ state: "hidden" });
    await page.waitForFunction(() => location.hash.includes("thread="));
    assert.equal(await page.evaluate(async () => (await caches.keys()).includes("hisyocode-share")), false);
    assert.deepEqual(errors, []);

    // A wide browser window shows the list and the conversation side by side.
    const desktopContext = await browser.newContext({
      viewport: { width: 1280, height: 800 }, serviceWorkers: "block", storageState: await page.context().storageState(),
    });
    const desktop = await desktopContext.newPage();
    desktop.setDefaultTimeout(10000);
    await desktop.goto(new URL("/", process.argv[2]).href);
    const list = desktop.locator("#thread-list");
    await list.getByText("Workspace thread", { exact: true }).click();
    await desktop.locator("#compose").waitFor({ state: "hidden" }).catch(() => {});
    await desktop.getByRole("button", { name: "差分", exact: true }).waitFor();
    await desktop.getByText("を直しました").waitFor();
    assert.equal(await list.isVisible(), true);
    assert.equal(await desktop.locator("#conversation").isVisible(), true);
    assert.equal(await desktop.getByRole("link", { name: /Workspace thread/ }).getAttribute("aria-current"), "page");
    const left = await list.boundingBox();
    const right = await desktop.locator("#conversation").boundingBox();
    assert.ok(left.x + left.width <= right.x + 1 && left.width >= 280 && right.width > 600);
    assert.equal(await desktop.locator("#back").isVisible(), false);
    if (process.env.HISYOCODE_WEBKIT_SCREENSHOTS) await desktop.screenshot({
      path: path.join(process.env.HISYOCODE_WEBKIT_SCREENSHOTS, "wide.png"), scale: "css",
    });
    console.log("WebKit workspace passed");
  } finally {
    await browser.close();
  }
}

main().catch(error => {
  console.error(error);
  process.exit(1);
});
