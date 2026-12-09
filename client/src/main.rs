//! passover: shows each macOS window streamed by `passoverd` as its own Wayland toplevel,
//! so Sway tiles Mac apps like native ones. Keyboard and pointer input go back to the Mac.

mod config;
mod groups;
mod keymap;
mod tui;

use std::{
    collections::HashSet,
    io::{BufRead, BufReader, Read, Write},
    net::{Shutdown, TcpStream},
    ptr,
    sync::{Arc, Mutex},
    thread,
    time::Duration,
};

use ffmpeg_next::{self as ffmpeg, ffi, format::Pixel, software::scaling};
use serde_json::{json, Value};
use smithay_client_toolkit::{
    compositor::{CompositorHandler, CompositorState, FrameCallbackData},
    delegate_registry,
    output::{OutputHandler, OutputState},
    reexports::{
        calloop::{
            channel::{self, Sender},
            EventLoop, LoopHandle,
        },
        calloop_wayland_source::WaylandSource,
    },
    registry::{ProvidesRegistryState, RegistryState, SimpleGlobal},
    registry_handlers,
    seat::{
        keyboard::{KeyEvent, KeyboardHandler, Keysym, Modifiers, RawModifiers},
        pointer::{CursorIcon, PointerEvent, PointerEventKind, PointerHandler, ThemeSpec, ThemedPointer},
        Capability, SeatHandler, SeatState,
    },
    shell::{
        xdg::{
            window::{Window, WindowConfigure, WindowDecorations, WindowHandler},
            XdgShell,
        },
        WaylandSurface,
    },
    shm::{
        slot::{Buffer, SlotPool},
        Shm, ShmHandler,
    },
};
use wayland_client::{
    globals::registry_queue_init,
    protocol::{wl_keyboard, wl_output, wl_pointer, wl_seat, wl_shm, wl_surface},
    Connection, Dispatch, QueueHandle,
};
use wayland_protocols::wp::viewporter::client::{
    wp_viewport::{self, WpViewport},
    wp_viewporter::WpViewporter,
};

const USAGE: &str = "usage: passover [mac-host] [--only @group,App] [--except @group,App] [--scale auto|1.5] [--zoom 1.33] [--control-port 7420] [--video-port 7421]
       passover setup         settings editor (saves ~/.config/passover/config.toml)
       passover --groups      list app groups (@dev, @browsers, @chat, ...)
token: $PASSOVER_TOKEN, or the first line of ~/.config/passover/token (copy it from the Mac)";

struct Args {
    host: String,
    filter: groups::Filter,
    scale: f64,
    zoom: f64,
    /// This PC's own choices (config/CLI); the Mac's menu bar can override them live, or hand back.
    own: (f64, f64),
    control_port: u16,
    video_port: u16,
    token: String,
}

