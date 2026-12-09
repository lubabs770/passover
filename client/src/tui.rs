//! `passover setup`: a small keyboard-driven settings editor for ~/.config/passover.

use std::{
    io::{BufRead, BufReader, Write},
    net::{TcpStream, ToSocketAddrs},
    time::{Duration, Instant},
};

use ratatui::{
    crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers},
    layout::{Constraint, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, BorderType, Paragraph, Wrap},
    Frame,
};

use crate::{config::Config, groups};

const AMBER: Color = Color::Rgb(255, 176, 0);
const TEAL: Color = Color::Rgb(95, 211, 196);
const RED: Color = Color::Rgb(255, 95, 69);
const DIM: Color = Color::Rgb(122, 120, 110);
const PAPER: Color = Color::Rgb(233, 229, 216);
const SEL: Color = Color::Rgb(44, 47, 39);

#[derive(Clone, Copy, PartialEq)]
enum Field {
    Host,
    Token,
    Only,
    Except,
    Scale,
    Zoom,
    ControlPort,
    VideoPort,
}

const FIELDS: [Field; 8] = [Field::Host, Field::Token, Field::Only, Field::Except, Field::Scale, Field::Zoom, Field::ControlPort, Field::VideoPort];

impl Field {
    fn label(self) -> &'static str {
        match self {
            Field::Host => "Mac host",
            Field::Token => "Token",
            Field::Only => "Only apps",
            Field::Except => "Except apps",
            Field::Scale => "Resolution",
            Field::Zoom => "Zoom",
            Field::ControlPort => "Control port",
            Field::VideoPort => "Video port",
        }
    }
}

struct App {
    cfg: Config,
    saved: Config,
    sel: usize,
    edit: Option<String>,
    reveal: bool,
    status: (String, Color),
    quit_armed: bool,
    sway_scales: Vec<String>,
    auto_scale: Option<f64>,
}

impl App {
    fn value(&self, f: Field) -> String {
        match f {
            Field::Host => self.cfg.host.clone(),
            Field::Token => self.cfg.token.clone(),
            Field::Only => self.cfg.only.join(","),
            Field::Except => self.cfg.except.join(","),
            Field::Scale if self.cfg.scale <= 0.0 => "auto".into(),
            Field::Scale => self.cfg.scale.to_string(),
            Field::Zoom => self.cfg.zoom.to_string(),
            Field::ControlPort => self.cfg.control_port.to_string(),
            Field::VideoPort => self.cfg.video_port.to_string(),
        }
    }

    fn display(&self, f: Field) -> (String, Color) {
        let v = self.value(f);
        match f {
            _ if v.is_empty() => (match f { Field::Only => "all apps", Field::Except => "nothing (besides @system)", _ => "not set" }.into(), DIM),
            Field::Token if !self.reveal => (format!("{}…  (r to reveal)", &v[..v.len().min(6)]), PAPER),
            Field::Scale if v == "auto" => (format!("auto ({}x from Sway)", self.effective_scale()), PAPER),
            Field::Zoom if (self.cfg.zoom - self.native_zoom()).abs() < 0.01 => (format!("{v}  ✓ native, pixel-perfect"), TEAL),
            _ => (v, PAPER),
        }
    }

    fn effective_scale(&self) -> f64 {
        if self.cfg.scale > 0.0 { self.cfg.scale } else { self.auto_scale.unwrap_or(1.0) }
    }

    /// Zoom at which a Retina (2x) Mac's pixels land 1:1 on this screen's pixels.
    fn native_zoom(&self) -> f64 {
        (2.0 / self.effective_scale() * 100.0).round() / 100.0
    }

