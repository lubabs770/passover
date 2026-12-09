# passover

Stream individual macOS windows to a Linux PC running Sway. Each Mac window becomes its own
native Wayland window that Sway tiles, focuses and moves like any other.

The Mac does all the compute. The PC is only the screen, the keyboard and a hardware decoder.
It works like waypipe or RemoteApp, but the source is native Mac apps.

**Site:** https://lubabs770.github.io/passover/

```
Mac  passoverd                                   PC  passover (Sway)
ScreenCaptureKit (one window)                    xdg_toplevel per Mac window
  → VideoToolbox H.264 ──── tcp :7421 per window ──→ VA-API decode → wl_shm + wp_viewporter
AX resize/raise/close, CGEvent input ←── tcp :7420 JSON control ──── keys, pointer, configure
```

## Status

| Stage | What | State |
|---|---|---|
| 1 | Stream one window, playable in ffplay/mpv (latency go/no-go) | works |
| 2 | Multi-window client, live add/retitle/remove | works (tested on a T480s with Sway) |
| 3 | Keyboard + pointer forwarding | works |
| 4 | Sway configure → AX resize of the Mac window | works |
| 5 | Settings UIs: Mac menu bar, `passover setup` on the PC | works |
| 6 | Clipboard, popups/menus, cursor shapes | not started |

## Install

