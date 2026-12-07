// JavaScript for Automation (osascript).
ObjC.import("AppKit");
ObjC.import("CoreGraphics");

function run(args) {
    const ref = $.CGWindowListCopyWindowInfo(17, 0);
    const wrapped = typeof ObjC.castRefToObject === "function" && ref
        ? ObjC.castRefToObject(ref)
        : ref;
    const windows = ObjC.deepUnwrap(wrapped) || [];
    const activePid = Number($.NSWorkspace.sharedWorkspace.frontmostApplication.processIdentifier);
    let foundFront = false;
    return JSON.stringify(windows.filter(item => item.kCGWindowLayer === 0).map(item => {
        const front = !foundFront && item.kCGWindowOwnerPID === activePid;
        foundFront = foundFront || front;
        const row = {
            id: item.kCGWindowNumber,
            pid: item.kCGWindowOwnerPID,
            app: item.kCGWindowOwnerName || "",
            title: item.kCGWindowName || "",
            front,
        };
        if (args.includes("control")) {
            const owner = $.NSRunningApplication.runningApplicationWithProcessIdentifier(item.kCGWindowOwnerPID);
            row.app_id = owner && !owner.isNil() ? ObjC.unwrap(owner.bundleIdentifier) || "" : "";
            const bounds = item.kCGWindowBounds;
            row.bounds = { x: Math.floor(bounds.X), y: Math.floor(bounds.Y),
                width: Math.floor(bounds.Width), height: Math.floor(bounds.Height) };
        }
        return row;
    }));
}
