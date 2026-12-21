use super::{KeyValue, credentials, home};
use std::path::{Path, PathBuf};
use winreg::{RegKey, enums::HKEY_CURRENT_USER};

#[derive(Default, PartialEq, Eq)]
pub struct Account {
    pub id: Option<u64>,
    pub display: String,
    login: String,
    pub avatar: Option<PathBuf>,
}

fn select(users: &KeyValue, active: Option<u64>) -> Account {
    let mut account = Account {
        id: active,
        ..Default::default()
    };
    let user = users.children().iter().find(|u| match active {
        Some(id) => u.name.parse::<u64>() == Ok(id),
        None => u["MostRecent"].as_str() == Some("1"),
    });
    if let Some(user) = user {
        account.id = user.name.parse().ok();
        account.login = user["AccountName"].as_str().unwrap_or_default().into();
        account.display = user["PersonaName"].as_str().unwrap_or_default().into();
    }
    account
}

pub fn current() -> Account {
    let key = RegKey::predef(HKEY_CURRENT_USER)
        .open_subkey(r"Software\Valve\Steam")
        .ok();
    let active = key
        .as_ref()
        .and_then(|k| k.open_subkey("ActiveProcess").ok())
        .and_then(|k| k.get_value::<u32, _>("ActiveUser").ok())
        .filter(|&id| id != 0)
        .map(|id| 76561197960265728 + u64::from(id));
    let mut profile = Account {
        id: active,
        ..Default::default()
    };
    if let Some(path) = key.and_then(|k| k.get_value::<String, _>("SteamPath").ok()) {
        let config = PathBuf::from(path).join("config");
        if let Ok(users) = KeyValue::load_text(config.join("loginusers.vdf")) {
            profile = select(&users, active);
        }
        if let Some(id) = profile.id {
            profile.avatar = Some(config.join("avatarcache").join(format!("{id}.png")));
        }
    }
    if profile.id.is_none()
        && let Ok(root) = home()
    {
        profile.id = std::fs::read_to_string(root.join("last-account"))
            .ok()
            .and_then(|s| s.parse().ok());
    }
    profile
}

pub fn path(root: &Path, id: u64) -> PathBuf {
    root.join("accounts").join(format!("{id}.bin"))
}

impl Account {
    pub fn session(&self) -> anyhow::Result<PathBuf> {
        let root = home()?;
        let old = root.join("session.bin");
        let Some(id) = self.id else { return Ok(old) };
        let p = path(&root, id);
        if !p.exists()
            && old.is_file()
            && !self.login.is_empty()
            && credentials(&old).is_ok_and(|(name, _)| name.eq_ignore_ascii_case(&self.login))
        {
            return Ok(old);
        }
        Ok(p)
    }
    pub fn saved(&self) -> bool {
        self.session().is_ok_and(|p| p.is_file())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn active_user_overrides_last_account() {
        let users=KeyValue::parse_text(r#""users" { "10" { "MostRecent" "1" "PersonaName" "First" } "20" { "PersonaName" "Second" } }"#).unwrap();
        assert_eq!(select(&users, None).display, "First");
        assert_eq!(select(&users, Some(20)).display, "Second");
        assert_eq!(select(&users, Some(30)).id, Some(30));
        assert!(select(&users, Some(30)).display.is_empty());
        assert_ne!(path(Path::new("."), 10), path(Path::new("."), 20));
    }
}
