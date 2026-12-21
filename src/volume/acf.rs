//! Virtual installation records for complete games on a registered SteamFS drive.
use super::{Root, Row, Volume, clean, item, key, name};
use crate::steam::InstallRecord;
use anyhow::Context;
use anyhow::{Result, ensure};
use std::{
    collections::{HashMap, HashSet},
    fs::File,
    io::Read,
    os::windows::fs::OpenOptionsExt,
    path::PathBuf,
};
use steamwire::types::kv::KeyValue;

#[derive(Default)]
pub(crate) struct Libraries {
    pub registered: bool,
    pub installed: HashSet<u32>,
    pub(super) paths: HashMap<u32, Vec<PathBuf>>,
}
impl Libraries {
    pub(crate) fn select_installed(&self, session: &crate::steam::Session, app: u32) -> bool {
        self.paths
            .get(&app)
            .and_then(|v| v.first())
            .is_some_and(|p| {
                p.metadata().is_ok_and(|m| m.len() <= 1024 * 1024)
                    && KeyValue::load_text(p).is_ok_and(|kv| session.select_installed(app, &kv))
            })
    }
    pub fn filter(&self, games: &mut Vec<(u32, String)>, all: bool) {
        if !all {
            games.retain(|(id, _)| !self.installed.contains(id));
        }
    }
}
pub(crate) fn libraries(drive: &str) -> Result<Libraries> {
    let key = winreg::RegKey::predef(winreg::enums::HKEY_CURRENT_USER)
        .open_subkey(r"Software\Valve\Steam")?;
    let steam = std::path::PathBuf::from(key.get_value::<String, _>("SteamPath")?);
    let libraries = KeyValue::load_text(steam.join("steamapps/libraryfolders.vdf"))?;
    let mut info = from_libraries(&libraries, drive)?;
    info.collect_paths(&libraries, drive)?;
    Ok(info)
}
fn from_libraries(libraries: &KeyValue, drive: &str) -> Result<Libraries> {
    ensure!(!libraries.children().is_empty(), "No Steam libraries found");
    let mut registered = false;
    let mut ids = HashSet::new();
    for lib in libraries.children() {
        let Some(p) = lib["path"].as_str() else {
            continue;
        };
        if p.replace('/', "\\")
            .trim_end_matches('\\')
            .eq_ignore_ascii_case(&format!(r"{drive}\SteamLibrary"))
        {
            registered = true;
        } else {
            ids.extend(
                lib["apps"]
                    .children()
                    .iter()
                    .filter_map(|a| a.name.parse::<u32>().ok()),
            );
        }
    }
    Ok(Libraries {
        registered,
        installed: ids,
        ..Default::default()
    })
}

pub(crate) fn steam_running() -> bool {
    let mut sys = sysinfo::System::new();
    sys.refresh_processes_specifics(
        sysinfo::ProcessesToUpdate::All,
        true,
        sysinfo::ProcessRefreshKind::nothing(),
    );
    sys.processes()
        .values()
        .any(|p| p.name().eq_ignore_ascii_case("steam.exe"))
}
impl Libraries {
    fn collect_paths(&mut self, libs: &KeyValue, drive: &str) -> Result<()> {
        for lib in libs.children() {
            let Some(path) = lib["path"].as_str() else {
                continue;
            };
            let path = path.replace('/', "\\");
            if path
                .to_ascii_uppercase()
                .starts_with(&drive.to_ascii_uppercase())
                || !matches!(
                    path.as_bytes(),
                    [b'A'..=b'Z' | b'a'..=b'z', b':', b'\\', ..]
                )
            {
                continue;
            }
            let dir = PathBuf::from(path).join("steamapps");
            let Ok(entries) = std::fs::read_dir(dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let file = entry.file_name().to_string_lossy().to_ascii_lowercase();
                let Some(id) = file
                    .strip_prefix("appmanifest_")
                    .and_then(|s| s.strip_suffix(".acf"))
                    .and_then(|s| s.parse::<u32>().ok())
                else {
                    continue;
                };
                if !entry.file_type().is_ok_and(|t| t.is_file()) {
                    continue;
                }
                self.installed.insert(id);
                self.paths.entry(id).or_default().push(entry.path());
            }
        }
        Ok(())
    }
    // Read-only, non-inheritable Windows handles. No rename, ACL or registry changes.
    // Releasing the last handle restores access even on process termination.
    pub fn hold(&self, ids: &HashSet<u32>) -> Result<Vec<File>> {
        let mut guards = Vec::new();
        let mut distinct = HashSet::new();
        for app in ids.intersection(&self.installed) {
            let paths = self
                .paths
                .get(app)
                .context("Local Steam manifest is unavailable")?;
            for path in paths {
                let canonical = path.canonicalize()?;
                if !distinct.insert(canonical) {
                    continue;
                }
                let mut file = File::options()
                    .read(true)
                    .share_mode(0)
                    .open(path)
                    .with_context(|| {
                        format!(
                            "Cannot reserve {}. Exit Steam or use Not installed.",
                            path.display()
                        )
                    })?;
                let mut text = String::new();
                ensure!(
                    file.metadata()?.len() <= 1024 * 1024,
                    "Unexpected Steam manifest size"
                );
                file.read_to_string(&mut text)?;
                let kv = KeyValue::parse_text(&text)?;
                ensure!(
                    // A fully installed local copy can be out of date (4 | 2)
                    // without an active patch. Never reserve a queued, staging
                    // or partially installed copy. Its files remain untouched.
                    kv["appid"].as_u32() == Some(*app)
                        && matches!(kv["StateFlags"].as_u32(), Some(4 | 6)),
                    "App {app} has a pending Steam operation. Use Not installed."
                );
                guards.push(file);
            }
        }
        Ok(guards)
    }
}

