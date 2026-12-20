//! Observe process lifetimes without hooking games or requiring elevation.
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
