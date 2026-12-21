use crate::{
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
mod tray;
use library::Library;
use tray::{Action, Tray};
pub type Reporter = mpsc::Sender<Event>;
pub enum Event {
    Code(qrcode::QrCode),
    Authenticated(Box<crate::Connection>),
    Renew,
    ClosingSteam,
    UnmountBlocked(String),
    SessionEnded(steam::SessionEnd),
    Preparing(usize, usize),
    Mounted(Vec<(u32, String)>, std::sync::Weak<crate::volume::Volume>),
    Sample(Stats, Duration),
    Done(Result<()>),
}
pub struct Control {
    pub events: Reporter,
    pub stop: Arc<AtomicBool>,
    pub cap: usize,
    pub all_games: bool,
    pub transfers: usize,
    pub priorities: crate::reader::Priorities,
    pub connection: Option<crate::Connection>,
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

pub fn run(quiet: bool) -> Result<()> {
    let Some(instance) = tray::Instance::acquire(&steam::home()?, quiet)? else {
        return Ok(());
    };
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
        Box::new(move |cc| {
            let mut app = Desktop::new(&cc.egui_ctx);
            tray::load_settings(&mut app);
            match Tray::new(&cc.egui_ctx, instance) {
                Ok(tray) => {
                    app.hidden = quiet && tray.enabled();
                    app.tray = Some(tray);
                    app.initial_hide = quiet;
                    if quiet
                        && app.saved
                        && app.driver
                        && let Some((drive, all, cap, slots)) = tray::resume()
                    {
                        app.drive = drive;
                        app.all_games = all;
                        app.cap = cap.min(app.max_cap);
                        app.transfers = slots;
                        app.start(false);
                    }
                }
                Err(e) => app.error = format!("Tray unavailable. Keep this window open. {e}"),
            }
            if app.saved && app.phase == Phase::Idle {
                app.start(true);
            }
            Ok(Box::new(app))
        }),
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
    tray: Option<Tray>,
    hidden: bool,
    initial_hide: bool,
    exiting: bool,
    logo: TextureHandle,
    qr: Option<TextureHandle>,
    phase: Phase,
    rx: Option<mpsc::Receiver<Event>>,
    stop: Arc<AtomicBool>,
    saved: bool,
    profile: steam::account::Account,
    avatar: Option<TextureHandle>,
    checked: std::time::Instant,
    switched: bool,
    resuming: bool,
    renew: bool,
    connection: Option<crate::Connection>,
    drive: char,
    cap: usize,
    all_games: bool,
    transfers: usize,
    max_cap: usize,
    settings: bool,
    priorities: crate::reader::Priorities,
    stats: Stats,
    uptime: Duration,
    speed: VecDeque<f32>,
    driver: bool,
    games: usize,
    preparing: String,
    library: Library,
    error: String,
    confirm: bool,
    quit: bool,
    forget: bool,
}
fn avatar(ctx: &Context, profile: &steam::account::Account) -> Option<TextureHandle> {
    let path = profile.avatar.as_ref()?;
    if path.metadata().ok()?.len() > 4 * 1024 * 1024 {
        return None;
    }
    let mut reader = image::ImageReader::open(path)
        .ok()?
        .with_guessed_format()
        .ok()?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(1024);
    limits.max_image_height = Some(1024);
    reader.limits(limits);
    let image = reader.decode().ok()?.thumbnail(80, 80).to_rgba8();
    Some(ctx.load_texture(
        "Steam avatar",
        ColorImage::from_rgba_unmultiplied(
            [image.width() as usize, image.height() as usize],
            image.as_raw(),
        ),
        TextureOptions::LINEAR,
    ))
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
        ctx.global_style_mut(|style| {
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
        let max_cap = crate::reader::ram_limit();
        let profile = steam::account::current();
        Self {
            logo,
            tray: None,
            hidden: false,
            initial_hide: false,
            exiting: false,
            qr: None,
            phase: Phase::Idle,
            rx: None,
            stop: Default::default(),
            saved: profile.saved(),
            avatar: avatar(ctx, &profile),
            profile,
            checked: std::time::Instant::now(),
            switched: false,
            resuming: false,
            renew: false,
            connection: None,
            drive: available_drives()
                .into_iter()
                .min_by_key(|c| (*c != 'S', *c))
                .unwrap_or('S'),
            all_games: false,
            transfers: 32,
            settings: false,
            priorities: Default::default(),
            cap: max_cap.min(8192),
            max_cap,
            stats: Stats::default(),
            uptime: Duration::ZERO,
            speed: VecDeque::new(),
            driver: crate::driver::installed().is_some(),
            games: 0,
            preparing: String::new(),
            library: Library::default(),
            error: String::new(),
            confirm: false,
            quit: false,
            forget: false,
        }
    }
    fn start(&mut self, sign_in: bool) {
        if self.phase != Phase::Idle || (!sign_in && (!self.saved || self.renew || !self.driver)) {
            return;
        }
        self.resuming = sign_in && self.saved && !self.renew;
        self.forget = false;
        self.phase = if sign_in {
            self.connection = None;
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
            all_games: self.all_games,
            transfers: self.transfers,
            priorities: self.priorities,
            connection: self.connection.take(),
        };
        let args = if self.resuming {
            vec!["resume".into()]
        } else if sign_in {
            vec!["login".into()]
        } else {
            vec!["library".into(), format!("{}:", self.drive)]
        };
        self.stats = Stats::default();
        self.speed.clear();
        self.uptime = Duration::ZERO;
        self.preparing.clear();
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
                Ok(Event::ClosingSteam) => self.preparing = "Waiting for Steam to exit…".into(),
                Ok(Event::UnmountBlocked(reason)) => {
                    self.phase = Phase::Mounted;
                    self.quit = false;
                    self.confirm = false;
                    self.preparing.clear();
                    self.error = reason;
                    self.show(ctx);
                }
                Ok(Event::Renew) => self.renew = true,
                Ok(Event::SessionEnded(reason)) => {
                    self.renew = reason == steam::SessionEnd::SignedOut;
                    self.error = format!(
                        "{} Close any running game so the drive can detach.",
                        reason.message()
                    );
                    self.phase = Phase::Stopping;
                    if self.confirm {
                        self.quit = false;
                        self.confirm = false;
                    }
                    self.show(ctx);
                }
                Ok(Event::Authenticated(conn)) => {
                    self.connection = Some(*conn);
                    self.qr = None;
                    self.saved = true;
                    self.renew = false;
                }
                Ok(Event::Preparing(done, total)) => {
                    self.preparing = format!("Preparing {done}/{total}")
                }
                Ok(Event::Mounted(games, view)) => {
                    self.preparing.clear();
                    self.games = games.len();
                    self.library = Library::new(self.drive, games, view);
                    if self.phase != Phase::Stopping {
                        self.phase = Phase::Mounted;
                        if self.tray.is_some()
                            && let Err(e) = tray::remember_mount(Some(self))
                        {
                            self.error = format!("Cannot save startup drive: {e}");
                        }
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
                        ColorImage::new([width, width], pixels),
                        TextureOptions::NEAREST,
                    ));
                }
                Err(mpsc::TryRecvError::Empty) => break,
                result => {
                    match result {
                        Ok(Event::Done(Err(e))) => {
                            self.error = e.to_string();
                            self.show(ctx);
                        }
                        Err(_) => {
                            self.error =
                                "Background worker stopped. Check the drive before retrying.".into()
                        }
                        _ => {}
                    }
                    if self.tray.is_some() && matches!(self.phase, Phase::Mounted | Phase::Stopping)
                    {
                        let _ = tray::remember_mount(None);
                    }
                    self.phase = Phase::Idle;
                    self.qr = None;
                    self.rx = None;
                    self.confirm = false;
                    self.saved = self.profile.saved();
                    self.resuming = false;
                    self.stats = Stats::default();
                    self.speed.clear();
                    self.games = 0;
                    self.library = Library::default();
                    self.uptime = Duration::ZERO;
                    if self.quit {
                        self.finish(ctx);
                    }
                }
            }
        }
    }
    fn controls(&mut self, ui: &mut Ui) {
        ui.set_width(242.);
        if self.profile.display.is_empty() {
            ui.label(title("Steam account", 18.));
        } else {
            ui.horizontal(|ui| {
                if let Some(texture) = &self.avatar {
                    ui.add(Image::new((texture.id(), vec2(34., 34.))).corner_radius(17));
                }
                ui.add(Label::new(title(&self.profile.display, 18.)).truncate());
            });
        }
        let idle = self.phase == Phase::Idle;
        let free = available_drives();
        if idle
            && !free.contains(&self.drive)
            && let Some(&next) = free.first()
        {
            self.drive = next;
        }
        ui.add_enabled_ui(idle, |ui| {
            ui.label(hint(if self.switched {
                "Unmount to switch Steam accounts"
            } else if self.resuming {
                "Connecting to Steam…"
            } else if self.renew {
                "Sign in again to continue"
            } else if self.phase == Phase::Mounted || self.connection.is_some() {
                "Connected to Steam"
            } else if self.saved {
                "Login saved on this PC"
            } else {
                "Sign in with Steam Guard first"
            }));
            ui.horizontal(|ui| {
                if ui
                    .button(if self.saved && !self.renew {
                        "Reconnect"
                    } else if self.saved {
                        "Sign in again"
                    } else {
                        "Sign in with Steam"
                    })
                    .clicked()
                {
                    self.start(true)
                }
                if self.saved && ui.button("Forget").clicked() {
                    self.forget = true;
                }
            });
            ui.add_space(5.);
            ui.separator();
            ui.add_space(4.);
            ui.label(title("Virtual drive", 18.));
            ui.horizontal(|ui|{
                ui.selectable_value(&mut self.all_games,false,"Not installed").on_hover_text("Only games not installed on another Steam drive");
                if ui.selectable_value(&mut self.all_games,true,"All games").on_hover_text("SteamFS restarts Steam when needed. Selecting this disables Start with Windows.").changed() && let Some(t)=&self.tray && t.startup.is_checked(){
                    t.startup.set_checked(false);
                    if let Err(e)=t.setting(Action::Startup){self.all_games=false;self.error=e.to_string();}
                }
            });
            if idle && self.all_games { ui.label(hint("Close games first. Steam may restart.")); }
            ui.label(hint(format!("{}:   ·   {}   ·   {} transfers",self.drive,memory(self.cap),self.transfers)));
        });
        if let Some((bytes, ready, total)) = self.library.usage() {
            ui.label(hint("Library size"));
            ui.label(title(format!("{:.2} GiB", bytes as f64 / 1073741824.), 18.));
            ui.label(hint(if ready == total {
                "Indexed all folders".into()
            } else {
                format!("{ready} of {total} indexed · estimated")
            }));
        }
        ui.add_space(7.);
        let action = match self.phase {
            Phase::Idle => "Mount library",
            Phase::Mounted => "Unmount drive",
            Phase::Stopping => "Stopping…",
            _ => "Cancel",
        };
        if ui
            .add_enabled(
                self.phase != Phase::Stopping
                    && !self.library.busy()
                    && (!idle || !free.is_empty() && self.driver && self.saved && !self.renew),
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
                Phase::Idle => self.start(false),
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
        {
            self.open_drive()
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
    fn settings_panel(&mut self, ui: &mut Ui) {
        let before = (self.drive, self.cap, self.transfers, self.priorities);
        card().show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(title("Windows", 18.));
            if let Some(t) = &self.tray {
                let mut startup = t.startup.is_checked();
                if ui
                    .add_enabled(
                        !self.all_games,
                        Checkbox::new(&mut startup, "Start with Windows"),
                    )
                    .changed()
                {
                    t.startup.set_checked(startup);
                    if let Err(e) = t.setting(Action::Startup) {
                        self.error = e.to_string();
                    }
                }
                let mut close = t.close_to_tray.get();
                if ui.checkbox(&mut close, "Close to tray").changed() {
                    t.close_to_tray.set(close);
                    if let Err(e) = t.setting(Action::CloseToTray) {
                        self.error = e.to_string();
                    }
                }
                ui.label(hint(if t.close_to_tray.get() {
                    "Minimize to the taskbar. Close to hide SteamFS in the tray."
                } else {
                    "Minimize to the taskbar. Close to quit SteamFS."
                }));
                ui.label(hint(if self.all_games {
                    "Start with Windows is unavailable in All games mode."
                } else {
                    "At sign-in, restore the drive if it was mounted at shutdown."
                }));
            } else {
                ui.label(hint("Tray unavailable"));
            }
        });
        card().show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(title("Drive and transfers", 18.));
            if self.phase != Phase::Idle {
                ui.label(hint("Unmount to change these settings."));
            }
            ui.add_enabled_ui(self.phase == Phase::Idle, |ui| {
                ui.label(hint("Drive letter"));
                ComboBox::from_id_salt("drive")
                    .width(242.)
                    .selected_text(
                        if self.phase == Phase::Idle && available_drives().is_empty() {
                            "No free letters".to_owned()
                        } else {
                            format!("{}:\\", self.drive)
                        },
                    )
                    .show_ui(ui, |ui| {
                        for c in available_drives() {
                            ui.selectable_value(&mut self.drive, c, format!("{c}:\\"));
                        }
                    });
                ui.label(hint("Adaptive RAM limit (max 50%)"));
                ComboBox::from_id_salt("ram")
                    .width(242.)
                    .selected_text(memory(self.cap))
                    .show_ui(ui, |ui| {
                        for size in ram_choices(self.max_cap) {
                            ui.selectable_value(&mut self.cap, size, memory(size));
                        }
                    });

                ui.label(hint("Simultaneous chunk transfers"));
                ui.horizontal(|ui| {
                    ui.spacing_mut().slider_width = 242.;
                    let mut slider = self.transfers.min(64);
                    if ui
                        .add(eframe::egui::Slider::new(&mut slider, 16..=64).show_value(false))
                        .changed()
                    {
                        self.transfers = slider;
                    }
                    ui.add(
                        DragValue::new(&mut self.transfers)
                            .range(16..=512)
                            .update_while_editing(false),
                    );
                    ui.label(hint("16–512"));
                });
                ui.separator();
                ui.horizontal(|ui| {
                    ui.label(title("Cache priority", 18.));
                    if ui.small_button("Reset limits").clicked() {
                        self.priorities = Default::default();
                    }
                });
                ui.horizontal(|ui| {
                    ui.add_sized([36., 36.], Label::new("High"));
                    ui.add(
                        DragValue::new(&mut self.priorities.high)
                            .range(1..=self.priorities.normal - 1)
                            .suffix(" MiB")
                            .update_while_editing(false),
                    );
                    ui.add_space(12.);
                    ui.add_sized([36., 36.], Label::new("Low"));
                    ui.add(
                        DragValue::new(&mut self.priorities.normal)
                            .range(self.priorities.high + 1..=u32::MAX as usize)
                            .suffix(" MiB")
                            .update_while_editing(false),
                    );
                });
                ui.label(hint(format!(
                    "Normal priority from {} to {} MiB",
                    self.priorities.high, self.priorities.normal
                )));
            });
        });
        if before != (self.drive, self.cap, self.transfers, self.priorities)
            && let Err(e) = tray::save_settings(self)
        {
            self.error = e.to_string();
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
                if s.pressure {
                    ui.colored_label(WARN, "Memory pressure")
                        .on_hover_text("RAM limit reduced until memory use recovers.");
                } else if s.recovering {
                    ui.colored_label(FADE, "Recovering").on_hover_text(
                        "Memory pressure has eased. The RAM limit recovers gradually.",
                    );
                }
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.label(format!(
                        "{} / {}",
                        memory(s.bytes / MIB),
                        memory(if s.limit == 0 {
                            self.cap
                        } else {
                            s.limit / MIB
                        })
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
fn available_drives() -> Vec<char> {
    let used = winsafe::GetLogicalDrives();
    ('D'..='Z')
        .filter(|&d| used != 0 && used & (1u32 << (d as u8 - b'A')) == 0)
        .collect()
}
fn ram_choices(max: usize) -> Vec<usize> {
    let mut choices = Vec::new();
    for size in [
        32, 128, 256, 512, 1024, 2048, 4096, 8192, 16384, 32768, 65536,
    ] {
        if size < max {
            choices.push(size);
        }
    }
    if max >= 32 {
        choices.push(max);
    }
    choices
}
fn memory(mib: usize) -> String {
    if mib >= 1024 && mib.is_multiple_of(1024) {
        format!("{} GiB", mib / 1024)
    } else if mib >= 1024 {
        format!("{:.2} GiB", mib as f64 / 1024.)
    } else {
        format!("{mib} MiB")
    }
}
impl eframe::App for Desktop {
    fn logic(&mut self, ctx: &Context, _: &mut eframe::Frame) {
        self.tick(ctx)
    }
    fn ui(&mut self, ui: &mut Ui, _: &mut eframe::Frame) {
        self.draw(ui)
    }
}
impl Desktop {
    fn finish(&mut self, ctx: &Context) {
        self.exiting = true;
        ctx.send_viewport_cmd(ViewportCommand::Close);
    }
    fn show(&mut self, ctx: &Context) {
        self.hidden = false;
        self.initial_hide = false;
        ctx.send_viewport_cmd(ViewportCommand::Visible(true));
        ctx.send_viewport_cmd(ViewportCommand::Minimized(false));
        ctx.send_viewport_cmd(ViewportCommand::Focus);
        ctx.request_repaint();
    }
    fn hide(&mut self, ctx: &Context) {
        self.hidden = true;
        self.confirm = false;
        self.forget = false;
        if self.phase != Phase::Stopping {
            self.quit = false;
        }
        if ctx.input(|i| i.viewport().minimized == Some(true)) {
            ctx.send_viewport_cmd(ViewportCommand::Minimized(false));
        }
        ctx.send_viewport_cmd(ViewportCommand::Visible(false));
    }
    fn action(&mut self, ctx: &Context, action: Action) {
        match action {
            Action::Show => self.show(ctx),
            Action::Library if self.phase == Phase::Mounted => {
                self.settings = false;
                self.library.visible = true;
                self.show(ctx);
            }
            Action::Drive if self.phase == Phase::Mounted => self.open_drive(),
            Action::Login if self.phase == Phase::Idle => {
                self.show(ctx);
                self.start(true);
            }
            Action::Mount if self.phase == Phase::Idle => self.start(false),
            Action::Unmount | Action::Exit => {
                if self.library.busy() {
                    self.error =
                        "Close the game or wait for the pending operation before exiting.".into();
                    self.show(ctx);
                    return;
                }
                self.forget = false;
                self.quit = action == Action::Exit;
                match self.phase {
                    Phase::Idle if self.quit => self.finish(ctx),
                    Phase::Mounted => {
                        self.show(ctx);
                        self.confirm = true;
                    }
                    Phase::Mounting | Phase::Signing if self.quit => self.cancel(),
                    _ => {}
                }
            }
            Action::Startup if self.all_games => {
                if let Some(t) = &self.tray {
                    t.startup.set_checked(false);
                }
            }
            Action::Startup | Action::CloseToTray => {
                if let Some(t) = &self.tray
                    && let Err(e) = t.setting(action)
                {
                    self.error = format!("{e:#}");
                    self.show(ctx);
                }
            }
            _ => {}
        }
    }
    fn open_drive(&mut self) {
        if Command::new("explorer.exe")
            .arg(format!("{}:\\", self.drive))
            .spawn()
            .is_err()
        {
            self.error = "Could not open Explorer.".into()
        }
    }
    fn tick(&mut self, ctx: &Context) {
        self.poll(ctx);
        self.library.poll();
        if self.exiting {
            return;
        }
        if self.checked.elapsed() >= Duration::from_secs(2)
            || self.switched && self.phase == Phase::Idle
        {
            self.checked = std::time::Instant::now();
            let profile = steam::account::current();
            self.switched = profile.id != self.profile.id;
            if self.phase == Phase::Idle && profile != self.profile {
                self.avatar = avatar(ctx, &profile);
                self.profile = profile;
                if self.switched {
                    self.switched = false;
                    self.connection = None;
                    self.forget = false;
                    self.renew = false;
                    self.error.clear();
                    self.saved = self.profile.saved();
                    if self.saved {
                        self.start(true);
                    }
                }
            }
        }
        if let Some(reason) = self
            .connection
            .as_ref()
            .and_then(|c| *c.session.status.borrow())
        {
            self.connection = None;
            self.renew = reason == steam::SessionEnd::SignedOut;
            self.error = reason.message().to_string();
            if self.renew {
                self.show(ctx);
            }
        }
        if self.tray.is_some() {
            if let Some(t) = self.tray.as_mut()
                && let Err(e) = t.sync_icon()
            {
                self.error = e.to_string();
            }
            let enabled = self.tray.as_ref().is_some_and(Tray::enabled);
            if self.initial_hide {
                self.initial_hide = false;
                if enabled {
                    self.hide(ctx);
                } else {
                    ctx.send_viewport_cmd(ViewportCommand::Minimized(true));
                }
            }
            if ctx.input(|i| i.viewport().close_requested()) {
                if !enabled && self.phase == Phase::Idle {
                    self.exiting = true;
                    return;
                }
                ctx.send_viewport_cmd(ViewportCommand::CancelClose);
                if enabled {
                    self.hide(ctx);
                } else {
                    self.action(ctx, Action::Exit);
                }
            }
            if self.tray.as_mut().is_some_and(|t| t.instance.reopen()) {
                self.show(ctx);
            }
            while let Some(action) = self.tray.as_ref().and_then(Tray::next) {
                self.action(ctx, action);
            }
            if let Some(mut tray) = self.tray.take() {
                if let Err(e) = tray.sync_icon() {
                    self.error = e.to_string();
                }
                if self.hidden && !tray.enabled() {
                    self.show(ctx);
                }
                tray.sync(self);
                self.tray = Some(tray);
            }
            ctx.request_repaint_after(Duration::from_secs(1));
            if self.hidden || self.exiting {
                return;
            }
        } else if self.phase != Phase::Idle && ctx.input(|i| i.viewport().close_requested()) {
            ctx.send_viewport_cmd(ViewportCommand::CancelClose);
            self.action(ctx, Action::Exit);
        }
        if self.phase != Phase::Idle {
            ctx.request_repaint_after(Duration::from_millis(if self.phase == Phase::Mounted {
                500
            } else {
                150
            }));
        }
    }
    fn draw(&mut self, root: &mut Ui) {
        if self.hidden || self.exiting {
            return;
        }
        let ctx = &root.ctx().clone();
        CentralPanel::default()
            .frame(Frame::new().fill(INK).inner_margin(22))
            .show_inside(root, |ui| {
                ScrollArea::vertical().show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.image((self.logo.id(), vec2(48., 48.)));
                        ui.label(title("SteamFS", 27.).color(Color32::WHITE));
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            let status = match self.phase {
                                Phase::Idle => "Not mounted",
                                Phase::Signing => "Signing in…",
                                Phase::Mounting if !self.preparing.is_empty() => {
                                    self.preparing.as_str()
                                }
                                Phase::Mounting => "Connecting…",
                                Phase::Mounted => "Mounted",
                                Phase::Stopping if !self.preparing.is_empty() => {
                                    self.preparing.as_str()
                                }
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
                    ui.horizontal(|ui| {
                        if ui
                            .selectable_label(!self.settings && !self.library.visible, "Activity")
                            .clicked()
                        {
                            self.settings = false;
                            self.library.visible = false;
                        }
                        if self.phase == Phase::Mounted
                            && ui
                                .selectable_label(!self.settings && self.library.visible, "Library")
                                .clicked()
                        {
                            self.settings = false;
                            self.library.visible = true;
                        }
                        if ui.selectable_label(self.settings, "Settings").clicked() {
                            self.settings = true;
                        }
                        if self.library.busy() {
                            ui.label(hint(self.library.status()));
                        }
                    });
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
                            if self.settings {
                                self.settings_panel(ui);
                            } else if self.phase == Phase::Mounted && self.library.visible {
                                self.library.show(ui);
                            } else {
                                self.dashboard(ui)
                            }
                        });
                    });
                });
            });
        if self.phase == Phase::Signing && !self.resuming {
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
                } else if self.quit {
                    "Unmount and quit SteamFS?"
                } else {
                    "Unmount this drive?"
                });
                ui.label(if self.forget {
                    "This removes the local SteamFS sign-in. Your game writes stay on disk."
                } else {
                    if self.all_games {"Close games first. SteamFS will restart Steam if needed to restore local libraries."}else{"Close games and files on the drive first. Unmounting clears the RAM window."}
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
                            match self.profile.session().and_then(|path|{if path.try_exists()?{std::fs::remove_file(path)?;} Ok(())}) {
                                Ok(()) => {
                                    self.connection = None;
                                    self.saved = false;
                                    let _=tray::remember_mount(None);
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
    fn blocked_shutdown_keeps_the_drive_and_cancels_quit() {
        let ctx = Context::default();
        let mut d = Desktop::new(&ctx);
        d.phase = Phase::Stopping;
        d.quit = true;
        let (tx, rx) = mpsc::channel();
        d.rx = Some(rx);
        tx.send(Event::ClosingSteam).unwrap();
        tx.send(Event::UnmountBlocked("Steam is still open".into()))
            .unwrap();
        d.poll(&ctx);
        assert!(d.phase == Phase::Mounted && !d.quit && !d.exiting);
        assert!(d.preparing.is_empty() && d.rx.is_some());
        assert_eq!(d.error, "Steam is still open");
    }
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
        d.start(false);
        assert!(d.phase == Phase::Idle && d.rx.is_none());
    }
    #[test]
    fn hidden_mount_survives_close_and_handles_revocation() {
        let ctx = Context::default();
        for reason in [steam::SessionEnd::SignedOut, steam::SessionEnd::Offline] {
            let mut d = Desktop::new(&ctx);
            let (tx, rx) = mpsc::channel();
            d.phase = Phase::Mounted;
            d.rx = Some(rx);
            d.hide(&ctx);
            assert!(d.hidden && !d.stop.load(Ordering::Relaxed) && d.phase == Phase::Mounted);
            tx.send(Event::SessionEnded(reason)).unwrap();
            d.poll(&ctx);
            assert!(!d.hidden && d.phase == Phase::Stopping && !d.exiting);
            assert!(!d.stop.load(Ordering::Relaxed));
            tx.send(Event::Done(Err(anyhow::anyhow!(reason.message()))))
                .unwrap();
            d.poll(&ctx);
            assert!(d.phase == Phase::Idle && d.rx.is_none());
            assert_eq!(d.renew, reason == steam::SessionEnd::SignedOut);
            assert_eq!(d.error, reason.message());
        }
    }
    #[test]
    fn ram_menu_respects_physical_limit() {
        assert!(ram_choices(31).is_empty());
        assert_eq!(ram_choices(32), [32]);
        assert_eq!(ram_choices(200), [32, 128, 200]);
        assert_eq!(memory(8191), "8.00 GiB");
        assert_eq!(memory(16384), "16 GiB");
    }
    #[test]
    fn tray_quit_waits_for_unmount() {
        let ctx = Context::default();
        let mut d = Desktop::new(&ctx);
        d.phase = Phase::Mounted;
        d.action(&ctx, Action::Exit);
        assert!(d.confirm && d.quit && !d.exiting);
        d.cancel();
        assert!(d.stop.load(Ordering::Relaxed) && !d.exiting);
        let (tx, rx) = mpsc::channel();
        d.rx = Some(rx);
        tx.send(Event::Done(Ok(()))).unwrap();
        d.poll(&ctx);
        assert!(d.exiting);
    }
    #[test]
    #[ignore = "requires an interactive Windows notification area"]
    fn native_tray_close_and_reopen() {
        let ctx = Context::default();
        let dir = tempfile::tempdir().unwrap();
        let instance = tray::Instance::acquire(dir.path(), false).unwrap().unwrap();
        let mut d = Desktop::new(&ctx);
        let mut tray = Tray::new(&ctx, instance).unwrap();
        tray.close_to_tray.set(true);
        tray.sync_icon().unwrap();
        assert!(tray.enabled());
        d.tray = Some(tray);
        d.phase = Phase::Mounted;
        let mut minimized = RawInput::default();
        minimized
            .viewports
            .get_mut(&ViewportId::ROOT)
            .unwrap()
            .minimized = Some(true);
        let output = ctx.run_ui(minimized, |ui| d.tick(ui.ctx()));
        let cmds = &output.viewport_output[&ViewportId::ROOT].commands;
        assert!(!d.hidden && !d.exiting);
        assert!(!cmds.contains(&ViewportCommand::Visible(false)));
        assert!(!cmds.contains(&ViewportCommand::Minimized(false)));
        let mut input = RawInput::default();
        input
            .viewports
            .get_mut(&ViewportId::ROOT)
            .unwrap()
            .events
            .push(ViewportEvent::Close);
        let output = ctx.run_ui(input, |ui| d.tick(ui.ctx()));
        let cmds = &output.viewport_output[&ViewportId::ROOT].commands;
        assert!(
            cmds.contains(&ViewportCommand::CancelClose)
                && cmds.contains(&ViewportCommand::Visible(false))
        );
        assert!(d.hidden && !d.stop.load(Ordering::Relaxed));
        d.action(&ctx, Action::Show);
        assert!(!d.hidden && d.phase == Phase::Mounted);
        d.tray.as_ref().unwrap().close_to_tray.set(false);
        let close = || {
            let mut input = RawInput::default();
            input
                .viewports
                .get_mut(&ViewportId::ROOT)
                .unwrap()
                .events
                .push(ViewportEvent::Close);
            input
        };
        let _ = ctx.run_ui(close(), |ui| d.tick(ui.ctx()));
        assert!(!d.tray.as_ref().unwrap().enabled());
        assert!(!d.hidden && d.confirm && d.quit && !d.exiting);
        d.phase = Phase::Idle;
        let _ = ctx.run_ui(close(), |ui| d.tick(ui.ctx()));
        assert!(d.exiting && !d.hidden);
    }
    #[test]
    fn settings_fit_and_keep_typed_transfer_limit() {
        let ctx = Context::default();
        let mut d = Desktop::new(&ctx);
        d.settings = true;
        d.transfers = 512;
        for _ in 0..3 {
            let input = RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(956., 684.))),
                ..Default::default()
            };
            let output = ctx.run_ui(input, |ui| d.draw(ui));
            let mut found = false;
            for shape in output.shapes {
                if let Shape::Text(t) = shape.shape
                    && t.galley.text().starts_with("Normal priority")
                {
                    assert!(t.visual_bounding_rect().bottom() < 684.);
                    found = true;
                }
            }
            assert!(found);
            assert_eq!(d.transfers, 512);
        }
    }
    #[test]
    #[ignore = "requires a running Steam client with an avatar and an authorized SteamFS account"]
    fn reconnect_matching_account_without_qr() {
        let ctx = Context::default();
        let mut d = Desktop::new(&ctx);
        assert!(d.profile.id.is_some(), "missing account");
        assert!(!d.profile.display.is_empty(), "missing profile");
        assert!(d.avatar.is_some(), "missing avatar");
        assert!(d.saved, "missing authorization");
        d.start(true);
        assert!(d.resuming);
        for _ in 0..300 {
            std::thread::sleep(Duration::from_millis(100));
            d.poll(&ctx);
            assert!(d.qr.is_none());
            if d.phase == Phase::Idle {
                break;
            }
        }
        assert!(
            d.connection.as_ref().is_some_and(|c| c.session.connected()
                && Some(c.session.profile.parse::<u64>().unwrap()) == d.profile.id),
            "reconnect failed"
        );
        assert!(d.profile.saved());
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
                let output = ctx.run_ui(input, |ui| {
                    desktop.tick(ui.ctx());
                    desktop.draw(ui)
                });
                let mut labels = std::collections::BTreeMap::new();
                for shape in output.shapes {
                    if let Shape::Text(t) = shape.shape {
                        labels.insert(t.galley.text().to_owned(), t.visual_bounding_rect());
                    }
                }
                assert_eq!(labels.contains_key("Download WinFsp"), !driver);
                assert!(!labels.contains_key("Read prediction"));
                assert!(labels.contains_key(if saved {
                    "Reconnect"
                } else {
                    "Sign in with Steam"
                }));
                if let (Some(mount), Some(header), Some(chart)) = (
                    labels.get("Mount library"),
                    labels.get("Steam account"),
                    labels.get("Download activity"),
                ) {
                    assert!(mount.top() > header.bottom() + 150. && mount.right() < chart.left());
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
