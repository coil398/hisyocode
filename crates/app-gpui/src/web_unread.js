(() => {
    if (window !== window.top) return;

    const report = window.ipc.postMessage.bind(window.ipc);
    report(JSON.stringify({ type: "hisyocode.document" }));
    let previous;

    const publish = () => {
        const title = document.title;
        const icons = Array.from(document.querySelectorAll('head link[rel~="icon" i]'),
            link => link.href).join("\n");
        const titleChanged = previous !== undefined && previous.title !== title;
        const iconChanged = previous !== undefined && previous.icons !== icons;
        if (!previous || titleChanged || iconChanged) {
            report(JSON.stringify({
                type: "hisyocode.metadata",
                title: title.slice(0, 512),
                initial: previous === undefined,
                title_changed: titleChanged,
                icon_changed: iconChanged,
            }));
            previous = { title, icons };
        }
    };

    const observe = () => {
        const head = document.head;
        if (!head) return;
        publish();
        const changes = new MutationObserver(publish);
        changes.observe(head, {
            subtree: true,
            childList: true,
            characterData: true,
            attributes: true,
            attributeFilter: ["href", "rel"],
        });
    };

    if (document.readyState === "loading") {
        document.addEventListener("DOMContentLoaded", observe, { once: true });
    } else {
        observe();
    }
})();
