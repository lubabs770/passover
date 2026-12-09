import AppKit
import ApplicationServices
import Network
import ScreenCaptureKit

// MARK: - Networking helpers

func tcpParams() -> NWParameters {
    let tcp = NWProtocolTCP.Options()
    tcp.noDelay = true
    return NWParameters(tls: nil, tcp: tcp)
}

/// Reads newline-terminated lines from a connection until it closes.
func readLines(_ c: NWConnection, buffer: Data = Data(), _ onLine: @escaping (String) -> Void) {
    c.receive(minimumIncompleteLength: 1, maximumLength: 64 * 1024) { data, _, done, err in
        var buf = buffer
        if let data { buf.append(data) }
        while let nl = buf.firstIndex(of: 0x0A) {
            onLine(String(decoding: buf[buf.startIndex..<nl], as: UTF8.self))
            buf = Data(buf[buf.index(after: nl)...])
        }
        if buf.count > 1 << 20 { c.cancel(); return }  // nobody sends a 1 MB line
        if done || err != nil { c.cancel(); return }
        readLines(c, buffer: buf, onLine)
    }
}

/// Fans each Annex-B access unit out to every viewer of one window.
final class Viewers {
    private(set) var conns: [NWConnection] = []
    let queue = DispatchQueue(label: "passover.viewers")

    func add(_ c: NWConnection) { queue.sync { conns.append(c) } }
    func remove(_ c: NWConnection) -> Int { queue.sync { conns.removeAll { $0 === c }; return conns.count } }

    func send(_ data: Data) {
        queue.async { [self] in
            for c in conns {
                c.send(content: data, completion: .contentProcessed { err in if err != nil { c.cancel() } })
            }
        }
    }
}

// MARK: - Accessibility

@_silgen_name("_AXUIElementGetWindow")
private func _AXUIElementGetWindow(_ element: AXUIElement, _ id: UnsafeMutablePointer<CGWindowID>) -> AXError

func axWindow(pid: pid_t, id: CGWindowID) -> AXUIElement? {
    let app = AXUIElementCreateApplication(pid)
    var value: CFTypeRef?
    guard AXUIElementCopyAttributeValue(app, kAXWindowsAttribute as CFString, &value) == .success,
          let windows = value as? [AXUIElement] else { return nil }
    return windows.first { w in
        var wid: CGWindowID = 0
        return _AXUIElementGetWindow(w, &wid) == .success && wid == id
    }
}

func axFrame(_ w: AXUIElement) -> CGRect? {
    var pos: CFTypeRef?, size: CFTypeRef?
    guard AXUIElementCopyAttributeValue(w, kAXPositionAttribute as CFString, &pos) == .success,
          AXUIElementCopyAttributeValue(w, kAXSizeAttribute as CFString, &size) == .success else { return nil }
    var p = CGPoint.zero, s = CGSize.zero
    AXValueGetValue(pos as! AXValue, .cgPoint, &p)
    AXValueGetValue(size as! AXValue, .cgSize, &s)
    return CGRect(origin: p, size: s)
}

func axSetSize(_ w: AXUIElement, _ size: CGSize) {
    var s = size
    if let v = AXValueCreate(.cgSize, &s) {
        let err = AXUIElementSetAttributeValue(w, kAXSizeAttribute as CFString, v)
        if err != .success { plog("resize rejected by app (\(err.rawValue))") }
    }
}

// MARK: - Server

/// One window known to the daemon.
final class Remote {
    let window: SCWindow
    var title: String
    var capture: WindowCapture?
    var target: CGSize?  // pixel size the PC wants (its tile's physical size)
    var scale = 1.0      // from the viewer's handshake
    let viewers = Viewers()
    init(_ w: SCWindow) { window = w; title = w.title ?? "" }
    var pid: pid_t { window.owningApplication?.processID ?? 0 }
    var json: [String: Any] {
        ["t": "add", "id": Int(window.windowID), "app": window.owningApplication?.applicationName ?? "?",
         "title": title, "w": Int(window.frame.width), "h": Int(window.frame.height)]
    }
}

final class Server {
    var token: String
    private(set) var bitrate: Int
    let state = ServerState()
    private var hidden: Set<CGWindowID> = []  // switched off in the menu-bar UI
    private var view = (zoom: Settings.load().zoom ?? 0, resolution: Settings.load().resolution ?? 0)
    private var visible: [SCWindow] = []
    private var windows: [CGWindowID: Remote] = [:]
    private var seenOnce: Set<CGWindowID> = []  // new windows wait one poll, so menus and tooltips never reach Sway
    private var controls: [NWConnection] = []
    private let q = DispatchQueue.main  // all server state lives on main
    private var front: CGWindowID = 0
    private var buttons = 0  // bitmask of held mouse buttons
    private var flags = CGEventFlags()
    private var lastClick = (time: 0.0, point: CGPoint.zero, count: 0, button: -1)
    private var scrollRest = (x: 0.0, y: 0.0)  // sub-pixel scroll carried to the next event

