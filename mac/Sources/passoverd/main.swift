import AppKit
import ApplicationServices
import Foundation
import Network
import ScreenCaptureKit

let usage = """
usage:
  passoverd
        menu-bar app: serves like `serve`, with settings, windows and token in the menu bar
  passoverd serve [--control-port 7420] [--video-port 7421] [--bitrate 15]
        run the daemon the Linux client (passover) connects to; prints the auth token
  passoverd list
        list capturable windows
  passoverd stream <window-id|app> [--port 7421] [--bitrate 15] [--scale 1|2]
        unauthenticated test stream of one window, for the latency go/no-go:
        ffplay -fflags nobuffer -flags low_delay -framedrop tcp://MAC:7421
"""

func arg(_ name: String, _ def: String) -> String {
    let a = CommandLine.arguments
    if let i = a.firstIndex(of: name), i + 1 < a.count { return a[i + 1] }
    return def
}

func describe(_ w: SCWindow) -> String {
    let app = w.owningApplication?.applicationName ?? "?"
    return "\(w.windowID)\t\(Int(w.frame.width))x\(Int(w.frame.height))\t\(w.isOnScreen ? "on " : "off")\t\(app)\t\(w.title ?? "")"
}

/// Shared secret the client must present. Kept in ~/.config/passover/token (mode 600) so it survives restarts.
let tokenFile = FileManager.default.homeDirectoryForCurrentUser.appendingPathComponent(".config/passover/token")

func loadToken() throws -> String {
    if let env = ProcessInfo.processInfo.environment["PASSOVER_TOKEN"], !env.isEmpty { return env }
    if let t = try? String(contentsOf: tokenFile, encoding: .utf8).trimmingCharacters(in: .whitespacesAndNewlines), !t.isEmpty {
        return t
    }
    return try newToken()
}

/// Generates a fresh token and stores it in ~/.config/passover/token (mode 600).
func newToken() throws -> String {
    var bytes = [UInt8](repeating: 0, count: 24)
    guard SecRandomCopyBytes(kSecRandomDefault, bytes.count, &bytes) == errSecSuccess else {
        throw NSError(domain: "passover", code: 3, userInfo: [NSLocalizedDescriptionKey: "no randomness for token"])
    }
    let t = bytes.map { String(format: "%02x", $0) }.joined()
    try FileManager.default.createDirectory(at: tokenFile.deletingLastPathComponent(), withIntermediateDirectories: true)
    try? FileManager.default.removeItem(at: tokenFile)
    FileManager.default.createFile(atPath: tokenFile.path, contents: Data((t + "\n").utf8), attributes: [.posixPermissions: 0o600])
    return t
}

func pick(_ query: String) async throws -> SCWindow {
    let windows = try await shareableWindows()
    if let id = UInt32(query), let w = windows.first(where: { $0.windowID == id }) { return w }
    let q = query.lowercased()
    let app = { (w: SCWindow) in w.owningApplication?.applicationName.lowercased() ?? "" }
    if let w = windows.first(where: { app($0) == q && $0.isOnScreen }) ?? windows.first(where: { app($0).contains(q) }) {
        return w
    }
    throw NSError(domain: "passover", code: 1, userInfo: [NSLocalizedDescriptionKey: "no window matches '\(query)' (try: passoverd list)"])
}

// ScreenCaptureKit needs a WindowServer connection; a background NSApplication sets one up.
let app = NSApplication.shared
app.setActivationPolicy(.prohibited)

let cmd = CommandLine.arguments.dropFirst().first ?? "app"
let settings = Settings.load()
let bitrate = (Int(arg("--bitrate", "")) ?? settings.bitrate ?? 15) * 1_000_000
var keepAlive: [AnyObject] = []

Task {
    do {
        switch cmd {
        case "list":
            for w in try await shareableWindows() { print(describe(w)) }
            exit(0)

        case "serve", "app":
            if !AXIsProcessTrustedWithOptions([kAXTrustedCheckOptionPrompt.takeUnretainedValue(): true] as CFDictionary) {
                plog("warning: no Accessibility permission yet; input and resize will not work until it is granted")
            }
            _ = try await shareableWindows()  // fail fast (and trigger the prompt) if Screen Recording is missing
            let token = try loadToken()
            let server = Server(token: token, bitrate: bitrate)
            let ports = (control: UInt16(arg("--control-port", "")) ?? UInt16(settings.control_port ?? 7420),
                         video: UInt16(arg("--video-port", "")) ?? UInt16(settings.video_port ?? 7421))
            try server.start(controlPort: ports.control, videoPort: ports.video)
            server.state.ports = (Int(ports.control), Int(ports.video))
            print("token: \(token)")
            keepAlive = [server]
            if cmd == "app" {
                let bar = await MainActor.run {
                    app.setActivationPolicy(.accessory)  // menu-bar only: no Dock icon
                    let bar = StatusBar(server: server)
                    if ProcessInfo.processInfo.environment["PASSOVER_OPEN_POPOVER"] != nil { bar.openSoon() }
                    return bar
                }
                keepAlive.append(bar)
            }

        case "stream":
            guard CommandLine.arguments.count > 2 else { print(usage); exit(2) }
            let window = try await pick(CommandLine.arguments[2])
            plog("streaming \(describe(window))")
            let viewers = Viewers()
            let encoder = H264Encoder(bitrate: bitrate) { viewers.send($0) }
            let cap = WindowCapture(window: window, scale: CGFloat(Double(arg("--scale", "1")) ?? 1), encoder: encoder)
            cap.onStop = { exit(1) }
            let port = UInt16(arg("--port", "7421")) ?? 7421
            let listener = try NWListener(using: tcpParams(), on: NWEndpoint.Port(rawValue: port)!)
            listener.newConnectionHandler = { c in
                c.stateUpdateHandler = { st in
                    switch st {
                    case .ready:
                        plog("viewer connected: \(c.endpoint)")
                        viewers.add(c)
                        cap.keyframeNow()
                    case .failed, .cancelled:
                        _ = viewers.remove(c)
                    default: break
                    }
                }
                c.start(queue: .main)
            }
            listener.start(queue: .main)
            plog("listening on tcp port \(port)")
            try await cap.start()
            keepAlive = [listener, encoder, cap, viewers]

        default:
            print(usage)
            exit(cmd == "-h" || cmd == "--help" ? 0 : 2)
        }
    } catch {
        plog("error: \(error.localizedDescription)")
        exit(1)
    }
}
app.run()