fn parse_args() -> Result<Args, String> {
    let cfg = config::load()?;
    let mut a = std::env::args().skip(1).peekable();
    if a.peek().map(String::as_str) == Some("setup") {
        tui::run(cfg).map_err(|e| format!("setup: {e}"))?;
        std::process::exit(0);
    }
    // CLI lists replace the config's lists rather than adding to them.
    let (mut only, mut except): (Option<Vec<String>>, Option<Vec<String>>) = (None, None);
    let mut args = Args {
        host: cfg.host.clone(),
        filter: groups::Filter::new(&[], &[])?,
        scale: cfg.scale,
        zoom: cfg.zoom,
        own: (0.0, 0.0),
        control_port: cfg.control_port,
        video_port: cfg.video_port,
        token: cfg.token.clone(),
    };
    let mut host_given = false;
    while let Some(s) = a.next() {
        let mut val = || a.next().ok_or(format!("{s} needs a value"));
        let list = |v: String| v.split(',').map(|x| x.trim().to_string()).filter(|x| !x.is_empty()).collect::<Vec<_>>();
        match s.as_str() {
            "--only" => only.get_or_insert_with(Vec::new).extend(list(val()?)),
            "--except" => except.get_or_insert_with(Vec::new).extend(list(val()?)),
            "--groups" => {
                groups::print();
                std::process::exit(0);
            }
            "--scale" => args.scale = match val()?.as_str() { "auto" => 0.0, v => v.parse().map_err(|_| "bad --scale")? },
            "--zoom" => args.zoom = val()?.parse().map_err(|_| "bad --zoom")?,
            "--control-port" => args.control_port = val()?.parse().map_err(|_| "bad --control-port")?,
            "--video-port" => args.video_port = val()?.parse().map_err(|_| "bad --video-port")?,
            "-h" | "--help" => return Err(String::new()),
            _ if !host_given && !s.starts_with('-') => {
                args.host = s;
                host_given = true;
            }
            _ => return Err(format!("unknown argument {s}")),
        }
    }
    if args.host.is_empty() {
        return Err("no Mac host: run `passover setup` once, or pass it: passover <mac-host>".into());
    }
    args.filter = groups::Filter::new(&only.unwrap_or(cfg.only), &except.unwrap_or(cfg.except))?;
    if let Some(t) = std::env::var("PASSOVER_TOKEN").ok().filter(|t| !t.is_empty()) {
        args.token = t;
    }
    if args.token.is_empty() {
        return Err("no token: run `passover setup`, or set PASSOVER_TOKEN".into());
    }
    if args.scale <= 0.0 {
        args.scale = config::sway_output_scale().unwrap_or(1.0);
    }
    if !(0.25..=4.0).contains(&args.zoom) {
        return Err("--zoom must be between 0.25 and 4".into());
    }
    args.own = (args.scale, args.zoom);
    eprintln!("passover: resolution {}x, zoom {}", args.scale, args.zoom);
    Ok(args)
}

/// A decoded frame, BGRx rows with `stride` bytes each.
struct Frame {
    w: u32,
    h: u32,
    stride: usize,
    data: Vec<u8>,
}

enum Msg {
    Ctrl(Value),
    CtrlClosed,
    Frame(u32),
    VideoEnded(u32),
}

// ---------------------------------------------------------------- video

/// End of the next access unit: passoverd ends every frame with an access-unit delimiter
/// (00 00 01 09 F0), so a frame is complete as soon as its delimiter arrives.
fn next_au(buf: &[u8]) -> Option<usize> {
    buf.windows(5).position(|w| w == [0, 0, 1, 9, 0xF0]).map(|p| p + 5)
}

struct Decoder {
    dec: ffmpeg::decoder::Video,
    scaler: Option<(Pixel, u32, u32, scaling::Context)>,
    hw: ffmpeg::frame::Video,
    bgr: ffmpeg::frame::Video,
}

impl Decoder {
    fn new() -> Result<Self, ffmpeg::Error> {
        let codec = ffmpeg::decoder::find(ffmpeg::codec::Id::H264).ok_or(ffmpeg::Error::DecoderNotFound)?;
        let mut ctx = ffmpeg::codec::context::Context::new_with_codec(codec);
        let vaapi = unsafe {
            let p = ctx.as_mut_ptr();
            (*p).flags |= 1 << 19; // AV_CODEC_FLAG_LOW_DELAY: output each frame as soon as it is decoded
            (*p).thread_type = 2; // FF_THREAD_SLICE: frame threading would add a frame of latency per thread
            let mut dev: *mut ffi::AVBufferRef = ptr::null_mut();
            let ok = ffi::av_hwdevice_ctx_create(&mut dev, ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_VAAPI, ptr::null(), ptr::null_mut(), 0) == 0;
            if ok {
                (*p).hw_device_ctx = dev; // the codec context now owns the reference
            }
            ok
        };
        eprintln!("passover: decoding with {}", if vaapi { "VA-API" } else { "software (VA-API unavailable)" });
        Ok(Self { dec: ctx.decoder().video()?, scaler: None, hw: ffmpeg::frame::Video::empty(), bgr: ffmpeg::frame::Video::empty() })
    }