    init(token: String, bitrate: Int) { self.token = token; self.bitrate = bitrate }

    func start(controlPort: UInt16, videoPort: UInt16) throws {
        let control = try NWListener(using: tcpParams(), on: NWEndpoint.Port(rawValue: controlPort)!)
        control.newConnectionHandler = { [self] c in acceptControl(c) }
        control.start(queue: q)
        let video = try NWListener(using: tcpParams(), on: NWEndpoint.Port(rawValue: videoPort)!)
        video.newConnectionHandler = { [self] c in acceptVideo(c) }
        video.start(queue: q)
        plog("control on tcp \(controlPort), video on tcp \(videoPort)")
        Task { [self] in
            while true {
                await poll()
                try? await Task.sleep(nanoseconds: 1_000_000_000)
            }
        }
    }

    // Window discovery: diff the shareable window list once a second.
    @MainActor private func poll() async {
        guard let onScreen = try? await shareableWindows().filter({ $0.isOnScreen }) else { return }
        visible = withoutUntitledDuplicates(onScreen)
        let current = visible.filter { !hidden.contains($0.windowID) }
        let ids = Set(current.map(\.windowID))
        for (id, r) in windows where !ids.contains(id) {
            r.capture?.stop()
            for c in r.viewers.conns { c.cancel() }  // ends the client's video thread
            windows[id] = nil
            broadcast(["t": "del", "id": Int(id)])
        }
        for w in current {
            if let r = windows[w.windowID] {
                let t = w.title ?? ""
                if t != r.title { r.title = t; broadcast(["t": "title", "id": Int(w.windowID), "title": t]) }
            } else if seenOnce.contains(w.windowID) {
                let r = Remote(w)
                windows[w.windowID] = r
                broadcast(r.json)
            }
        }
        seenOnce = ids.subtracting(windows.keys)
        publish()
    }

    // MARK: menu-bar UI

    /// Mirrors server state into the observable model the menu-bar popover renders.
    func publish() {
        state.clients = controls.map { "\($0.endpoint)" }
        state.windows = visible.map { w in
            WindowRow(id: w.windowID, app: w.owningApplication?.applicationName ?? "?", title: w.title ?? "",
                      pid: w.owningApplication?.processID ?? 0, hidden: hidden.contains(w.windowID),
                      live: windows[w.windowID]?.capture != nil)
        }
        state.bitrateMbps = Double(bitrate / 1_000_000)
        state.zoom = view.zoom
        state.resolution = view.resolution
        state.token = token
    }

    /// Hiding a window removes it from every connected PC; showing it again brings it back on the next poll.
    func setHidden(_ id: CGWindowID, _ hide: Bool) {
        if hide {
            hidden.insert(id)
            if let r = windows.removeValue(forKey: id) {
                r.capture?.stop()
                for c in r.viewers.conns { c.cancel() }
                broadcast(["t": "del", "id": Int(id)])
            }
        } else {
            hidden.remove(id)
            seenOnce.insert(id)  // no need to debounce a window the user just switched on
        }
        publish()
    }

    /// Zoom/resolution for every connected PC, live; 0 hands each back to the PC's own setting.
    func setView(zoom: Double, resolution: Double) {
        view = (zoom, resolution)
        Settings.update { $0.zoom = zoom; $0.resolution = resolution }
        broadcast(["t": "view", "zoom": zoom, "scale": resolution])
        publish()
    }

    func setBitrate(mbps: Int) {
        bitrate = mbps * 1_000_000
        for r in windows.values { r.capture?.encoder.bitrate = bitrate }
        Settings.update { $0.bitrate = mbps }
        publish()
    }

    /// New token for future connections; PCs already connected stay connected.
    func regenerateToken() {
        if let t = try? newToken() { token = t }
        publish()
    }

    private func broadcast(_ msg: [String: Any]) {
        for c in controls { send(c, msg) }
    }

    private func send(_ c: NWConnection, _ msg: [String: Any]) {
        guard var d = try? JSONSerialization.data(withJSONObject: msg) else { return }
        d.append(0x0A)
        c.send(content: d, completion: .contentProcessed { _ in })
    }

    // MARK: control channel

