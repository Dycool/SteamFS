//! Look for the registered WinFsp installation and its kernel service.
//! SxS installs add a timestamp to the service name.
use std::path::PathBuf;
use winreg::{
    RegKey,
    enums::{HKEY_LOCAL_MACHINE, KEY_READ, KEY_WOW64_32KEY, KEY_WOW64_64KEY},
};

fn kernel_service(name: &str) -> bool {
    name.eq_ignore_ascii_case("winfsp")
        || name
            .get(..7)
            .is_some_and(|s| s.eq_ignore_ascii_case("winfsp+"))
}

pub fn installed() -> Option<PathBuf> {
    let machine = RegKey::predef(HKEY_LOCAL_MACHINE);
    let services = machine
        .open_subkey(r"SYSTEM\CurrentControlSet\Services")
        .ok()?;
    if !services
        .enum_keys()
        .flatten()
        .any(|name| kernel_service(&name))
    {
        return None;
    }
    [KEY_WOW64_32KEY, KEY_WOW64_64KEY]
        .into_iter()
        .find_map(|view| {
            let key = machine
                .open_subkey_with_flags(r"SOFTWARE\WinFsp", KEY_READ | view)
                .ok()?;
            let root = PathBuf::from(key.get_value::<String, _>("InstallDir").ok()?);
            let dll = root.join(r"bin\winfsp-x64.dll");
            (dll.is_absolute() && dll.is_file()).then_some(dll)
        })
}
#[test]
fn detect_driver_not_just_launcher() {
    assert!(kernel_service("WinFsp+20260101T000000Z"));
    assert!(kernel_service("winfsp"));
    assert!(!kernel_service("WinFsp.Launcher"));
    assert!(!kernel_service("WinFsp.Np"));
}