    /// `convert: false` still decodes (later frames reference this one) but skips the copy and color conversion.
    fn decode(&mut self, au: &[u8], convert: bool) -> Result<Option<Frame>, ffmpeg::Error> {
        self.dec.send_packet(&ffmpeg::Packet::copy(au))?;
        let mut out = None;
        let mut f = ffmpeg::frame::Video::empty();
        while self.dec.receive_frame(&mut f).is_ok() {
            if !convert {
                continue;
            }
            let src = if f.format() == Pixel::VAAPI {
                // ponytail: GPU -> RAM -> swscale -> wl_shm copies; switch to VA-API DMA-BUF + zwp_linux_dmabuf_v1 if this is the bottleneck
                let r = unsafe {
                    ffi::av_frame_unref(self.hw.as_mut_ptr());
                    ffi::av_hwframe_transfer_data(self.hw.as_mut_ptr(), f.as_ptr(), 0)
                };
                if r < 0 {
                    return Err(ffmpeg::Error::from(r));
                }
                &self.hw
            } else {
                &f
            };
            let (fmt, w, h) = (src.format(), src.width(), src.height());
            if !matches!(&self.scaler, Some((a, b, c, _)) if (*a, *b, *c) == (fmt, w, h)) {
                let ctx = scaling::Context::get(fmt, w, h, Pixel::BGRZ, w, h, scaling::Flags::FAST_BILINEAR)?;
                self.scaler = Some((fmt, w, h, ctx));
                self.bgr = ffmpeg::frame::Video::new(Pixel::BGRZ, w, h);
            }
            self.scaler.as_mut().unwrap().3.run(src, &mut self.bgr)?;
            let stride = self.bgr.stride(0);
            out = Some(Frame { w, h, stride, data: self.bgr.data(0)[..stride * h as usize].to_vec() });
        }
        Ok(out)
    }
}

fn run_video(mut sock: TcpStream, id: u32, slot: Arc<Mutex<Option<Frame>>>, tx: &Sender<Msg>) -> Result<(), Box<dyn std::error::Error>> {
    let mut dec = Decoder::new()?;
    let mut buf = Vec::with_capacity(1 << 20);
    let mut chunk = vec![0u8; 256 * 1024];
    loop {
        let n = sock.read(&mut chunk)?;
        if n == 0 {
            return Ok(());
        }
        buf.extend_from_slice(&chunk[..n]);
        while let Some(end) = next_au(&buf) {
            let au: Vec<u8> = buf.drain(..end).collect();
            // The UI hasn't taken the previous frame yet: don't spend CPU converting one it will never show.
            let busy = slot.lock().unwrap().is_some();
            match dec.decode(&au, !busy) {
                Ok(Some(frame)) => {
                    // Keep only the newest frame: if the compositor side falls behind we drop, not queue.
                    let had = slot.lock().unwrap().replace(frame).is_some();
                    if !had {
                        tx.send(Msg::Frame(id))?;
                    }
                }
                Ok(None) => {}
                Err(e) => eprintln!("passover: window {id}: decode error: {e}"),
            }
        }
    }
}

// ---------------------------------------------------------------- wayland state

struct Win {
    id: u32,
    window: Window,
    viewport: WpViewport,
    sock: TcpStream,
    slot: Arc<Mutex<Option<Frame>>>,
    last: Option<Frame>,
    buffers: Vec<Buffer>,
    frame_pending: bool,
    dirty: bool,
    size: (u32, u32),
    sent_size: (u32, u32),
    configured: bool,
}

impl Drop for Win {
    fn drop(&mut self) {
        let _ = self.sock.shutdown(Shutdown::Both);
        self.viewport.destroy();
    }
}

