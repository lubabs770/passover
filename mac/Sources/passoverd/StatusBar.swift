import AppKit
import Combine
import SwiftUI

// MARK: - Settings file (~/.config/passover/config.json). Precedence: CLI flags > this file > defaults.

struct Settings: Codable {
    var bitrate: Int?        // Mbps
    var control_port: Int?
    var video_port: Int?
    var zoom: Double?        // 0/nil = each PC uses its own setting
    var resolution: Double?  // 0/nil = auto

    static var file: URL {
        FileManager.default.homeDirectoryForCurrentUser.appendingPathComponent(".config/passover/config.json")
    }

    static func load() -> Settings {
        (try? JSONDecoder().decode(Settings.self, from: Data(contentsOf: file))) ?? Settings()
    }

    static func update(_ change: (inout Settings) -> Void) {
        var s = load()
        change(&s)
        let enc = JSONEncoder()
        enc.outputFormatting = [.prettyPrinted, .sortedKeys]
        try? FileManager.default.createDirectory(at: file.deletingLastPathComponent(), withIntermediateDirectories: true)
        try? enc.encode(s).write(to: file)
    }
}

// MARK: - Observable state the popover renders (written by Server on the main queue)

struct WindowRow: Identifiable, Equatable {
    let id: CGWindowID
    let app: String
    let title: String
    let pid: pid_t
    let hidden: Bool
    let live: Bool
}

final class ServerState: ObservableObject {
    @Published var clients: [String] = []
    @Published var windows: [WindowRow] = []
    @Published var bitrateMbps: Double = 15
    @Published var token = ""
    @Published var zoom = 0.0        // 0 = the PC decides
    @Published var resolution = 0.0  // 0 = auto
    @Published var pcScale: Double?  // reported by the connected PC; native zoom = 2 / pcScale
    // Popover-only UI flags (kept here rather than @State so the target builds without SwiftUI macros).
    @Published var revealToken = false
    @Published var confirmNewToken = false
    @Published var copied: String?
    var address = lanAddress() ?? "this Mac"
    var ports = (control: 7420, video: 7421)
}

/// First IPv4 address on a Wi-Fi/Ethernet interface, for the "connect to" line.
func lanAddress() -> String? {
    var head: UnsafeMutablePointer<ifaddrs>?
    guard getifaddrs(&head) == 0 else { return nil }
    defer { freeifaddrs(head) }
    var p = head
    while let ifa = p?.pointee {
        defer { p = ifa.ifa_next }
        let name = String(cString: ifa.ifa_name)
        guard name.hasPrefix("en"), let addr = ifa.ifa_addr, addr.pointee.sa_family == UInt8(AF_INET) else { continue }
        var host = [CChar](repeating: 0, count: Int(NI_MAXHOST))
        if getnameinfo(addr, socklen_t(addr.pointee.sa_len), &host, socklen_t(host.count), nil, 0, NI_NUMERICHOST) == 0 {
            return String(cString: host)
        }
    }
    return nil
}

// MARK: - Menu-bar item

final class StatusBar: NSObject {
    private let item = NSStatusBar.system.statusItem(withLength: NSStatusItem.variableLength)
    private let popover = NSPopover()
    private var watch: Any?

    init(server: Server) {
        super.init()
        popover.behavior = .transient
        popover.contentViewController = NSHostingController(rootView: SettingsView(state: server.state, server: server))
        if let button = item.button {
            button.image = NSImage(systemSymbolName: "rectangle.split.2x1", accessibilityDescription: "passover")
            button.imagePosition = .imageLeading
            button.target = self
            button.action = #selector(toggle)
        }
        // Show the connected-PC count next to the icon.
        watch = server.state.$clients.receive(on: RunLoop.main).sink { [weak self] clients in
            self?.item.button?.title = clients.isEmpty ? "" : " \(clients.count)"
        }
    }

    /// Docs/debug aid: PASSOVER_OPEN_POPOVER=1 opens the popover a few seconds after launch.
    func openSoon() {
        DispatchQueue.main.asyncAfter(deadline: .now() + 4) { [self] in if !popover.isShown { toggle() } }
    }

