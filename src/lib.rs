#![forbid(unsafe_code)]
mod driver;
mod gui;
mod lifecycle;
mod overlay;
mod predict;
mod reader;
mod steam;
mod volume;
use anyhow::{Context, Result, bail, ensure};
use overlay::Overlay;
use predict::Mode;
use reader::Reader;
use std::{
    fs,
    path::Path,
    sync::{Arc, atomic::Ordering},
    time::{Duration, Instant},
};
use steam::{Session, SignIn};
use volume::{Drive, Volume};
use winfsp::host::{FileSystemHost, VolumeParams};

fn number(name: &str, default: usize, min: usize, max: usize) -> Result<usize> {
    let value = std::env::var(name).map_or(Ok(default), |s| s.parse())?;
    ensure!(
        (min..=max).contains(&value),
        "Bad {name}, expected {min}..{max}"
    );
    Ok(value)
}
const USAGE: &str = "SteamFS.exe [--tray] | login | logout | unmount S: | audit S: [app IDs...] | library S: [--qr] | game <app> S: [--qr] | steam-library <app> T: [--qr] | preview <app> T: [--qr] | mount <app> <depot> S: [--qr]\nUse check-game or check for a read-only smoke test. Use --license for the license.";

fn lock_executable(path: &Path) -> std::io::Result<fs::File> {
    use std::os::windows::fs::OpenOptionsExt;
    // Other instances may read the image, but replacement and deletion
    // must wait for the last running instance to exit.
    fs::OpenOptions::new().read(true).share_mode(1).open(path)
}

#[test]
fn executable_lock_expires_on_exit() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let file = dir.path().join("test.exe");
    fs::write(&file, b"test")?;
    let guard = lock_executable(&file)?;
    let other = lock_executable(&file)?;
    drop(other);
    assert!(fs::remove_file(&file).is_err());
    assert!(fs::rename(&file, dir.path().join("other.exe")).is_err());
    drop(guard);
    fs::remove_file(file)?;
    Ok(())
}

pub fn start() -> Result<()> {
    let _image = lock_executable(&std::env::current_exe()?)
        .context("Cannot protect the running SteamFS executable")?;
    let args: Vec<_> = std::env::args().skip(1).collect();
    if args.is_empty() || args == ["--tray"] {
        return gui::run(args == ["--tray"]);
    }
    // Preserve redirected streams. A Windows GUI executable otherwise starts
    // with no console even when invoked by a terminal.
    let _ = winsafe::AttachConsole(winsafe::PidParent::Parent);
    if args == ["--help"] || args == ["-h"] || args == ["help"] {
        println!("{USAGE}");
        return Ok(());
    }
    if args == ["--license"] {
        print!("{}", include_str!("../LICENSE"));
        return Ok(());
    }
    run(args, None)
}

// Preload the absolute, registered WinFsp runtime before the delay loader
// resolves its module name. Never extract a copy into the executable folder.
fn init_driver() -> Result<winfsp::FspInit> {
    static DRIVER: std::sync::OnceLock<winfsp::FspInit> = std::sync::OnceLock::new();
    if let Some(init) = DRIVER.get() {
        return Ok(*init);
    }
    let runtime =
        driver::installed().context("Install WinFsp from https://winfsp.dev/rel/ and retry")?;
    let _installed = winsafe::HINSTANCE::LoadLibrary(
        runtime
            .to_str()
            .context("Invalid WinFsp installation path")?,
    )
    .context("Unable to load installed WinFsp runtime")?;
    let init = winfsp::winfsp_init()?;
    Ok(*DRIVER.get_or_init(|| init))
}