struct State {
    args: Args,
    qh: QueueHandle<State>,
    loop_handle: LoopHandle<'static, State>,
    tx: Sender<Msg>,
    ctrl: TcpStream,
    registry_state: RegistryState,
    seat_state: SeatState,
    output_state: OutputState,
    compositor: CompositorState,
    xdg: XdgShell,
    shm: Shm,
    viewporter: SimpleGlobal<WpViewporter, 1>,
    pool: SlotPool,
    wins: Vec<Win>,
    keyboard: Option<wl_keyboard::WlKeyboard>,
    pointer: Option<ThemedPointer>,
    kb_win: Option<u32>,
    held: HashSet<u16>,
}

impl State {
    fn send(&mut self, v: Value) {
        let mut s = v.to_string();
        s.push('\n');
        if let Err(e) = self.ctrl.write_all(s.as_bytes()) {
            eprintln!("passover: control write failed: {e}");
        }
    }

    fn win_for(&self, surface: &wl_surface::WlSurface) -> Option<usize> {
        self.wins.iter().position(|w| w.window.wl_surface() == surface)
    }

    fn on_msg(&mut self, msg: Msg) {
        match msg {
            Msg::Ctrl(v) => self.on_ctrl(v),
            Msg::CtrlClosed => {
                eprintln!("passover: connection to passoverd closed");
                std::process::exit(1);
            }
            Msg::Frame(id) => {
                if let Some(i) = self.wins.iter().position(|w| w.id == id) {
                    self.draw(i);
                }
            }
            Msg::VideoEnded(id) => eprintln!("passover: video for window {id} ended"),
        }
    }

    fn on_ctrl(&mut self, v: Value) {
        let id = v["id"].as_u64().unwrap_or(0) as u32;
        match v["t"].as_str().unwrap_or("") {
            "add" => {
                let app = v["app"].as_str().unwrap_or("?").to_string();
                if !self.args.filter.wants(&app) {
                    return;
                }
                if self.wins.iter().any(|w| w.id == id) {
                    return;
                }
                if let Err(e) = self.open(id, &app, v["title"].as_str().unwrap_or(""), &v) {
                    eprintln!("passover: could not open window {id} ({app}): {e}");
                }
            }
            // Zoom/resolution set from the Mac's menu bar; 0 hands control back to this PC's settings.
            "view" => {
                let pick = |k: &str, own: f64| v[k].as_f64().filter(|x| *x > 0.0).unwrap_or(own);
                self.args.zoom = pick("zoom", self.args.own.1).clamp(0.25, 4.0);
                self.args.scale = pick("scale", self.args.own.0).clamp(0.5, 4.0);
                eprintln!("passover: Mac set resolution {}x, zoom {}", self.args.scale, self.args.zoom);
                for i in 0..self.wins.len() {
                    self.wins[i].sent_size = (0, 0);
                    self.sync_size(i);
                }
            }
            "title" => {
                if let Some(w) = self.wins.iter().find(|w| w.id == id) {
                    w.window.set_title(v["title"].as_str().unwrap_or(""));
                }
            }
            "del" => self.wins.retain(|w| w.id != id),
            _ => {}
        }
    }

