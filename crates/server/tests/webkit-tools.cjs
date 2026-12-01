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
    page.setDefaultTimeout(8000);
    const errors = [];
    page.on("pageerror", error => errors.push(error.message));
    const capture = name => {
      const output = process.env.HISYOCODE_TOOLFMT_SCREENSHOTS;
      if (output) return page.screenshot({ path: path.join(output, `toolfmt-mobile-${name}.png`), scale: "css" });
    };
    const openThread = title => page.getByText(title, { exact: true }).click();
    const work = page.locator(".work");
    const header = work.locator(":scope > summary");
    const disclosed = work.locator(".work-entry[open] > pre");
    const activity = page.locator("#activity-label");
    const label = "cargo test --workspace を実行中";

    await page.goto(process.argv[2]);
    await openThread("進行中のツール");
    await activity.waitFor();
    assert.equal(await activity.innerText(), label);
    assert.equal(await page.getByText(label, { exact: true }).count(), 2);
    assert.deepEqual(await page.getByText(label, { exact: true }).evaluateAll(nodes =>
      nodes.filter(node => !node.closest("details:not([open])")).map(node => node.id)), ["activity-label"]);
    assert.match(await header.innerText(), /^ツール 2 件 · \d+:\d{2}$/);
    assert.equal(await activity.evaluate(node => getComputedStyle(node).animationName), "text-shimmer");
    assert.match(await activity.evaluate(node => getComputedStyle(node).fontFamily), /Mono|monospace/);
    assert.equal(await page.locator("#activity-commands").innerText(), ">_ 1");
    await capture("running");

    await header.click();
    await work.getByText("テストの完了 を待った", { exact: true }).waitFor();
    const command = work.locator("summary").filter({ hasText: label });
    await command.waitFor();
    assert.equal(await disclosed.count(), 0);
    const monitor = work.locator("summary").filter({ hasText: "テストの完了 を待った" });
    await monitor.click();
    assert.equal(await disclosed.innerText(),
      '{\n  "description": "テストの完了",\n  "timeout_ms": 1800000\n}');
    await capture("open");
    await command.click();
    assert.match(await disclosed.filter({ hasText: "R=/home/operator/runs" }).innerText(),
      /^R=\/home\/operator\/runs; cd/);

    await page.locator("#back").click();
    await openThread("完了したツール");
    await header.waitFor();
    assert.equal(await header.innerText(), "ツール 2 件 · 0:26");
    assert.equal(await page.locator("#activity").isVisible(), false);
    await capture("done");
    assert.deepEqual(errors, []);
    console.log("tool labels, timing, shimmer and argument disclosures passed");
  } finally {
    await browser.close();
  }
}

main().catch(error => {
  console.error(error);
  process.exitCode = 1;
});