async fn cancelled(stop: &std::sync::atomic::AtomicBool) {
    while !stop.load(Ordering::Relaxed) {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

// The dashboard can hold a fresh Steam session between separate sign-in
// and mount actions. Dropping it disconnects Steam before dropping Tokio.
struct Connection {
    session: Arc<Session>,
    runtime: tokio::runtime::Runtime,
}

fn run(mut args: Vec<String>, mut control: Option<gui::Control>) -> Result<()> {
    let connected = control.as_mut().and_then(|c| c.connection.take());
    let events = control.as_ref().map(|c| &c.events);
    let stop = control.as_ref().map(|c| c.stop.clone()).unwrap_or_default();
    let qr = args.last().is_some_and(|s| s == "--qr");
    if qr {
        args.pop();
    }
    ensure!(
        !args.iter().any(|arg| arg.starts_with("--")),
        "Unknown option. Mounts require a saved SteamFS login or --qr."
    );
    let args: Vec<_> = args.iter().map(String::as_str).collect();
    if args == ["logout"] {
        let p = steam::account::current().session()?;
        if p.try_exists()? {
            fs::remove_file(p)?;
        }
        return Ok(());
    }
    let (rt, connected) = if let Some(Connection { session, runtime }) = connected {
        (runtime, Some(session))
    } else {
        (
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(16)
                .enable_all()
                .build()?,
            None,
        )
    };
    if args == ["login"] || (args == ["resume"] && events.is_some()) {
        let method = if args == ["resume"] {
            SignIn::Saved
        } else {
            SignIn::Remember
        };
        let session=rt.block_on(async{
            tokio::select! {
                result=Session::connect(method,events)=>result.map(Some),
                _=cancelled(&stop)=>Ok(None),
                _=tokio::time::sleep(Duration::from_secs(180))=>bail!("Sign-in timed out. Try again.")
            }
        })?;
        if let Some(session) = session {
            if let Some(tx) = events {
                let _ = tx.send(gui::Event::Authenticated(Box::new(Connection {
                    session: Arc::new(session),
                    runtime: rt,
                })));
            }
            println!("Saved SteamFS login.");
        }
        return Ok(());
    }
    let (app, depot, drive) = match args.as_slice() {
        ["library" | "unmount", d] | ["audit", d, ..] => (None, None, *d),
        ["game" | "check-game" | "preview" | "steam-library", a, d] => (Some(a.parse()?), None, *d),
        ["mount" | "check", a, b, d] => (Some(a.parse()?), Some(b.parse()?), *d),
        _ => bail!("{USAGE}"),
    };
    ensure!(
        drive.len() == 2 && drive.as_bytes()[0].is_ascii_alphabetic() && drive.ends_with(':'),
        "Use a drive letter such as S:"
    );
    let drive = drive.to_ascii_uppercase();
    let root = format!("{drive}\\");
    let home = steam::home()?;
    fs::create_dir_all(&home)?;
    let flag = home.join(format!("drive-{}.stop", &drive[..1]));
    if args[0] == "unmount" {
        ensure!(flag.try_exists()?, "No Rust mount on {drive}");
        fs::write(&flag, b"stop")?;
        return Ok(());
    }
    if args[0] == "audit" {
        let local = volume::acf::libraries(&drive)?;
        return rt.block_on(async {
            let session = Session::connect(SignIn::Saved, None).await?;
            let games = session.games().await?;
            println!("{} catalog entries", games.len());
            let mut ids: Vec<_> = local
                .installed
                .iter()
                .copied()
                .filter(|id| {
                    !Path::new(&root)
                        .join(format!("SteamLibrary/steamapps/appmanifest_{id}.acf"))
                        .is_file()
                })
                .collect();
            if args.len() > 2 {
                ids = args[2..]
                    .iter()
                    .map(|s| s.parse::<u32>())
                    .collect::<std::result::Result<_, _>>()?;
            }
            ids.sort_unstable();
            ids.dedup();
            let catalog: Vec<_> = games
                .iter()
                .map(|g| g.0)
                .chain(ids.iter().copied())
                .collect();
            for batch in catalog.chunks(64) {
                session.prime(batch).await?;
            }
            for id in ids {
                let matched = local.select_installed(&session, id);
                let dir = session.install_dir(id).unwrap_or_default();
                if !games.iter().any(|g| g.0 == id) {
                    println!("{id} outside catalog");
                }
                for (other, title) in &games {
                    if *other != id
                        && !dir.is_empty()
                        && session
                            .install_dir(*other)
                            .is_some_and(|p| p.eq_ignore_ascii_case(&dir))
                    {
                        println!(
                            "{id} shares {dir} with {other} {title} (tool: {})",
                            session.tool(*other)
                        );
                    }
                }
                let status = if session.version(id).is_none_or(|v| v.is_empty()) {
                    "No Windows depots"
                } else if session.install_record(id).is_none() {
                    "No supported launch or build"
                } else {
                    match session.authorize(id, None).await {
                        Ok(a) if Some(a.version()) == session.version(id) => "Authorized",
                        Ok(_) => "Partial access",
                        Err(_) => "Authorization failed",
                    }
                };
                println!(
                    "{id} {status} (installed set matched: {matched}) {}",
                    session.install_dir(id).unwrap_or_default()
                );
            }
            Ok(())
        });
    }
    ensure!(!Path::new(&root).try_exists()?, "Drive already in use");
    let _fsp = init_driver()?;
    let mode = if control.is_some() {
        Mode::Auto
    } else {
        Mode::parse(&std::env::var("STEAMFS_READ_MODE").unwrap_or("Auto".into()))?
    };
    let max = reader::ram_limit();
    ensure!(max >= 32, "Cannot establish a safe 32 MiB RAM budget");
    let cap = if let Some(c) = &control {
        c.cap.min(max)
    } else {
        number("STEAMFS_RAM_MIB", max.min(8192), 32, max)?
    };
    let transfers = match &control {
        Some(c) => c.transfers,
        None => number("STEAMFS_TRANSFERS", 32, 16, 512)?,
    };
    let check = args[0].starts_with("check");
    let layout = args[0] == "steam-library";
    let preview = args[0] == "preview";
    let writable = depot.is_none() && !check && !preview;
    println!("Rust SteamFS {mode:?}, RAM ceiling {cap} MiB, {transfers} slots");
    let method = if qr { SignIn::Once } else { SignIn::Saved };
    let setup = async {
        let session = match connected {
            Some(session) => {
                ensure!(
                    steam::account::current()
                        .id
                        .is_none_or(|id| id.to_string() == session.profile),
                    "Steam account changed. Retry the mount."
                );
                session
            }
            None => Arc::new(Session::connect(method, events).await?),
        };
        let games = match app {
            Some(id) if depot.is_none() && !preview => vec![(id, String::from("App"))],
            Some(_) => vec![],
            None => {
                let catalog = steam::while_signed_in(&session.status, session.games()).await;
                if let Some(reason) = *session.status.borrow() {
                    if let Some(tx) = events {
                        let _ = tx.send(gui::Event::SessionEnded(reason));
                    }
                    bail!(reason.message());
                }
                catalog?
            }
        };
        Ok::<_, anyhow::Error>((session, games))
    };
    let Some((session,games))=rt.block_on(async {
        tokio::select! {
            result=setup=>result.map(Some),
            _=cancelled(&stop)=>Ok(None),
            _=tokio::time::sleep(Duration::from_secs(if method!=SignIn::Saved{210}else{90}))=>bail!("Steam took too long to respond. Retry the mount.")
        }
    })? else{return Ok(())};
    let mut games = games;
    let all = app.is_none()
        && match &control {
            Some(c) => c.all_games,
            None => match std::env::var("STEAMFS_LIBRARY_MODE").as_deref() {
                Ok("all") => true,
                Err(_) | Ok("missing") => false,
                _ => bail!("Use STEAMFS_LIBRARY_MODE=missing or all"),
            },
        };
    let libraries = if app.is_none() || layout {
        let info = volume::acf::libraries(&drive).context("Cannot identify Steam libraries")?;
        if !layout {
            info.filter(&mut games, all);
        }
        Some(info)
    } else {
        None
    };
    let prefer = all
        && libraries
            .as_ref()
            .is_some_and(|l| l.registered && !l.installed.is_empty());

    let count = games.len();
    if stop.load(Ordering::Relaxed) {
        return Ok(());
    }
    println!("{} catalog entries", count);
    let overlay = if writable {
        Some(Overlay::open(
            &std::env::var_os("STEAMFS_OVERLAY_ROOT")
                .map(std::path::PathBuf::from)
                .unwrap_or_else(|| home.join("overlays"))
                .join(&session.profile)
                .join(if layout {
                    format!("steam-library-{}", app.context("Missing app")?)
                } else {
                    String::new()
                }),
        )?)
    } else {
        None
    };
    let reader = {
        let _guard = rt.enter();
        if let Some(c) = &control {
            Reader::configured(mode, cap, transfers, c.priorities)
        } else {
            Reader::new(mode, cap, transfers)
        }
    };
    let status = session.status.clone();
    let catalog = events.map(|_| games.clone());
    if layout || app.is_none() {
        use futures::{StreamExt, stream};
        let ids = games.iter().map(|(id, _)| *id).collect::<Vec<_>>();
        let prime = stream::iter(ids.chunks(64)).for_each_concurrent(4, |batch| async {
            let _ = session.prime(batch).await;
        });
        rt.block_on(async {
            tokio::select! {
                _=prime=>{},
                _=tokio::time::sleep(Duration::from_secs(15))=>{},
                _=cancelled(&stop)=>{}
            }
        });
        if stop.load(Ordering::Relaxed) {
            return Ok(());
        }
    }
    let mut volume = Volume::library(rt.handle().clone(), session, reader.clone(), games, overlay);
    if layout || app.is_none() {
        volume.steam_library(libraries.as_ref(), prefer)?;
    }
    let fs = Arc::new(volume);
    let view = Arc::downgrade(&fs);
    let closing = fs.closing.clone();
    if let Some(id) = app {
        // With indefinite file-info caching Windows may keep the first volume
        // size until a write. Publish single-game sizes before mounting.
        if preview {
            fs.preview(id)?;
        } else if let Some(depot) = depot {
            fs.load(id, "", Some(depot))?;
        } else {
            fs.inspect(&volume::folder(id, "App"))?;
        }
    }
    let mut params = VolumeParams::new();
    // Win32 can resolve a per-user drive to a UNC path without elevation.
    // WinFsp handles this prefix locally, with no SMB share or server.
    params
        .prefix(lifecycle::volume_prefix(&drive))
        .filesystem_name("SteamFS")
        .sector_size(512)
        .sectors_per_allocation_unit(8)
        .max_component_length(255)
        .case_preserved_names(true)
        .unicode_on_disk(true)
        .read_only_volume(!writable)
        .file_info_timeout(
            if writable && std::env::var("STEAMFS_WINDOWS_CACHE").as_deref() == Ok("0") {
                0
            } else if app.is_none() || layout {
                2000
            } else {
                u32::MAX
            },
        )
        .volume_info_timeout(1000)
        .flush_and_purge_on_cleanup(true)
        .post_cleanup_when_modified_only(true)
        .irp_timeout(60000);
    let mut host = FileSystemHost::<Drive>::new(params, Drive(fs.clone()))?;
    if control.is_none() {
        let signal = stop.clone();
        ctrlc::set_handler(move || signal.store(true, Ordering::Relaxed))?;
    }
    // Steam enumerates appmanifest files as soon as the drive becomes visible.
    if app.is_none() {
        let mut index = fs.start_index(stop.clone());
        rt.block_on(async {
            loop {
                let (_, done, total) = fs.usage();
                if let Some(tx) = events {
                    let _ = tx.send(gui::Event::Preparing(done, total));
                }
                tokio::select! {
                    result=&mut index=>break result,
                    _=cancelled(&stop)=>{
                        fs.index_stop.send_replace(true);
                        index.abort();
                        break Ok(());
                    },
                    _=tokio::time::sleep(Duration::from_millis(250))=>{}
                }
            }
        })?;
    }
    if stop.load(Ordering::Relaxed) {
        return Ok(());
    }
    if let Some(reason) = *status.borrow() {
        if let Some(tx) = events {
            let _ = tx.send(gui::Event::SessionEnded(reason));
        }
        bail!(reason.message());
    }
    let mut pause = None;
    let guards = if prefer {
        let info = libraries.as_ref().context("Missing Steam library info")?;
        let ready = fs.ready_ids();
        if !info.installed.is_disjoint(&ready) {
            pause = lifecycle::SteamPause::begin(events)?;
        }
        if stop.load(Ordering::Relaxed) {
            return Ok(());
        }
        let handles = info.hold(&ready)?;
        ensure!(
            handles.is_empty() || !volume::acf::steam_running(),
            "Steam opened during preparation. Exit Steam and retry."
        );
        println!("Reserved {} local manifests until unmount", handles.len());
        handles
    } else {
        Vec::new()
    };
    if let Err(e) = lifecycle::label_drive(&drive) {
        eprintln!("Could not set the Explorer drive label: {e}");
    }
    host.mount(drive.clone())?;
    host.start_with_threads(32)?;

    drop(pause.take());
    println!("Mounted {drive}. Close games and press Ctrl+C to stop.");
    let result = (|| -> Result<()> {
        fs::write(&flag, b"running")?;
        if check {
            let dir = if depot.is_none() {
                format!(r"{root}App [{}]\Files", app.context("Missing app")?)
            } else {
                root
            };
            return sample(Path::new(&dir));
        }
        let start = Instant::now();
        let mut last = start;
        let mut tick = 0;
        if let Some(tx) = events {
            let _ = tx.send(gui::Event::Mounted(catalog.unwrap_or_default(), view));
        }
        let mut games = lifecycle::Games::default();
        let mut ended = false;
        loop {
            if let Some(reason) = *status.borrow() {
                if !ended {
                    ended = true;
                    eprintln!("{}", reason.message());
                    if let Some(tx) = events {
                        let _ = tx.send(gui::Event::SessionEnded(reason));
                    }
                }
                if let Ok(mut state) = closing.try_lock() {
                    *state = true;
                    bail!(reason.message());
                }
            }
            if tick % 4 == 0 {
                games.poll(&root, &fs, &reader);
            }
            tick += 1;
            if let Some(tx) = events
                && tick % 4 == 1
                && tx
                    .send(gui::Event::Sample(reader.snapshot(), start.elapsed()))
                    .is_err()
            {
                break;
            }
            if (stop.load(Ordering::Relaxed) || fs::read(&flag).is_ok_and(|s| s == b"stop"))
                && let Ok(mut state) = closing.try_lock()
            {
                if !guards.is_empty() {
                    match lifecycle::SteamPause::begin(events) {
                        Ok(guard) => pause = guard,
                        Err(e) => {
                            stop.store(false, Ordering::Relaxed);
                            let _ = fs::write(&flag, b"running");
                            eprintln!("Drive remains mounted: {e}");
                            if let Some(tx) = events {
                                let _ = tx.send(gui::Event::UnmountBlocked(e.to_string()));
                            }
                            continue;
                        }
                    }
                }
                *state = true;
                break;
            }
            if last.elapsed() >= Duration::from_secs(5) {
                println!("{}s {}", start.elapsed().as_secs(), reader.stats());
                last = Instant::now();
            }
            std::thread::sleep(Duration::from_millis(250));
        }
        Ok(())
    })();
    stop.store(true, Ordering::Relaxed);
    fs.index_stop.send_replace(true);

    host.stop();
    host.unmount();
    drop(host);
    drop(guards);
    drop(pause);
    let _ = fs::remove_file(flag);
    println!("Unmounted. {}", reader.stats());
    result
}
fn sample(dir: &Path) -> Result<()> {
    use std::io::Read;
    let mut dirs = vec![dir.to_owned()];
    while let Some(d) = dirs.pop() {
        for file in fs::read_dir(d)? {
            let f = file?;
            let m = f.metadata()?;
            if m.is_dir() {
                dirs.push(f.path())
            } else if m.len() >= 4096 {
                let mut bytes = [0; 4096];
                fs::File::open(f.path())?.read_exact(&mut bytes)?;
                println!(
                    "Read 4096 verified bytes via WinFsp from {}",
                    f.path().display()
                );
                return Ok(());
            }
        }
    }
    bail!("No file with at least 4096 bytes")
}