    fn open(&mut self, id: u32, app: &str, title: &str, v: &Value) -> std::io::Result<()> {
        let mut sock = TcpStream::connect((self.args.host.as_str(), self.args.video_port))?;
        sock.set_nodelay(true)?;
        writeln!(sock, "{} {} {}", self.args.token, id, self.args.scale)?;
        let reader = sock.try_clone()?;

        let surface = self.compositor.create_surface(&self.qh);
        let window = self.xdg.create_window(surface, WindowDecorations::RequestServer, &self.qh);
        window.set_app_id(app);
        window.set_title(title);
        window.commit();
        let viewport = self.viewporter.get().expect("wp_viewporter required").get_viewport(window.wl_surface(), &self.qh, ());

        let slot = Arc::new(Mutex::new(None));
        let (thread_slot, tx) = (slot.clone(), self.tx.clone());
        thread::spawn(move || {
            if let Err(e) = run_video(reader, id, thread_slot, &tx) {
                eprintln!("passover: window {id}: {e}");
            }
            let _ = tx.send(Msg::VideoEnded(id));
        });

        let z = |k: &str, d: u64| (v[k].as_u64().unwrap_or(d) as f64 * self.args.zoom).round() as u32;
        let size = (z("w", 800), z("h", 600));
        self.wins.push(Win { id, window, viewport, sock, slot, last: None, buffers: Vec::new(), frame_pending: false, dirty: false, size, sent_size: (0, 0), configured: false });
        eprintln!("passover: opened {app}: {title}");
        Ok(())
    }

    /// Paced by frame callbacks: at most one frame in flight per window, drawn into one of two reused
    /// buffers. If Sway falls behind we skip to the newest frame instead of queueing buffers.
    fn draw(&mut self, i: usize) {
        let win = &mut self.wins[i];
        if !win.configured || win.frame_pending {
            win.dirty = true;
            return;
        }
        win.dirty = false;
        // Take the newest frame only now that Sway can show it; until then the decoder sees the slot
        // full and skips converting frames that would be dropped.
        let newest = win.slot.lock().unwrap().take();
        if newest.is_some() {
            win.last = newest;
        }
        // No frame yet: a 1x1 dark pixel stretched to the tile, so Sway maps and tiles the window immediately.
        let (w, h) = win.last.as_ref().map_or((1, 1), |f| (f.w, f.h));
        win.buffers.retain(|b| b.height() == h as i32 && b.stride() == w as i32 * 4);
        let free = win.buffers.iter().position(|b| b.canvas(&mut self.pool).is_some());
        let idx = match free {
            Some(i) => i,
            None if win.buffers.len() < 2 => match self.pool.create_buffer(w as i32, h as i32, w as i32 * 4, wl_shm::Format::Xrgb8888) {
                Ok((b, _)) => {
                    win.buffers.push(b);
                    win.buffers.len() - 1
                }
                Err(e) => return eprintln!("passover: shm buffer: {e}"),
            },
            None => {
                win.dirty = true; // both buffers still on screen; the next frame callback retries
                return;
            }
        };
        let buffer = &win.buffers[idx];
        let canvas = buffer.canvas(&mut self.pool).expect("buffer checked free");
        match &win.last {
            Some(f) => {
                let row = f.w as usize * 4;
                // The pool can round the slot up; only touch the rows we asked for.
                for (y, dst) in canvas[..row * f.h as usize].chunks_exact_mut(row).enumerate() {
                    dst.copy_from_slice(&f.data[y * f.stride..y * f.stride + row]);
                }
            }
            None => canvas[..4].copy_from_slice(&[0x17, 0x19, 0x14, 0xFF]),
        }
        let surface = win.window.wl_surface().clone();
        win.viewport.set_destination(win.size.0 as i32, win.size.1 as i32);
        surface.damage_buffer(0, 0, w as i32, h as i32);
        surface.frame(&self.qh, FrameCallbackData(surface.clone()));
        if buffer.attach_to(&surface).is_ok() {
            surface.commit();
            win.frame_pending = true;
        }
    }

    fn key(&mut self, evdev: u32, down: bool, repeat: bool) {
        let (Some(id), Some(code)) = (self.kb_win, keymap::mac_keycode(evdev)) else { return };
        if down {
            self.held.insert(code);
        } else {
            self.held.remove(&code);
        }
        self.send(json!({"t": "key", "id": id, "code": code, "down": down, "repeat": repeat}));
    }
}

// ---------------------------------------------------------------- handlers

