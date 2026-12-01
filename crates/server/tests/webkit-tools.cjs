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
      if (output) return page.screenshot({
        path: path.join(output, `toolfmt-mobile-${name}.png`), scale: "css", animations: "disabled",
      });
    };
    const openThread = title => page.getByText(title, { exact: true }).click();
    const work = page.locator(".work");
    const header = work.locator(":scope > summary");
    const disclosed = work.locator(".work-entry[open] .work-output > pre");
    const activity = page.locator(".work-current");
    const label = "cargo test --workspace を実行中";

    await page.goto(process.argv[2]);
    await openThread("進行中のツール");
    await activity.waitFor();
    assert.equal(await activity.innerText(), label);
    assert.equal(await page.getByText(label, { exact: true }).count(), 2);
    assert.equal(await work.locator(".work-step .shimmer").evaluate(node => getComputedStyle(node).animationName), "none");
    assert.match(await header.locator("time").innerText(), /^\d+:\d{2}$/);
    await page.waitForFunction(() => getComputedStyle(document.querySelector(".work-current")).animationName === "text-shimmer");
    assert.equal(await page.locator("#activity").isVisible(), false);
    await capture("running");

    await header.click();
    await work.getByText("テストの完了を待った", { exact: true }).waitFor();
    const command = work.locator(".work-entry > summary").filter({ hasText: label });
    await command.waitFor();
    assert.equal(await disclosed.count(), 0);
    const monitor = work.locator("summary").filter({ hasText: "テストの完了を待った" });
    await monitor.click();
    await page.waitForFunction(() => {
      const output = document.querySelector(".work-entry[open] .work-output");
      if (!output?.innerText.trim()) return false;
      const clip = output.parentElement.getBoundingClientRect();
      return clip.bottom >= output.getBoundingClientRect().bottom - .5;
    });
    assert.equal(await disclosed.innerText(),
      '{\n  "description": "テストの完了",\n  "timeout_ms": 1800000\n}');
    await capture("open");
    await command.click();
    const commandOutput = disclosed.filter({ hasText: "R=/home/operator/runs" });
    await page.waitForFunction(() => Array.from(document.querySelectorAll(".work-entry[open] .work-output pre"))
      .some(node => node.innerText.startsWith("R=/home/operator/runs")));
    assert.match(await commandOutput.innerText(),
      /^R=\/home\/operator\/runs; cd/);

    await page.locator("#back").click();
    await openThread("完了したツール");
    await header.waitFor();
    assert.equal(await header.locator(".work-label").innerText(), "ツール 2 件");
    assert.equal(await header.locator("time").innerText(), "0:26");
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
