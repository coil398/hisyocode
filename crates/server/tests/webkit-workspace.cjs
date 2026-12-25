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
    const open = async name => {
      await page.getByRole("button", { name: "スレッドの操作", exact: true }).click();
      const action = page.locator("#thread-actions").getByRole("button", { name, exact: true });
      assert.equal(await action.evaluate(node => node.getBoundingClientRect().height >= 44), true);
      await action.click();
      await dialog.waitFor();
    };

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

    // A slow file answer does not replace the folder opened after it.
    let answerFile;
    const heldFile = new Promise(resolve => { answerFile = resolve; });
    await page.route("**/phone", async route => {
      if (route.request().postDataJSON().method === "phone.file") answerFile(route);
      else await route.continue();
    });
    await dialog.getByRole("button", { name: "README.md", exact: true }).click();
    const slowFile = await heldFile;
    await dialog.getByRole("button", { name: "src", exact: true }).click();
    await dialog.getByRole("button", { name: "main.rs", exact: true }).waitFor();
    const answered = page.waitForResponse(response => response.request() === slowFile.request());
    await slowFile.continue();
    await (await answered).finished();
    await page.waitForTimeout(100);
    assert.equal(await dialog.locator("#workspace-title").innerText(), "src");
    assert.equal(await dialog.getByRole("button", { name: "main.rs", exact: true }).count(), 1);
    await page.unroute("**/phone");
    await dialog.getByRole("button", { name: "..", exact: true }).click();
    await dialog.getByRole("button", { name: "README.md", exact: true }).waitFor();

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
    await open("作業フォルダ");
    await tab("ターミナル").click();
    await page.waitForFunction(() => document.querySelector(".terminal-output").textContent.includes("terminal-42"));

    // Review each scope, verify an added line, and quote it into the existing draft.
    await dialog.getByRole("button", { name: "閉じる", exact: true }).click();
    await page.locator("#prompt").fill("変更を確認してください。");
    await open("作業フォルダ");
    await tab("変更").click();
    const scope = dialog.getByRole("combobox", { name: "差分の種類" });
    await dialog.getByRole("combobox", { name: "リポジトリ" }).waitFor();
    assert.equal(await dialog.locator("#workspace-review-controls").evaluate(node => node.scrollWidth <= node.clientWidth), true);
    await scope.selectOption("staged");
    await dialog.getByText("変更はありません", { exact: true }).waitFor();
    await scope.selectOption("unstaged");
    await dialog.getByText("notes.txt", { exact: true }).click();
    await dialog.getByText("@@ -0,0 +1 @@", { exact: true }).waitFor();
    const row = dialog.locator(".review-line").filter({ hasText: "+メモ" });
    await row.waitFor();
    assert.deepEqual(await row.locator(":scope > span").allTextContents(), ["", "1"]);
    assert.equal(await row.locator("code").evaluate(code =>
      getComputedStyle(code).color !== getComputedStyle(code.firstElementChild).color), true);
    const quote = row.getByRole("button", { name: "変更前 なし、変更後 1 の行を引用" });
    await quote.click();
    await page.waitForFunction(() => document.querySelector("#prompt").textContent.includes("notes.txt:1"));
    const draft = await page.locator("#prompt").innerText();
    assert.match(draft, /^変更を確認してください。/);
    assert.match(draft, /> \+メモ/);
    await page.getByText("利用枠 75%", { exact: true }).click();
    await page.getByText(/5h 残り 75% · リセット/).waitFor();

    await open("差分");
    await dialog.getByText("notes.txt", { exact: true }).waitFor();
    await dialog.getByRole("button", { name: "更新", exact: true }).click();
    await dialog.getByText("notes.txt", { exact: true }).waitFor();
    await shot("git");
    const repository = dialog.getByRole("combobox", { name: "リポジトリ" });
    const mainRepo = await repository.inputValue();
    const extraRepo = await repository.evaluate(node => Array.from(node.options).find(option => !option.selected).value);
    const message = dialog.getByRole("textbox", { name: "コミットメッセージ" });
    const commits = [];
    const launches = [];
    let fromPull = false;
    let holdReview;
    await page.route("**/phone", async route => {
      const frame = route.request().postDataJSON();
      if (frame.method === "phone.review" && frame.body.repository === extraRepo && holdReview) {
        const held = holdReview;
        holdReview = null;
        held({ route, frame });
      } else if (fromPull && frame.method === "phone.prs" && frame.body.repository === extraRepo) {
        await route.fulfill({ json: { id: frame.id, body: {
          prs: [{ number: 67, title: "差分レビュー", url: "https://example.com/pull/67" }],
        } } });
      } else if (fromPull && frame.method === "phone.options") {
        await route.fulfill({ json: { id: frame.id, body: [{ id: "codex" }] } });
      } else if (fromPull && frame.method === "agent.models") {
        await route.fulfill({ json: { id: frame.id, body: { entries: [], refreshing: false } } });
      } else if (fromPull && frame.method === "phone.start") {
        launches.push(frame.body);
        await route.fulfill({ json: { id: frame.id, error: "起動先を確認しました" } });
      } else {
        if (frame.method === "phone.commit") commits.push(frame.body);
        await route.continue();
      }
    });
    const switchToExtra = async () => {
      await message.fill("元のリポジトリの下書き");
      const form = await message.evaluateHandle(node => node.form);
      const pending = new Promise(resolve => { holdReview = resolve; });
      await repository.selectOption(extraRepo);
      const review = await pending;
      assert.equal(await message.count(), 0);
      assert.equal(await dialog.getByText("notes.txt", { exact: true }).count(), 0);
      assert.equal(await dialog.getByRole("button", { name: "コミットして push", exact: true }).count(), 0);
      await form.evaluate(node => {
        node.dispatchEvent(new Event("submit", { cancelable: true }));
        node.querySelector("button:last-child").click();
      });
      await form.dispose();
      return review;
    };
    const failed = await switchToExtra();
    await failed.route.fulfill({ json: { id: failed.frame.id, error: "取得できませんでした" } });
    await dialog.getByText("取得できませんでした", { exact: true }).waitFor();
    assert.equal(await message.count(), 0);
    await repository.selectOption(mainRepo);
    await dialog.getByText("notes.txt", { exact: true }).waitFor();
    const loaded = await switchToExtra();
    await loaded.route.continue();
    await dialog.getByText("extra.txt", { exact: true }).waitFor();
    assert.equal(await dialog.getByText("notes.txt", { exact: true }).count(), 0);
    assert.equal(await message.inputValue(), "");
    await message.fill("追加リポジトリの変更");
    await dialog.getByRole("button", { name: "コミット", exact: true }).click();
    await dialog.getByText("変更はありません", { exact: true }).waitFor();
    assert.deepEqual(commits.map(({ repository, message, push }) => [repository, message, push]),
      [[extraRepo, "追加リポジトリの変更", false]]);
    await repository.selectOption(mainRepo);
    await dialog.getByText("notes.txt", { exact: true }).waitFor();
    await dialog.getByRole("button", { name: "コミット", exact: true }).click();
    await dialog.getByText("コミットメッセージを入力してください").waitFor();
    await dialog.getByRole("textbox", { name: "コミットメッセージ" }).fill("メモを追加");
    await dialog.getByRole("button", { name: "コミット", exact: true }).click();
    await dialog.getByText("変更はありません", { exact: true }).waitFor();
    assert.deepEqual(commits.map(({ repository }) => repository), [extraRepo, mainRepo]);
    fromPull = true;
    await repository.selectOption(extraRepo);
    await dialog.getByRole("button", { name: "#67 差分レビュー" }).click();
    const model = page.locator("#model");
    assert.match(await model.locator("#initial-prompt").innerText(), /PR #67/);
    await model.locator("#model-submit").click();
    await model.getByText("起動先を確認しました").waitFor();
    assert.deepEqual(launches.map(({ cwd, repository }) => [cwd, repository]), [[mainRepo, extraRepo]]);
    await model.evaluate(node => node.close());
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
    await desktop.getByRole("button", { name: "スレッドの操作", exact: true }).waitFor();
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
    // Widening the window from the list does not bring back the thread that was left.
    await desktop.setViewportSize({ width: 390, height: 844 });
    await desktop.locator("#back").click();
    await desktop.waitForFunction(() => !location.hash);
    await desktop.setViewportSize({ width: 1280, height: 800 });
    await desktop.waitForFunction(() => !document.querySelector("#turns").textContent.includes("を直しました"));
    await list.getByText("Workspace thread", { exact: true }).click();
    await desktop.getByText("を直しました").waitFor();
    console.log("WebKit workspace passed");
  } finally {
    await browser.close();
  }
}

main().catch(error => {
  console.error(error);
  process.exit(1);
});
