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
        let active = system
            .processes()
            .values()
            .filter_map(|p| p.exe())
            .any(|path| {
                path.to_string_lossy()
                    .get(..2)
                    .is_some_and(|d| d.eq_ignore_ascii_case(&root[..2]))
            });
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