    private func acceptControl(_ c: NWConnection) {
        var authed = false
        c.stateUpdateHandler = { [self] st in
            if case .cancelled = st { controls.removeAll { $0 === c }; publish() }
            if case .failed = st { c.cancel() }
        }
        c.start(queue: q)
        readLines(c) { [self] line in
            q.async { [self] in
                guard let msg = try? JSONSerialization.jsonObject(with: Data(line.utf8)) as? [String: Any] else { return }
                if !authed {
                    guard msg["t"] as? String == "hello", msg["token"] as? String == token else {
                        plog("control: bad token from \(c.endpoint)")
                        c.cancel()
                        return
                    }
                    authed = true
                    controls.append(c)
                    if let s = msg["scale"] as? Double, s > 0 { state.pcScale = s }
                    if view.zoom > 0 || view.resolution > 0 { send(c, ["t": "view", "zoom": view.zoom, "scale": view.resolution]) }
                    publish()
                    plog("client connected: \(c.endpoint)")
                    for r in windows.values { send(c, r.json) }
                    return
                }
                handle(msg)
            }
        }
    }

    private func handle(_ m: [String: Any]) {
        guard let t = m["t"] as? String, let idNum = m["id"] as? Int, let r = windows[CGWindowID(idNum)] else { return }
        let num = { (k: String) in (m[k] as? NSNumber)?.doubleValue ?? 0 }
        switch t {
        case "resize":
            let size = CGSize(width: num("w"), height: num("h"))
            if size.width >= 40, size.height >= 40, let ax = axWindow(pid: r.pid, id: r.window.windowID) { axSetSize(ax, size) }
            if num("pw") >= 2, num("ph") >= 2 {
                r.target = CGSize(width: num("pw"), height: num("ph"))
                plog("window \(idNum): tile is \(Int(num("pw")))x\(Int(num("ph"))) px")
                r.capture?.setTarget(r.target!)
            }
        case "focus":
            raise(r)
        case "close":
            var button: CFTypeRef?
            if let ax = axWindow(pid: r.pid, id: r.window.windowID),
               AXUIElementCopyAttributeValue(ax, kAXCloseButtonAttribute as CFString, &button) == .success, let button {
                AXUIElementPerformAction(button as! AXUIElement, kAXPressAction as CFString)
            }
        case "motion":
            pointer(r, fx: num("x"), fy: num("y"), button: nil, down: false)
        case "button":
            pointer(r, fx: num("x"), fy: num("y"), button: Int(num("button")), down: m["down"] as? Bool ?? false)
        case "scroll":
            raise(r)
            // Wayland: positive = scroll down. macOS pixel wheel: positive = scroll up.
            // Touchpads send fractions; carry the remainder so slow scrolls still move.
            scrollRest.x -= num("dx"); scrollRest.y -= num("dy")
            let dx = Int32(scrollRest.x.rounded(.towardZero)), dy = Int32(scrollRest.y.rounded(.towardZero))
            scrollRest.x -= Double(dx); scrollRest.y -= Double(dy)
            if dx != 0 || dy != 0 {
                CGEvent(scrollWheelEvent2Source: nil, units: .pixel, wheelCount: 2,
                        wheel1: dy, wheel2: dx, wheel3: 0)?.post(tap: .cghidEventTap)
            }
        case "key":
            raise(r)
            key(CGKeyCode(num("code")), down: m["down"] as? Bool ?? false, isRepeat: m["repeat"] as? Bool ?? false)
        default: break
        }
    }

    // MARK: input injection

    /// Events are posted to the HID tap, so they go to whatever is frontmost and under the
    /// real (invisible) cursor: bring the target window to the front before any input.
    private func raise(_ r: Remote) {
        guard front != r.window.windowID else { return }
        front = r.window.windowID
        if let ax = axWindow(pid: r.pid, id: r.window.windowID) {
            AXUIElementPerformAction(ax, kAXRaiseAction as CFString)
        }
        NSRunningApplication(processIdentifier: r.pid)?.activate()
    }

    private func pointer(_ r: Remote, fx: Double, fy: Double, button: Int?, down: Bool) {
        raise(r)
        guard let ax = axWindow(pid: r.pid, id: r.window.windowID), let f = axFrame(ax) else { return }
        let p = CGPoint(x: f.minX + min(max(fx, 0), 1) * f.width, y: f.minY + min(max(fy, 0), 1) * f.height)
        let type: CGEventType
        let cgButton: CGMouseButton
        if let button {
            cgButton = button == 0 ? .left : button == 1 ? .right : .center
            if down { buttons |= 1 << button } else { buttons &= ~(1 << button) }
            switch (button, down) {
            case (0, true): type = .leftMouseDown
            case (0, false): type = .leftMouseUp
            case (1, true): type = .rightMouseDown
            case (1, false): type = .rightMouseUp
            case (_, true): type = .otherMouseDown
            default: type = .otherMouseUp
            }
        } else {
            cgButton = buttons & 1 != 0 ? .left : buttons & 2 != 0 ? .right : .center
            type = buttons & 1 != 0 ? .leftMouseDragged : buttons & 2 != 0 ? .rightMouseDragged
                : buttons != 0 ? .otherMouseDragged : .mouseMoved
        }
        guard let e = CGEvent(mouseEventSource: nil, mouseType: type, mouseCursorPosition: p, mouseButton: cgButton) else { return }
        if button != nil {
            // Synthetic events carry no click count; compute it so double/triple click work.
            if down {
                let now = ProcessInfo.processInfo.systemUptime
                let again = button == lastClick.button && abs(p.x - lastClick.point.x) < 5 && abs(p.y - lastClick.point.y) < 5
                    && now - lastClick.time < NSEvent.doubleClickInterval
                lastClick = (now, p, again ? lastClick.count + 1 : 1, button ?? -1)
            }
            e.setIntegerValueField(.mouseEventClickState, value: Int64(lastClick.count))
        }
        e.flags = flags
        e.post(tap: .cghidEventTap)
    }

