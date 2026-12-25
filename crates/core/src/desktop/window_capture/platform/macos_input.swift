import AppKit
import ApplicationServices

func result(_ value: String) -> Never {
    print(value)
    exit(0)
}

struct Request: Decodable {
    let id: UInt32
    let pid: Int32
    let app_id: String
    let action: Action
}

struct Action: Decodable {
    let type: String
    let x: Int?
    let y: Int?
    let dx: Int32?
    let dy: Int32?
    let button: String?
    let key: String?
    let text: String?
}

guard CommandLine.arguments.count == 2,
      let data = try? Data(contentsOf: URL(fileURLWithPath: CommandLine.arguments[1])),
      let request = try? JSONDecoder().decode(Request.self, from: data),
      CGPreflightPostEventAccess() else { result("unavailable") }

func windowBounds(_ window: [String: Any]) -> CGRect? {
    guard let bounds = window[kCGWindowBounds as String] as? [String: NSNumber],
          let x = bounds["X"], let y = bounds["Y"],
          let width = bounds["Width"], let height = bounds["Height"] else { return nil }
    return CGRect(x: x.doubleValue, y: y.doubleValue, width: width.doubleValue, height: height.doubleValue)
}

func frontAndBounds() -> (CGRect, [[String: Any]]) {
    guard let owner = NSRunningApplication(processIdentifier: request.pid),
          owner.bundleIdentifier?.lowercased() == request.app_id,
          request.pid != getpid(),
          let windows = CGWindowListCopyWindowInfo([.optionOnScreenOnly, .excludeDesktopElements], kCGNullWindowID) as? [[String: Any]],
          let target = windows.first(where: { $0[kCGWindowLayer as String] as? Int == 0
              && $0[kCGWindowOwnerPID as String] as? Int32 == request.pid }),
          target[kCGWindowNumber as String] as? UInt32 == request.id,
          let bounds = windowBounds(target) else { result("changed") }
    guard NSWorkspace.shared.frontmostApplication?.processIdentifier == request.pid else { result("front") }
    return (bounds, windows)
}

let (bounds, windows) = frontAndBounds()
let action = request.action
switch action.type {
case "click", "scroll":
    guard let x = action.x, let y = action.y else { result("invalid") }
    let point = CGPoint(x: bounds.minX + CGFloat(x), y: bounds.minY + CGFloat(y))
    guard bounds.contains(point) else { result("bounds") }
    let hit = windows.first { window in
        guard let rectangle = windowBounds(window) else { return false }
        return rectangle.contains(point) && (window[kCGWindowAlpha as String] as? Double ?? 1) > 0
    }
    guard hit?[kCGWindowNumber as String] as? UInt32 == request.id else { result("front") }
    if action.type == "scroll" {
        guard let dx = action.dx, let dy = action.dy,
              let event = CGEvent(scrollWheelEvent2Source: nil, units: .line, wheelCount: 2,
                                  wheel1: -dy, wheel2: -dx, wheel3: 0) else { result("invalid") }
        event.location = point
        event.postToPid(request.pid)
    } else {
        let right = action.button == "right"
        let button: CGMouseButton = right ? .right : .left
        for count in 1...(action.button == "double" ? 2 : 1) {
            guard let down = CGEvent(mouseEventSource: nil, mouseType: right ? .rightMouseDown : .leftMouseDown,
                                     mouseCursorPosition: point, mouseButton: button),
                  let up = CGEvent(mouseEventSource: nil, mouseType: right ? .rightMouseUp : .leftMouseUp,
                                   mouseCursorPosition: point, mouseButton: button) else { result("invalid") }
            down.setIntegerValueField(.mouseEventClickState, value: Int64(count))
            up.setIntegerValueField(.mouseEventClickState, value: Int64(count))
            down.postToPid(request.pid)
            up.postToPid(request.pid)
        }
    }
case "text":
    guard let text = action.text else { result("invalid") }
    // Post whole Unicode scalars, including surrogate pairs, to the selected process.
    for scalar in text.unicodeScalars {
        _ = frontAndBounds()
        let units = Array(String(scalar).utf16)
        guard let down = CGEvent(keyboardEventSource: nil, virtualKey: 0, keyDown: true),
              let up = CGEvent(keyboardEventSource: nil, virtualKey: 0, keyDown: false) else { result("invalid") }
        for event in [down, up] {
            units.withUnsafeBufferPointer { buffer in
                event.keyboardSetUnicodeString(stringLength: buffer.count, unicodeString: buffer.baseAddress)
            }
            event.postToPid(request.pid)
        }
    }
case "key":
    let keys: [String: CGKeyCode] = [
        "Enter": 36, "Tab": 48, "Escape": 53, "Backspace": 51, "Delete": 117, "Space": 49,
        "Left": 123, "Right": 124, "Up": 126, "Down": 125, "Home": 115, "End": 119,
        "PageUp": 116, "PageDown": 121, "A": 0, "C": 8, "V": 9, "X": 7, "Z": 6,
        "Y": 16, "F": 3, "S": 1,
    ]
    let pieces = action.key?.split(separator: "+") ?? []
    guard let name = pieces.last, let code = keys[String(name)],
          let down = CGEvent(keyboardEventSource: nil, virtualKey: code, keyDown: true),
          let up = CGEvent(keyboardEventSource: nil, virtualKey: code, keyDown: false) else { result("invalid") }
    for event in [down, up] {
        if pieces.count == 2 { event.flags = pieces[0] == "Cmd" ? .maskCommand : .maskControl }
        event.postToPid(request.pid)
    }
default:
    result("invalid")
}
result("ok")