impl CompositorHandler for State {
    fn scale_factor_changed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface, _: i32) {}
    fn transform_changed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface, _: wl_output::Transform) {}
    fn frame(&mut self, _: &Connection, _: &QueueHandle<Self>, surface: &wl_surface::WlSurface, _: u32) {
        if let Some(i) = self.win_for(surface) {
            self.wins[i].frame_pending = false;
            if self.wins[i].dirty {
                self.draw(i);
            }
        }
    }
    fn surface_enter(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface, _: &wl_output::WlOutput) {}
    fn surface_leave(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface, _: &wl_output::WlOutput) {}
}

impl OutputHandler for State {
    fn output_state(&mut self) -> &mut OutputState {
        &mut self.output_state
    }
    fn new_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
    fn update_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
    fn output_destroyed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
}

impl WindowHandler for State {
    /// Closing the Sway window closes the Mac window; passoverd then reports it gone.
    fn request_close(&mut self, _: &Connection, _: &QueueHandle<Self>, window: &Window) {
        if let Some(id) = self.wins.iter().find(|w| w.window == *window).map(|w| w.id) {
            self.send(json!({"t": "close", "id": id}));
        }
    }

    fn configure(&mut self, _: &Connection, _: &QueueHandle<Self>, window: &Window, configure: WindowConfigure, _: u32) {
        let Some(i) = self.wins.iter().position(|w| w.window == *window) else { return };
        let win = &mut self.wins[i];
        win.configured = true;
        if let (Some(w), Some(h)) = configure.new_size {
            win.size = (w.get(), h.get());
        }
        self.sync_size(i);
        self.draw(i);
    }
}

impl State {
    // Sway decided the size: size the real Mac window to match (divided by zoom, so zoom > 1 makes
        // Mac content bigger here) and the stream follows. pw/ph: the tile's size in real pixels, so the
        // Mac captures exactly that and we draw 1:1 (any resampling here, even 0.5%, softens text).
        // At zoom = 2 / scale the Mac's Retina pixels land 1:1 on ours: nothing is resampled anywhere.
    fn sync_size(&mut self, i: usize) {
        let (scale, zoom) = (self.args.scale, self.args.zoom);
        let win = &mut self.wins[i];
        if win.configured && win.size != win.sent_size {
            win.sent_size = win.size;
            let (id, (w, h)) = (win.id, win.size);
            let px = |v: u32| (v as f64 * scale).round() as u32;
            let pt = |v: u32| (v as f64 / zoom).round() as u32;
            self.send(json!({"t": "resize", "id": id, "w": pt(w), "h": pt(h), "pw": px(w), "ph": px(h)}));
        }
    }
}

impl SeatHandler for State {
    fn seat_state(&mut self) -> &mut SeatState {
        &mut self.seat_state
    }
    fn new_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_seat::WlSeat) {}
    fn new_capability(&mut self, _: &Connection, qh: &QueueHandle<Self>, seat: wl_seat::WlSeat, cap: Capability) {
        if cap == Capability::Keyboard && self.keyboard.is_none() {
            let repeat = Box::new(|s: &mut State, _: &wl_keyboard::WlKeyboard, e: KeyEvent| s.key(e.raw_code, true, true));
            self.keyboard = self.seat_state.get_keyboard_with_repeat(qh, &seat, None, self.loop_handle.clone(), repeat).ok();
        }
        if cap == Capability::Pointer && self.pointer.is_none() {
            let surface = self.compositor.create_surface(qh);
            self.pointer = self.seat_state.get_pointer_with_theme::<_, ()>(qh, &seat, self.shm.wl_shm(), surface, ThemeSpec::default()).ok();
        }
    }
    fn remove_capability(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_seat::WlSeat, cap: Capability) {
        if cap == Capability::Keyboard {
            if let Some(k) = self.keyboard.take() {
                k.release();
            }
        }
        if cap == Capability::Pointer {
            self.pointer = None;
        }
    }
    fn remove_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_seat::WlSeat) {}
}

