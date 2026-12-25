// Run phone_settings_webkit with Playwright and WebKit installed.
const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const { devices, webkit } = require("playwright");

const [qr, home, version] = process.argv.slice(2);
const prefs = path.join(home, ".hisyocode", "ui-prefs.json");
const defaults = path.join(home, ".hisyocode", "defaults.json");
const screenshots = process.env.HISYOCODE_WEBKIT_SCREENSHOTS;
const read = file => JSON.parse(fs.readFileSync(file, "utf8"));

async function main() {
  const browser = await webkit.launch();
  try {
    const context = await browser.newContext({
      ...devices["iPhone 13"], viewport: { width: 390, height: 844 }, colorScheme: "dark",
      serviceWorkers: "block",
    });
    const page = await context.newPage();
    page.setDefaultTimeout(8000);
    const errors = [];
    page.on("pageerror", error => errors.push(error.message));
    const settings = page.locator("#settings");
    const tab = name => settings.getByRole("navigation").getByRole("button", { name, exact: true });
    const row = name => settings.getByRole("switch", { name, exact: true });
    const segment = name => settings.getByRole("radiogroup", { name, exact: true });
    const choice = (name, label) => segment(name).getByRole("radio", { name: label, exact: true });
    const select = name => settings.getByRole("combobox", { name, exact: true });
    const showWorking = row("作業内容を一覧に出す");
    const autoComplete = "応答が終わったら「完了」へ移す";
    const shot = name => screenshots && page.screenshot({ path: path.join(screenshots, `websettings-${name}.png`), caret: "hide", scale: "css" });
    const changed = (method = "phone.setSetting") => page.waitForResponse(response =>
      response.request().method() === "POST" &&
      new URL(response.url()).pathname === "/phone" &&
      response.request().postDataJSON()?.method === method);
    const set = async (action, method) => {
      const response = changed(method);
      await action();
      assert.ok((await (await response).json()).body);
      await page.locator("#settings-content:not([inert])").waitFor({ state: "attached" });
    };

    await page.goto(qr);
    await page.getByRole("button", { name: "設定", exact: true }).click();
    await showWorking.waitFor();
    assert.equal(await showWorking.isChecked(), true);
    assert.equal(Math.round(await settings.evaluate(node => node.getBoundingClientRect().width)), 390);
    assert.equal(await tab("一般").evaluate(node => node.getBoundingClientRect().height >= 44), true);
    assert.deepEqual(await settings.getByRole("navigation").getByRole("button").allTextContents(),
      ["一般", "フォルダ", "プロバイダー", "プラグイン", "この端末", "接続"]);
    await shot("general-dark");

    const pluginVisibility = row("サイドバーに表示");
    const pluginPosition = select("サイドバーでの位置");
    assert.equal(await pluginVisibility.count(), 0);
    await tab("プラグイン").click();
    await set(() => pluginVisibility.uncheck());
    await set(() => pluginPosition.selectOption({ label: "下" }));
    const plugins = read(path.join(home, ".hisyocode", "sidebar-plugins.json"));
    assert.equal(plugins.hidden, true);
    assert.equal(plugins.position, "bottom");

    await tab("一般").click();
    await set(() => showWorking.uncheck());
    assert.equal(read(prefs).show_working, false);
    const pcChange = path.join(home, ".hisyocode", "ui-prefs-write.json");
    fs.writeFileSync(pcChange, JSON.stringify({ ...read(prefs), show_working: true }));
    fs.renameSync(pcChange, prefs);
    await settings.locator('#setting-features\\.toggleWorking:checked').waitFor();

    await settings.getByRole("searchbox").fill("応答が終わったら");
    const searchResult = settings.getByRole("button", { name: `${autoComplete} 一般` });
    await searchResult.waitFor();
    await shot("search-dark");
    await searchResult.click();
    await row(autoComplete).waitFor();
    assert.equal(await row(autoComplete).evaluate(node => node === document.activeElement), true);
    await settings.getByRole("searchbox").fill("一致しない検索語");
    assert.equal(await settings.locator(".settings-results button").count(), 0);
    await settings.getByRole("searchbox").fill("");

    await set(() => select("既定の承認方法").selectOption("AutoEdits"));
    assert.equal(read(defaults).permission, "auto_edits");
    await select("既定の承認方法").waitFor();
    await shot("permissions-dark");

    await tab("プロバイダー").click();
    await select("Codex · モデル").waitFor();
    await shot("providers-dark");
    await tab("プラグイン").click();
    await row("ChatGPT").waitFor();
    await row("Dot").waitFor();
    assert.equal(await pluginVisibility.isChecked(), false);
    await shot("plugins-dark");
    await tab("フォルダ").click();
    const project = select("フォルダ");
    await project.selectOption({ label: "共有フォルダ" });
    await settings.getByLabel("名前を編集").waitFor();
    await row("Codex").waitFor();
    await shot("project-dark");
    await tab("プロバイダー").click();
    assert.equal(await project.count(), 0);
    await tab("フォルダ").click();
    await project.selectOption("");
    await settings.getByLabel("名前を編集").waitFor({ state: "hidden" });
    await row("Codex").waitFor({ state: "hidden" });
    await tab("一般").click();
    await page.emulateMedia({ colorScheme: "light" });
    await showWorking.waitFor();
    assert.equal(await showWorking.evaluate(node => {
      const box = node.getBoundingClientRect();
      return box.width >= 44 && box.height >= 44;
    }), true);
    await shot("general-light");
    await tab("この端末").click();
    await choice("テーマ", "ダーク").click();
    await page.waitForFunction(() => getComputedStyle(document.documentElement).colorScheme === "dark");
    await choice("文字の大きさ", "大きめ").click();
    await page.waitForFunction(() => document.documentElement.dataset.textSize === "large");
    assert.equal(await row("通知").count(), 0);
    for (const [label, kind] of [
      ["完了の通知", "completed"], ["失敗の通知", "failed"], ["承認待ちの通知", "waitingApproval"],
    ]) {
      const filter = row(label);
      assert.equal(await filter.isChecked(), true);
      await set(() => filter.uncheck(), "phone.setNotification");
      const [saved] = read(path.join(home, ".hisyocode", "phone-devices.json"));
      assert.equal(saved.notifications[kind], false);
    }
    assert.equal(await choice("テーマ", "ダーク").evaluate(node => node.getBoundingClientRect().height >= 44), true);
    assert.equal(await row("Shift+Enter で送信").count(), 0);
    await shot("device-dark");
    await choice("テーマ", "ライト").click();
    await page.waitForFunction(() => getComputedStyle(document.documentElement).colorScheme === "light");
    await shot("device-light");
    await settings.getByRole("button", { name: "戻る", exact: true }).click();
    await settings.waitFor({ state: "hidden" });
    await page.getByRole("button", { name: "設定", exact: true }).click();
    await page.goBack();
    await settings.waitFor({ state: "hidden" });
    await page.getByText("Web thread", { exact: true }).click();
    await page.locator("#conversation").waitFor();
    assert.equal(await page.getByRole("button", { name: "設定", exact: true }).count(), 0);
    // The device preference survives a full reload and never changes the desktop send key.
    await page.reload();
    await page.locator("#conversation").waitFor();
    await page.locator("#back").click();
    await page.getByRole("button", { name: "設定", exact: true }).click();
    await tab("この端末").click();
    assert.equal(await choice("文字の大きさ", "大きめ").getAttribute("aria-checked"), "true");
    assert.equal(await choice("テーマ", "ライト").getAttribute("aria-checked"), "true");
    assert.equal(read(prefs).shift_enter_sends, false);
    await row("完了の通知").waitFor();
    assert.equal(await row("完了の通知").isChecked(), false);
    assert.equal(await row("失敗の通知").isChecked(), false);
    assert.equal(await row("承認待ちの通知").isChecked(), false);

    await tab("接続").click();
    await settings.getByText(version, { exact: true }).waitFor();
    await settings.getByText(new URL(qr).host, { exact: true }).waitFor();
    assert.ok(await settings.locator("#setting-computer").textContent());
    await shot("connection-light");
    await settings.getByRole("button", { name: "この端末を外す", exact: true }).click();
    const confirmation = page.getByRole("dialog", { name: "この端末を外しますか？" });
    await confirmation.getByRole("button", { name: "キャンセル" }).click();
    await confirmation.waitFor({ state: "hidden" });
    await settings.getByRole("button", { name: "この端末を外す", exact: true }).click();
    await shot("disconnect-light");
    await confirmation.getByRole("button", { name: "外す", exact: true }).click();
    await page.getByRole("heading", { name: "PC をつなぐ" }).waitFor();
    assert.equal((await context.cookies()).some(cookie => cookie.name === "hisyocode_web"), false);
    assert.deepEqual(errors, []);
    console.log("WebKit settings passed (390×844, dark/light, desktop settings round trip)");
  } finally {
    await browser.close();
  }
}

main().catch(error => { console.error(error); process.exitCode = 1; });