    @objc private func toggle() {
        guard let button = item.button else { return }
        if popover.isShown {
            popover.performClose(nil)
        } else {
            NSApp.activate()  // so the popover's controls take keyboard focus
            popover.show(relativeTo: button.bounds, of: button, preferredEdge: .minY)
        }
    }
}

// MARK: - Popover

private let amber = Color(red: 1, green: 0.69, blue: 0)
private let teal = Color(red: 0.37, green: 0.83, blue: 0.77)

struct SettingsView: View {
    @ObservedObject var state: ServerState
    let server: Server

    var body: some View {
        VStack(alignment: .leading, spacing: 14) {
            header
            card("Connected PCs", trailing: state.clients.isEmpty ? nil : "\(state.clients.count)") {
                if state.clients.isEmpty {
                    Text("None yet. On the PC run `passover setup`, then `passover`.")
                        .font(.callout).foregroundStyle(.secondary)
                } else {
                    ForEach(state.clients, id: \.self) { c in
                        Label(c, systemImage: "display").font(.callout.monospaced())
                    }
                }
            }
            card("Windows", trailing: "\(state.windows.filter { !$0.hidden }.count) shared") {
                if state.windows.isEmpty {
                    Text("No windows on this Space.").font(.callout).foregroundStyle(.secondary)
                } else {
                    ScrollView {
                        VStack(spacing: 6) { ForEach(state.windows) { windowRow($0) } }
                    }
                    .frame(height: min(CGFloat(state.windows.count) * 40, 240))  // a bare ScrollView collapses to zero height
                }
            }
            card("On the PC", trailing: state.zoom > 0 ? String(format: "zoom %.2f×", state.zoom) : "PC's own zoom") {
                Slider(value: Binding(get: { state.zoom > 0 ? state.zoom : 1 }, set: { state.zoom = $0 }), in: 0.5...2.5) { editing in
                    if !editing { server.setView(zoom: (state.zoom * 100).rounded() / 100, resolution: state.resolution) }
                }
                .tint(amber)
                HStack(spacing: 6) {
                    if let s = state.pcScale {
                        let native = (2 / s * 100).rounded() / 100
                        Button(String(format: "Native %.2f×", native)) { server.setView(zoom: native, resolution: state.resolution) }
                            .controlSize(.small)
                            .help("The Mac draws on the PC's exact pixel grid: the sharpest text")
                    }
                    Button("PC default") { server.setView(zoom: 0, resolution: state.resolution) }.controlSize(.small)
                    Spacer()
                }
                HStack {
                    Text("Resolution").font(.caption).foregroundStyle(.secondary)
                    Spacer()
                    Picker("", selection: Binding(get: { state.resolution }, set: { server.setView(zoom: state.zoom, resolution: $0) })) {
                        Text("Auto").tag(0.0)
                        Text("1×").tag(1.0)
                        Text("1.5×").tag(1.5)
                        Text("2×").tag(2.0)
                    }
                    .pickerStyle(.segmented).labelsHidden().frame(width: 190)
                }
                Text("Zoom above 1 makes Mac content bigger on the PC. Native is the sharpest. Applies live.")
                    .font(.caption).foregroundStyle(.secondary).fixedSize(horizontal: false, vertical: true)
            }
            card("Stream quality", trailing: "\(Int(state.bitrateMbps.rounded())) Mbps") {
                Slider(value: $state.bitrateMbps, in: 4...40) { editing in
                    if !editing { server.setBitrate(mbps: Int(state.bitrateMbps.rounded())) }
                }
                .tint(amber)
                Text("Per active window. Higher keeps text sharper. Applies live.")
                    .font(.caption).foregroundStyle(.secondary)
            }
            card("Token") {
                HStack {
                    Text(state.revealToken ? state.token : String(state.token.prefix(6)) + String(repeating: "•", count: 10))
                        .font(.callout.monospaced()).lineLimit(1).truncationMode(.middle)
                        .textSelection(.enabled)
                    Spacer()
                    iconButton(state.revealToken ? "eye.slash" : "eye") { state.revealToken.toggle() }
                    iconButton(state.copied == "token" ? "checkmark" : "doc.on.doc") { copy(state.token, as: "token") }
                }
                HStack {
                    Text(state.confirmNewToken ? "PCs will need the new token." : "Paste it into `passover setup` on the PC.")
                        .font(.caption).foregroundStyle(state.confirmNewToken ? amber : .secondary)
                    Spacer()
                    Button(state.confirmNewToken ? "Confirm" : "New token") {
                        if state.confirmNewToken { server.regenerateToken() }
                        state.confirmNewToken.toggle()
                    }
                    .controlSize(.small)
                }
            }
            HStack {
                Text("config: ~/.config/passover").font(.caption2).foregroundStyle(.tertiary)
                Spacer()
                Button("Quit") { NSApp.terminate(nil) }.controlSize(.small)
            }
        }
        .padding(16)
        .frame(width: 360)
    }

