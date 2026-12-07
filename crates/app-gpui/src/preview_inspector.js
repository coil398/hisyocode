// Runs in the main frame of the dedicated preview. Reports are untrusted in the app.
(token, properties, accent) => {
    if (!["http:", "https:"].includes(location.protocol)) return;
    window.__hisyocodePreview?.close();

    const outline = document.createElement("div");
    Object.assign(outline.style, {
        all: "initial", position: "fixed", boxSizing: "border-box",
        display: "none", pointerEvents: "none", zIndex: "2147483647",
        outline: "2px solid " + accent,
    });
    const topLayer = CSS.supports("selector(:popover-open)") ? ":modal, :popover-open" : ":modal";

    let start, selected, originalStyle, appliedStyle, finishTimer;
    let originalInline, appliedInline;
    const originalComputed = new Map();
    const report = (event) => window.ipc.postMessage(JSON.stringify({ token, ...event }));
    const bounds = (rect) => ({ x: rect.x + scrollX, y: rect.y + scrollY,
        width: rect.width, height: rect.height });
    const rectangle = (a, b) => ({ x: Math.min(a.x, b.x), y: Math.min(a.y, b.y),
        width: Math.abs(a.x - b.x), height: Math.abs(a.y - b.y) });
    const point = (e) => ({ x: e.clientX, y: e.clientY });
    const highlight = (rect, node) => {
        outline.style.display = rect ? "block" : "none";
        if (!rect) return;
        const parent = node?.closest(topLayer) ?? document.documentElement;
        if (outline.parentElement !== parent) parent.append(outline);
        Object.assign(outline.style, {
            left: rect.x + "px", top: rect.y + "px",
            width: rect.width + "px", height: rect.height + "px",
        });
    };
    const hit = ({ x, y }) => document.elementFromPoint(x, y);
    const selector = (node) => {
        const path = [];
        while (node && path.length < 12) {
            if (node.id && node.id.length < 100) {
                const id = "#" + CSS.escape(node.id);
                if (document.querySelectorAll(id).length === 1) {
                    path.unshift(id);
                    break;
                }
            }
            const parent = node.parentElement;
            const tag = CSS.escape(node.localName);
            const siblings = parent ? Array.from(parent.children).filter(el => el.localName === node.localName) : [];
            path.unshift(siblings.length > 1 ? tag + ":nth-of-type(" + (siblings.indexOf(node) + 1) + ")" : tag);
            node = parent;
        }
        return path.join(" > ").slice(0, 500);
    };
    const snapshot = (keys) => {
        const computed = getComputedStyle(selected);
        return Object.fromEntries(keys.map(key => [key, computed.getPropertyValue(key).slice(0, 128)]));
    };
    const inline = () => new Map(Array.from(selected.style, key =>
        [key, [selected.style.getPropertyValue(key), selected.style.getPropertyPriority(key)]]));
    const sameDeclaration = (a, b) => a?.[0] === b?.[0] && a?.[1] === b?.[1];
    const restoreStyle = (style) => {
        if (style === null) selected.removeAttribute("style");
        else selected.style.cssText = style;
    };
    const snapshotWithoutTransitions = (keys) => {
        const style = selected.getAttribute("style");
        const transitionKeys = keys.filter(key => key === "transition" || key.startsWith("transition-"));
        const transitions = snapshot(transitionKeys);
        selected.style.setProperty("transition", "none", "important");
        // Flush even on reset, when there may be no values to report.
        void getComputedStyle(selected).transitionProperty;
        const values = snapshot(keys);
        restoreStyle(style);
        return { ...values, ...transitions };
    };
    const reset = () => {
        if (appliedStyle === undefined) return;
        if (selected.getAttribute("style") === appliedStyle) {
            restoreStyle(originalStyle);
        } else {
            const current = inline();
            for (const key of new Set([...originalInline.keys(), ...appliedInline.keys()])) {
                const before = originalInline.get(key);
                const after = appliedInline.get(key);
                if (sameDeclaration(before, after) || !sameDeclaration(current.get(key), after)) continue;
                if (before) selected.style.setProperty(key, ...before);
                else selected.style.removeProperty(key);
            }
        }
        snapshotWithoutTransitions([]);
        appliedStyle = undefined;
    };
    const removeListeners = () => {
        clearTimeout(finishTimer);
        for (const event of pointerEvents) window.removeEventListener(event, capturePointer, capture);
        window.removeEventListener("keydown", escape, capture);
        outline.remove();
    };
    const close = () => {
        reset();
        removeListeners();
        delete window.__hisyocodePreview;
    };
    const escape = (e) => {
        if (e.key !== "Escape") return;
        e.preventDefault();
        e.stopImmediatePropagation();
        close();
        report({ event: "cancelled" });
    };
    let target;
    const finish = () => {
        removeListeners();
        if (target) report({ event: "selected", url: location.href, target });
    };
    const pointerEvents = [
        "pointerdown", "pointermove", "pointerup", "pointercancel",
        "mousedown", "mousemove", "mouseup", "click",
    ];
    const capture = { capture: true };
    const capturePointer = (e) => {
        e.preventDefault();
        e.stopImmediatePropagation();
        if (!e.isTrusted) return;
        if (e.type === "click") {
            if (target) finish();
            return;
        }
        if (target) return;
        const pos = point(e);
        if (e.type === "pointerdown" && e.button === 0) {
            start = pos;
        } else if (e.type === "pointercancel") {
            start = undefined;
            highlight(null);
        } else if (e.type === "pointermove") {
            const node = hit(pos);
            highlight(start ? rectangle(start, pos) : node?.getBoundingClientRect(), node);
        }
        if (e.type !== "pointerup" || !start || e.button !== 0) return;
        const rect = rectangle(start, pos);
        start = undefined;
        if (Math.max(rect.width, rect.height) >= 5) {
            target = { kind: "range", rect: bounds(rect) };
        } else {
            selected = hit(pos);
            if (!selected) return;
            target = { kind: "element", selector: selector(selected),
                tag: selected.localName.slice(0, 32),
                text: (selected.innerText ?? selected.textContent ?? "").trim().slice(0, 380),
                rect: bounds(selected.getBoundingClientRect()), computed: snapshot(properties) };
        }
        // Keep consuming events until the click. Some drag gestures have no click.
        finishTimer = setTimeout(finish, 100);
    };
    for (const event of pointerEvents) window.addEventListener(event, capturePointer, capture);
    window.addEventListener("keydown", escape, capture);
    window.__hisyocodePreview = {
        close,
        trial(expected, request, entries) {
            if (expected !== token || !selected?.isConnected || !selected.style) {
                report({ event: "trial", request, changes: null });
                return;
            }
            if (!entries.every(([key, value]) => CSS.supports(key, value))) {
                report({ event: "trial", request, changes: null });
                return;
            }
            reset();
            if (!entries.length) {
                report({ event: "trial", request, changes: {} });
                return;
            }
            const keys = entries.map(([key]) => key);
            const newKeys = keys.filter(key => !originalComputed.has(key));
            if (newKeys.length) {
                const before = snapshotWithoutTransitions(newKeys);
                for (const key of newKeys) originalComputed.set(key, before[key]);
            }
            originalStyle = selected.getAttribute("style");
            originalInline = inline();
            for (const [key, value] of entries) selected.style.setProperty(key, value, "important");
            const after = snapshotWithoutTransitions(keys);
            appliedInline = inline();
            appliedStyle = selected.getAttribute("style");
            const changes = Object.fromEntries(keys.map(key => [key, [originalComputed.get(key), after[key]]]));
            report({ event: "trial", request, changes });
        },
    };
}
