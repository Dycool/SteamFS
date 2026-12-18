#![forbid(unsafe_code)]
// The only installed-game comparison path. The mount never consults this copy.
use anyhow::{Context, Result, ensure};
use std::{
    fs::{self, File},
    io::{Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    time::Instant,
};
use steamwire::types::kv::KeyValue;

fn install() -> Result<PathBuf> {
    let key = winreg::RegKey::predef(winreg::enums::HKEY_CURRENT_USER)
        .open_subkey(r"Software\Valve\Steam")?;
    let steam = PathBuf::from(key.get_value::<String, _>("SteamPath")?);
    let libraries = KeyValue::load_text(steam.join("steamapps/libraryfolders.vdf"))?;
    for lib in libraries.children() {
        if let Some(p) = lib["path"].as_str() {
            let acf = PathBuf::from(p).join("steamapps/appmanifest_730.acf");
            if acf.is_file() {
                return Ok(acf);
            }
        }
    }
    anyhow::bail!("No CS2 installation found")
}
fn range(p: &Path, off: u64, size: usize) -> Result<Vec<u8>> {
    let mut f = File::open(p)?;
    f.seek(SeekFrom::Start(off))?;
    let mut buf = vec![0; size];
    f.read_exact(&mut buf)?;
    Ok(buf)
}
fn take<'a>(input: &mut &'a [u8], n: usize) -> Result<&'a [u8]> {
    let (a, b) = input.split_at_checked(n).context("Short VPK")?;
    *input = b;
    Ok(a)
}
fn field<'a>(input: &mut &'a [u8]) -> Result<&'a [u8]> {
    let n = input
        .iter()
        .position(|&b| b == 0)
        .context("Missing terminator")?;
    Ok(&take(input, n + 1)?[..n])
}
fn icons(remote: &Path, local: &Path) -> Result<usize> {
    let data = fs::read(remote.join("game/csgo/pak01_dir.vpk"))?;
    ensure!(
        data == fs::read(local.join("game/csgo/pak01_dir.vpk"))?,
        "Index mismatch"
    );
    ensure!(data.starts_with(&[0x34, 0x12, 0xaa, 0x55, 2, 0, 0, 0]) && data.len() >= 28);
    let len = u32::from_le_bytes(data[8..12].try_into()?) as usize;
    let mut tree = data.get(28..28 + len).context("Bad VPK size")?;
    let mut found = 0;
    while !field(&mut tree)?.is_empty() {
        loop {
            let folder = field(&mut tree)?;
            if folder.is_empty() {
                break;
            }
            while !field(&mut tree)?.is_empty() {
                let e = take(&mut tree, 18)?;
                let id = u16::from_le_bytes(e[6..8].try_into()?);
                take(&mut tree, u16::from_le_bytes(e[4..6].try_into()?) as usize)?;
                let off = u32::from_le_bytes(e[8..12].try_into()?) as u64;
                let n = u32::from_le_bytes(e[12..16].try_into()?) as usize;
                if folder.starts_with(b"panorama/images/icons/") && id != 0x7fff && n > 0 {
                    ensure!(n <= 32 << 20);
                    let p = format!("game/csgo/pak01_{id:03}.vpk");
                    ensure!(
                        range(&remote.join(&p), off, n)? == range(&local.join(&p), off, n)?,
                        "Icon mismatch"
                    );
                    found += 1;
                }
            }
        }
    }
    ensure!(found > 0);
    Ok(found)
}
#[test]
#[ignore = "needs matching installed game and SteamFS read-only CS2 depot mount"]
fn compare() -> Result<()> {
    let remote = PathBuf::from(std::env::var("STEAMFS_TEST_ROOT")?);
    let acf = install()?;
    let state = KeyValue::load_text(&acf)?;
    ensure!(state["StateFlags"].as_u32() == Some(4));
    let manifest = state["InstalledDepots"]["2347770"]["manifest"]
        .as_str()
        .context("manifest")?;
    ensure!(
        manifest == std::env::var("STEAMFS_TEST_MANIFEST")?,
        "Manifest differs"
    );
    let local = acf
        .parent()
        .context("No parent")?
        .join("common")
        .join(state["installdir"].as_str().context("Install dir")?);
    ensure!(
        remote.is_absolute() && local.components().next() != remote.components().next(),
        "Use a separate virtual drive"
    );
    for p in [
        "game/csgo/pak01_000.vpk",
        "game/csgo/pak01_dir.vpk",
        "game/csgo/maps/de_dust2.vpk",
        "game/core/pak01_000.vpk",
    ] {
        let a = local.join(p);
        let b = remote.join(p);
        let len = fs::metadata(&a)
            .with_context(|| format!("Local metadata for {p}"))?
            .len();
        ensure!(
            len == fs::metadata(&b)
                .with_context(|| format!("Mounted metadata for {p}"))?
                .len()
                && len > 131072
        );
        for off in [0, 1, 4095, len / 2 - 1, len / 3, len - 65536] {
            ensure!(
                range(&a, off, 65536)? == range(&b, off, 65536)?,
                "Range mismatch {p}"
            );
        }
    }
    let p = "game/csgo/maps/de_dust2.vpk";
    let len = fs::metadata(local.join(p))?.len();
    let mut seed = 730u64;
    let mut reads = Vec::new();
    for _ in 0..96 {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
        let off = seed % (len - 4096);
        reads.push((off, range(&local.join(p), off, 4096)?));
    }
    for (name, depth, items) in [
        ("serial", 1, &reads[..32]),
        ("parallel", 12, &reads[32..]),
        ("warm", 12, &reads[32..]),
    ] {
        let t = Instant::now();
        for group in items.chunks(depth) {
            std::thread::scope(|s| {
                for (off, expected) in group {
                    let target = remote.join(p);
                    s.spawn(move || {
                        assert!(range(&target, *off, 4096).is_ok_and(|v| v == *expected))
                    });
                }
            });
        }
        println!("{name}: {} reads in {:?}", items.len(), t.elapsed());
    }
    println!(
        "Verified 24 ranges and {} icon ranges",
        icons(&remote, &local)?
    );
    let after = KeyValue::load_text(&acf)?;
    ensure!(
        after["InstalledDepots"]["2347770"]["manifest"].as_str() == Some(manifest),
        "Updated during comparison"
    );
    Ok(())
}
