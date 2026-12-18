use crate::{
    predict::Mode,
    reader::{MIB, Stats},
    steam,
};
use anyhow::Result;
use eframe::egui::*;
use std::{
    collections::VecDeque,
    process::Command,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::Duration,
};

mod library;
use library::Library;
pub type Reporter = mpsc::Sender<Event>;
pub enum Event {
    Code(qrcode::QrCode),
    SignedIn,
    Renew,
    Mounted(Vec<(u32, String)>, std::sync::Weak<crate::volume::Volume>),
    Sample(Stats, Duration),
    Done(Result<()>),
}
pub struct Control {
    pub events: Reporter,
    pub stop: Arc<AtomicBool>,
    pub cap: usize,
    pub sign_in: bool,
    pub mode: Mode,
}
const ICON: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/icon.rgba"));
const INK: Color32 = Color32::from_rgb(10, 17, 29);
const PANEL: Color32 = Color32::from_rgb(18, 30, 48);
const LINE: Color32 = Color32::from_rgb(39, 57, 79);
const FADE: Color32 = Color32::from_rgb(156, 177, 200);
const CYAN: Color32 = Color32::from_rgb(97, 222, 239);
const MINT: Color32 = Color32::from_rgb(115, 235, 184);
const WARN: Color32 = Color32::from_rgb(255, 172, 140);
fn card() -> Frame {
    Frame::new()
        .fill(PANEL)
        .stroke((1., LINE))
        .corner_radius(12)
        .inner_margin(18)
}
fn title(s: impl Into<String>, size: f32) -> RichText {
    RichText::new(s).font(FontId::new(size, FontFamily::Name("title".into())))
}
fn hint(s: impl Into<String>) -> RichText {
    RichText::new(s).size(13.).color(FADE)
}

pub fn run() -> Result<()> {
    let viewport = ViewportBuilder::default()
        .with_inner_size([956., 684.])
        .with_min_inner_size([895., 660.])
        .with_icon(IconData {
            rgba: ICON.to_vec(),
            width: 256,
            height: 256,
        });
    eframe::run_native(
        "SteamFS",
        eframe::NativeOptions {
            viewport,
            ..Default::default()
        },
        Box::new(|cc| Ok(Box::new(Desktop::new(&cc.egui_ctx)))),
    )
    .map_err(|e| anyhow::anyhow!("{e}"))
}

