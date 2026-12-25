# Embedded by the desktop adapter and run with the OS accessibility bindings.
import json
import sys

import pyatspi

pid, title = int(sys.argv[1]), sys.argv[2]
desktop = pyatspi.Registry.getDesktop(0)
windows = [
    window
    for app in desktop
    if app.get_process_id() == pid
    for window in app
    if window.name == title and window.getRoleName() in ("frame", "dialog", "window")
]
rows = []
if len(windows) == 1:
    pending = [(windows[0], 0)]
    visited = 0
    while pending and len(rows) < 32 and visited < 400:
        node, depth = pending.pop()
        visited += 1
        state = node.getState()
        role = node.getRoleName()
        if role == "password text" and state.contains(pyatspi.STATE_SHOWING):
            rows.append({"text": "", "protected": True})
        if role in ("password text", "entry", "text") or state.contains(pyatspi.STATE_EDITABLE):
            continue
        if role in ("label", "static", "paragraph", "heading", "push button", "link"):
            if state.contains(pyatspi.STATE_SHOWING) and node.name:
                rows.append({"text": node.name[:500]})
        if depth < 12:
            pending.extend((node[index], depth + 1) for index in reversed(range(min(node.childCount, 80))))
print(json.dumps(rows))