impl KeyboardHandler for State {
    fn enter(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_keyboard::WlKeyboard, surface: &wl_surface::WlSurface, _: u32, _: &[u32], _: &[Keysym]) {
        if let Some(i) = self.win_for(surface) {
            let id = self.wins[i].id;
            self.kb_win = Some(id);
            self.send(json!({"t": "focus", "id": id}));
        }
    }
    fn leave(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_keyboard::WlKeyboard, _: &wl_surface::WlSurface, _: u32) {
        // Release anything still held on the Mac, or it would see e.g. Command stuck down.
        for code in std::mem::take(&mut self.held) {
            if let Some(id) = self.kb_win {
                self.send(json!({"t": "key", "id": id, "code": code, "down": false}));
            }
        }
        self.kb_win = None;
    }
    fn press_key(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_keyboard::WlKeyboard, _: u32, e: KeyEvent) {
        self.key(e.raw_code, true, false);
    }
    fn repeat_key(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_keyboard::WlKeyboard, _: u32, e: KeyEvent) {
        self.key(e.raw_code, true, true);
    }
    fn release_key(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_keyboard::WlKeyboard, _: u32, e: KeyEvent) {
        self.key(e.raw_code, false, false);
    }
    fn update_modifiers(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_keyboard::WlKeyboard, _: u32, _: Modifiers, _: RawModifiers, _: u32) {}
}

impl PointerHandler for State {
    fn pointer_frame(&mut self, conn: &Connection, _: &QueueHandle<Self>, _: &wl_pointer::WlPointer, events: &[PointerEvent]) {
        for e in events {
            let Some(i) = self.win_for(&e.surface) else { continue };
            let (id, (w, h)) = (self.wins[i].id, self.wins[i].size);
            let (x, y) = (e.position.0 / w.max(1) as f64, e.position.1 / h.max(1) as f64);
            match e.kind {
                PointerEventKind::Enter { .. } => {
                    if let Some(p) = &self.pointer {
                        let _ = p.set_cursor(conn, CursorIcon::Default);
                    }
                    self.send(json!({"t": "motion", "id": id, "x": x, "y": y}));
                }
                PointerEventKind::Leave { .. } => {}
                PointerEventKind::Motion { .. } => self.send(json!({"t": "motion", "id": id, "x": x, "y": y})),
                PointerEventKind::Press { button, .. } | PointerEventKind::Release { button, .. } => {
                    let down = matches!(e.kind, PointerEventKind::Press { .. });
                    // BTN_LEFT 0x110, BTN_RIGHT 0x111, BTN_MIDDLE 0x112
                    let b = match button { 0x110 => 0, 0x111 => 1, 0x112 => 2, _ => continue };
                    self.send(json!({"t": "button", "id": id, "button": b, "down": down, "x": x, "y": y}));
                }
                PointerEventKind::Axis { horizontal, vertical, .. } => {
                    self.send(json!({"t": "scroll", "id": id, "dx": horizontal.absolute, "dy": vertical.absolute}));
                }
            }
        }
    }
}

impl ShmHandler for State {
    fn shm_state(&mut self) -> &mut Shm {
        &mut self.shm
    }
}

impl ProvidesRegistryState for State {
    fn registry(&mut self) -> &mut RegistryState {
        &mut self.registry_state
    }
    registry_handlers![OutputState, SeatState];
}

impl AsMut<SimpleGlobal<WpViewporter, 1>> for State {
    fn as_mut(&mut self) -> &mut SimpleGlobal<WpViewporter, 1> {
        &mut self.viewporter
    }
}

impl Dispatch<WpViewport, ()> for State {
    fn event(_: &mut State, _: &WpViewport, _: wp_viewport::Event, _: &(), _: &Connection, _: &QueueHandle<State>) {}
}

