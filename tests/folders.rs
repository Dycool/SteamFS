//! Independent enumeration through Windows. Only reads directory metadata.
use std::{
    fs,
    path::PathBuf,
    time::{Duration, Instant},
};

#[test]
#[ignore = "requires a complete mounted SteamFS library in STEAMFS_LIBRARY_ROOT"]
fn walk_all_game_directories() -> anyhow::Result<()> {
    let drive = PathBuf::from(std::env::var("STEAMFS_LIBRARY_ROOT")?);
    let mut games = 0;
    let mut directories = 0;
    let mut files = 0;
    let mut total = 0u64;
    let started = Instant::now();
    for dir in fs::read_dir(&drive)? {
        let dir = dir?;
        if !dir.file_name().to_string_lossy().ends_with(']') || !dir.file_type()?.is_dir() {
            continue;
        }
        let mut pending = vec![dir.path().join("Files")];
        games += 1;
        while let Some(folder) = pending.pop() {
            directories += 1;
            for entry in fs::read_dir(folder)? {
                let entry = entry?;
                let kind = entry.file_type()?;
                if kind.is_dir() {
                    pending.push(entry.path());
                } else if kind.is_file() {
                    files += 1;
                    total += entry.metadata()?.len();
                }
            }
        }
    }
    assert!(games > 0 && files > 0);
    println!(
        "{games} games, {directories} directories, {files} files, {total} bytes in {:?}",
        started.elapsed()
    );
    // Allow the mount's volume-info cache to refresh after the last listing.
    std::thread::sleep(Duration::from_secs(3));
    let (mut capacity, mut free) = (0, 0);
    winsafe::GetDiskFreeSpaceEx(drive.to_str(), None, Some(&mut capacity), Some(&mut free))?;
    let used = capacity - free;
    println!("Windows reports {used} bytes used");
    assert!(
        used.abs_diff(total) < 4096,
        "Volume size differs by more than sector rounding"
    );
    Ok(())
}
