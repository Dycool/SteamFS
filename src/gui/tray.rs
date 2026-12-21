use super::{Desktop, ICON, Phase};
use anyhow::{Context, Result, ensure};
use std::{
    fs::{self, File},
    path::{Path, PathBuf},
    sync::mpsc,
    time::{Duration, Instant},
};
use tray_icon::{
    Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent,
    menu::{CheckMenuItem, Menu, MenuEvent, MenuItem, PredefinedMenuItem},
};
use winreg::{
    RegKey,
    enums::{HKEY_CURRENT_USER, KEY_READ, KEY_SET_VALUE},
};

const RUN: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const PREFS: &str = r"Software\SteamFS";

// Scope startup to the current user. Quotes keep spaces in a portable install path intact.
fn command(exe: &Path) -> Result<String> {
    let path = exe.to_str().context("Unsupported SteamFS path")?;
    ensure!(
        exe.is_absolute() && !path.contains('"'),
        "Invalid startup path"
    );
    let cmd = format!(r#""{path}" --tray"#);
    ensure!(
        cmd.encode_utf16().count() < 260,
        "Move SteamFS to a shorter path to use Windows startup."
    );
    Ok(cmd)
}
fn starts_with_windows() -> bool {
    let Some(cmd) = std::env::current_exe().ok().and_then(|p| command(&p).ok()) else {
        return false;
    };
    RegKey::predef(HKEY_CURRENT_USER)
        .open_subkey(RUN)
        .and_then(|k| k.get_value::<String, _>("SteamFS"))
        .is_ok_and(|v| v == cmd)
}
fn startup(enable: bool) -> Result<()> {
    let cmd = command(&std::env::current_exe()?)?;
    let (key, _) = RegKey::predef(HKEY_CURRENT_USER)
        .create_subkey_with_flags(RUN, KEY_READ | KEY_SET_VALUE)?;
    match key.get_value::<String, _>("SteamFS") {
        Ok(value) => ensure!(
            value == cmd || value.to_lowercase().ends_with(r#"\steamfs.exe" --tray"#),
            "Another startup command uses the SteamFS name."
        ),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if !enable {
                return Ok(());
            }
        }
        Err(e) => return Err(e.into()),
    }
    if enable {
        key.set_value("SteamFS", &cmd)?;
    } else {
        key.delete_value("SteamFS")?;
    }
    Ok(())
}
pub(super) fn remember_mount(app: Option<&Desktop>) -> std::io::Result<()> {
    let (key, _) = RegKey::predef(HKEY_CURRENT_USER).create_subkey(PREFS)?;
    if let Some(app) = app.filter(|a| !a.all_games) {
        key.set_value(
            "ResumeMount",
            &format!(
                "{} {} {} {}",
                app.drive, app.all_games, app.cap, app.transfers
            ),
        )
    } else {
        match key.delete_value("ResumeMount") {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            r => r,
        }
    }
}
fn parse_mount(value: &str) -> Option<(char, bool, usize, usize)> {
    let mut fields = value.split_whitespace();
    let drive = fields.next()?.parse().ok()?;
    let all = fields.next()?.parse().ok()?;
    let cap = fields.next()?.parse().ok()?;
    let slots = fields.next()?.parse().ok()?;
    (('D'..='Z').contains(&drive)
        && cap >= 32
        && (16..=512).contains(&slots)
        && fields.next().is_none())
    .then_some((drive, all, cap, slots))
}
pub(super) fn save_settings(app: &Desktop) -> std::io::Result<()> {
    let (key, _) = RegKey::predef(HKEY_CURRENT_USER).create_subkey(PREFS)?;
    key.set_value(
        "DriveSettings",
        &format!(
            "{} {} {} {} {} {}",
            app.drive,
            app.all_games,
            app.cap,
            app.transfers,
            app.priorities.high,
            app.priorities.normal
        ),
    )
}
pub(super) fn load_settings(app: &mut Desktop) {
    let Ok(value) = RegKey::predef(HKEY_CURRENT_USER)
        .open_subkey(PREFS)
        .and_then(|k| k.get_value::<String, _>("DriveSettings"))
    else {
        return;
    };
    let Some((head, normal)) = value.rsplit_once(' ') else {
        return;
    };
    let Some((head, high)) = head.rsplit_once(' ') else {
        return;
    };
    if let Some((drive, _, cap, slots)) = parse_mount(head) {
        if super::available_drives().contains(&drive) {
            app.drive = drive;
        }
        app.cap = cap.min(app.max_cap);
        app.transfers = slots;
        let p = crate::reader::Priorities {
            high: high.parse().unwrap_or_default(),
            normal: normal.parse().unwrap_or_default(),
        };
        if p.valid() {
            app.priorities = p;
        }
    }
}
pub(super) fn resume() -> Option<(char, bool, usize, usize)> {
    let value = RegKey::predef(HKEY_CURRENT_USER)
        .open_subkey(PREFS)
        .ok()?
        .get_value::<String, _>("ResumeMount")
        .ok()?;
    parse_mount(&value).filter(|(_, all, _, _)| !*all)
}
// Keep the original registry key so upgrades preserve the tray preference.
fn close_to_tray_setting() -> bool {
    RegKey::predef(HKEY_CURRENT_USER)
        .open_subkey(PREFS)
        .and_then(|k| k.get_value::<u32, _>("MinimizeToTray"))
        .unwrap_or_default()
        != 0
}

pub struct Instance {
    _lock: File,
    signal: PathBuf,
    checked: Instant,
}
impl Instance {
    pub fn acquire(root: &Path, quiet: bool) -> Result<Option<Self>> {
        fs::create_dir_all(root)?;
        let signal = root.join("show-dashboard");
        let lock = File::options()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(root.join("desktop.lock"))?;
        match lock.try_lock() {
            Ok(()) => {
                let _ = fs::remove_file(&signal);
                Ok(Some(Self {
                    _lock: lock,
                    signal,
                    checked: Instant::now(),
                }))
            }
            Err(std::fs::TryLockError::WouldBlock) => {
                if !quiet {
                    fs::write(signal, [])?;
                }
                Ok(None)
            }
            Err(std::fs::TryLockError::Error(e)) => Err(e.into()),
        }
    }
    pub fn reopen(&mut self) -> bool {
        if self.checked.elapsed() < Duration::from_secs(1) {
            return false;
        }
        self.checked = Instant::now();
        self.signal.exists() && fs::remove_file(&self.signal).is_ok()
    }
}
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Action {
    Show,
    Login,
    Mount,
    Unmount,
    Drive,
    Library,
    Startup,
    CloseToTray,
    Exit,
}
impl Action {
    fn parse(name: &str) -> Option<Self> {
        Some(match name {
            "show" => Self::Show,
            "sign" => Self::Login,
            "mount" => Self::Mount,
            "unmount" => Self::Unmount,
            "drive" => Self::Drive,
            "library" => Self::Library,
            "startup" => Self::Startup,
            "close_to_tray" => Self::CloseToTray,
            "exit" => Self::Exit,
            _ => return None,
        })
    }
}

pub struct Tray {
    icon: Option<TrayIcon>,
    menu: Menu,
    actions: mpsc::Receiver<Action>,
    pub close_to_tray: CheckMenuItem,
    pub startup: CheckMenuItem,
    sign: MenuItem,
    mount: MenuItem,
    unmount: MenuItem,
    drive: MenuItem,
    library: MenuItem,
    summary: MenuItem,
    previous: String,
    pub instance: Instance,
}
impl Tray {
    pub fn new(ctx: &eframe::egui::Context, instance: Instance) -> Result<Self> {
        let show = MenuItem::with_id("show", "Show SteamFS", true, None);
        let sign = MenuItem::with_id("sign", "Sign in with Steam…", true, None);
        let mount = MenuItem::with_id("mount", "Mount library", false, None);
        let unmount = MenuItem::with_id("unmount", "Unmount drive…", false, None);
        let drive = MenuItem::with_id("drive", "Open drive", false, None);
        let library = MenuItem::with_id("library", "Game library", false, None);
        let startup = CheckMenuItem::with_id(
            "startup",
            "Start with Windows",
            true,
            starts_with_windows(),
            None,
        );
        let close_to_tray = CheckMenuItem::with_id(
            "close_to_tray",
            "Close to tray",
            true,
            close_to_tray_setting(),
            None,
        );
        let exit = MenuItem::with_id("exit", "Quit SteamFS", true, None);
        let summary = MenuItem::new("SteamFS", false, None);
        let menu = Menu::with_items(&[
            &summary,
            &PredefinedMenuItem::separator(),
            &show,
            &library,
            &drive,
            &PredefinedMenuItem::separator(),
            &sign,
            &mount,
            &unmount,
            &PredefinedMenuItem::separator(),
            &startup,
            &close_to_tray,
            &PredefinedMenuItem::separator(),
            &exit,
        ])?;
        let icon = close_to_tray
            .is_checked()
            .then(|| Self::make_icon(&menu))
            .transpose()?;
        let (tx, actions) = mpsc::channel();
        let wake = ctx.clone();
        let clicks = tx.clone();
        TrayIconEvent::set_event_handler(Some(move |event| {
            if matches!(
                event,
                TrayIconEvent::Click {
                    button: MouseButton::Left,
                    button_state: MouseButtonState::Up,
                    ..
                }
            ) {
                let _ = clicks.send(Action::Show);
                wake.request_repaint();
            }
        }));
        let wake = ctx.clone();
        MenuEvent::set_event_handler(Some(move |event: MenuEvent| {
            if let Some(action) = Action::parse(event.id.as_ref()) {
                let _ = tx.send(action);
                wake.request_repaint();
            }
        }));
        Ok(Self {
            icon,
            menu,
            actions,
            close_to_tray,
            startup,
            sign,
            mount,
            unmount,
            drive,
            library,
            summary,
            previous: String::new(),
            instance,
        })
    }
    fn make_icon(menu: &Menu) -> Result<TrayIcon> {
        Ok(TrayIconBuilder::new()
            .with_tooltip("SteamFS")
            .with_menu_on_left_click(false)
            .with_menu(Box::new(menu.clone()))
            .with_icon(Icon::from_rgba(ICON.to_vec(), 256, 256)?)
            .build()?)
    }
    pub fn enabled(&self) -> bool {
        self.icon.is_some()
    }
    pub fn sync_icon(&mut self) -> Result<()> {
        if self.close_to_tray.is_checked() != self.enabled() {
            self.previous.clear();
            if self.close_to_tray.is_checked() {
                match Self::make_icon(&self.menu) {
                    Ok(icon) => self.icon = Some(icon),
                    Err(e) => {
                        self.close_to_tray.set_checked(false);
                        self.setting(Action::CloseToTray)?;
                        return Err(e);
                    }
                }
            } else {
                self.icon = None;
            }
        }
        Ok(())
    }
    pub fn next(&self) -> Option<Action> {
        self.actions.try_recv().ok()
    }
    pub fn setting(&self, action: Action) -> Result<()> {
        match action {
            Action::Startup => {
                let result = startup(self.startup.is_checked());
                self.startup.set_checked(starts_with_windows());
                result.context("Windows startup could not be changed")
            }
            Action::CloseToTray => {
                let result = RegKey::predef(HKEY_CURRENT_USER)
                    .create_subkey_with_flags(PREFS, KEY_SET_VALUE)
                    .and_then(|(key, _)| {
                        key.set_value(
                            "MinimizeToTray",
                            &u32::from(self.close_to_tray.is_checked()),
                        )
                    });
                self.close_to_tray.set_checked(close_to_tray_setting());
                result.context("Could not save your close-to-tray preference")
            }
            _ => Ok(()),
        }
    }
    pub fn sync(&mut self, app: &Desktop) {
        self.startup.set_enabled(!app.all_games);
        let Some(icon) = &self.icon else { return };
        let mounted = app.phase == Phase::Mounted;
        let idle = app.phase == Phase::Idle;
        let status = match app.phase {
            Phase::Idle if app.renew || !app.saved => "Sign in required".to_owned(),
            Phase::Idle => "Not mounted".into(),
            Phase::Signing => "Signing in…".into(),
            Phase::Mounting => "Connecting…".into(),
            Phase::Mounted => format!(
                "{}:  ·  {} games  ·  {:.1} MiB/s",
                app.drive,
                app.games,
                app.speed.back().unwrap_or(&0.)
            ),
            Phase::Stopping => "Stopping…".into(),
        };
        let key = format!(
            "{status}-{}-{}-{}-{}-{}",
            app.drive,
            app.hidden,
            app.library.busy(),
            app.driver,
            app.saved
        );
        if key == self.previous {
            return;
        }
        self.previous = key;
        let _ = icon.set_tooltip(Some(format!("SteamFS  ·  {status}")));
        self.summary.set_text(status);
        self.sign.set_enabled(idle);
        self.sign.set_text(if app.saved {
            "Sign in again…"
        } else {
            "Sign in with Steam…"
        });
        self.mount
            .set_text(format!("Mount library on {}:", app.drive));
        self.mount
            .set_enabled(idle && app.driver && app.saved && !app.renew);
        self.unmount.set_enabled(mounted && !app.library.busy());
        self.drive.set_enabled(mounted);
        self.library.set_enabled(mounted);
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn resume_settings_are_validated() {
        assert_eq!(parse_mount("S true 16383 64"), Some(('S', true, 16383, 64)));
        assert_eq!(
            parse_mount("S false 16383 512"),
            Some(('S', false, 16383, 512))
        );
        for bad in [
            "C false 32 16",
            "S true 0 16",
            "S true 32 513",
            "S false 32 15",
            "S false",
        ] {
            assert!(parse_mount(bad).is_none());
        }
    }
    #[test]
    fn startup_quotes() {
        assert_eq!(
            command(Path::new(r"C:\My Games\SteamFS.exe")).unwrap(),
            r#""C:\My Games\SteamFS.exe" --tray"#
        );
        assert!(command(Path::new("relative.exe")).is_err());
    }
    #[test]
    fn repeated_launch() {
        let dir = tempfile::tempdir().unwrap();
        let first = Instance::acquire(dir.path(), false).unwrap().unwrap();
        assert!(Instance::acquire(dir.path(), true).unwrap().is_none());
        assert!(!first.signal.exists());
        assert!(Instance::acquire(dir.path(), false).unwrap().is_none());
        assert!(first.signal.exists());
        drop(first);
        assert!(Instance::acquire(dir.path(), true).unwrap().is_some());
    }
}
