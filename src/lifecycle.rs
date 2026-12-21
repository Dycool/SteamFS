//! Observe process lifetimes without hooking games or requiring elevation.
use anyhow::{Context, Result, ensure};
use std::{path::PathBuf, process::Command, time::Duration};
use sysinfo::{ProcessRefreshKind, ProcessesToUpdate, System, UpdateKind};

fn processes() -> System {
    let mut system = System::new();
    system.refresh_processes_specifics(
        ProcessesToUpdate::All,
        true,
        ProcessRefreshKind::nothing().with_exe(UpdateKind::Always),
    );
    system
}
// Keep this guard until the drive and manifest handles have changed. On
// unsuccessful mounts it also restores the client after unwinding the mount.
pub struct SteamPause(PathBuf);
impl SteamPause {
    pub fn begin(events: Option<&crate::gui::Reporter>) -> Result<Option<Self>> {
        let sys = processes();
        let Some(client) = sys
            .processes()
            .values()
            .find(|p| p.name().eq_ignore_ascii_case("steam.exe"))
        else {
            return Ok(None);
        };
        let key = winreg::RegKey::predef(winreg::enums::HKEY_CURRENT_USER)
            .open_subkey(r"Software\Valve\Steam")?;
        let path = PathBuf::from(key.get_value::<String, _>("SteamExe")?);
        let exe = client
            .exe()
            .context("Cannot identify Steam. Exit Steam and retry.")?;
        ensure!(
            path.file_name()
                .is_some_and(|s| s.eq_ignore_ascii_case("steam.exe"))
                && path
                    .canonicalize()?
                    .as_os_str()
                    .eq_ignore_ascii_case(exe.canonicalize()?.as_os_str()),
            "Steam path mismatch. Exit Steam and retry."
        );
        ensure!(
            key.get_value::<u32, _>("RunningAppID").unwrap_or(0) == 0
                && !sys.processes().values().filter_map(|p| p.exe()).any(|p| p
                    .components()
                    .any(|c| c.as_os_str().eq_ignore_ascii_case("steamapps"))),
            "Close running Steam games and tools first, then retry."
        );
        if let Some(tx) = events {
            let _ = tx.send(crate::gui::Event::ClosingSteam);
        }
        println!("Waiting for Steam to exit normally…");
        Command::new(&path)
            .arg("-shutdown")
            .spawn()
            .context("Could not request Steam shutdown")?;
        for _ in 0..120 {
            std::thread::sleep(Duration::from_millis(250));
            if !crate::volume::acf::steam_running() {
                return Ok(Some(Self(path)));
            }
        }
        anyhow::bail!("Steam is still open. Check Steam for prompts, then retry.")
    }
}
impl Drop for SteamPause {
    fn drop(&mut self) {
        if !crate::volume::acf::steam_running()
            && let Err(e) = Command::new(&self.0).spawn()
        {
            eprintln!("Could not reopen Steam: {e}");
        }
    }
}
pub fn volume_prefix(drive: &str) -> String {
    format!(r"\localhost\SteamFS-{}", &drive[..1])
}

// Explorer uses the UNC share's display name for mapped drives, even when
// the filesystem already reports a volume label. Respect manual renames.
pub fn label_drive(drive: &str) -> std::io::Result<()> {
    use winreg::{RegKey, enums::HKEY_CURRENT_USER};
    let share = volume_prefix(drive).replace('\\', "#");
    let path = format!(r"Software\Microsoft\Windows\CurrentVersion\Explorer\MountPoints2\#{share}");
    let (key, _) = RegKey::predef(HKEY_CURRENT_USER).create_subkey(path)?;
    match key.get_value::<String, _>("_LabelFromReg") {
        Ok(label) if !label.is_empty() => return Ok(()),
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    key.set_value("_LabelFromReg", &"SteamFS")
}

fn on_drive(path: &str, root: &str, unc: &str) -> bool {
    let path = path.strip_prefix(r"\\?\").unwrap_or(path);
    if path
        .get(..2)
        .is_some_and(|d| d.eq_ignore_ascii_case(&root[..2]))
    {
        return true;
    }
    let network = path.strip_prefix(r"\").or_else(|| path.strip_prefix("UNC"));
    network.is_some_and(|s| {
        s.get(..unc.len())
            .is_some_and(|p| p.eq_ignore_ascii_case(unc))
    })
}

#[derive(Default)]
pub struct Games {
    running: bool,
    missing: u8,
    clearing: bool,
}
impl Games {
    fn observe(&mut self, active: bool) -> bool {
        if active {
            self.running = true;
            self.missing = 0;
            self.clearing = false;
        } else if self.running {
            self.missing += 1;
            if self.missing >= 3 {
                self.running = false;
                self.clearing = true;
                return true;
            }
        }
        false
    }
    pub fn poll(&mut self, root: &str, fs: &crate::volume::Volume, reader: &crate::reader::Reader) {
        let system = processes();
        if system.processes().is_empty() {
            return;
        }
        let unc = format!("{}\\", volume_prefix(root));
        let active = system
            .processes()
            .values()
            .filter_map(|p| p.exe())
            .any(|path| on_drive(&path.to_string_lossy(), root, &unc));
        if self.observe(active) {
            fs.game_exit();
        }
        if self.clearing && reader.release_idle() {
            self.clearing = false;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn game_paths_use_drive_or_local_unc() {
        let root = "S:\\";
        let unc = format!("{}\\", volume_prefix(root));
        for path in [
            r"s:\game.exe",
            r"\\?\S:\game.exe",
            r"\\localhost\SteamFS-S\game.exe",
            r"\\?\UNC\LOCALHOST\STEAMFS-S\game.exe",
        ] {
            assert!(on_drive(path, root, &unc));
        }
        for path in [
            r"C:\game.exe",
            r"\\localhost\SteamFS-SS\game.exe",
            r"\\localhost\SteamFS-T\game.exe",
        ] {
            assert!(!on_drive(path, root, &unc));
        }
    }
    #[test]
    fn launcher_handoff_does_not_clear_cache() {
        let mut g = Games::default();
        for active in [false, true, false, false, true, false, false] {
            assert!(!g.observe(active));
        }
        assert!(g.observe(false));
        assert!(!g.observe(false));
        assert!(g.clearing);
        assert!(!g.observe(true));
        assert!(!g.clearing);
    }
}