    /// Validates and stores an edited value; Err keeps the editor open.
    fn commit(&mut self, f: Field, text: &str) -> Result<(), String> {
        let list = |t: &str| t.split(',').map(|x| x.trim().to_string()).filter(|x| !x.is_empty()).collect::<Vec<_>>();
        let port = |t: &str| t.trim().parse::<u16>().map_err(|_| "a port is a number from 1 to 65535".to_string());
        match f {
            Field::Host => self.cfg.host = text.trim().to_string(),
            Field::Token => self.cfg.token = text.trim().to_string(),
            Field::Only | Field::Except => {
                let l = list(text);
                groups::Filter::new(&l, &[])?; // rejects unknown @groups
                if f == Field::Only { self.cfg.only = l } else { self.cfg.except = l }
            }
            Field::Scale if text.trim().eq_ignore_ascii_case("auto") || text.trim().is_empty() => self.cfg.scale = 0.0,
            Field::Scale => {
                let s: f64 = text.trim().parse().map_err(|_| "resolution is auto, or a number like 1, 1.5 or 2")?;
                if !(0.5..=4.0).contains(&s) {
                    return Err("resolution must be between 0.5 and 4".into());
                }
                self.cfg.scale = s;
            }
            Field::Zoom if text.trim().eq_ignore_ascii_case("native") => self.cfg.zoom = self.native_zoom(),
            Field::Zoom => {
                let z: f64 = text.trim().parse().map_err(|_| "zoom is a number like 1 or 1.33, or `native`")?;
                if !(0.25..=4.0).contains(&z) {
                    return Err("zoom must be between 0.25 and 4".into());
                }
                self.cfg.zoom = z;
            }
            Field::ControlPort => self.cfg.control_port = port(text)?,
            Field::VideoPort => self.cfg.video_port = port(text)?,
        }
        Ok(())
    }
}

/// Connects like the real client would and reports what the Mac says.
fn test_connection(cfg: &Config) -> (String, Color) {
    if cfg.host.is_empty() {
        return ("Set the Mac host first.".into(), RED);
    }
    let addr = match (cfg.host.as_str(), cfg.control_port).to_socket_addrs().ok().and_then(|mut a| a.next()) {
        Some(a) => a,
        None => return (format!("Can't resolve {}.", cfg.host), RED),
    };
    let start = Instant::now();
    let mut s = match TcpStream::connect_timeout(&addr, Duration::from_millis(1500)) {
        Ok(s) => s,
        Err(e) => return (format!("No passoverd at {addr}: {e}. Is `passoverd` running on the Mac?"), RED),
    };
    let rtt = start.elapsed();
    let _ = writeln!(s, "{}", serde_json::json!({"t": "hello", "token": cfg.token}));
    let _ = s.set_read_timeout(Some(Duration::from_millis(800)));
    let filter = groups::Filter::new(&cfg.only, &cfg.except).ok();
    let (mut total, mut shown, mut closed) = (0, Vec::new(), false);
    let mut r = BufReader::new(s);
    loop {
        let mut line = String::new();
        match r.read_line(&mut line) {
            Ok(0) => {
                closed = true;
                break;
            }
            Ok(_) => {
                let v: serde_json::Value = serde_json::from_str(&line).unwrap_or_default();
                if v["t"] == "add" {
                    total += 1;
                    let app = v["app"].as_str().unwrap_or("?").to_string();
                    if filter.as_ref().is_some_and(|f| f.wants(&app)) && !shown.contains(&app) {
                        shown.push(app);
                    }
                }
            }
            Err(_) => break, // timeout: the list has arrived
        }
    }
    if closed && total == 0 {
        return (format!("Reached {addr} in {} ms, but the Mac rejected the token.", rtt.as_millis()), RED);
    }
    (
        format!("Connected in {} ms. {total} Mac windows, these apps would show: {}", rtt.as_millis(), if shown.is_empty() { "none".into() } else { shown.join(", ") }),
        TEAL,
    )
}

fn sway_scales() -> Vec<String> {
    let out = std::process::Command::new("swaymsg").args(["-t", "get_outputs", "-r"]).output();
    let Ok(out) = out else { return vec![] };
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap_or_default();
    v.as_array()
        .map(|a| a.iter().filter(|o| o["active"] == true).map(|o| format!("{} → {}", o["name"].as_str().unwrap_or("?"), o["scale"])).collect())
        .unwrap_or_default()
}

