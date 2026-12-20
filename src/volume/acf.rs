//! Virtual installation records for complete games on a registered SteamFS drive.
use super::{Root, Row, Volume, clean, item, key, name};
use crate::steam::InstallRecord;
use anyhow::{Result, ensure};
use std::collections::HashSet;
use steamwire::types::kv::KeyValue;

pub(super) fn exclusions(drive: &str) -> Result<HashSet<u32>> {
    let key = winreg::RegKey::predef(winreg::enums::HKEY_CURRENT_USER)
        .open_subkey(r"Software\Valve\Steam")?;
    let steam = std::path::PathBuf::from(key.get_value::<String, _>("SteamPath")?);
    let libraries = KeyValue::load_text(steam.join("steamapps/libraryfolders.vdf"))?;
    from_libraries(&libraries, drive)
}
fn from_libraries(libraries: &KeyValue, drive: &str) -> Result<HashSet<u32>> {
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
    ensure!(registered, "Steam library is not registered");
    Ok(ids)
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
        data.push_str(&format!("        \"{id}\"\n        {{\n            \"manifest\" \"{gid}\"\n            \"size\" \"{bytes}\"\n        }}\n"));
    }
    data.push_str("    }\n    \"UserConfig\"\n    {\n        \"language\" \"english\"\n    }\n    \"MountedConfig\"\n    {\n        \"language\" \"english\"\n    }\n}\n");
    Some(data.into_bytes())
}
fn compatible(db: &crate::overlay::Overlay, row: &Row, app: u32, record: &InstallRecord) -> bool {
    if row.kind != 0 || row.size > 1024 * 1024 {
        return false;
    }
    let Ok(ranges) = db.ranges(row, 0, row.size) else {
        return false;
    };
    let mut bytes = vec![0; row.size as usize];
    for (offset, block) in ranges {
        let Some(dst) = bytes
            .get_mut(offset as usize..)
            .and_then(|b| b.get_mut(..block.len()))
        else {
            return false;
        };
        dst.copy_from_slice(&block);
    }
    let Ok(text) = std::str::from_utf8(&bytes) else {
        return false;
    };
    let Ok(kv) = KeyValue::parse_text(text) else {
        return false;
    };
    kv["appid"].as_u32() == Some(app)
        && kv["buildid"].as_u64() == Some(record.build)
        && kv["installdir"].as_str() == Some(record.dir.as_str())
        && record.depots.iter().all(|&(id, gid, _)| {
            kv["InstalledDepots"][id.to_string().as_str()]["manifest"].as_u64() == Some(gid)
        })
}

impl Volume {
    pub(super) fn publish_record(&self, root: &Root, version: &[(u32, u64)], size: u64) {
        let Some(excluded) = &self.excluded else {
            return;
        };
        if excluded.contains(&root.app) || self.shared(root).is_some() {
            return;
        }
        let Some(record) = self.session.install_record(root.app) else {
            return;
        };
        if record.dir != name(&root.prefix) {
            return;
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
        assert_eq!(from_libraries(&libs, "s:").unwrap(), HashSet::from([730]));
        assert!(from_libraries(&libs, "T:").is_err());
    }
    #[test]
    fn writable_record_preserves_steam_edits_until_build_changes() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db = crate::overlay::Overlay::open(dir.path())?;
        let mut record = InstallRecord {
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
    fn complete_depot_set_only() {
        let record = InstallRecord {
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
        assert_eq!(kv["installdir"].as_str(), Some("Sample Game"));
        assert_eq!(kv["buildid"].as_u64(), Some(99));
    }
}