    private var header: some View {
        HStack(alignment: .center, spacing: 10) {
            ZStack {
                RoundedRectangle(cornerRadius: 8).fill(amber).frame(width: 32, height: 32)
                Image(systemName: "rectangle.split.2x1").font(.system(size: 15, weight: .semibold)).foregroundStyle(.black)
            }
            VStack(alignment: .leading, spacing: 2) {
                HStack(spacing: 0) {
                    Text("pass").font(.headline)
                    Text("/").font(.headline).foregroundStyle(amber)
                    Text("over").font(.headline)
                }
                Button {
                    copy("\(state.address)", as: "addr")
                } label: {
                    HStack(spacing: 4) {
                        Text("\(state.address) · \(String(state.ports.control))/\(String(state.ports.video))").font(.caption.monospaced())
                        Image(systemName: state.copied == "addr" ? "checkmark" : "doc.on.doc").font(.caption2)
                    }
                    .foregroundStyle(.secondary)
                }
                .buttonStyle(.plain)
                .focusable(false)
                .help("Copy this Mac's address")
            }
            Spacer()
            statusPill
        }
    }

    private var statusPill: some View {
        let live = !state.clients.isEmpty
        return HStack(spacing: 5) {
            Circle().fill(live ? teal : amber).frame(width: 7, height: 7)
            Text(live ? "Streaming" : "Waiting").font(.caption.weight(.medium))
        }
        .padding(.horizontal, 8).padding(.vertical, 4)
        .background(Capsule().fill((live ? teal : amber).opacity(0.15)))
    }

    private func windowRow(_ w: WindowRow) -> some View {
        HStack(spacing: 8) {
            Image(nsImage: NSRunningApplication(processIdentifier: w.pid)?.icon ?? NSImage())
                .resizable().frame(width: 20, height: 20)
                .opacity(w.hidden ? 0.4 : 1)
            VStack(alignment: .leading, spacing: 0) {
                HStack(spacing: 5) {
                    Text(w.app).font(.callout.weight(.medium))
                    if w.live && !w.hidden {
                        Circle().fill(teal).frame(width: 6, height: 6).help("Being streamed")
                    }
                }
                if !w.title.isEmpty {
                    Text(w.title).font(.caption).foregroundStyle(.secondary).lineLimit(1).truncationMode(.middle)
                }
            }
            Spacer()
            Toggle("", isOn: Binding(get: { !w.hidden }, set: { server.setHidden(w.id, !$0) }))
                .toggleStyle(.switch).controlSize(.mini).labelsHidden().tint(amber)
        }
        .padding(.vertical, 2)
    }

    private func card<Content: View>(_ title: String, trailing: String? = nil, @ViewBuilder _ content: () -> Content) -> some View {
        VStack(alignment: .leading, spacing: 8) {
            HStack {
                Text(title.uppercased()).font(.caption2.weight(.semibold)).foregroundStyle(.secondary).kerning(0.6)
                Spacer()
                if let trailing { Text(trailing).font(.caption2.monospacedDigit()).foregroundStyle(.secondary) }
            }
            content()
        }
        .padding(12)
        .background(RoundedRectangle(cornerRadius: 10).fill(.quaternary.opacity(0.5)))
    }

    private func iconButton(_ symbol: String, _ action: @escaping () -> Void) -> some View {
        Button(action: action) { Image(systemName: symbol).frame(width: 16) }.buttonStyle(.borderless)
    }

    private func copy(_ text: String, as key: String) {
        NSPasteboard.general.clearContents()
        NSPasteboard.general.setString(text, forType: .string)
        state.copied = key
        DispatchQueue.main.asyncAfter(deadline: .now() + 1.5) { if state.copied == key { state.copied = nil } }
    }
}
