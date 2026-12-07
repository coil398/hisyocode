// JavaScript for Automation (osascript).
ObjC.import("AppKit");
ObjC.import("CoreGraphics");

function run() {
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
        return {
            id: item.kCGWindowNumber,
            pid: item.kCGWindowOwnerPID,
            app: item.kCGWindowOwnerName || "",
            title: item.kCGWindowName || "",
            front,
        };
    }));
}
