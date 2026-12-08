# passover

Stream individual macOS windows to a Linux PC running Sway, where each one shows up as its own
native Wayland window that Sway tiles, focuses and moves like any other.

Use case: a powerful Mac does all the compute; a weak Linux box is only the screen, keyboard and
decoder. Like waypipe or RemoteApp, with native Mac apps as the source.

**Status:** work in progress. See the roadmap below.

- `mac/` — `passoverd`, the Swift daemon on the Mac (ScreenCaptureKit → VideoToolbox H.264 → TCP)
- `client/` — `passover`, the Rust Wayland client on the PC (coming next)

## Stage 1: latency check

On the Mac:

```sh
cd mac && swift build -c release
.build/release/passoverd list               # find a window id
.build/release/passoverd stream <id|app>    # streams on tcp :7421
```

On the PC:

```sh
ffplay -fflags nobuffer -flags low_delay -framedrop tcp://MAC_IP:7421
```

The first run asks for Screen Recording permission for the terminal running `passoverd`.