    private func key(_ code: CGKeyCode, down: Bool, isRepeat: Bool) {
        let modifier: CGEventFlags? = switch code {
        case 0x37, 0x36: .maskCommand
        case 0x38, 0x3C: .maskShift
        case 0x3A, 0x3D: .maskAlternate
        case 0x3B, 0x3E: .maskControl
        default: nil
        }
        if let modifier {
            if down { flags.insert(modifier) } else { flags.remove(modifier) }
            let e = CGEvent(source: nil)
            e?.type = .flagsChanged
            e?.setIntegerValueField(.keyboardEventKeycode, value: Int64(code))
            e?.flags = flags
            e?.post(tap: .cghidEventTap)
            return
        }
        guard let e = CGEvent(keyboardEventSource: nil, virtualKey: code, keyDown: down) else { return }
        e.flags = flags
        if isRepeat { e.setIntegerValueField(.keyboardEventAutorepeat, value: 1) }
        e.post(tap: .cghidEventTap)
    }

    // MARK: video channel

    /// Starts capturing a window for its viewers. If macOS interrupts the capture (it does, e.g. when
    /// another capture session starts), it restarts a second later instead of leaving the tile frozen.
    private func startCapture(_ r: Remote) {
        let enc = H264Encoder(bitrate: bitrate) { [weak r] in r?.viewers.send($0) }
        let cap = WindowCapture(window: r.window, scale: CGFloat(r.scale), encoder: enc)
        if let t = r.target { cap.setTarget(t) }
        r.capture = cap
        cap.onStop = { [weak self, weak r, weak cap] in
            self?.q.asyncAfter(deadline: .now() + 1) {
                guard let self, let r, r.capture === cap, !r.viewers.conns.isEmpty,
                      self.windows[r.window.windowID] === r else { return }
                plog("restarting capture of window \(r.window.windowID)")
                self.startCapture(r)
            }
        }
        Task {
            do { try await cap.start() } catch {
                plog("capture \(r.window.windowID) failed: \(error.localizedDescription)")
                for c in r.viewers.conns { c.cancel() }
            }
        }
    }

    /// Handshake line: "<token> <window-id> <scale>\n", then raw Annex-B H.264 until either side closes.
    private func acceptVideo(_ c: NWConnection) {
        var remote: Remote?  // set once the handshake names a window
        c.stateUpdateHandler = { st in
            switch st {
            case .failed: c.cancel()
            case .cancelled:
                if let r = remote, r.viewers.remove(c) == 0 { r.capture?.stop(); r.capture = nil }
            default: break
            }
        }
        c.start(queue: q)
        var handled = false
        readLines(c) { [self] line in
            q.async { [self] in
                guard !handled else { return }
                handled = true
                let parts = line.split(separator: " ")
                guard parts.count >= 2, parts[0] == token, let id = UInt32(parts[1]), let r = windows[id] else {
                    plog("video: rejected handshake from \(c.endpoint)")
                    c.cancel()
                    return
                }
                let scale = parts.count > 2 ? Double(parts[2]) ?? 1 : 1
                remote = r
                r.viewers.add(c)
                if let cap = r.capture {
                    cap.keyframeNow()
                } else {
                    r.scale = scale
                    startCapture(r)
                }
                plog("viewer for window \(id) (\(r.window.owningApplication?.applicationName ?? "?"))")
            }
        }
    }
}

/// Some apps keep an untitled window stacked exactly on a titled one (Rex does), which would show up
/// as a second, identical tile. Drop untitled windows that share an app and frame with a titled window.
func withoutUntitledDuplicates(_ windows: [SCWindow]) -> [SCWindow] {
    let titled = windows.filter { !($0.title ?? "").isEmpty }
    return windows.filter { w in
        guard (w.title ?? "").isEmpty else { return true }
        return !titled.contains { $0.owningApplication?.processID == w.owningApplication?.processID && $0.frame == w.frame }
    }
}