fn help(app: &App, f: Field) -> Vec<Line<'static>> {
    let p = |s: &str| Line::from(Span::styled(s.to_string(), Style::new().fg(PAPER)));
    let d = |s: &str| Line::from(Span::styled(s.to_string(), Style::new().fg(DIM)));
    match f {
        Field::Host => vec![p("The Mac running passoverd."), d(""), d("A LAN IP (192.168.1.20), a .local name, or a Tailscale name.")],
        Field::Token => vec![p("Shared secret from the Mac."), d(""), d("Copy it from the passover menu-bar icon,"), d("or from `passoverd serve` output."), d(""), d("Stored in ~/.config/passover/token (600).")],
        Field::Only | Field::Except => {
            let mut v = vec![p("Comma-separated apps and @groups."), d("Adobe* matches a prefix. Empty = no filter."), d("")];
            for (name, about, _) in groups::GROUPS {
                v.push(Line::from(vec![Span::styled(format!("@{name:<9}"), Style::new().fg(AMBER)), Span::styled(about.to_string(), Style::new().fg(DIM))]));
            }
            v
        }
        Field::Zoom => vec![
            p("How big Mac content looks here."),
            d(""),
            d("1 = a Mac point is a screen point here."),
            d("Above 1 = bigger text, less fits; below 1 = smaller."),
            d(""),
            Line::from(vec![Span::styled(format!("native = {}", app.native_zoom()), Style::new().fg(TEAL)), Span::styled("  (type `native`)", Style::new().fg(DIM))]),
            d("The Mac draws at exactly your pixel grid,"),
            d("so nothing is rescaled: the sharpest text."),
        ],
        Field::Scale => {
            let mut v = vec![p("Stream pixels per screen point."), d("`auto` follows your Sway output scale,"), d("which is what you want almost always."), d("")];
            if app.sway_scales.is_empty() {
                v.push(d("(swaymsg not reachable)"));
            }
            for s in &app.sway_scales {
                v.push(Line::from(Span::styled(s.clone(), Style::new().fg(TEAL))));
            }
            v
        }
        Field::ControlPort | Field::VideoPort => vec![p("Must match passoverd on the Mac."), d(""), d("Defaults: 7420 control, 7421 video.")],
    }
}

fn draw(fr: &mut Frame, app: &App) {
    let [top, body, status, keys] = Layout::vertical([Constraint::Length(1), Constraint::Min(10), Constraint::Length(3), Constraint::Length(1)]).areas(fr.area());

    let dirty = app.cfg != app.saved;
    fr.render_widget(
        Paragraph::new(Line::from(vec![
            Span::styled(" pass", Style::new().fg(PAPER).add_modifier(Modifier::BOLD)),
            Span::styled("/", Style::new().fg(AMBER).add_modifier(Modifier::BOLD)),
            Span::styled("over ", Style::new().fg(PAPER).add_modifier(Modifier::BOLD)),
            Span::styled(" setup ", Style::new().fg(Color::Black).bg(AMBER)),
            Span::styled(if dirty { "  ● unsaved" } else { "" }, Style::new().fg(AMBER)),
            Span::styled(format!("   {}", crate::config::dir().join("config.toml").display()), Style::new().fg(DIM)),
        ])),
        top,
    );

    let [form, side] = Layout::horizontal([Constraint::Percentage(55), Constraint::Percentage(45)]).areas(body);
    let block = |title: &'static str| Block::bordered().border_type(BorderType::Rounded).border_style(Style::new().fg(DIM)).title(Span::styled(title, Style::new().fg(PAPER)));

    let mut lines = vec![Line::raw("")];
    let mut cursor = None;
    for (i, f) in FIELDS.iter().enumerate() {
        let selected = i == app.sel;
        let (value, color) = match (&app.edit, selected) {
            (Some(buf), true) => (buf.clone(), AMBER),
            _ => app.display(*f),
        };
        let bg = if selected { SEL } else { Color::Reset };
        let marker = if selected { "▌" } else { " " };
        lines.push(Line::from(vec![
            Span::styled(marker, Style::new().fg(AMBER).bg(bg)),
            Span::styled(format!(" {:<13}", f.label()), Style::new().fg(if selected { PAPER } else { DIM }).bg(bg)),
            Span::styled(value.clone(), Style::new().fg(color).bg(bg)),
        ]));
        if selected && app.edit.is_some() {
            cursor = Some((form.x + 1 + 1 + 14 + value.chars().count() as u16, form.y + 1 + lines.len() as u16 - 1));
        }
        lines.push(Line::raw(""));
    }
    fr.render_widget(Paragraph::new(lines).block(block(" settings ")), form);
    fr.render_widget(Paragraph::new(help(app, FIELDS[app.sel])).wrap(Wrap { trim: false }).block(block(" help ")), side.inner_margin());
    if let Some(c) = cursor {
        fr.set_cursor_position(c);
    }

    fr.render_widget(
        Paragraph::new(Span::styled(app.status.0.clone(), Style::new().fg(app.status.1))).wrap(Wrap { trim: true }).block(block(" status ")),
        status,
    );
    let k = |key: &'static str, what: &'static str| [Span::styled(key, Style::new().fg(AMBER)), Span::styled(what, Style::new().fg(DIM))];
    let hints: Vec<Span> = if app.edit.is_some() {
        [k(" ⏎", " keep  "), k("esc", " cancel  "), k("^u", " clear")].concat()
    } else {
        [k(" ↑↓/jk", " move  "), k("⏎", " edit  "), k("t", " test  "), k("s", " save  "), k("r", " reveal token  "), k("q", " quit")].concat()
    };
    fr.render_widget(Paragraph::new(Line::from(hints)), keys);
}

