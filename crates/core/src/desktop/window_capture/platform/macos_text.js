// JavaScript for Automation (osascript).
function run(args) {
    const system = Application("System Events");
    const windows = system.applicationProcesses.whose({unixId: Number(args[0])})()
        .flatMap(process => process.windows.whose({name: args[1]})());
    const rows = [];
    const pending = windows.length === 1 ? [[windows[0], 0]] : [];
    let visited = 0;
    while (pending.length && rows.length < 32 && visited++ < 400) {
        const [node, depth] = pending.pop();
        const role = node.role();
        if (role === "AXSecureTextField" || (role === "AXTextField" && node.subrole() === "AXSecureTextField")) {
            rows.push({text: "", protected: true});
            continue;
        }
        if (["AXTextField", "AXTextArea", "AXComboBox", "AXSecureTextField"].includes(role)) {
            continue;
        }
        if (["AXStaticText", "AXHeading", "AXButton", "AXLink"].includes(role)) {
            const value = role === "AXStaticText" ? node.value() : node.title();
            if (typeof value === "string" && value) {
                rows.push({text: value.slice(0, 500)});
            }
        }
        if (depth < 12) {
            const children = node.uiElements().slice(0, 80);
            for (const child of children.reverse()) {
                pending.push([child, depth + 1]);
            }
        }
    }
    return JSON.stringify(rows);
}
