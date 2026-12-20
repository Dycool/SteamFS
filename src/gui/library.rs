use super::{CYAN, INK, MINT, WARN, card, hint, title};
use crate::volume::{Details, Volume, folder};
use eframe::egui::*;
use std::{
    path::PathBuf,
    process::{Child, Command},
    sync::{Arc, Weak, mpsc},
};

struct Game {
    name: String,
    id: u32,
    directory: String,
    prefix: String,
    search: String,
    registration: &'static str,
}
impl Game {
    fn new((id, name): (u32, String)) -> Self {
        Self {
            registration: "Unavailable",
            directory: folder(id, &name),
            prefix: format!(r"SteamLibrary\steamapps\common\{}", folder(id, &name)),
            search: format!("{} {id}", name.to_lowercase()),
            id,
            name,
        }
    }
    fn files(&self, drive: char) -> PathBuf {
        PathBuf::from(format!(r"{drive}:\{}", self.prefix))
    }
}
struct Running {
    child: Child,
    _lease: tokio::sync::OwnedMutexGuard<bool>,
}
enum Reply {
    Inspected(Arc<Details>),
    Launched(Running),
}
#[derive(Default)]
pub(super) struct Library {
    pub visible: bool,
    drive: char,
    volume: Weak<Volume>,
    games: Vec<Game>,
    search: String,
    selected: Option<usize>,
    details: Option<Arc<Details>>,
    error: String,
    work: Option<mpsc::Receiver<anyhow::Result<Reply>>>,
    child: Option<Running>,
    launching: bool,
    pending: Option<(usize, f64)>,
}
impl Library {
    pub fn new(drive: char, games: Vec<(u32, String)>, volume: Weak<Volume>) -> Self {
        let mut games: Vec<_> = games.into_iter().map(Game::new).collect();
        if let Some(fs) = volume.upgrade() {
            for game in &mut games {
                game.registration = if fs.folder_visible(&game.directory) {
                    fs.registration(&game.directory)
                } else {
                    "No accessible files"
                };
                game.search
                    .push_str(&format!(" {}", game.registration.to_lowercase()));
                if let Some(p) = fs.game_path(&game.directory) {
                    if p.contains(r"\steamapps\music\") {
                        game.search.push_str(" soundtrack music");
                    }
                    game.prefix = p.into();
                }
            }
        }
        games.sort_by(|a, b| a.search.cmp(&b.search));
        Self {
            drive,
            volume,
            games,
            ..Default::default()
        }
    }
    pub fn usage(&self) -> Option<(u64, usize, usize)> {
        self.volume.upgrade().map(|v| v.usage())
    }
    pub fn busy(&self) -> bool {
        self.child.is_some() || self.work.is_some()
    }
    pub fn status(&self) -> &'static str {
        if self.child.is_some() {
            "Game running"
        } else if self.launching {
            "Starting game…"
        } else {
            "Reading game manifests…"
        }
    }
    fn request(&mut self, idx: usize, exe: Option<String>, warm: bool) {
        if self.busy() {
            return;
        }
        self.launching = exe.is_some();
        let game = &self.games[idx];
        let app = game.id;
        self.selected = Some(idx);
        self.error.clear();
        if !self.launching {
            self.details = None;
        }
        let (tx, rx) = mpsc::channel();
        self.work = Some(rx);
        let volume = self.volume.clone();
        let root = game.files(self.drive);
        let dir = game.directory.clone();
        std::thread::spawn(move || {
            let result = (|| -> anyhow::Result<Reply> {
                let fs = volume
                    .upgrade()
                    .ok_or_else(|| anyhow::anyhow!("Drive is no longer mounted"))?;
                let lease = fs
                    .closing
                    .clone()
                    .try_lock_owned()
                    .map_err(|_| anyhow::anyhow!("Drive is busy"))?;
                anyhow::ensure!(!*lease, "Drive is unmounting");
                let Some(exe) = exe else {
                    let details = fs.inspect(&dir)?;
                    if warm {
                        fs.preload(app, None);
                    }
                    return Ok(Reply::Inspected(details));
                };
                // Never pass Steam launch strings to a shell. Only a path previously
                // matched to an original manifest entry may be launched.
                fs.validate_launch(&dir, &exe)?;
                fs.preload(app, None);
                let target = root.join(exe);
                let child = Command::new(&target)
                    .current_dir(target.parent().unwrap_or(&root))
                    .spawn()?;
                Ok(Reply::Launched(Running {
                    child,
                    _lease: lease,
                }))
            })();
            let _ = tx.send(result);
        });
    }
    pub fn poll(&mut self) {
        if let Some(rx) = &self.work {
            match rx.try_recv() {
                Ok(Ok(Reply::Inspected(details))) => self.details = Some(details),
                Ok(Ok(Reply::Launched(child))) => self.child = Some(child),
                Ok(Err(err)) => self.error = err.to_string(),
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.error = "Game lookup stopped unexpectedly.".into()
                }
                Err(mpsc::TryRecvError::Empty) => return,
            }
            self.work = None;
        }
        if let Some(child) = &mut self.child {
            match child.child.try_wait() {
                Ok(Some(status)) => {
                    if !status.success() {
                        self.error = format!("The game closed with {status}.");
                    }
                    self.child = None;
                }
                Ok(None) => {}
                Err(e) => {
                    self.error = format!("Could not check the game process. {e}");
                    self.child = None;
                }
            }
        }
    }
    pub fn show(&mut self, ui: &mut Ui) {
        card().show(ui, |ui| self.contents(ui));
    }
    fn contents(&mut self, ui: &mut Ui) {
        ui.set_width(ui.available_width());
        ui.set_min_height(473.);
        if let Some(idx) = self.selected {
            if ui
                .add_enabled(!self.busy(), Button::new("‹   All games"))
                .clicked()
            {
                self.selected = None;
                self.error.clear();
                self.details = None;
                return;
            }
            let game = &self.games[idx];
            ui.add_space(5.);
            ui.label(title(&game.name, 22.));
            ui.label(hint(format!(
                "App {}     ·     {}",
                game.id,
                game.files(self.drive).display()
            )));
            ui.label(hint(game.registration));
            if let Some(child) = &self.child {
                ui.colored_label(MINT, format!("Running   ·   Process {}", child.child.id()));
            } else if self.work.is_some() {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label(hint(self.status()));
                });
            }
            let mut launch = None;
            if let Some(data) = &self.details {
                ui.separator();
                ui.label(hint(format!(
                    "{:.2} GiB virtual size",
                    data.size as f64 / 1073741824.
                )));
                if data.restricted > 0 {
                    ui.colored_label(
                        WARN,
                        format!(
                            "Steam denied access to {} depots. This game may be incomplete.",
                            data.restricted
                        ),
                    );
                }
                if game.id == 730 {
                    ui.label("VAC may reject direct launches from the virtual drive. Use Steam’s installed copy for secure matchmaking.");
                    if ui.button("Play CS2 via Steam").clicked()
                        && let Err(e) = Command::new("explorer.exe")
                            .arg("steam://rungameid/730")
                            .spawn()
                    {
                        self.error = e.to_string();
                    }
                } else if data.executables.is_empty() {
                    ui.label(
                        "No unmodified Windows launch target was found. Check game folder in Explorer.",
                    );
                } else {
                    ui.label(hint(
                        "Direct launch uses the mounted executable without Steam launch arguments.",
                    ));
                    for exe in &data.executables {
                        ui.horizontal_wrapped(|ui| {
                            if ui
                                .add_enabled(
                                    !self.busy(),
                                    Button::new(
                                        title(format!("Launch from {}:", self.drive), 15.)
                                            .color(INK),
                                    )
                                    .fill(CYAN),
                                )
                                .clicked()
                            {
                                launch = Some(exe.clone());
                            }
                            ui.label(exe);
                        });
                    }
                }
                ui.add_space(8.);
                if ui.button("Open game folder").clicked()
                    && let Err(e) = Command::new("explorer.exe")
                        .arg(game.files(self.drive))
                        .spawn()
                {
                    self.error = e.to_string();
                }
            }
            if !self.error.is_empty() {
                ui.colored_label(WARN, &self.error);
                if !self.busy() && ui.button("Retry").clicked() {
                    self.request(idx, None, false);
                }
            }
            if launch.is_some() {
                self.request(idx, launch, true);
            }
            return;
        }
        ui.label(title("Game library", 20.));
        if !self.error.is_empty() {
            ui.colored_label(WARN, &self.error);
        }
        ui.add(
            TextEdit::singleline(&mut self.search)
                .hint_text("Search by title, App ID or status")
                .desired_width(f32::INFINITY)
                .margin(Margin::symmetric(10, 8)),
        );
        let query = self.search.trim().to_lowercase();
        let matches: Vec<_> = self
            .games
            .iter()
            .enumerate()
            .filter(|(_, g)| g.search.contains(&query))
            .collect();
        ui.label(hint(format!(
            "{} items     ·     {} Steam manifests",
            matches.len(),
            matches
                .iter()
                .filter(|(_, g)| g.registration == "Steam manifest")
                .count()
        )))
        .on_hover_ui(|ui| {
            let mut counts = std::collections::BTreeMap::new();
            for (_, game) in &matches {
                *counts.entry(game.registration).or_insert(0) += 1;
            }
            for (reason, count) in counts {
                ui.label(format!("{count}  {reason}"));
            }
        });
        let now = ui.input(|i| i.time);
        let mut selected = None;
        ScrollArea::vertical()
            .id_salt("library_list")
            .max_height(378.)
            .show_rows(ui, 38., matches.len(), |ui, range| {
                for n in range {
                    let (idx, g) = matches[n];
                    ui.horizontal(|ui| {
                        if g.registration == "No accessible files" {
                            ui.add_sized(
                                [ui.available_width() - 159., 36.],
                                Label::new(hint(&g.name)).truncate(),
                            );
                            ui.label(hint(g.registration));
                            return;
                        }
                        let response = ui
                            .add_sized(
                                [ui.available_width() - 159., 36.],
                                Button::new(title(&g.name, 15.)).truncate(),
                            )
                            .on_hover_text(
                                "Click for details or double-click to preload launch data in RAM",
                            );
                        if response.double_clicked() {
                            selected = Some((idx, true));
                        } else if response.clicked() {
                            self.pending = Some((idx, now));
                        }
                        if ui
                            .button("Folder")
                            .on_hover_text("Open game folder in Explorer")
                            .clicked()
                            && let Err(e) = Command::new("explorer.exe")
                                .arg(g.files(self.drive))
                                .spawn()
                        {
                            self.error = e.to_string();
                        }
                        ui.label(hint(g.id.to_string()))
                            .on_hover_text(g.registration);
                    });
                }
            });
        if let Some((idx, at)) = self.pending
            && selected.is_none()
        {
            if now - at >= 0.3 {
                selected = Some((idx, false));
            } else {
                ui.ctx()
                    .request_repaint_after(std::time::Duration::from_millis(30));
            }
        }
        if let Some((idx, warm)) = selected {
            self.pending = None;
            self.request(idx, None, warm);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn catalog() {
        let lib = Library::new(
            'T',
            vec![(20, "Puzzle".into()), (9, "a/b: Test".into())],
            Weak::new(),
        );
        assert_eq!(
            lib.games[0].files('T'),
            PathBuf::from(r"T:\SteamLibrary\steamapps\common\a_b_ Test [9]")
        );
        assert!(lib.games[1].search.contains("puzzle 20"));
        assert!(!lib.busy());
    }
}