trait InnerMargin {
    fn inner_margin(self) -> Rect;
}
impl InnerMargin for Rect {
    /// One column of air between the two panels.
    fn inner_margin(self) -> Rect {
        Rect { x: self.x + 1, width: self.width.saturating_sub(1), ..self }
    }
}

pub fn run(cfg: Config) -> std::io::Result<()> {
    let mut app = App {
        saved: cfg.clone(),
        cfg,
        sel: 0,
        edit: None,
        reveal: false,
        status: ("Edit a field with ⏎, press t to test the connection, s to save.".into(), DIM),
        quit_armed: false,
        sway_scales: sway_scales(),
        auto_scale: crate::config::sway_output_scale(),
    };
    let mut term = ratatui::init();
    let result = (|| loop {
        term.draw(|f| draw(f, &app))?;
        let Event::Key(key) = event::read()? else { continue };
        if key.kind != KeyEventKind::Press {
            continue;
        }
        let field = FIELDS[app.sel];
        if let Some(buf) = app.edit.as_mut() {
            match key.code {
                KeyCode::Esc => app.edit = None,
                KeyCode::Enter => {
                    let text = buf.clone();
                    match app.commit(field, &text) {
                        Ok(()) => {
                            app.edit = None;
                            app.status = (format!("{} updated. Press s to save.", field.label()), DIM);
                        }
                        Err(e) => app.status = (e, RED),
                    }
                }
                KeyCode::Backspace => {
                    buf.pop();
                }
                KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => buf.clear(),
                KeyCode::Char(c) => buf.push(c),
                _ => {}
            }
            continue;
        }
        let armed = std::mem::take(&mut app.quit_armed);
        match key.code {
            KeyCode::Char('q') | KeyCode::Esc => {
                if app.cfg == app.saved || armed {
                    return Ok(());
                }
                app.quit_armed = true;
                app.status = ("Unsaved changes. Press q again to discard, or s to save.".into(), AMBER);
            }
            KeyCode::Up | KeyCode::Char('k') => app.sel = (app.sel + FIELDS.len() - 1) % FIELDS.len(),
            KeyCode::Down | KeyCode::Char('j') | KeyCode::Tab => app.sel = (app.sel + 1) % FIELDS.len(),
            KeyCode::Enter => app.edit = Some(app.value(field)),
            KeyCode::Char('r') => app.reveal = !app.reveal,
            KeyCode::Char('t') => {
                app.status = ("Testing…".into(), DIM);
                term.draw(|f| draw(f, &app))?;
                app.status = test_connection(&app.cfg);
            }
            KeyCode::Char('s') => match crate::config::save(&app.cfg) {
                Ok(()) => {
                    app.saved = app.cfg.clone();
                    let launch = if app.cfg.host.is_empty() { String::new() } else { "  Now just run: passover".into() };
                    app.status = (format!("Saved.{launch}"), TEAL);
                }
                Err(e) => app.status = (format!("Could not save: {e}"), RED),
            },
            _ => {}
        }
    })();
    ratatui::restore();
    result
}
