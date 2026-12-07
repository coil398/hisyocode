const assert = require("node:assert/strict");
const { webkit } = require("playwright");

async function main() {
  const browser = await webkit.launch();
  try {
    const context = await browser.newContext();
    const page = await context.newPage();
    const errors = [];
    const retrying = "一時的に接続できませんでした。少し待ってから再試行しています";
    const rateLimited = "アクセスが集中しています";
    page.on("pageerror", error => errors.push(error));
    await page.addInitScript(() => {
      const fetchResponse = window.fetch.bind(window);
      window.fetch = async (...args) => {
        const response = await fetchResponse(...args);
        if (!response.headers.has("x-test-body-disconnect")) return response;
        return new Response(new ReadableStream({
          start(controller) { controller.enqueue(new TextEncoder().encode('{"session":')); },
          pull(controller) { controller.error(new TypeError("connection lost while reading body")); },
        }));
      };
    });
    await page.route("**/guest/session", route => route.fulfill({
      status: 200,
      headers: { "x-test-body-disconnect": "1" },
    }), { times: 1 });
    await page.route("**/guest/session", route => route.fulfill({
      status: 429, json: { error: "too many attempts" },
    }), { times: 1 });
    await page.route("**/guest/session", route => route.abort(), { times: 1 });
    await page.goto(process.argv[2]);
    await page.getByText(retrying, { exact: true }).waitFor();
    assert.equal(new URL(page.url()).hash, new URL(process.argv[2]).hash);
    await page.getByText(`${rateLimited}。少し待ってから再試行しています`, { exact: true }).waitFor();
    await page.getByText(retrying, { exact: true }).waitFor();
    assert.equal(new URL(page.url()).hash, new URL(process.argv[2]).hash);
    await page.getByRole("heading", { name: "Guest WebKit" }).waitFor();
    await page.getByText('<img src=x onerror="alert(1)">', { exact: true }).waitFor();
    assert.equal(await page.locator("#transcript img").count(), 0);
    assert.equal(new URL(page.url()).hash, "");
    const savedSession = tab => tab.evaluate(() => sessionStorage.getItem("hisyocode.guest.session"));
    const firstSession = await savedSession(page);
    assert.ok(firstSession);
    const cookieName = session => `hisyocode_guest_${session}`;
    const cookie = (await context.cookies()).find(cookie => cookie.name === cookieName(firstSession));
    assert.equal(cookie.httpOnly, true);
    assert.equal(cookie.sameSite, "Strict");
    assert.equal(cookie.path, "/guest/");

    const tabs = [await context.newPage(), await context.newPage()];
    let resumeExchanges;
    const waitForBothTabs = new Promise(resolve => { resumeExchanges = resolve; });
    let exchanges = 0;
    for (const tab of tabs) {
      tab.on("pageerror", error => errors.push(error));
      await tab.route("**/guest/session", async route => {
        if (++exchanges === tabs.length) resumeExchanges();
        await waitForBothTabs;
        await route.continue();
      }, { times: 1 });
    }
    await Promise.all(tabs.map(tab => tab.goto(process.argv[2])));
    await Promise.all(tabs.map(tab => tab.getByRole("heading", { name: "Guest WebKit" }).waitFor()));
    const sessions = await Promise.all(tabs.map(savedSession));
    assert.equal(new Set([firstSession, ...sessions]).size, 3);
    await Promise.all(tabs.map(tab => tab.waitForResponse(response =>
      response.url().endsWith("/guest/rpc") && response.status() === 200)));
    await page.route("**/guest/rpc", route => route.fulfill({ status: 503 }), { times: 1 });
    await page.getByText("会話を読み込めませんでした。再接続しています").waitFor();
    assert.equal(await savedSession(page), firstSession);
    await page.getByText("会話を読み込めませんでした。再接続しています").waitFor({ state: "hidden" });
    await page.getByRole("heading", { name: "Guest WebKit" }).waitFor();

    await page.getByLabel("名前（任意）").fill("Taylor");
    await page.getByLabel("返信", { exact: true }).fill("Browser review");
    const replyButton = page.getByRole("button", { name: "確認を依頼する" });
    for (const [response, message] of [
      [{ status: 503 }, "一時的に接続できませんでした"],
      [{ status: 429, json: { error: "too many attempts" } }, rateLimited],
    ]) {
      const unavailableReply = route => {
        if (route.request().postDataJSON().method === "guest.reply") return route.fulfill(response);
        return route.continue();
      };
      await page.route("**/guest/rpc", unavailableReply);
      await replyButton.click();
      await page.getByText(message, { exact: true }).waitFor();
      assert.equal(await savedSession(page), firstSession);
      assert.equal(await page.getByLabel("返信", { exact: true }).inputValue(), "Browser review");
      await page.unroute("**/guest/rpc", unavailableReply);
    }
    await replyButton.click();
    await page.getByText("ホストに確認を依頼しました").waitFor();
    await page.getByText("Browser review", { exact: false }).waitFor();
    await page.reload();
    await page.getByText("Browser review", { exact: false }).waitFor();

    const [duplicate] = await Promise.all([
      page.waitForEvent("popup"),
      page.evaluate(() => { window.open(location.pathname); }),
    ]);
    duplicate.on("pageerror", error => errors.push(error));
    await duplicate.getByRole("heading", { name: "Guest WebKit" }).waitFor();
    assert.equal(await savedSession(duplicate), firstSession);

    let finishSwitch;
    let continueSwitch;
    const exchangeRetry = new Promise(resolve => { continueSwitch = resolve; });
    const waitForSwitch = new Promise(resolve => { finishSwitch = resolve; });
    await duplicate.route("**/guest/session", async route => {
      await exchangeRetry;
      await route.continue();
    }, { times: 1 });
    await duplicate.route("**/guest/session", async route => {
      await waitForSwitch;
      await route.fulfill({ status: 503 });
    }, { times: 1 });
    await duplicate.evaluate(token => { location.hash = `g=${token}`; }, process.argv[3]);
    try {
      await duplicate.locator("#transcript:empty").waitFor({ state: "attached" });
      assert.equal(await duplicate.locator("#reply button").isDisabled(), true);
      assert.equal(await duplicate.getByText("Browser review", { exact: false }).count(), 0);
    } finally {
      finishSwitch();
    }
    try {
      await duplicate.getByText(retrying, { exact: true }).waitFor();
      assert.equal(await savedSession(duplicate), firstSession);
    } finally {
      continueSwitch();
    }
    await duplicate.getByRole("heading", { name: "Next guest conversation" }).waitFor();
    await duplicate.getByText("Next conversation message", { exact: true }).waitFor();
    assert.equal(await duplicate.locator("#transcript .message").count(), 1);
    assert.equal(await duplicate.locator("#reply button").isVisible(), false);
    assert.equal(new URL(duplicate.url()).hash, "");
    const nextSession = await savedSession(duplicate);
    assert.ok(nextSession);
    assert.notEqual(nextSession, firstSession);
    const cookieNames = (await context.cookies()).map(cookie => cookie.name);
    for (const session of [firstSession, nextSession, ...sessions]) {
      assert.ok(cookieNames.includes(cookieName(session)));
    }
    const activeResponses = await Promise.all([page, ...tabs].map(tab => tab.waitForResponse(response =>
      response.url().endsWith("/guest/rpc"))));
    for (const response of activeResponses) assert.equal(response.status(), 200);
    assert.equal(await savedSession(page), firstSession);
    await page.getByText("Browser review", { exact: false }).waitFor();
    await Promise.all(tabs.map(tab => tab.close()));

    await duplicate.route("**/guest/rpc", route => route.fulfill({ status: 401 }));
    await duplicate.getByText("このリンクは期限切れまたは無効です").waitFor();
    assert.equal(await duplicate.locator("#transcript .message").count(), 0);
    assert.equal(await savedSession(duplicate), null);
    assert.equal(await duplicate.getByRole("button", { name: "確認を依頼する" }).isVisible(), false);
    assert.deepEqual(errors, []);
  } finally {
    await browser.close();
  }
}

main().catch(error => {
  console.error(error);
  process.exitCode = 1;
});