fn matches_local(kv: &KeyValue, app: u32, record: &InstallRecord, version: &[(u32, u64)]) -> bool {
    !version.is_empty()
        && kv["appid"].as_u32() == Some(app)
        && kv["StateFlags"].as_u32() == Some(4)
        && kv["buildid"].as_u64() == Some(record.build)
        && kv["installdir"].as_str() == Some(record.dir.as_str())
        && kv["InstalledDepots"].children().len() == version.len()
        && version.iter().all(|&(id, gid)| {
            kv["InstalledDepots"][id.to_string().as_str()]["manifest"].as_u64() == Some(gid)
        })
}

fn encode(
    app: u32,
    title: &str,
    record: &InstallRecord,
    version: &[(u32, u64)],
    size: u64,
) -> Option<Vec<u8>> {
    if size == 0
        || record.build == 0
        || record.depots.is_empty()
        || !clean(&record.dir)
        || record.dir.contains('\\')
        || !record
            .depots
            .iter()
            .map(|&(id, gid, _)| (id, gid))
            .eq(version.iter().copied())
    {
        return None;
    }
    let title = title
        .replace(['"', '\\'], "_")
        .replace(char::is_control, " ");
    let mut data = format!(
        r#""AppState"
{{
    "appid" "{app}"
    "universe" "1"
    "name" "{title}"
    "StateFlags" "4"
    "installdir" "{}"
    "SizeOnDisk" "{size}"
    "buildid" "{}"
    "TargetBuildID" "{}"
    "AutoUpdateBehavior" "1"
    "InstalledDepots"
    {{
"#,
        record.dir, record.build, record.build
    );
    for &(id, gid, bytes) in &record.depots {
        let owner = record
            .owners
            .get(&id)
            .map(|dlc| format!("            \"dlcappid\" \"{dlc}\"\n"))
            .unwrap_or_default();
        data.push_str(&format!("        \"{id}\"\n        {{\n            \"manifest\" \"{gid}\"\n            \"size\" \"{bytes}\"\n{owner}        }}\n"));
    }
    data.push_str("    }\n");
    for section in ["UserConfig", "MountedConfig"] {
        data.push_str(&format!(
            "    \"{section}\"\n    {{\n        \"language\" \"{}\"\n",
            record.language
        ));
        if !record.optional.is_empty() {
            let ids = record
                .optional
                .iter()
                .map(u32::to_string)
                .collect::<Vec<_>>()
                .join(",");
            data.push_str(&format!("        \"OptionalDLC\" \"{ids}\"\n"));
        }
        if !record.disabled.is_empty() {
            let ids = record
                .disabled
                .iter()
                .map(u32::to_string)
                .collect::<Vec<_>>()
                .join(",");
            data.push_str(&format!("        \"DisabledDLC\" \"{ids}\"\n"));
        }
        data.push_str("    }\n");
    }
    data.push_str("}\n");
    Some(data.into_bytes())
}
pub(super) fn saved_config(db: &crate::overlay::Overlay, row: &Row) -> Option<KeyValue> {
    if row.kind != 0 || row.size > 1024 * 1024 {
        return None;
    }
    let mut bytes = vec![0; row.size as usize];
    for (offset, block) in db.ranges(row, 0, row.size).ok()? {
        bytes
            .get_mut(offset as usize..)?
            .get_mut(..block.len())?
            .copy_from_slice(&block);
    }
    KeyValue::parse_text(std::str::from_utf8(&bytes).ok()?).ok()
}
// Steam rewrites virtual manifests even when a patch cannot be staged.
// Only reuse clean records. publish_record requires a verified depot set
// before it can replace a pending record with a fresh installation record.
fn clean_install(kv: &KeyValue, build: u64) -> bool {
    kv["StateFlags"].as_u32() == Some(4)
        && kv["AutoUpdateBehavior"].as_u32() == Some(1)
        && kv["TargetBuildID"]
            .as_u64()
            .is_none_or(|id| id == 0 || id == build)
        && ["BytesToDownload", "BytesToStage", "ScheduledAutoUpdate"]
            .iter()
            .all(|key| kv[*key].as_u64().unwrap_or_default() == 0)
        && kv["StagedDepots"].children().is_empty()
}

fn compatible(db: &crate::overlay::Overlay, row: &Row, app: u32, record: &InstallRecord) -> bool {
    let Some(kv) = saved_config(db, row) else {
        return false;
    };
    clean_install(&kv, record.build)
        && kv["appid"].as_u32() == Some(app)
        && kv["buildid"].as_u64() == Some(record.build)
        && kv["installdir"].as_str() == Some(record.dir.as_str())
        && crate::steam::disabled_dlc(&kv) == record.disabled
        && crate::steam::optional_dlc(&kv) == record.optional
        && kv["UserConfig"]["language"].as_str() == Some(record.language.as_str())
        && kv["InstalledDepots"].children().len() == record.depots.len()
        && record.depots.iter().all(|&(id, gid, _)| {
            let dep = &kv["InstalledDepots"][id.to_string().as_str()];
            dep["manifest"].as_u64() == Some(gid)
                && dep["dlcappid"].as_u32().unwrap_or_default()
                    == record.owners.get(&id).copied().unwrap_or_default()
        })
}

impl Volume {
    pub(super) fn local_version(&self, app: u32) -> Option<Vec<(u32, u64)>> {
        let paths = self.local_records.get(&app)?;
        let record = self.session.install_record(app)?;
        let kv = KeyValue::load_text(paths.first()?).ok()?;
        let version: Vec<_> = record
            .depots
            .iter()
            .map(|&(id, gid, _)| (id, gid))
            .filter(|(id, gid)| {
                kv["InstalledDepots"][id.to_string().as_str()]["manifest"].as_u64() == Some(*gid)
            })
            .collect();
        (version.len() == record.depots.len() && matches_local(&kv, app, &record, &version))
            .then_some(version)
    }
    pub(crate) fn ready_ids(&self) -> HashSet<u32> {
        let tree = self.tree.read();
        self.roots
            .values()
            .filter(|root| {
                tree.contains_key(&key(&format!(
                    r"SteamLibrary\steamapps\appmanifest_{}.acf",
                    root.app
                )))
            })
            .map(|r| r.app)
            .collect()
    }
    pub fn registration(&self, dir: &str) -> &'static str {
        let Some(root) = self.roots.get(&key(dir)) else {
            return "Unavailable";
        };
        if root.prefix.starts_with(r"SteamLibrary\steamapps\tools\") {
            return "Separate tool folder";
        }
        let Some(excluded) = &self.excluded else {
            return "Drive not registered";
        };
        if excluded.contains(&root.app) {
            return "Installed elsewhere";
        }
        if self.shared(root).is_some() {
            return "Shared folder";
        }
        if self.tree.read().contains_key(&key(&format!(
            r"SteamLibrary\steamapps\appmanifest_{}.acf",
            root.app
        ))) {
            return "Steam manifest";
        }
        let state = root.loaded.lock();
        if state.failure.is_some() {
            return "Index failed";
        }
        if state
            .index
            .as_ref()
            .is_some_and(|idx| idx.version.last() == Some(&(0, 0)))
            || state.ready.as_ref().is_some_and(|d| d.restricted > 0)
        {
            return "Restricted depots";
        }
        if self.session.install_record(root.app).is_none() {
            return "No Windows build";
        }
        "No manifest"
    }
    pub(super) fn publish_record(&self, root: &Root, version: &[(u32, u64)], size: u64) {
        let Some(excluded) = &self.excluded else {
            return;
        };
        if root.prefix.starts_with(r"SteamLibrary\steamapps\tools\")
            || excluded.contains(&root.app)
            || self.shared(root).is_some()
        {
            return;
        }
        let Some(mut record) = self.session.install_record(root.app) else {
            return;
        };
        if record.dir != name(&root.prefix) {
            return;
        }
        // Public depot lists can include optional packages. Trust a narrower
        // set only when Steam installed exactly these manifests for this build.
        if version.len() < record.depots.len() {
            let Some(paths) = self.local_records.get(&root.app) else {
                return;
            };
            if !paths.iter().all(|path| {
                path.metadata().is_ok_and(|m| m.len() <= 1024 * 1024)
                    && KeyValue::load_text(path)
                        .is_ok_and(|kv| matches_local(&kv, root.app, &record, version))
            }) {
                return;
            }
            record
                .depots
                .retain(|&(id, gid, _)| version.contains(&(id, gid)));
        }
        let Some(bytes) = encode(root.app, &root.title, &record, version, size) else {
            return;
        };
        let path = format!(r"SteamLibrary\steamapps\appmanifest_{}.acf", root.app);
        let Some(db) = self.overlay.as_ref() else {
            return;
        };
        let mut tree = self.tree.write();
        if tree.contains_key(&key(&path)) {
            return;
        }
        let row = if let Some(row) = self
            .saved_records
            .get(&key(&path))
            .filter(|r| compatible(db, r, root.app, &record))
        {
            row.clone()
        } else {
            let mut row = Row::empty(u32::MAX, path.clone(), 0);
            row.size = bytes.len() as u64;
            if let Err(e) = db.replace_record(&row, &bytes) {
                eprintln!("Cannot persist Steam metadata for {}: {e}", root.app);
                return;
            }
            row
        };
        let node = item(&path, row);
        node.write().modified = true;
        tree.insert(key(&path), node);
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn require_registered_drive_and_exclude_other_installs() {
        let libs=KeyValue::parse_text(r#""libraryfolders" { "0" { "path" "C:\\Steam" "apps" { "730" "123" } } "1" { "path" "S:\\SteamLibrary" "apps" { "42" "111" } } }"#).unwrap();
        let info = from_libraries(&libs, "s:").unwrap();
        assert!(info.registered);
        assert_eq!(info.installed, HashSet::from([730]));
        let mut games = vec![(730, String::new()), (42, String::new())];
        info.filter(&mut games, true);
        assert_eq!(games.len(), 2);
        info.filter(&mut games, false);
        assert_eq!(games, vec![(42, String::new())]);
        assert!(!from_libraries(&libs, "T:").unwrap().registered);
    }
    #[test]
    fn pending_updates_are_not_replayed_on_remount() {
        let parse = |flags, policy, target, extra: &str| {
            let data = format!(
                r#""AppState" {{ "StateFlags" "{flags}" "AutoUpdateBehavior" "{policy}" "TargetBuildID" "{target}" {extra} }}"#
            );
            KeyValue::parse_text(&data).unwrap()
        };
        assert!(clean_install(&parse(4, 1, 99, ""), 99));
        for flags in [6, 20, 22, 516] {
            assert!(!clean_install(&parse(flags, 1, 99, ""), 99));
        }
        assert!(!clean_install(&parse(4, 0, 99, ""), 99));
        assert!(!clean_install(&parse(4, 1, 100, ""), 99));
        for key in ["BytesToDownload", "BytesToStage", "ScheduledAutoUpdate"] {
            assert!(!clean_install(
                &parse(4, 1, 99, &format!(r#""{key}" "123""#)),
                99
            ));
        }
    }
    #[test]
    fn writable_record_preserves_steam_edits_until_build_changes() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db = crate::overlay::Overlay::open(dir.path())?;
        let mut record = InstallRecord {
            disabled: vec![42, 99],
            optional: vec![77],
            owners: std::collections::BTreeMap::from([(5, 77)]),
            language: "english".into(),
            build: 99,
            dir: "Sample".into(),
            depots: vec![(5, 7, 123)],
        };
        let mut row = Row::empty(u32::MAX, "appmanifest_1.acf".into(), 0);
        let bytes = encode(1, "Test", &record, &[(5, 7)], 123).unwrap();
        row.size = bytes.len() as u64;
        db.replace_record(&row, &bytes)?;
        db.update(&row, 0, Some(&bytes[..5]))?;
        assert!(compatible(&db, &row, 1, &record));
        record.build = 100;
        assert!(!compatible(&db, &row, 1, &record));
        Ok(())
    }
    #[test]
    fn manifest_reservations_release_on_drop_and_failure() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("appmanifest_7.acf");
        let body = r#""AppState" { "appid" "7" "StateFlags" "4" }"#;
        std::fs::write(&path, body)?;
        let mut l = Libraries::default();
        l.installed.insert(7);
        l.paths.insert(7, vec![path.clone()]);
        assert!(l.hold(&HashSet::from([9]))?.is_empty());
        let guards = l.hold(&l.installed)?;
        assert!(File::open(&path).is_err());
        drop(guards);
        assert_eq!(std::fs::read_to_string(&path)?, body);
        for (flags, allowed) in [(6, true), (20, false), (22, false), (2, false)] {
            let modified = body.replace("\"4\"", &format!("\"{flags}\""));
            std::fs::write(&path, &modified)?;
            assert_eq!(l.hold(&l.installed).is_ok(), allowed);
            assert_eq!(std::fs::read_to_string(&path)?, modified);
        }
        std::fs::write(&path, body)?;
        l.paths
            .get_mut(&7)
            .unwrap()
            .push(dir.path().join("missing.acf"));
        assert!(l.hold(&l.installed).is_err());
        assert_eq!(std::fs::read_to_string(path)?, body);
        Ok(())
    }
    #[test]
    fn local_depot_evidence_requires_same_build_and_exact_manifests() {
        let kv=KeyValue::parse_text(r#""AppState" { "appid" "7" "StateFlags" "4" "buildid" "8" "installdir" "Test" "InstalledDepots" { "9" { "manifest" "10" } } }"#).unwrap();
        let mut r = InstallRecord {
            disabled: vec![42, 99],
            optional: vec![77],
            owners: std::collections::BTreeMap::from([(5, 77)]),
            language: "english".into(),
            build: 8,
            dir: "Test".into(),
            depots: vec![(9, 10, 1), (11, 12, 1)],
        };
        assert!(matches_local(&kv, 7, &r, &[(9, 10)]));
        assert!(!matches_local(&kv, 7, &r, &[(9, 11)]));
        assert!(!matches_local(&kv, 7, &r, &[]));
        r.build = 9;
        assert!(!matches_local(&kv, 7, &r, &[(9, 10)]));
    }
    #[test]
    fn complete_depot_set_only() {
        let record = InstallRecord {
            disabled: vec![42, 99],
            optional: vec![77],
            owners: std::collections::BTreeMap::from([(5, 77)]),
            language: "portuguese".into(),
            build: 99,
            dir: "Sample Game".into(),
            depots: vec![(5, u64::MAX, 123), (8, 17, 456)],
        };
        assert!(encode(1, "Test", &record, &[(5, u64::MAX)], 123).is_none());
        assert!(encode(1, "Test", &record, &[(5, 1), (8, 17)], 579).is_none());
        let data = encode(
            1,
            "A \"title\"\n{}",
            &record,
            &[(5, u64::MAX), (8, 17)],
            579,
        )
        .unwrap();
        let kv = KeyValue::parse_text(std::str::from_utf8(&data).unwrap()).unwrap();
        assert_eq!(
            kv["InstalledDepots"]["5"]["manifest"].as_u64(),
            Some(u64::MAX)
        );
        assert_eq!(crate::steam::disabled_dlc(&kv), vec![42, 99]);
        assert_eq!(crate::steam::optional_dlc(&kv), vec![77]);
        assert_eq!(kv["InstalledDepots"]["5"]["dlcappid"].as_u32(), Some(77));
        assert_eq!(kv["MountedConfig"]["DisabledDLC"].as_str(), Some("42,99"));
        assert_eq!(kv["UserConfig"]["language"].as_str(), Some("portuguese"));
        assert_eq!(kv["installdir"].as_str(), Some("Sample Game"));
        assert_eq!(kv["buildid"].as_u64(), Some(99));
    }
}
