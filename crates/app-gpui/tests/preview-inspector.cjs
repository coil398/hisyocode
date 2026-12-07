const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const { test } = require("node:test");
const { chromium, webkit } = require("playwright");

const script = fs.readFileSync(path.join(__dirname, "../src/preview_inspector.js"), "utf8");
const pageUrl = "http://localhost/preview";
const markup = `<!doctype html>
<style>
  #target { color: rgb(255, 0, 0); opacity: 0.5; transition: color 180ms, opacity 180ms; }
</style>
<button id="target" style="margin: 8px">Target</button>
<div id="menu"><button id="menu-item">Open menu item</button></div>
<dialog id="dialog"><button id="dialog-item">Dialog item</button></dialog>`;

async function withPage(engine, run, response = { body: markup }) {
    const browser = await engine.launch();
    try {
        const page = await browser.newPage();
        await page.route(pageUrl, route => route.fulfill({ contentType: "text/html", ...response }));
        await page.goto(pageUrl);
        await page.evaluate(() => {
            window.reports = [];
            window.leaked = [];
            window.ipc = { postMessage: json => reports.push(JSON.parse(json)) };
            for (const type of ["pointerdown", "pointermove", "pointerup", "mousedown", "mousemove", "mouseup", "click"]) {
                document.addEventListener(type, () => leaked.push(type), true);
            }
        });
        await run(page);
    } finally {
        await browser.close();
    }
}

async function pick(page, token) {
    await page.evaluate(({ source, token }) => {
        (0, eval)(source)(token, ["color"], "#7766ff");
    }, { source: script, token });
}

for (const [name, engine] of Object.entries({ chromium, webkit })) {
    test(`${name}: picker consumes pointer and mouse events over page menus and modal dialogs`, () =>
        withPage(engine, async page => {
            for (const [token, selector] of [[1, "#menu-item"], [2, "#dialog-item"]]) {
                if (token === 2) await page.locator("#dialog").evaluate(dialog => dialog.showModal());
                await pick(page, token);
                const { x, y, width, height } = await page.locator(selector).boundingBox();
                await page.mouse.move(x + width / 2, y + height / 2);
                await page.mouse.down();
                await page.mouse.up();
                await page.waitForFunction(token => reports.some(report => report.token === token), token);
                const report = await page.evaluate(token => reports.find(report => report.token === token), token);
                assert.equal(report.event, "selected");
                assert.equal(report.target.selector, selector);
                assert.deepEqual(await page.evaluate(() => leaked), []);
            }
            await pick(page, 3);
            const cancelled = await page.locator("#dialog-item").evaluate(button =>
                ["pointerdown", "pointermove", "pointerup", "mousedown", "mousemove", "mouseup", "click"]
                    .map(type => !button.dispatchEvent(new MouseEvent(type, { bubbles: true, cancelable: true }))));
            assert.deepEqual(cancelled, Array(7).fill(true));
            assert.deepEqual(await page.evaluate(() => leaked), []);
            await page.keyboard.press("Escape");
            assert.equal(await page.evaluate(() => reports.at(-1).event), "cancelled");
            assert.equal(await page.locator("#dialog").evaluate(dialog => dialog.open), true);
            await page.locator("#dialog-item").click();
            assert.ok((await page.evaluate(() => leaked)).includes("click"));
        }));

    test(`${name}: repeated CSS trials report original values and reset the applied style`, () =>
        withPage(engine, async page => {
            await pick(page, 7);
            await page.locator("#target").click();
            await page.waitForFunction(() => reports.some(report => report.event === "selected"));
            const trial = (request, entries) => page.evaluate(({ request, entries }) => {
                window.__hisyocodePreview.trial(7, request, entries);
                return reports.at(-1).changes;
            }, { request, entries });
            const originalColor = "rgb(255, 0, 0)";
            for (const [request, value, expected] of [
                [1, "blue", "rgb(0, 0, 255)"],
                [2, "green", "rgb(0, 128, 0)"],
                [3, "purple", "rgb(128, 0, 128)"],
            ]) {
                const changes = await trial(request, [["color", value], ["opacity", "1"]]);
                assert.deepEqual(changes, { color: [originalColor, expected], opacity: ["0.5", "1"] });
                await page.waitForFunction(color => getComputedStyle(document.querySelector("#target")).color === color, expected);
            }
            const target = page.locator("#target");
            await target.evaluate(node => node.style.padding = "4px");
            assert.deepEqual(await trial(4, []), {});
            assert.deepEqual(await target.evaluate(node => {
                const style = getComputedStyle(node);
                return [style.color, style.opacity, style.margin, style.padding, style.transitionDuration];
            }), [originalColor, "0.5", "8px", "4px", "0.18s, 0.18s"]);
            assert.deepEqual(await trial(5, [["color", "blue"]]), { color: [originalColor, "rgb(0, 0, 255)"] });
        }));

    test(`${name}: consecutive CSS trials and reset restore styles under CSP`, () =>
        withPage(engine, async page => {
            const target = page.locator("#target");
            await target.evaluate(node => {
                node.style.color = "red";
                node.style.opacity = "0.5";
            });
            await pick(page, 8);
            await target.click();
            await page.waitForFunction(() => reports.some(report => report.event === "selected"));

            for (const [request, entries, expected] of [
                [1, [["color", "blue"]], ["rgb(0, 0, 255)", "0.5"]],
                [2, [["opacity", "1"]], ["rgb(255, 0, 0)", "1"]],
                [3, [], ["rgb(255, 0, 0)", "0.5"]],
            ]) {
                const actual = await target.evaluate((node, { request, entries }) => {
                    window.__hisyocodePreview.trial(8, request, entries);
                    const style = getComputedStyle(node);
                    return [style.color, style.opacity];
                }, { request, entries });
                assert.deepEqual(actual, expected, `trial ${request}`);
            }
        }, {
            body: '<!doctype html><button id="target">Target</button>',
            headers: { "Content-Security-Policy": "style-src 'self'" },
        }));
}
