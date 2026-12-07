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

const automation = fs.readFileSync(path.join(__dirname, "../src/preview_automation.js"), "utf8");

for (const [engineName, engine] of Object.entries({ chromium, webkit })) {
    test(`${engineName}: browser verification acts, reads, and reports bounded diagnostics`, async () => {
        const browser = await engine.launch();
        try {
            const page = await browser.newPage();
            await page.addInitScript(automation);
            await page.route(pageUrl, route => route.fulfill({
                contentType: "text/html",
                body: `<!doctype html><title>Local preview</title>
                    <style>body{height:3000px}</style>
                    <input id="password" type="password" aria-label="Password">
                    <button id="verify">Verify</button><p id="result"></p>
                    <form id="search"><input id="query"><button>Search</button></form>
                    <a id="outside" href="http://localhost:5174/">Outside</a>
                    <a id="unsafe" href="javascript:console.error('must not run')">Unsafe</a>
                    <script>
                        console.warn("page warning");
                        console.log("page loaded");
                        document.getElementById("password").addEventListener("input", event =>
                            console.error("value " + event.target.value));
                        document.getElementById("verify").addEventListener("click", () => {
                            document.getElementById("result").textContent = "Verified";
                        });
                        document.getElementById("search").addEventListener("submit", event => {
                            event.preventDefault();
                            document.getElementById("result").textContent = "Submitted";
                        });
                        fetch("/failed").catch(() => {});
                        const xhr = new XMLHttpRequest();
                        xhr.open("GET", "/missing");
                        xhr.send();
                        setTimeout(() => { throw new Error("uncaught test"); }, 0);
                    </script>`,
            }));
            await page.route("http://localhost/failed", route => route.fulfill({ status: 503, body: "" }));
            await page.route("http://localhost/missing", route => route.fulfill({ status: 404, body: "" }));
            await page.goto(pageUrl);
            const origin = new URL(pageUrl).origin;
            const run = action => page.evaluate(({ origin, action }) =>
                window.__hisyocodeBrowser(origin, action, [origin]), { origin, action });
            await page.waitForFunction(origin => {
                const page = window.__hisyocodeBrowser(origin, { action: "observe" }, [origin]);
                return page.network.length === 2 && page.console.some(item => item.message.includes("uncaught test"));
            }, origin);

            assert.deepEqual(await run({ action: "click", selector: "#outside" }), { error: "blocked" });
            assert.deepEqual(await run({ action: "click", selector: "#unsafe" }), { error: "blocked" });
            assert.deepEqual(await page.evaluate(() =>
                window.__hisyocodeBrowser("http://localhost:5174", { action: "observe" }, ["http://localhost:5174"])),
                { error: "blocked" });
            assert.equal((await run({ action: "evaluate", selector: ".absent", property: "count" })).value, 0);
            assert.deepEqual(await run({ action: "click", selector: "#absent" }), { error: "missing" });
            assert.deepEqual(await run({ action: "fill", selector: "#password", text: "test-P4ssword" }),
                { ok: true, sensitive: true });
            assert.deepEqual(await run({ action: "press", key: "Tab" }), { ok: true });
            assert.equal(await page.evaluate(() => document.activeElement.id), "verify");
            assert.deepEqual(await run({ action: "click", selector: "#verify" }), { ok: true });
            assert.equal((await run({ action: "evaluate", selector: "#result", property: "text" })).value, "Verified");
            await page.locator("#query").focus();
            assert.deepEqual(await run({ action: "press", key: "Enter" }), { ok: true });
            assert.equal((await run({ action: "evaluate", selector: "#result", property: "text" })).value, "Submitted");
            assert.deepEqual(await run({ action: "scroll", x: 0, y: 500 }), { ok: true });
            await page.waitForFunction(() => scrollY >= 500);

            const observation = await run({ action: "observe" });
            assert.equal(observation.title, "Local preview");
            assert.equal(observation.url, pageUrl);
            assert.ok(observation.dom.some(item => item.selector === "#password" && item.label === "Password"));
            assert.ok(observation.console.some(item => item.level === "error" && item.message === "value [masked]"));
            assert.ok(observation.console.some(item => item.level === "warn" && item.message === "page warning"));
            assert.ok(observation.console.some(item => item.level === "log" && item.message === "page loaded"));
            assert.ok(observation.network.some(item => item === "503 http://localhost/failed"));
            assert.ok(observation.network.some(item => item === "404 http://localhost/missing"));
            assert.ok(!JSON.stringify(observation).includes("test-P4ssword"));
        } finally {
            await browser.close();
        }
    });

    test(`${engineName}: browser verification masks typed secrets and preserves selectors and ordinary text`, async () => {
        const browser = await engine.launch();
        try {
            const page = await browser.newPage();
            await page.addInitScript(automation);
            await page.route(pageUrl, route => route.fulfill({
                contentType: "text/html",
                body: `<!doctype html><main id="form">
                    <input id="password" type="password"><input id="code" autocomplete="one-time-code">
                    <input id="quantity" type="number"><input id="item">
                    <a href="#form">Back</a><p id="result" role="status"></p>
                    <script>
                        document.getElementById("item").addEventListener("input", event => {
                            document.getElementById("result").textContent = event.target.value;
                            console.log("item", event.target.value);
                        });
                        document.getElementById("code").addEventListener("input", event =>
                            console.log("code", event.target.value));
                    </script></main>`,
            }));
            await page.goto(pageUrl);
            const origin = new URL(pageUrl).origin;
            const run = action => page.evaluate(({ origin, action }) =>
                window.__hisyocodeBrowser(origin, action, [origin]), { origin, action });
            await page.locator("#password").pressSequentially("admin1");
            await page.evaluate(() => console.log("login", document.getElementById("password").value));
            const takenOver = await run({ action: "observe" });
            assert.deepEqual(takenOver.console, [{ level: "log", message: "login [masked]" }]);
            assert.ok(!JSON.stringify(takenOver.console).includes("dmin1"));
            const link = takenOver.dom.find(item => item.tag === "a");
            assert.equal(link.selector, "#form > a:nth-of-type(1)");
            assert.equal((await run({ action: "evaluate", selector: link.selector, property: "count" })).value, 1);

            assert.deepEqual(await run({ action: "fill", selector: "#quantity", text: "1" }),
                { ok: true, sensitive: false });
            assert.deepEqual(await run({ action: "fill", selector: "#item", text: "牛乳" }),
                { ok: true, sensitive: false });
            assert.equal((await run({ action: "evaluate", selector: "#result", property: "text" })).value, "牛乳");
            assert.deepEqual(await run({ action: "fill", selector: "#code", text: "ad" }),
                { ok: true, sensitive: true });
            await page.evaluate(() => console.log("login", document.getElementById("password").value));
            assert.deepEqual(await run({ action: "fill", selector: "#code", text: "masked" }),
                { ok: true, sensitive: true });
            const observed = await run({ action: "observe" });
            assert.equal(observed.dom.find(item => item.tag === "a").selector, link.selector);
            assert.deepEqual(observed.console.map(item => item.message),
                ["login [masked]", "item 牛乳", "code [masked]", "login [masked]", "code [masked]"]);
        } finally {
            await browser.close();
        }
    });
}