#[derive(PartialEq, Eq, Clone, Copy)]
enum Phase {
    Idle,
    Signing,
    Mounting,
    Mounted,
    Stopping,
}
struct Desktop {
    logo: TextureHandle,
    qr: Option<TextureHandle>,
    phase: Phase,
    rx: Option<mpsc::Receiver<Event>>,
    stop: Arc<AtomicBool>,
    saved: bool,
    renew: bool,
    drive: char,
    cap: usize,
    mode: Mode,
    stats: Stats,
    uptime: Duration,
    speed: VecDeque<f32>,
    driver: bool,
    about: bool,
    games: usize,
    library: Library,
    error: String,
    confirm: bool,
    quit: bool,
    forget: bool,
}
impl Desktop {
    fn new(ctx: &Context) -> Self {
        ctx.set_theme(Theme::Dark);
        let mut fonts = FontDefinitions::default();
        if let Some(dir) = std::env::var_os("WINDIR") {
            let path = std::path::PathBuf::from(dir).join("Fonts");
            for (file, name, family) in [
                ("segoeui.ttf", "ui", FontFamily::Proportional),
                ("seguisb.ttf", "bold", FontFamily::Name("title".into())),
            ] {
                if let Ok(data) = std::fs::read(path.join(file)) {
                    fonts
                        .font_data
                        .insert(name.into(), FontData::from_owned(data).into());
                    fonts
                        .families
                        .entry(family)
                        .or_default()
                        .insert(0, name.into());
                }
            }
        }
        let body = fonts.families[&FontFamily::Proportional].clone();
        fonts
            .families
            .entry(FontFamily::Name("title".into()))
            .or_insert(body);
        ctx.set_fonts(fonts);
        let mut visuals = Visuals::dark();
        visuals.override_text_color = Some(Color32::from_rgb(234, 243, 255));
        visuals.window_fill = PANEL;
        visuals.panel_fill = INK;
        visuals.widgets.inactive.bg_fill = LINE;
        visuals.widgets.inactive.weak_bg_fill = LINE;
        visuals.widgets.hovered.weak_bg_fill = Color32::from_rgb(53, 78, 109);
        visuals.hyperlink_color = CYAN;
        visuals.widgets.inactive.corner_radius = CornerRadius::same(7);
        visuals.widgets.hovered.corner_radius = CornerRadius::same(7);
        visuals.widgets.active.corner_radius = CornerRadius::same(7);
        visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0_f32, LINE);
        visuals.selection.bg_fill = Color32::from_rgb(27, 85, 110);
        ctx.set_visuals(visuals);
        ctx.style_mut(|style| {
            style.spacing.item_spacing = vec2(9., 7.);
            style.spacing.button_padding = vec2(12., 8.);
            style
                .text_styles
                .insert(TextStyle::Body, FontId::proportional(15.));
            style
                .text_styles
                .insert(TextStyle::Button, FontId::proportional(15.));
        });
        let logo = ctx.load_texture(
            "SteamFS",
            ColorImage::from_rgba_unmultiplied([256, 256], ICON),
            Default::default(),
        );
        Self {
            logo,
            qr: None,
            phase: Phase::Idle,
            rx: None,
            stop: Default::default(),
            saved: steam::session_path().is_ok_and(|p| p.is_file()),
            renew: false,
            drive: 'S',
            cap: 8192,
            mode: Mode::NextChunk,
            stats: Stats::default(),
            uptime: Duration::ZERO,
            speed: VecDeque::new(),
            driver: crate::driver::installed().is_some(),
            about: false,
            games: 0,
            library: Library::default(),
            error: String::new(),
            confirm: false,
            quit: false,
            forget: false,
        }
    }
    fn start(&mut self) {
        if self.phase != Phase::Idle {
            return;
        }
        let sign_in = !self.saved || self.renew;
        self.phase = if sign_in {
            Phase::Signing
        } else {
            Phase::Mounting
        };
        self.error.clear();
        self.qr = None;
        let (events, rx) = mpsc::channel();
        self.rx = Some(rx);
        self.stop = Arc::default();
        let control = Control {
            events: events.clone(),
            stop: self.stop.clone(),
            cap: self.cap,
            sign_in,
            mode: self.mode,
        };
        let args = vec!["library".into(), format!("{}:", self.drive)];
        self.stats = Stats::default();
        self.speed.clear();
        self.uptime = Duration::ZERO;
        self.games = 0;
        std::thread::spawn(move || {
            let result = crate::run(args, Some(control));
            let _ = events.send(Event::Done(result));
        });
    }
    fn cancel(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        self.qr = None;
        self.phase = Phase::Stopping;
        self.confirm = false;
    }
    fn poll(&mut self, ctx: &Context) {
        while let Some(rx) = &self.rx {
            match rx.try_recv() {
                Ok(Event::Renew) => self.renew = true,
                Ok(Event::SignedIn) => {
                    self.qr = None;
                    self.saved = true;
                    self.renew = false;
                    if self.phase != Phase::Stopping {
                        self.phase = Phase::Mounting;
                    }
                }
                Ok(Event::Mounted(games, view)) => {
                    self.games = games.len();
                    self.library = Library::new(self.drive, games, view);
                    if self.phase != Phase::Stopping {
                        self.phase = Phase::Mounted;
                    }
                }
                Ok(Event::Sample(s, t)) => {
                    let delta = t.saturating_sub(self.uptime).as_secs_f32();
                    if delta > 0.1 {
                        self.speed.push_back(
                            s.wire.saturating_sub(self.stats.wire) as f32 / MIB as f32 / delta,
                        );
                        if self.speed.len() > 60 {
                            self.speed.pop_front();
                        }
                    }
                    self.stats = s;
                    self.uptime = t;
                }
                Ok(Event::Code(code)) => {
                    if self.phase != Phase::Signing {
                        continue;
                    }
                    let width = code.width() + 8;
                    let mut pixels = vec![Color32::WHITE; width * width];
                    for (i, c) in code.to_colors().iter().enumerate() {
                        if *c == qrcode::Color::Dark {
                            pixels[(i / code.width() + 4) * width + i % code.width() + 4] =
                                Color32::BLACK;
                        }
                    }
                    self.qr = Some(ctx.load_texture(
                        "Steam Guard",
                        ColorImage {
                            size: [width, width],
                            pixels,
                        },
                        TextureOptions::NEAREST,
                    ));
                }
                Err(mpsc::TryRecvError::Empty) => break,
                result => {
                    match result {
                        Ok(Event::Done(Err(e))) => self.error = e.to_string(),
                        Err(_) => {
                            self.error =
                                "Background worker stopped. Check the drive before retrying.".into()
                        }
                        _ => {}
                    }
                    self.phase = Phase::Idle;
                    self.qr = None;
                    self.rx = None;
                    self.confirm = false;
                    self.saved = steam::session_path().is_ok_and(|p| p.is_file());
                    self.stats = Stats::default();
                    self.speed.clear();
                    self.games = 0;
                    self.library = Library::default();
                    self.uptime = Duration::ZERO;
                    if self.quit {
                        ctx.send_viewport_cmd(ViewportCommand::Close);
                    }
                }
            }
        }
    }
    fn controls(&mut self, ui: &mut Ui) {
        ui.set_width(242.);
        ui.label(title("Steam account", 18.));
        let idle = self.phase == Phase::Idle;
        ui.add_enabled_ui(idle, |ui| {
            if self.saved {
                ui.horizontal(|ui|{
                    ui.label(hint(if self.phase==Phase::Mounted{"Signed in to Steam"}else{"Saved login"}));
                    if ui.button("Forget").clicked(){self.forget=true;}
                });
                ui.checkbox(&mut self.renew,"Sign in again on mount");
            }else{
                ui.label(hint("Sign in with Steam Guard to mount your library. Your login will be saved on this PC."));
            }
            ui.add_space(5.);
            ui.separator();
            ui.add_space(4.);
            ui.label(title("Virtual drive", 18.));
            ui.label(hint("Drive letter"));
            ComboBox::from_id_salt("drive")
                .width(242.)
                .selected_text(format!("{}:\\", self.drive))
                .show_ui(ui, |ui| {
                    for c in 'D'..='Z' {
                        ui.selectable_value(&mut self.drive, c, format!("{c}:\\"));
                    }
                });
            ui.label(hint("Adaptive RAM limit"));
            ComboBox::from_id_salt("ram")
                .width(242.)
                .selected_text(memory(self.cap))
                .show_ui(ui, |ui| {
                    for size in [32, 128, 256, 512, 1024, 2048, 4096, 8192] {
                        ui.selectable_value(&mut self.cap, size, memory(size));
                    }
                });
            ui.label(hint("Read prediction"));
            ComboBox::from_id_salt("mode")
                .width(242.)
                .selected_text(label(self.mode))
                .show_ui(ui, |ui| {
                    for mode in [
                        Mode::NextChunk,
                        Mode::MultiStream,
                        Mode::Adaptive,
                        Mode::Demand,
                        Mode::Scan,
                        Mode::Leap,
                        Mode::Tap,
                        Mode::Juice,
                        Mode::Fixed,
                    ] {
                        ui.selectable_value(&mut self.mode, mode, label(mode));
                    }
                });
        });
        ui.add_space(7.);
        let action = match self.phase {
            Phase::Idle if !self.saved || self.renew => "Sign in & mount",
            Phase::Idle => "Mount library",
            Phase::Mounted => "Unmount drive",
            Phase::Stopping => "Stopping…",
            _ => "Cancel",
        };
        if ui
            .add_enabled(
                self.phase != Phase::Stopping && !self.library.busy() && (self.driver || !idle),
                Button::new(title(action, 16.).color(INK))
                    .fill(if self.phase == Phase::Mounted {
                        WARN
                    } else {
                        CYAN
                    })
                    .min_size(vec2(242., 39.))
                    .corner_radius(8),
            )
            .clicked()
        {
            match self.phase {
                Phase::Idle => self.start(),
                Phase::Mounted => self.confirm = true,
                _ => self.cancel(),
            }
        }
        if ui
            .add_enabled(
                self.phase == Phase::Mounted,
                Button::new("Open in Explorer").min_size(vec2(242., 35.)),
            )
            .clicked()
            && Command::new("explorer.exe")
                .arg(format!("{}:\\", self.drive))
                .spawn()
                .is_err()
        {
            self.error = "Could not open Explorer.".into()
        }
    }
    fn graph(&self, ui: &mut Ui) {
        let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 112.), Sense::hover());
        let p = ui.painter();
        for row in 0..=3 {
            let y = rect.top() + row as f32 * rect.height() / 3.;
            p.line_segment([pos2(rect.left(), y), pos2(rect.right(), y)], (1., LINE));
        }
        let peak = self.speed.iter().copied().fold(4f32, f32::max);
        for (i, &sample) in self.speed.iter().rev().enumerate() {
            let w = rect.width() / 60.;
            let x = rect.right() - (i + 1) as f32 * w;
            let height = (rect.height() * sample / peak).max(2.);
            p.rect_filled(
                Rect::from_min_size(pos2(x, rect.bottom() - height), vec2(w - 2., height)),
                2.,
                CYAN,
            );
        }
        if self.speed.is_empty() {
            p.text(
                rect.center(),
                Align2::CENTER_CENTER,
                "Waiting for drive activity",
                FontId::proportional(14.),
                FADE,
            );
        }
    }
    fn dashboard(&self, ui: &mut Ui) {
        let s = self.stats;
        card().show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.label(title("Download activity", 18.));
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.label(hint("Last 60 seconds"));
                });
            });
            ui.horizontal(|ui| {
                ui.label(
                    title(format!("{:.1}", self.speed.back().unwrap_or(&0.)), 36.)
                        .color(CYAN)
                        .strong(),
                );
                ui.label(hint("MiB/s"));
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.label(hint(format!(
                        "{:.2} GiB received",
                        s.wire as f64 / 1073741824.
                    )));
                });
            });
            self.graph(ui);
        });
        ui.add_space(3.);
        card().show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.label(title("RAM window", 18.));
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.label(format!(
                        "{} / {} MiB",
                        s.bytes / MIB,
                        if s.limit == 0 {
                            self.cap
                        } else {
                            s.limit / MIB
                        }
                    ));
                });
            });
            ui.add(
                ProgressBar::new(s.bytes as f32 / s.limit.max(1) as f32)
                    .fill(MINT)
                    .desired_height(7.),
            );
            ui.add_space(5.);
            ui.label(title("Session", 18.));
            Grid::new("counts")
                .num_columns(4)
                .min_col_width(68.)
                .spacing(vec2(35., 12.))
                .show(ui, |ui| {
                    for (a, b, c, d) in [
                        (
                            "Library",
                            format!("{} games", self.games),
                            "In flight",
                            s.active.to_string(),
                        ),
                        (
                            "RAM hits",
                            s.hits.to_string(),
                            "New reads",
                            s.misses.to_string(),
                        ),
                        (
                            "Prefetch used",
                            format!("{} / {}", s.used, s.issued),
                            "Ready early",
                            s.ready.to_string(),
                        ),
                        (
                            "Network",
                            format!("{} ms", s.network),
                            "Decode",
                            format!("{} ms", s.decode),
                        ),
                        (
                            "Read errors",
                            s.errors.to_string(),
                            "Uptime",
                            format!(
                                "{}m {:02}s",
                                self.uptime.as_secs() / 60,
                                self.uptime.as_secs() % 60
                            ),
                        ),
                    ] {
                        ui.label(hint(a));
                        ui.label(title(b, 15.));
                        ui.label(hint(c));
                        ui.label(title(d, 15.));
                        ui.end_row();
                    }
                });
        });
    }
}
fn memory(mib: usize) -> String {
    if mib >= 1024 {
        format!("{} GiB", mib / 1024)
    } else {
        format!("{mib} MiB")
    }
}
fn label(m: Mode) -> &'static str {
    match m {
        Mode::Demand => "On demand only",
        Mode::NextChunk => "Next chunk",
        Mode::MultiStream => "Multiple streams",
        Mode::Adaptive => "Adaptive",
        Mode::Scan => "Scan",
        Mode::Leap => "Majority stride",
        Mode::Tap => "Parallel streams",
        Mode::Juice => "Dual stream",
        Mode::Fixed => "Fixed depth",
    }
}
impl eframe::App for Desktop {
    fn update(&mut self, ctx: &Context, _: &mut eframe::Frame) {
        self.draw(ctx)
    }
}
impl Desktop {
    fn draw(&mut self, ctx: &Context) {
        self.poll(ctx);
        self.library.poll();
        if self.phase != Phase::Idle {
            ctx.request_repaint_after(Duration::from_millis(if self.phase == Phase::Mounted {
                500
            } else {
                150
            }));
            if ctx.input(|i| i.viewport().close_requested()) {
                ctx.send_viewport_cmd(ViewportCommand::CancelClose);
                if self.library.busy() {
                    self.error =
                        "Close the game or wait for the pending operation before exiting.".into();
                } else if self.phase == Phase::Mounted {
                    self.quit = true;
                    self.confirm = true
                } else {
                    self.quit = true;
                    self.cancel()
                }
            }
        }
        CentralPanel::default()
            .frame(Frame::new().fill(INK).inner_margin(22))
            .show(ctx, |ui| {
                ScrollArea::vertical().show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.image((self.logo.id(), vec2(48., 48.)));
                        ui.label(title("SteamFS", 27.).color(Color32::WHITE));
                        ui.label(
                            RichText::new("   PREVIEW   ")
                                .size(11.)
                                .color(CYAN)
                                .background_color(LINE),
                        );
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if ui.button("About").clicked() {
                                self.about = true;
                            }
                            let status = match self.phase {
                                Phase::Idle => "Not mounted",
                                Phase::Signing => "Signing in…",
                                Phase::Mounting => "Connecting…",
                                Phase::Mounted => "Mounted",
                                Phase::Stopping => "Stopping…",
                            };
                            let tone = if self.phase == Phase::Mounted {
                                MINT
                            } else {
                                FADE
                            };
                            Frame::new()
                                .fill(PANEL)
                                .corner_radius(16)
                                .inner_margin(Margin::symmetric(13, 6))
                                .show(ui, |ui| {
                                    ui.colored_label(tone, format!("{}:    {status}", self.drive));
                                    let (dot, _) =
                                        ui.allocate_exact_size(vec2(9., 9.), Sense::hover());
                                    ui.painter().circle_filled(dot.center(), 4., tone);
                                });
                            if !matches!(self.phase, Phase::Idle | Phase::Mounted) {
                                ui.spinner();
                            }
                        });
                    });
                    if self.phase == Phase::Mounted {
                        ui.horizontal(|ui| {
                            ui.selectable_value(&mut self.library.visible, false, "Activity");
                            ui.selectable_value(
                                &mut self.library.visible,
                                true,
                                format!("Library  ·  {}", self.games),
                            );
                            if self.library.busy() {
                                ui.label(hint(self.library.status()));
                            }
                        });
                    }
                    ui.add_space(8.);
                    if !self.driver {
                        Frame::new()
                            .fill(Color32::from_rgb(59, 42, 38))
                            .corner_radius(9)
                            .inner_margin(12)
                            .show(ui, |ui| {
                                ui.horizontal_wrapped(|ui| {
                                    ui.colored_label(WARN, "WinFsp is required to mount a drive.");
                                    ui.hyperlink_to("Download WinFsp", "https://winfsp.dev/rel/");
                                    if ui.button("Check again").clicked() {
                                        self.driver = crate::driver::installed().is_some();
                                    }
                                });
                            });
                    }
                    if !self.error.is_empty() {
                        ui.horizontal_wrapped(|ui| {
                            ui.colored_label(WARN, &self.error);
                            if ui.small_button("Dismiss").clicked() {
                                self.error.clear();
                            }
                        });
                    }
                    ui.horizontal_top(|ui| {
                        ui.vertical(|ui| {
                            ui.set_width(280.);
                            card().show(ui, |ui| self.controls(ui));
                        });
                        ui.add_space(4.);
                        ui.vertical(|ui| {
                            if self.phase == Phase::Mounted && self.library.visible {
                                self.library.show(ui);
                            } else {
                                self.dashboard(ui)
                            }
                        });
                    });
                });
            });
        if self.about {
            Modal::new(Id::new("about")).show(ctx, |ui| {
                ui.set_width(378.);
                ui.label(title(concat!("SteamFS  ", env!("CARGO_PKG_VERSION")), 22.));
                ui.label("Work in progress. Back up important saves before testing.");
                ui.hyperlink_to(
                    "Documentation and source",
                    "https://github.com/Dycool/SteamFS",
                );
                ui.separator();
                ui.hyperlink_to(
                    "WinFsp - Windows File System Proxy, Copyright (C) Bill Zissimopoulos",
                    "https://github.com/winfsp/winfsp",
                );
                if ui.button("Close").clicked() {
                    self.about = false;
                }
            });
        }
        if self.phase == Phase::Signing {
            Modal::new(Id::new("login")).show(ctx, |ui| {
                ui.set_width(318.);
                ui.vertical_centered(|ui| {
                    ui.heading("Sign in to Steam");
                    ui.label("Scan with Steam Guard and approve SteamFS.");
                    if let Some(qr) = &self.qr {
                        let size = qr.size()[0] as f32;
                        let points = size * (280. * ctx.pixels_per_point() / size).floor()
                            / ctx.pixels_per_point();
                        ui.image((qr.id(), vec2(points, points)));
                    } else {
                        ui.spinner();
                    }
                    ui.label(hint(
                        "This Windows account will remember your sign-in. Keep this code private.",
                    ));
                    if ui.button("Cancel").clicked() {
                        self.cancel();
                    }
                });
            });
        }
        if self.confirm || self.forget {
            Modal::new(Id::new("confirm")).show(ctx, |ui| {
                ui.set_width(320.);
                ui.heading(if self.forget {
                    "Forget saved login?"
                } else {
                    "Unmount this drive?"
                });
                ui.label(if self.forget {
                    "This removes the local SteamFS sign-in. Your game writes stay on disk."
                } else {
                    "Close games and files on the drive first. Unmounting clears the RAM window."
                });
                ui.horizontal(|ui| {
                    if ui.button("Cancel").clicked() {
                        self.forget = false;
                        self.quit = false;
                        self.confirm = false;
                    }
                    if ui
                        .button(if self.forget {
                            "Forget login"
                        } else {
                            "Unmount"
                        })
                        .clicked()
                    {
                        if self.forget {
                            self.forget = false;
                            match crate::run(vec!["logout".into()], None) {
                                Ok(()) => {
                                    self.saved = false;
                                    self.renew = false;
                                }
                                Err(e) => self.error = e.to_string(),
                            }
                        } else {
                            self.cancel()
                        }
                    }
                });
            });
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn renew_login_without_fallback() {
        let ctx = Context::default();
        let mut d = Desktop::new(&ctx);
        let (tx, rx) = mpsc::channel();
        d.rx = Some(rx);
        d.saved = true;
        d.phase = Phase::Mounting;
        tx.send(Event::Renew).unwrap();
        tx.send(Event::Done(Err(anyhow::anyhow!("login rejected"))))
            .unwrap();
        d.poll(&ctx);
        assert!(d.renew && d.phase == Phase::Idle && d.rx.is_none());
        let (tx, rx) = mpsc::channel();
        d.rx = Some(rx);
        d.phase = Phase::Signing;
        tx.send(Event::SignedIn).unwrap();
        d.poll(&ctx);
        assert!(!d.renew && d.phase == Phase::Mounting && d.saved);
    }
    #[test]
    fn dashboard_fits_window() {
        let ctx = Context::default();
        let mut desktop = Desktop::new(&ctx);
        for (driver, saved) in [(true, true), (true, false), (false, true)] {
            desktop.driver = driver;
            desktop.saved = saved;
            for _ in 0..3 {
                let input = RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(956., 684.))),
                    ..Default::default()
                };
                let output = ctx.run(input, |ctx| desktop.draw(ctx));
                let mut labels = std::collections::BTreeMap::new();
                for shape in output.shapes {
                    if let Shape::Text(t) = shape.shape {
                        labels.insert(t.galley.text().to_owned(), t.visual_bounding_rect());
                    }
                }
                assert_eq!(labels.contains_key("Download WinFsp"), !driver);
                if let (Some(mount), Some(header), Some(chart)) = (
                    labels.get(if saved {
                        "Mount library"
                    } else {
                        "Sign in & mount"
                    }),
                    labels.get("Steam account"),
                    labels.get("Download activity"),
                ) {
                    assert!(mount.top() > header.bottom() + 200. && mount.right() < chart.left());
                    assert!(chart.right() < 956.);
                    if driver {
                        assert!(labels.get("Open in Explorer").unwrap().bottom() < 684.);
                    }
                } else {
                    panic!("dashboard controls unavailable");
                }
            }
        }
    }
}