wayland_client::delegate_noop!(State: WpViewporter);
delegate_registry!(State);
smithay_client_toolkit::delegate_dispatch2!(State);

// ---------------------------------------------------------------- main

fn main() {
    let args = parse_args().unwrap_or_else(|e| {
        if !e.is_empty() {
            eprintln!("passover: {e}");
        }
        eprintln!("{USAGE}");
        std::process::exit(2);
    });
    ffmpeg::init().expect("ffmpeg init");

    let mut ctrl = TcpStream::connect((args.host.as_str(), args.control_port)).unwrap_or_else(|e| {
        eprintln!("passover: cannot reach passoverd at {}:{}: {e}", args.host, args.control_port);
        std::process::exit(1);
    });
    ctrl.set_nodelay(true).ok();
    // scale: lets the Mac's menu bar offer the native zoom (2 / scale) for this screen.
    writeln!(ctrl, "{}", json!({"t": "hello", "token": args.token, "scale": args.scale})).expect("send hello");

    let conn = Connection::connect_to_env().expect("not running under a Wayland compositor");
    let (globals, queue) = registry_queue_init(&conn).expect("wayland registry");
    let qh = queue.handle();
    let mut event_loop: EventLoop<'static, State> = EventLoop::try_new().expect("event loop");
    WaylandSource::new(conn.clone(), queue).insert(event_loop.handle()).expect("wayland source");

    let (tx, rx) = channel::channel::<Msg>();
    event_loop
        .handle()
        .insert_source(rx, |ev, _, state: &mut State| {
            if let channel::Event::Msg(m) = ev {
                state.on_msg(m);
            }
        })
        .expect("channel source");

    let reader = ctrl.try_clone().expect("clone control socket");
    let ctrl_tx = tx.clone();
    thread::spawn(move || {
        for line in BufReader::new(reader).lines() {
            let Ok(line) = line else { break };
            if let Ok(v) = serde_json::from_str::<Value>(&line) {
                if ctrl_tx.send(Msg::Ctrl(v)).is_err() {
                    return;
                }
            }
        }
        let _ = ctrl_tx.send(Msg::CtrlClosed);
    });

    let shm = Shm::bind(&globals, &qh).expect("wl_shm");
    let pool = SlotPool::new(1920 * 1080 * 4, &shm).expect("shm pool");
    let mut state = State {
        qh: qh.clone(),
        loop_handle: event_loop.handle(),
        tx,
        ctrl,
        registry_state: RegistryState::new(&globals),
        seat_state: SeatState::new(&globals, &qh),
        output_state: OutputState::new(&globals, &qh),
        compositor: CompositorState::bind(&globals, &qh).expect("wl_compositor"),
        xdg: XdgShell::bind(&globals, &qh).expect("xdg_shell"),
        viewporter: SimpleGlobal::<WpViewporter, 1>::bind(&globals, &qh).expect("wp_viewporter"),
        shm,
        pool,
        wins: Vec::new(),
        keyboard: None,
        pointer: None,
        kb_win: None,
        held: HashSet::new(),
        args,
    };
    eprintln!("passover: connected to {}", state.args.host);
    loop {
        event_loop.dispatch(Duration::from_millis(100), &mut state).expect("event loop dispatch");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_on_trailing_aud() {
        let aud = [0, 0, 0, 1, 9, 0xF0];
        let mut s = vec![0, 0, 0, 1, 0x67, 1, 2, 0, 0, 0, 1, 0x65, 9, 9];
        s.extend_from_slice(&aud);
        let first = s.len();
        s.extend_from_slice(&[0, 0, 0, 1, 0x41, 7]);
        assert_eq!(next_au(&s), Some(first));
        assert_eq!(next_au(&s[first..]), None); // second frame not finished yet
        assert_eq!(keymap::mac_keycode(30), Some(0x00)); // A
        assert_eq!(keymap::mac_keycode(125), None); // Super stays with Sway
    }
}
