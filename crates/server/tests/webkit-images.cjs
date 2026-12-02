const assert = require("node:assert/strict");
const path = require("node:path");
const { devices, webkit } = require("playwright");

async function main() {
  const browser = await webkit.launch();
  try {
    const context = await browser.newContext({
      ...devices["iPhone 13"], viewport: { width: 390, height: 844 },
      colorScheme: "dark", serviceWorkers: "block",
    });
    const page = await context.newPage();
    const errors = [];
    page.on("pageerror", error => errors.push(error.message));
    await page.goto(process.argv[2]);
    await page.getByText("画像の確認", { exact: true }).tap();
    const first = page.locator(".assistant .image-thumbnail");
    await first.first().waitFor({ state: "attached" });
    assert.equal(await first.count(), 2);
    await first.last().locator("img[src]").waitFor();
    await page.waitForFunction(() => document.querySelectorAll('.assistant .image-thumbnail[data-state="ready"]').length === 2);
    assert.equal(await page.locator(".assistant .image-gallery").getAttribute("data-columns"), "2");
    const work = page.locator("details.work");
    assert.equal(await work.count(), 1);
    assert.equal(await work.getAttribute("open"), null);
    await page.locator(".work + .image-gallery .image-thumbnail[data-state=ready]").waitFor();
    const screenshot = name => process.env.HISYOCODE_WEBKIT_SCREENSHOTS && page.screenshot({
      path: path.join(process.env.HISYOCODE_WEBKIT_SCREENSHOTS, `images-webkit-${name}.png`),
      animations: "disabled",
    });
    await screenshot("thumbnails");
    await first.first().tap();
    const dialog = page.getByRole("dialog", { name: "画像" });
    await dialog.waitFor();
    await dialog.locator(".image-stage[data-state=ready] img").waitFor();
    assert.equal(await dialog.locator("img").getAttribute("alt"), "青いグラフ");
    const touch = (type, pointerId, clientX, clientY) => dialog.locator(".image-stage").dispatchEvent(type, {
      pointerId, pointerType: "touch", clientX, clientY, bubbles: true,
    });
    await touch("pointerdown", 1, 130, 400);
    await touch("pointerdown", 2, 230, 400);
    await touch("pointermove", 2, 330, 400);
    assert.match(await dialog.locator("img").evaluate(image => image.style.transform), /scale\(2\)/);
    await touch("pointerup", 1, 130, 400);
    await touch("pointerup", 2, 330, 400);
    await page.keyboard.press("ArrowRight");
    await dialog.locator(".image-stage[data-state=ready] img").waitFor();
    assert.equal(await dialog.locator("img").getAttribute("alt"), "緑のグラフ");
    await screenshot("lightbox");
    await page.keyboard.press("Escape");
    await dialog.waitFor({ state: "detached" });
    await first.first().tap();
    await dialog.waitFor();
    await page.mouse.click(10, 100);
    await dialog.waitFor({ state: "detached" });
    assert.deepEqual(errors, []);
    console.log("WebKit conversation images passed");
  } finally {
    await browser.close();
  }
}

main().catch(error => { console.error(error); process.exitCode = 1; });