Download `passoverd-macos-arm64.bin` and `passover-linux-x86_64-arch.bin` from the
[releases](https://github.com/lubabs770/passover/releases), or build from source:

```sh
# Mac (Apple Silicon, macOS 14+)
cd mac && swift build -c release            # → .build/release/passoverd

# Linux PC: needs ffmpeg, wayland, libxkbcommon, clang (for bindgen)
cd client && cargo build --release          # → target/release/passover
```

## 1. Latency check (do this first)

```sh
mac$ passoverd list                       # window ids, sizes, apps
mac$ passoverd stream Safari              # or a window id; serves tcp :7421, no auth
pc$  ffplay -fflags nobuffer -flags low_delay -framedrop tcp://MAC_IP:7421
```

Type into the Mac window and watch the PC. If the latency or text sharpness is not acceptable
here, the rest of the build won't fix it.

Also check hardware decode on the PC: `vainfo | grep -i h264` should list `VAProfileH264High`.

## 2. Daily use

**On the Mac**, run `passoverd` with no arguments. A menu-bar icon appears, with a count of
connected PCs next to it. Its popover shows:

- this Mac's address and ports (click to copy)
- connected PCs
- every shareable window, with an on/off switch each: switching one off removes it from the PC right away
- a stream-quality slider (Mbps per active window, applied live)
- the token: reveal, copy, or generate a new one

`passoverd serve` is the same server without the menu bar, for running it headless or from a script.

**On the PC**, run `passover setup` once. It's a keyboard-driven settings screen for the Mac host,
the token, app filters, scale and ports. It shows your Sway output scales and the app groups as you
edit, and `t` tests the connection (latency, and which Mac apps would show) before you save. After
that, plain `passover` is all you need.

```sh
pc$  passover setup                       # once: host, token, filters, scale → ~/.config/passover/
pc$  passover                             # uses the saved settings
pc$  passover --only @chat --scale 2      # flags override the saved settings for this run
```

Settings live in `~/.config/passover/`: `config.toml` on the PC, `config.json` on the Mac, and
`token` (mode 600) on both. Precedence: command-line flags > `PASSOVER_TOKEN` > config file > defaults.

- `--only` / `--except`: comma-separated Mac app names (case-insensitive, `Adobe*` matches a prefix)
  and groups. `passover --groups` lists them:

  | Group | Apps (examples) |
  |---|---|
  | `@browsers` | Safari, Firefox, Chrome, Arc, Brave, Edge, Zen, Orion |
  | `@dev` | Zed, VS Code, Cursor, Xcode, JetBrains IDEs, Ghostty, iTerm2, Terminal, WezTerm, Docker, TablePlus |
  | `@chat` | Slack, Discord, Messages, WhatsApp, Telegram, Signal, Teams, Zoom, Mail |
  | `@office` | Notes, Pages, Numbers, Keynote, Word, Excel, Notion, Obsidian, Linear, Calendar, Preview |
  | `@design` | Figma, Sketch, Pixelmator Pro, Affinity\*, Adobe\*, Blender, Final Cut Pro, Logic Pro |
  | `@media` | Music, Spotify, TV, IINA, VLC, QuickTime Player |
  | `@system` | Dock, Control Center, Notification Center and other macOS chrome, hidden unless you name it |

- `--scale` (Resolution in `passover setup`): stream pixels per screen point. `auto`, the default,
  follows your Sway output's scale.
- `--zoom`: how big Mac content looks. `1` maps a Mac point to a screen point. **For the sharpest
  text use the native zoom, `2 ÷ your output scale`** (1.33 on a 1.5x output, 1 on a 2x output): the
  Retina Mac then draws at exactly your pixel grid and nothing is rescaled anywhere. At other zooms
  the Mac's 2x rendering is resampled, which makes thin text look grainy. `passover setup` shows the
  native value for your screen; type `native` in the Zoom field.
- `PASSOVER_TOKEN` in the environment overrides the token file on either side.
- `passoverd --bitrate 15` sets Mbps per active window (default 15; the menu-bar slider saves it too).

Sway sees each window with `app_id` = the Mac app name and `title` = the Mac window title:

```
for_window [app_id="Safari"] move to workspace 2
bindsym $mod+b exec passover my-mac.local --only @browsers
```

Closing a Sway window (`$mod+Shift+q`) presses the Mac window's close button.

### Keys

Mapping is by physical key position, and the Mac applies its own layout. Left Alt is ⌘,
Right Alt is ⌥, Ctrl and Shift pass through. Super is never forwarded: it stays Sway's mod key.

### Permissions (Mac, once)

The terminal or app that runs `passoverd` needs **Screen & System Audio Recording**, for capture,
and **Accessibility**, for input, resize and raise. Grant both in System Settings → Privacy & Security.

## Protocol

Control, TCP 7420, one JSON object per line:

| Direction | Message |
|---|---|
| PC → Mac | `{"t":"hello","token":…}` first, or the connection is closed |
| Mac → PC | `add {id, app, title, w, h}` · `title {id, title}` · `del {id}` |
| PC → Mac | `focus {id}` · `resize {id, w, h}` in points · `close {id}` |
| PC → Mac | `motion {id, x, y}` · `button {id, button 0/1/2, down, x, y}` (x, y are 0–1 fractions of the window) |
| PC → Mac | `scroll {id, dx, dy}` in Wayland pixels · `key {id, code (macOS kVK), down, repeat}` |

Video, TCP 7421: the PC sends `"<token> <window-id> <scale>\n"`, then receives raw Annex-B H.264.
Every frame ends with an access-unit delimiter, so a frame can be decoded the moment it arrives.
Capture starts when the first viewer connects and stops when the last one disconnects.

## Troubleshooting

`PASSOVER_DEBUG=1 passoverd …` logs every frame's ScreenCaptureKit status. Status `1` (idle)
forever means the window isn't being drawn, for example because it's on another Space. Status `3`
(suspended) means macOS paused capture, usually because the Mac's display is asleep or locked.
Keep the Mac awake, e.g. with `caffeinate -d`.

## Known limits

- Windows on other Spaces and minimized windows can't be captured. Keep streamed windows on one Space.
- H.264 4:2:0 softens colored text a little. Use a higher bitrate, or a `--scale` that matches your output.
- The token keeps strangers out, but the traffic is not encrypted. Use Tailscale or WireGuard off a trusted LAN.
- Apps with fixed or minimum sizes may refuse a resize. The stream is then scaled to fit the tile.
- Not yet: clipboard, drag and drop, IME, audio, cursor shapes, popup/menu windows as `xdg_popup`.

## License

MIT
