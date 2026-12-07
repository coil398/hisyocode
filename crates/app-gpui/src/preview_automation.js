(() => {
    if (window !== window.top) return;

    const consoleEntries = [];
    const network = [];
    const secrets = new Map();
    const push = (list, entry) => {
        if (list.length === 60) list.shift();
        list.push(entry);
    };
    const remember = field => {
        if (field.value.length > 0) secrets.set(field, field.value);
        else secrets.delete(field);
    };
    const sensitive = node => node instanceof HTMLInputElement &&
        (node.type === "password" || /(?:password|one-time-code|cc-number|cc-csc)/i.test(node.autocomplete));
    window.addEventListener("input", event => {
        if (sensitive(event.target)) remember(event.target);
    }, true);
    const clean = (value, max = 320) => {
        let text = String(value ?? "");
        if (secrets.size) {
            const alternatives = [...new Set(secrets.values())]
                .sort((a, b) => b.length - a.length)
                .map(secret => secret.replace(/[.*+?^${}()|[\]\\]/g, "\\$&"));
            const pattern = new RegExp([...alternatives, "\\[masked\\]"].join("|"), "g");
            text = text.replace(pattern, "[masked]");
        }
        return text.slice(0, max);
    };
    const endpoint = value => {
        try {
            const url = new URL(value, location.href);
            return ["http:", "https:"].includes(url.protocol) ? url.origin + url.pathname : "";
        } catch {
            return "";
        }
    };
    const failure = (url, reason) => push(network, clean(`${reason} ${endpoint(url)}`));
    const log = (level, message) => push(consoleEntries, { level, message: clean(message, 4096) });

    for (const level of ["error", "warn", "log"]) {
        const original = console[level];
        console[level] = function (...args) {
            log(level, args.map(arg => typeof arg === "string" ? arg :
                (typeof arg === "number" || typeof arg === "boolean") ? String(arg) : "[object]").join(" "));
            return Reflect.apply(original, this, args);
        };
    }
    window.addEventListener("error", event => {
        if (event instanceof ErrorEvent) log("error", event.message);
        else if (event.target?.src || event.target?.href) failure(event.target.src || event.target.href, "resource");
    }, true);
    window.addEventListener("unhandledrejection", event => {
        log("error", typeof event.reason === "string" ? event.reason :
            event.reason instanceof Error ? event.reason.message : "Unhandled promise rejection");
    });
    const fetchPage = window.fetch;
    window.fetch = async function (...args) {
        const input = args[0];
        const url = input instanceof Request ? input.url : input;
        try {
            const response = await Reflect.apply(fetchPage, this, args);
            if (!response.ok && response.status) failure(response.url || url, response.status);
            return response;
        } catch (error) {
            failure(url, "fetch");
            throw error;
        }
    };
    const xhrOpen = XMLHttpRequest.prototype.open;
    const xhrSend = XMLHttpRequest.prototype.send;
    const requests = new WeakMap();
    XMLHttpRequest.prototype.open = function (method, url, ...rest) {
        const result = Reflect.apply(xhrOpen, this, [method, url, ...rest]);
        requests.set(this, url);
        return result;
    };
    XMLHttpRequest.prototype.send = function (...args) {
        const url = requests.get(this);
        this.addEventListener("loadend", () => {
            if (this.status === 0 || this.status >= 400) failure(this.responseURL || url, this.status || "xhr");
        }, { once: true });
        return Reflect.apply(xhrSend, this, args);
    };

    const controls = "a[href],button,input:not([type=hidden]),textarea,select,summary,[role=button],[tabindex],[contenteditable=true]";
    const visible = node => Boolean(node?.getClientRects().length) &&
        getComputedStyle(node).visibility === "visible";
    const enabled = node => !node.matches(":disabled,[aria-disabled=true]");
    const editable = node => node instanceof HTMLTextAreaElement ||
        (node instanceof HTMLInputElement && /^(text|search|email|tel|url|number|password)$/i.test(node.type));
    const label = node => {
        const labelled = (node.getAttribute("aria-labelledby") || "").split(/\s+/)
            .map(id => document.getElementById(id)?.innerText).filter(Boolean).join(" ");
        return clean(node.getAttribute("aria-label") || labelled ||
            Array.from(node.labels || [], item => item.innerText).join(" ") ||
            node.getAttribute("alt") || node.innerText || node.placeholder || node.getAttribute("name"), 180);
    };
    const selector = node => {
        const parts = [];
        for (let item = node; item; item = item.parentElement) {
            if (item.id && document.querySelectorAll("#" + CSS.escape(item.id)).length === 1) {
                parts.unshift("#" + CSS.escape(item.id));
                break;
            }
            let n = 1;
            for (let sibling = item.previousElementSibling; sibling; sibling = sibling.previousElementSibling) {
                if (sibling.localName === item.localName) n++;
            }
            parts.unshift(`${CSS.escape(item.localName)}:nth-of-type(${n})`);
        }
        return parts.join(" > ").slice(0, 1024);
    };
    const observe = value => {
        const dom = [];
        for (const node of document.querySelectorAll(`${controls},h1,h2,h3,[role=status],[role=alert]`)) {
            if (!visible(node)) continue;
            dom.push({ tag: node.getAttribute("role") || node.localName, label: label(node), selector: selector(node) });
            if (dom.length === 50) break;
        }
        return {
            url: location.href, title: clean(document.title), dom,
            console: consoleEntries.map(({ level, message }) => ({ level, message: clean(message) })),
            network: network.map(item => clean(item)), value,
        };
    };
    const destination = (url, origins) => {
        const target = new URL(url, location.href);
        return !target.username && !target.password && ["http:", "https:"].includes(target.protocol) &&
            origins.includes(target.origin);
    };
    const formAllowed = (form, submitter, origins) =>
        !form || (submitter?.getAttribute("formmethod") || form.method) === "dialog" ||
        destination(submitter?.getAttribute("formaction") || form.action, origins);

    const click = (node, origins) => {
        if (!(node instanceof HTMLElement) || !visible(node) || !enabled(node)) return { error: "missing" };
        const link = node.closest("a[href],area[href]");
        const submitter = node.closest("button,input[type=submit],input[type=image]");
        if ((link && !destination(link.href, origins)) ||
            (["submit", "image"].includes(submitter?.type) &&
                !formAllowed(submitter.form, submitter, origins))) return { error: "blocked" };
        if (link?.target && !["_self", "_top", "_parent"].includes(link.target.toLowerCase())) {
            return { error: "failed" };
        }
        node.scrollIntoView({ block: "nearest", inline: "nearest" });
        node.focus({ preventScroll: true });
        node.click();
        return { ok: true };
    };

    const run = (expected, action, origins) => {
        if (location.origin !== expected || !origins.includes(location.origin)) return { error: "blocked" };
        if (action.action === "observe" || action.action === "evaluate") {
            for (const field of document.querySelectorAll("input")) {
                if (sensitive(field)) remember(field);
            }
        }
        let node;
        if ("selector" in action) {
            node = document.querySelector(action.selector);
            if (!node && !(action.action === "evaluate" && action.property === "count")) {
                return { error: "missing" };
            }
        }
        switch (action.action) {
            case "observe":
                return observe(null);
            case "evaluate": {
                let value;
                switch (action.property) {
                    case "count": value = document.querySelectorAll(action.selector).length; break;
                    case "visible": value = visible(node); break;
                    case "enabled": value = enabled(node); break;
                    case "checked": value = node.checked ?? node.getAttribute("aria-checked") === "true"; break;
                    case "text": value = clean(node.innerText); break;
                    default: return { error: "failed" };
                }
                return observe(value);
            }
            case "click":
                return click(node, origins);
            case "fill": {
                if ((!editable(node) && !node.isContentEditable) || !visible(node) || !enabled(node) || node.readOnly) {
                    return { error: "input" };
                }
                const secret = sensitive(node);
                node.focus();
                if (node.isContentEditable) {
                    node.textContent = action.text;
                } else {
                    const prototype = node instanceof HTMLTextAreaElement ? HTMLTextAreaElement.prototype : HTMLInputElement.prototype;
                    Object.getOwnPropertyDescriptor(prototype, "value").set.call(node, action.text);
                }
                if (secret) remember(node);
                node.dispatchEvent(new InputEvent("input", { bubbles: true, composed: true, inputType: "insertText" }));
                node.dispatchEvent(new Event("change", { bubbles: true }));
                return { ok: true, sensitive: secret };
            }
            case "press": {
                const focused = document.activeElement;
                const key = action.key === "Space" ? " " : action.key;
                const init = { key, bubbles: true, cancelable: true, composed: true };
                if (focused.dispatchEvent(new KeyboardEvent("keydown", init))) {
                    if (key === "Tab") {
                        const candidates = Array.from(document.querySelectorAll(controls))
                            .filter(item => item.tabIndex >= 0 && visible(item) && enabled(item))
                            .sort((a, b) => (a.tabIndex || Infinity) - (b.tabIndex || Infinity));
                        candidates[(candidates.indexOf(focused) + 1) % candidates.length]?.focus();
                    } else if (key === "Escape") {
                        const dialog = focused.closest("dialog[open]");
                        if (dialog?.dispatchEvent(new Event("cancel", { cancelable: true }))) dialog.close();
                    } else if (key === "Enter" && focused instanceof HTMLInputElement && editable(focused) && focused.form) {
                        const submitter = Array.from(focused.form.elements)
                            .find(item => ["submit", "image"].includes(item.type) && enabled(item));
                        if (!formAllowed(focused.form, submitter, origins)) return { error: "blocked" };
                        focused.form.requestSubmit(submitter);
                    } else if ((key === "Enter" || key === " ") && focused.matches("button,a[href],input[type=submit]")) {
                        const result = click(focused, origins);
                        if (!result.ok) return result;
                    } else if (key === "ArrowDown" || key === "ArrowUp") {
                        window.scrollBy(0, key === "ArrowDown" ? 40 : -40);
                    }
                }
                focused.dispatchEvent(new KeyboardEvent("keyup", init));
                break;
            }
            case "scroll":
                window.scrollBy(action.x, action.y);
                break;
            default:
                return { error: "failed" };
        }
        return { ok: true };
    };
    Object.defineProperty(window, "__hisyocodeBrowser", {
        value(expected, action, origins) {
            try {
                return run(expected, action, origins);
            } catch {
                return { error: "failed" };
            }
        },
    });
})();
