use crate::{
    overlay::{Overlay, Row, now},
    reader::{Asset, Reader},
    steam::Session,
};
use anyhow::{Context, ensure};
use parking_lot::RwLock;
use std::{
    collections::{BTreeMap, HashMap},
    ffi::c_void,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};
use steamwire::enums::EDepotFileFlag;
use tokio::runtime::Handle;
use windows::Win32::Foundation::*;
use winfsp::{FspError, Result, U16CStr, filesystem::*};

pub(crate) mod acf;
mod index;
mod launch;
use index::{Index, List};
fn manifest_path(f: &steamwire::cdn::FileData) -> Option<(String, bool)> {
    let relative = f.file_name.replace('/', r"\");
    if !clean(&relative)
        || f.flags.contains(EDepotFileFlag::Symlink)
        || f.link_target.as_ref().is_some_and(|p| !p.is_empty())
    {
        return None;
    }
    Some((relative, f.flags.contains(EDepotFileFlag::Directory)))
}

type Node = Arc<RwLock<Item>>;
type Tree = BTreeMap<String, Node>;
static IDS: AtomicU64 = AtomicU64::new(1);

pub struct Item {
    full: String,
    row: Row,
    asset: Option<Arc<Asset>>,
    link: Option<Vec<u8>>,
    id: u64,
    modified: bool,
    removed: bool,
}
fn item(full: &str, row: Row) -> Node {
    Arc::new(RwLock::new(Item {
        full: full.into(),
        row,
        asset: None,
        link: None,
        id: IDS.fetch_add(1, Ordering::Relaxed),
        modified: false,
        removed: false,
    }))
}
fn key(s: &str) -> String {
    s.to_uppercase()
}
fn parent(path: &str) -> &str {
    path.rsplit_once('\\').map_or("", |x| x.0)
}
fn name(path: &str) -> &str {
    path.rsplit('\\').next().unwrap_or_default()
}
fn clean(path: &str) -> bool {
    path.split('\\').all(|n| {
        !n.is_empty()
            && !n.ends_with(['.', ' '])
            && n.encode_utf16().count() <= 255
            && !n
                .chars()
                .any(|c| c.is_control() || r#"<>:"/|?*"#.contains(c))
    })
}
fn path(n: &U16CStr) -> Result<String> {
    let s = n.to_string().map_err(|_| STATUS_OBJECT_NAME_INVALID)?;
    let relative = s.strip_prefix('\\').unwrap_or(&s);
    if relative.is_empty() || clean(relative) {
        Ok(relative.into())
    } else {
        Err(STATUS_OBJECT_NAME_INVALID.into())
    }
}
fn io(e: anyhow::Error) -> FspError {
    eprintln!("Filesystem request failed: {e}");
    STATUS_IO_DEVICE_ERROR.into()
}
fn separate_tool(tool: bool, install: &str, games: &std::collections::HashSet<String>) -> bool {
    tool && games.contains(&key(install))
}

pub(crate) fn folder(id: u32, title: &str) -> String {
    let title: String = title
        .chars()
        .take(100)
        .map(|c| {
            if c.is_control() || r#"<>:"/\|?*"#.contains(c) {
                '_'
            } else {
                c
            }
        })
        .collect();
    let title = title.trim_matches([' ', '.']);
    format!("{} [{id}]", if title.is_empty() { "App" } else { title })
}
fn attributes(bits: u32, kind: i32) -> u32 {
    let flags = bits & 0x3127;
    if kind == 1 {
        flags | 16
    } else if flags == 0 {
        128
    } else {
        flags
    }
}
impl Item {
    fn info(&self) -> FileInfo {
        let r = &self.row;
        FileInfo {
            file_attributes: r.attrs,
            file_size: r.size,
            allocation_size: r.size.next_multiple_of(4096),
            index_number: self.id,
            creation_time: if r.created == 0 { r.time } else { r.created },
            last_access_time: if r.accessed == 0 { r.time } else { r.accessed },
            last_write_time: r.time,
            change_time: if r.changed == 0 { r.time } else { r.changed },
            ..Default::default()
        }
    }
    fn writable(&self) -> Result<()> {
        if self.row.app == u32::MAX
            && matches!(
                key(&self.full).as_str(),
                "STEAMLIBRARY"
                    | r"STEAMLIBRARY\STEAMAPPS"
                    | r"STEAMLIBRARY\STEAMAPPS\TEMP"
                    | r"STEAMLIBRARY\STEAMAPPS\SHADERCACHE"
                    | r"STEAMLIBRARY\STEAMAPPS\COMPATDATA"
            )
        {
            return Err(STATUS_ACCESS_DENIED.into());
        }
        if self.row.app == 0 || self.row.path.is_empty() || self.removed {
            return Err(STATUS_ACCESS_DENIED.into());
        }
        Ok(())
    }
}
#[derive(Clone, Debug, Default)]
pub(crate) struct Details {
    pub executables: Vec<String>,
    pub restricted: usize,
    pub size: u64,
}

#[derive(Default)]
struct LoadState {
    index: Option<Arc<Index>>,
    ready: Option<Arc<Details>>,
    failure: Option<(std::time::Instant, String)>,
}
impl LoadState {
    // One metadata request per game even if the UI and Explorer race.
    fn get(
        &mut self,
        load: impl FnOnce() -> anyhow::Result<Details>,
    ) -> anyhow::Result<Arc<Details>> {
        if let Some(details) = &self.ready {
            return Ok(details.clone());
        }
        if let Some((at, message)) = &self.failure
            && at.elapsed() < std::time::Duration::from_secs(3)
        {
            anyhow::bail!("{message}")
        }
        match load() {
            Ok(details) => {
                let value = Arc::new(details);
                self.ready = Some(value.clone());
                self.index = None;
                self.failure = None;
                Ok(value)
            }
            Err(e) => {
                self.failure = Some((std::time::Instant::now(), e.to_string()));
                Err(e)
            }
        }
    }
}
struct Root {
    title: String,
    app: u32,
    prefix: String,
    loaded: parking_lot::Mutex<LoadState>,
}
#[derive(Default)]
struct Preload {
    record: Option<tokio::sync::mpsc::Sender<launch::Id>>,
    files: Vec<std::sync::Weak<RwLock<Item>>>,
    executables: Vec<String>,
    task: Option<tokio::task::JoinHandle<()>>,
    started: Option<std::time::Instant>,
}
pub struct Volume {
    runtime: Handle,
    browsing: std::sync::atomic::AtomicBool,
    pub index_stop: tokio::sync::watch::Sender<bool>,
    session: Arc<Session>,
    reader: Arc<Reader>,
    overlay: Option<Overlay>,
    tree: RwLock<Tree>,
    roots: HashMap<String, Root>,
    saved_records: HashMap<String, Row>,
    local_records: std::collections::HashMap<u32, Vec<std::path::PathBuf>>,
    excluded: Option<std::collections::HashSet<u32>>,
    common: HashMap<String, Vec<String>>,
    preloads: parking_lot::Mutex<HashMap<u32, Preload>>,
    sizes: parking_lot::Mutex<HashMap<u32, (u64, bool)>>,
    recent: parking_lot::Mutex<std::collections::VecDeque<(u32, Arc<List>)>>,
    // A GUI launch keeps this lease until the direct child exits. CLI
    // unmount cannot detach the drive between validation and process start.
    pub closing: Arc<tokio::sync::Mutex<bool>>,
}
impl Volume {
    pub fn library(
        runtime: Handle,
        session: Arc<Session>,
        reader: Arc<Reader>,
        games: Vec<(u32, String)>,
        overlay: Option<Overlay>,
    ) -> Self {
        let mut tree = Tree::new();
        let mut roots = HashMap::new();
        tree.insert(String::new(), item("", Row::empty(0, String::new(), 1)));
        for (app, title) in games {
            let dir = folder(app, &title);
            let prefix = format!(r"{dir}\Files");
            tree.insert(key(&dir), item(&dir, Row::empty(0, String::new(), 1)));
            tree.insert(
                key(&prefix),
                item(&prefix, Row::empty(app, String::new(), 1)),
            );
            let shortcut = format!(r"{dir}\Play via Steam.url");
            let body =
                format!("[InternetShortcut]\r\nURL=steam://rungameid/{app}\r\n").into_bytes();
            let mut r = Row::empty(0, String::new(), 0);
            r.size = body.len() as u64;
            let link = item(&shortcut, r);
            link.write().link = Some(body);
            tree.insert(key(&shortcut), link);
            roots.insert(
                key(&dir),
                Root {
                    title,
                    app,
                    prefix,
                    loaded: Default::default(),
                },
            );
        }
        Self {
            runtime,
            browsing: Default::default(),
            index_stop: tokio::sync::watch::channel(false).0,
            session,
            reader,
            overlay,
            tree: RwLock::new(tree),
            roots,
            saved_records: Default::default(),
            local_records: Default::default(),
            excluded: None,
            common: Default::default(),
            preloads: Default::default(),
            sizes: Default::default(),
            recent: Default::default(),
            closing: Default::default(),
        }
    }
    pub fn usage(&self) -> (u64, usize, usize) {
        let sizes = self.sizes.lock();
        (
            sizes
                .values()
                .fold(0u64, |sum, (bytes, _)| sum.saturating_add(*bytes)),
            sizes.values().filter(|(_, done)| *done).count(),
            self.roots.len(),
        )
    }
    fn resize(&self, app: u32, old: u64, new: u64) {
        if old != new {
            let mut sizes = self.sizes.lock();
            if app >= u32::MAX - 8 {
                return;
            }
            let size = &mut sizes.entry(app).or_default().0;
            *size = size.saturating_sub(old).saturating_add(new);
        }
    }
    pub fn start_index(
        self: &Arc<Self>,
        stop: Arc<std::sync::atomic::AtomicBool>,
    ) -> tokio::task::JoinHandle<()> {
        use futures::{StreamExt, stream};
        self.browsing.store(true, Ordering::Relaxed);
        let fs = self.clone();
        self.runtime.spawn(async move {
            let mut dirs = fs.roots.keys().cloned().collect::<Vec<_>>();
            dirs.sort();
            let ids = dirs
                .iter()
                .map(|dir| fs.roots[dir].app)
                .filter(|id| fs.session.install_dir(*id).is_none())
                .collect::<Vec<_>>();
            let work = async {
                stream::iter(ids.chunks(32).map(<[_]>::to_vec).collect::<Vec<_>>())
                    .for_each_concurrent(3, |batch| {
                        let fs = fs.clone();
                        async move {
                            let _ = tokio::time::timeout(
                                std::time::Duration::from_secs(12),
                                fs.session.prime(&batch),
                            )
                            .await;
                            let mut sizes = fs.sizes.lock();
                            for app in batch {
                                if let Some(size) = fs.session.estimate(app) {
                                    sizes.entry(app).or_insert((size, false));
                                }
                            }
                        }
                    })
                    .await;
                // Bound concurrent manifest decoding before exposing the volume.
                stream::iter(dirs)
                    .for_each_concurrent(4, |dir| {
                        let fs = fs.clone();
                        let stop = stop.clone();
                        async move {
                            let _ = tokio::task::spawn_blocking(move || {
                                if !stop.load(Ordering::Relaxed) && fs.session.connected() {
                                    let root = &fs.roots[&dir];
                                    if fs.shared(root).is_some_and(|g| g.first() != Some(&dir)) {
                                        return;
                                    }
                                    if let Err(e) = fs.index(root) {
                                        eprintln!("Folder index {}: {e}", root.app);
                                    }
                                }
                            })
                            .await;
                        }
                    })
                    .await;
                let (size, done, count) = fs.usage();
                println!("Folder index {done}/{count}, {size} bytes");
                Ok(())
            };
            let _ = crate::steam::while_signed_in(&fs.session.status, work).await;
        })
    }
    fn index(&self, root: &Root) -> anyhow::Result<Option<Arc<Index>>> {
        if !self.browsing.load(Ordering::Relaxed) {
            self.ensure_loaded(root)?;
            return Ok(None);
        }
        let mut state = root.loaded.lock();
        if state.ready.is_some() {
            return Ok(None);
        }
        if let Some(index) = &state.index {
            return Ok(Some(index.clone()));
        }
        if let Some((at, message)) = &state.failure
            && at.elapsed() < std::time::Duration::from_secs(3)
        {
            anyhow::bail!("{message}");
        }
        let result = self.listing(root);
        match result {
            Ok(index) => {
                let index = Arc::new(index);
                if self.shared(root).is_none() {
                    self.sizes.lock().insert(root.app, (index.bytes, true));
                }
                if !self.common.is_empty() && index.top.0.is_empty() {
                    // A package grant may have no readable Windows content.
                    // Keep the reason in Library, omit the empty Explorer entry.
                    self.tree.write().remove(&key(&root.prefix));
                }
                self.publish_record(root, &index.version, index.bytes);
                state.index = Some(index.clone());
                state.failure = None;
                Ok(Some(index))
            }
            Err(e) => {
                state.failure = Some((std::time::Instant::now(), e.to_string()));
                Err(e)
            }
        }
    }
    fn listing(&self, root: &Root) -> anyhow::Result<Index> {
        let Some(group) = self.shared(root) else {
            return self.with_changes(root.app);
        };
        let mut merged = List::default();
        let mut sizes = Vec::new();
        for dir in group {
            let app = self.roots[dir].app;
            let index = self.with_changes(app)?;
            let mut size = 0u64;
            for (path, entry) in &index.full()?.0 {
                if let std::collections::btree_map::Entry::Vacant(slot) =
                    merged.0.entry(path.clone())
                {
                    size = size.saturating_add(entry.size);
                    slot.insert(entry.clone());
                }
            }
            sizes.push((app, size));
        }
        let index = Index::memory(merged, Vec::new())?;
        let mut usage = self.sizes.lock();
        for (app, size) in sizes {
            usage.insert(app, (size, true));
        }
        Ok(index)
    }
    fn with_changes(&self, app: u32) -> anyhow::Result<Index> {
        let index = self.build_index(app)?;
        let Some(db) = self.overlay.as_ref().filter(|db| db.has_changes(app)) else {
            return Ok(index);
        };
        let mut list = Arc::unwrap_or_clone(index.full()?);
        for row in db.rows(app)? {
            if row.kind < 0 {
                list.0.remove(&key(&row.path));
            } else {
                list.add(&row.path, row.kind == 1, row.size)?;
            }
        }
        Index::memory(list, index.version)
    }
    fn build_index(&self, app: u32) -> anyhow::Result<Index> {
        let path = crate::steam::home()?
            .join("metadata")
            .join(&self.session.profile)
            .join(format!("{app}.idx"));
        let work = async {
            // Browsing never grants data access. Opening content still calls Session::load.
            let local = self.local_version(app);
            if let Some(version) = self.session.version(app)
                && let Ok(index) = if let Some(expected) = &local {
                    Index::read(&path, expected)
                } else if self.session.has_child_depots(app) {
                    // Retry partial listings whose DLC entitlements may have changed.
                    Index::read(&path, &version)
                } else {
                    Index::listing(&path, &version)
                }
            {
                return Ok(index);
            }
            let access = match self.session.authorize(app, None).await {
                Err(e)
                    if matches!(
                        e.downcast_ref::<steamwire::Error>(),
                        Some(steamwire::Error::Timeout)
                    ) =>
                {
                    tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                    self.session.authorize(app, None).await?
                }
                result => result?,
            };
            let actual = access.version();
            let public = self.session.version(app).context("No depot list")?;
            let version = if actual == public || local.as_ref() == Some(&actual) {
                actual.clone()
            } else {
                Index::partial_version(public)
            };
            if let Ok(mut index) = Index::read(&path, &actual) {
                if actual != version {
                    let list = Arc::unwrap_or_clone(index.full()?);
                    index = Index::new(&path, version, list)?;
                }
                return Ok(index);
            }
            let list = List::from_content(access.download().await?)?;
            Index::new(&path, version, list)
        };
        let mut stop = self.index_stop.subscribe();
        self.runtime.block_on(async{
            tokio::select!{
                _=stop.wait_for(|x|*x)=>anyhow::bail!("Drive unmounting"),
                result=tokio::time::timeout(std::time::Duration::from_secs(42),crate::steam::while_signed_in(&self.session.status,work))=>result.context("Steam folder lookup timed out")?
            }
        })
    }
    fn root_for<'a>(&self, p: &'a str) -> Option<(&Root, &'a str)> {
        if !self.common.is_empty() {
            let mut parts = p.splitn(5, '\\');
            if !parts.next()?.eq_ignore_ascii_case("SteamLibrary") {
                return None;
            }
            if !parts.next()?.eq_ignore_ascii_case("steamapps") {
                return None;
            }
            let kind = parts.next()?;
            let dir = self
                .common
                .get(&key(&format!(
                    r"SteamLibrary\steamapps\{kind}\{}",
                    parts.next()?
                )))?
                .first()?;
            return Some((self.roots.get(dir)?, parts.next().unwrap_or("")));
        }
        let (game, part) = p.split_once('\\')?;
        let root = self.roots.get(&key(game))?;
        let (files, relative) = part.split_once('\\').unwrap_or((part, ""));
        files
            .eq_ignore_ascii_case("Files")
            .then_some((root, relative))
    }
    fn subtree(&self, app: u32, index: &Index) -> anyhow::Result<Arc<List>> {
        if let Some((_, list)) = self.recent.lock().iter().find(|(id, _)| *id == app) {
            return Ok(list.clone());
        }
        let list = index.full()?;
        let mut recent = self.recent.lock();
        recent.retain(|(id, _)| *id != app);
        if recent.len() >= 3 {
            recent.pop_front();
        }
        recent.push_back((app, list.clone()));
        Ok(list)
    }
    pub fn game_path(&self, dir: &str) -> Option<&str> {
        self.roots.get(&key(dir)).map(|r| r.prefix.as_str())
    }
    pub fn steam_library(
        &mut self,
        libraries: Option<&acf::Libraries>,
        prefer: bool,
    ) -> anyhow::Result<()> {
        let db = self.overlay.as_ref().context("Missing library storage")?;
        self.excluded = libraries.filter(|l| l.registered).map(|l| {
            if prefer {
                self.local_records = l.paths.clone();
                for app in l.paths.keys() {
                    l.select_installed(&self.session, *app);
                }
                Default::default()
            } else {
                l.installed.clone()
            }
        });
        // Independent, immovable roots prevent cross-directory renames into
        // game content and keep the Steam client metadata separate from saves.
        let mut map = Tree::new();
        let id = u32::MAX;
        map.insert(String::new(), item("", Row::empty(id, String::new(), 1)));
        for row in db.rows(id)? {
            if row.kind < 0 {
                continue;
            }
            ensure!(
                clean(&row.path) && row.base == 0,
                "Invalid library metadata"
            );
            let path = row.path.clone();
            // Never restore old patch staging directories as writable
            // overlay parents. Leave their backing records untouched.
            if key(&path).starts_with(r"STEAMLIBRARY\STEAMAPPS\DOWNLOADING\") {
                continue;
            }
            if parent(&path).eq_ignore_ascii_case(r"SteamLibrary\steamapps")
                && name(&path).to_ascii_lowercase().starts_with("appmanifest_")
                && path.to_ascii_lowercase().ends_with(".acf")
            {
                if let Some(app) = name(&path)
                    .to_ascii_lowercase()
                    .strip_prefix("appmanifest_")
                    .and_then(|s| s.strip_suffix(".acf"))
                    .and_then(|id| id.parse::<u32>().ok())
                    && !self.local_records.contains_key(&app)
                    && let Some(kv) = acf::saved_config(db, &row)
                {
                    self.session.restore_dlc(app, &kv);
                }
                self.saved_records.insert(key(&path), row);
                continue;
            }
            let node = item(&path, row);
            node.write().modified = true;
            map.insert(key(&path), node);
        }
        // Keep Steam's own libraryfolder.vdf and steam.dll across remounts.
        for path in [
            "SteamLibrary",
            r"SteamLibrary\steamapps",
            r"SteamLibrary\steamapps\temp",
            r"SteamLibrary\steamapps\shadercache",
            r"SteamLibrary\steamapps\compatdata",
            r"SteamLibrary\steamapps\common",
            r"SteamLibrary\steamapps\music",
            r"SteamLibrary\steamapps\tools",
            r"SteamLibrary\steamapps\downloading",
            r"SteamLibrary\steamapps\workshop",
        ] {
            let protected = matches!(
                name(path),
                "common" | "music" | "tools" | "downloading" | "workshop"
            );
            if let Some(node) = map.get(&key(path)) {
                ensure!(node.read().row.kind == 1, "File conflicts with {path}");
            }
            map.insert(
                key(path),
                item(
                    path,
                    Row::empty(if protected { 0 } else { id }, path.to_owned(), 1),
                ),
            );
        }
        // SDKs and editors may advertise the base game's install directory.
        // Keep their files separate so they cannot shadow game binaries.
        let installs = self
            .roots
            .values()
            .filter(|r| !self.session.tool(r.app) && !self.session.music(r.app))
            .filter_map(|r| self.session.install_dir(r.app))
            .map(|d| key(&d))
            .collect();
        let mut games = self.roots.iter_mut().collect::<Vec<_>>();
        games.sort_by_key(|(_, r)| r.app);
        for (dir, r) in games {
            ensure!(r.app > 0 && r.app < u32::MAX - 8);
            let install = self
                .session
                .install_dir(r.app)
                .filter(|s| clean(s) && !s.contains('\\'))
                .unwrap_or_else(|| name(parent(&r.prefix)).to_owned());
            let kind = if self.session.music(r.app) {
                "music"
            } else {
                "common"
            };
            r.prefix = if separate_tool(self.session.tool(r.app), &install, &installs) {
                format!(r"SteamLibrary\steamapps\tools\{dir}")
            } else {
                format!(r"SteamLibrary\steamapps\{kind}\{install}")
            };
            let group = self.common.entry(key(&r.prefix)).or_default();
            group.push(dir.clone());

            if group.len() > 1 {
                continue;
            }
            map.insert(
                key(&r.prefix),
                item(&r.prefix, Row::empty(r.app, String::new(), 1)),
            );
        }
        *self.tree.write() = map;
        Ok(())
    }
    pub fn preview(&self, app: u32) -> anyhow::Result<()> {
        ensure!(self.overlay.is_none() && self.roots.is_empty());
        self.runtime.block_on(self.session.prime(&[app]))?;
        let dir = self.session.install_dir(app).context("No app info")?;
        ensure!(clean(&dir) && !dir.contains('\\'), "Invalid install folder");
        let prefix = format!(r"SteamLibrary\steamapps\common\{dir}");
        let mut tree = self.tree.write();
        let mut path = prefix.as_str();
        while !path.is_empty() {
            tree.insert(key(path), item(path, Row::empty(0, String::new(), 1)));
            path = parent(path);
        }
        drop(tree);
        let details = self.load(app, &prefix, None)?;
        ensure!(details.restricted == 0, "Restricted depots in preview");
        println!(r"Read-only preview: {prefix}");
        Ok(())
    }
    pub fn load(&self, app: u32, prefix: &str, only: Option<u32>) -> anyhow::Result<Details> {
        let crate::steam::Content {
            depots,
            restricted,
            executables,
        } = self.runtime.block_on(async{
            let mut stop=self.index_stop.subscribe();
            tokio::select!{
                _=stop.wait_for(|x|*x)=>anyhow::bail!("Drive unmounting"),
                result=tokio::time::timeout(std::time::Duration::from_secs(45),self.session.load(app,only))=>result.context("Steam manifest request timed out")?
            }
        })?;
        let mut map = Tree::new();
        let full = |relative: &str| {
            if prefix.is_empty() {
                relative.to_owned()
            } else {
                format!(r"{prefix}\{relative}")
            }
        };
        for (depot, manifest) in depots {
            for f in manifest.files {
                let Some((relative, is_dir)) = manifest_path(&f) else {
                    continue;
                };
                let mut dir = if is_dir {
                    relative.as_str()
                } else {
                    parent(&relative)
                };
                while !dir.is_empty() {
                    let p = full(dir);
                    if let Some(old) = map.get(&key(&p)) {
                        ensure!(old.read().row.kind == 1, "Manifest path conflict");
                        break;
                    }
                    map.insert(key(&p), item(&p, Row::empty(app, dir.into(), 1)));
                    dir = parent(dir);
                }
                if is_dir {
                    continue;
                }
                let p = full(&relative);
                ensure!(
                    !map.get(&key(&p)).is_some_and(|n| n.read().row.kind == 1),
                    "Manifest directory conflict"
                );
                let mut r = Row::empty(app, relative.clone(), 0);
                r.base = f.total_size;
                r.size = r.base;
                r.source = relative;
                r.hash = hex::encode_upper(&f.file_hash);
                r.time = 116444736000000000 + u64::from(manifest.creation_time) * 10_000_000;
                let file = item(&p, r);
                file.write().asset = Some(Arc::new(Asset::new(f, depot.clone())?));
                map.insert(key(&p), file);
            }
        }
        if let Some(db) = &self.overlay {
            let rows = db.rows(app)?;
            let original = if rows.is_empty() {
                Tree::new()
            } else {
                map.clone()
            };
            for r in rows {
                ensure!(
                    clean(&r.path) && r.base <= r.size && (-1..=1).contains(&r.kind),
                    "Invalid local change"
                );
                let p = full(&r.path);
                if r.kind < 0 {
                    map.remove(&key(&p));
                    continue;
                }
                // A new manifest may omit the parent of a local save.
                let mut dir = parent(&r.path);
                while !dir.is_empty() {
                    let path = full(dir);
                    if map.contains_key(&key(&path)) {
                        break;
                    }
                    map.insert(key(&path), item(&path, Row::empty(app, dir.into(), 1)));
                    dir = parent(dir);
                }
                let asset = if r.base > 0 {
                    let source = key(&full(&r.source));
                    let asset = original.get(&source).and_then(|node| {
                        let base = node.read();
                        if base.row.hash == r.hash && r.base <= base.row.size {
                            base.asset.clone()
                        } else {
                            None
                        }
                    });
                    if asset.is_none() {
                        eprintln!("App {app}: missing or changed base for {}", r.path);
                    }
                    // Keep the local bytes. Only reads needing missing bytes fail.
                    asset
                } else {
                    None
                };
                let node = item(&p, r);
                {
                    let mut f = node.write();
                    f.asset = asset;
                    f.modified = true;
                }
                map.insert(key(&p), node);
            }
            let parent_key = key(prefix);
            for p in map.keys() {
                if parent(p) != parent_key {
                    ensure!(
                        map.get(parent(p)).is_some_and(|n| n.read().row.kind == 1),
                        "Overlay directory conflict"
                    )
                }
            }
        }
        let mut details = Details {
            restricted,
            ..Default::default()
        };
        let mut plan = Preload::default();
        for node in map.values() {
            let f = node.read();
            if !f.modified && f.asset.is_some() && f.row.size > 0 {
                plan.files.push(Arc::downgrade(node));
            }
            details.size = details.size.saturating_add(f.row.size);
        }
        for exe in executables {
            if clean(&exe)
                && exe.to_ascii_lowercase().ends_with(".exe")
                && let Some(file) = map.get(&key(&full(&exe)))
            {
                let f = file.read();
                if f.asset.is_some() && !f.modified && !details.executables.contains(&f.row.path) {
                    details.executables.push(f.row.path.clone());
                }
            }
        }
        plan.executables = details.executables.iter().map(|p| key(p)).collect();
        self.preloads.lock().insert(app, plan);
        let mut tree = self.tree.write();
        // Shared installs (for example Source mods) expose one copy of each path.
        // Load members in app-ID order. Never overwrite an existing writable node.
        let mut added = 0u64;
        for (path, node) in map {
            if let std::collections::btree_map::Entry::Vacant(slot) = tree.entry(path) {
                added = added.saturating_add(node.read().row.size);
                slot.insert(node);
            }
        }
        self.sizes.lock().insert(app, (added, true));
        Ok(details)
    }
    pub fn folder_visible(&self, dir: &str) -> bool {
        self.game_path(dir)
            .is_some_and(|p| self.tree.read().contains_key(&key(p)))
    }
    pub fn game_exit(&self) {
        for plan in self.preloads.lock().values_mut() {
            if let Some(task) = plan.task.take() {
                task.abort();
            }
            plan.record = None;
            plan.started = None;
        }
    }
    pub fn preload(&self, app: u32, exe: Option<&str>) {
        let mut plans = self.preloads.lock();
        let Some(plan) = plans.get_mut(&app) else {
            return;
        };
        if exe.is_some_and(|p| !plan.executables.contains(&key(p)))
            || plan.task.as_ref().is_some_and(|t| !t.is_finished())
            || plan.started.is_some_and(|t| t.elapsed().as_secs() < 10)
        {
            return;
        }
        let path = crate::steam::home().ok().map(|dir| {
            dir.join("metadata")
                .join(&self.session.profile)
                .join(format!("{app}.launch"))
        });
        if let Some(p) = path.clone()
            && plan.record.as_ref().is_none_or(|tx| tx.is_closed())
        {
            let (tx, rx) = tokio::sync::mpsc::channel(4096);
            plan.record = Some(tx);
            self.runtime
                .spawn(launch::record(p, rx, self.index_stop.subscribe()));
        }
        let nodes = plan.files.clone();
        let reader = self.reader.clone();
        let stop = self.index_stop.subscribe();
        let status = self.session.status.clone();
        plan.started = Some(std::time::Instant::now());
        plan.task = Some(self.runtime.spawn(async move {
            let mut files: Vec<_> = nodes
                .into_iter()
                .filter_map(|weak| {
                    let node = weak.upgrade()?;
                    let f = node.read();
                    if f.modified || f.removed {
                        return None;
                    }
                    f.asset.clone()
                })
                .collect();
            files.sort_unstable_by_key(|asset| {
                let f = &asset.file;
                let code = f.file_name.rsplit('.').next().is_some_and(|ext| {
                    ext.eq_ignore_ascii_case("dll") || ext.eq_ignore_ascii_case("exe")
                });
                (
                    f.total_size > crate::reader::SMALL_FILE,
                    !code,
                    f.total_size,
                )
            });
            let _ = crate::steam::while_signed_in(&status, async {
                let ids = if let Some(p) = path {
                    tokio::task::spawn_blocking(move || launch::load(&p))
                        .await
                        .unwrap_or_default()
                } else {
                    Vec::new()
                };
                reader.warm(files, &ids, stop).await;
                Ok(())
            })
            .await;
        }));
    }
    fn shared(&self, root: &Root) -> Option<&Vec<String>> {
        self.common
            .get(&key(&root.prefix))
            .filter(|group| group.len() > 1)
    }
    fn load_game(&self, root: &Root) -> anyhow::Result<Details> {
        let details = self.load(root.app, &root.prefix, None)?;
        if details.restricted == 0
            && !details.executables.is_empty()
            && let Some(version) = self.session.version(root.app)
        {
            self.publish_record(root, &version, details.size);
        }
        Ok(details)
    }
    fn ensure_loaded(&self, root: &Root) -> anyhow::Result<Arc<Details>> {
        if let Some(group) = self.shared(root) {
            let mut requested = None;
            for dir in group {
                let member = &self.roots[dir];
                let result = member
                    .loaded
                    .lock()
                    .get(|| self.load(member.app, &member.prefix, None));
                if member.app == root.app {
                    requested = Some(result);
                }
            }
            return requested.context("Missing shared game")?;
        }
        root.loaded.lock().get(|| self.load_game(root))
    }
    pub fn inspect(&self, dir: &str) -> anyhow::Result<Arc<Details>> {
        let root = self
            .roots
            .get(&key(dir))
            .context("Game is no longer mounted")?;
        self.ensure_loaded(root)
    }
    pub fn validate_launch(&self, dir: &str, exe: &str) -> anyhow::Result<()> {
        ensure!(self.session.connected(), "Steam session ended");
        let details = self.inspect(dir)?;
        ensure!(
            details.executables.iter().any(|e| e == exe),
            "Unknown launch target"
        );
        let p = key(&format!(
            r"{}\{exe}",
            self.game_path(dir).context("Unknown game")?
        ));
        let app = self.roots[&key(dir)].app;
        self.runtime.block_on(async {
            tokio::time::timeout(
                std::time::Duration::from_secs(10),
                self.session.check_release(app),
            )
            .await
            .context("Steam release check timed out. Retry the launch.")?
        })?;
        let tree = self.tree.read();
        let f = tree.get(&p).context("Executable was removed")?.read();
        ensure!(
            !f.removed
                && !f.modified
                && f.asset
                    .as_ref()
                    .is_some_and(|a| key(&a.file.file_name.replace('/', "\\")) == key(exe)),
            "Executable changed. Inspect the game folder manually."
        );
        Ok(())
    }
    fn resolve(&self, p: &str) -> Result<()> {
        if let Some((root, _)) = self.root_for(p) {
            self.ensure_loaded(root).map_err(io)?;
        }
        Ok(())
    }
    fn lookup(&self, p: &str) -> Result<Node> {
        if let Some((root, rel)) = self.root_for(p)
            && !rel.is_empty()
        {
            self.ensure_loaded(root).map_err(io)?;
        }
        self.tree
            .read()
            .get(&key(p))
            .cloned()
            .ok_or(STATUS_OBJECT_NAME_NOT_FOUND.into())
    }
    // Directory traversal and attribute probes do not need chunk tables.
    // Never use a listing-only handle to read, execute or modify a file.
    fn browse(&self, p: &str, access: u32) -> Result<Node> {
        if let Some((root, rel)) = self.root_for(p)
            && !rel.is_empty()
            && let Some(index) = self.index(root).map_err(io)?
        {
            let full;
            let list = if rel.contains('\\') {
                full = self.subtree(root.app, &index).map_err(io)?;
                &*full
            } else {
                &index.top
            };
            let entry = list.0.get(&key(rel)).ok_or(STATUS_OBJECT_NAME_NOT_FOUND)?;
            let attributes = 0x0012_0088; // synchronize, read control, attributes and EA
            if access & !(attributes | if entry.dir { 0x21 } else { 0 }) == 0 {
                let mut row = Row::empty(0, String::new(), i32::from(entry.dir));
                row.size = entry.size;
                let node = item(&format!(r"{}\{}", root.prefix, entry.path), row);
                node.write().id = entry.id;
                return Ok(node);
            }
        }
        self.lookup(p)
    }
    fn db(&self) -> Result<&Overlay> {
        self.overlay
            .as_ref()
            .ok_or(STATUS_MEDIA_WRITE_PROTECTED.into())
    }
    fn change(&self, f: &mut Item, size: u64, write: Option<(u64, &[u8])>) -> Result<()> {
        f.writable()?;
        if f.row.kind != 0 {
            return Err(STATUS_FILE_IS_A_DIRECTORY.into());
        }
        let mut row = f.row.clone();
        row.size = size;
        row.base = row.base.min(size);
        if row.created == 0 {
            row.created = row.time;
        }
        row.time = now();
        row.changed = row.time;
        row.attrs = attributes(row.attrs | 32, 0);
        if let Some((0, data)) = write
            && data.len() as u64 >= row.base
        {
            row.base = 0;
        }
        self.db()?
            .update(&row, write.map_or(size, |w| w.0), write.map(|w| w.1))
            .map_err(io)?;
        self.resize(row.app, f.row.size, row.size);
        f.row = row;
        f.modified = true;
        Ok(())
    }
    fn dest(map: &Tree, p: &str) -> Result<(u32, String, String)> {
        let dir = map
            .get(&key(parent(p)))
            .ok_or(STATUS_OBJECT_PATH_NOT_FOUND)?
            .read();
        if dir.row.app == 0 || dir.row.kind != 1 {
            return Err(STATUS_ACCESS_DENIED.into());
        }
        let n = name(p);
        let rel = if dir.row.path.is_empty() {
            n.into()
        } else {
            format!(r"{}\{n}", dir.row.path)
        };
        Ok((
            dir.row.app,
            rel,
            if dir.full.is_empty() {
                n.to_owned()
            } else {
                format!(r"{}\{n}", dir.full)
            },
        ))
    }
}
fn has_children(map: &Tree, k: &str) -> bool {
    let prefix = format!("{k}\\");
    map.range(prefix.clone()..)
        .next()
        .is_some_and(|(p, _)| p.starts_with(&prefix))
}

// Win32 FindFirstFile("*") needs a first entry even in an empty subdirectory.
// Dot entries precede every real name, including names sorting before ".".
fn directory_start<'a>(
    dir: &str,
    marker: &'a str,
    mut add: impl FnMut(&str, &str) -> Result<bool>,
) -> Result<Option<&'a str>> {
    if dir.is_empty() || !matches!(marker, "" | "." | "..") {
        return Ok(Some(marker));
    }
    if marker.is_empty() && !add(".", dir)? {
        return Ok(None);
    }
    if marker != ".." && !add("..", parent(dir))? {
        return Ok(None);
    }
    Ok(Some(""))
}

// Seek past descendant ranges rather than walking every file under a game
// for each parent query. Resume strictly after the last returned name.
fn children<T>(
    map: &BTreeMap<String, T>,
    folder: &str,
    marker: &str,
    mut visit: impl FnMut(&T) -> Result<bool>,
) -> Result<bool> {
    use std::ops::Bound::{Excluded, Unbounded};
    let prefix = if folder.is_empty() {
        String::new()
    } else {
        format!("{folder}\\")
    };
    let mut iter = map.range((Excluded(format!("{prefix}{marker}")), Unbounded));
    while let Some((path, node)) = iter.next() {
        let Some(rel) = path.strip_prefix(&prefix) else {
            break;
        };
        if let Some((first, _)) = rel.split_once('\\') {
            // ']' is the byte immediately following '\'. Include the boundary
            // itself since it may be a valid sibling name.
            iter = map.range(format!("{prefix}{first}]")..);
        } else if !visit(node)? {
            return Ok(false);
        }
    }
    Ok(true)
}
pub struct Drive(pub Arc<Volume>);
impl std::ops::Deref for Drive {
    type Target = Volume;
    fn deref(&self) -> &Volume {
        &self.0
    }
}
impl FileSystemContext for Drive {
    type FileContext = Node;
    fn get_security_by_name(
        &self,
        n: &U16CStr,
        _: Option<&mut [c_void]>,
        _: impl FnOnce(&U16CStr) -> Option<FileSecurity>,
    ) -> Result<FileSecurity> {
        let node = self.browse(&path(n)?, 0)?;
        let attributes = node.read().info().file_attributes;
        Ok(FileSecurity {
            attributes,
            reparse: false,
            sz_security_descriptor: 0,
        })
    }
    fn get_security(&self, _: &Node, _: Option<&mut [c_void]>) -> Result<u64> {
        Ok(0)
    }
    fn open(&self, n: &U16CStr, _: u32, access: u32, info: &mut OpenFileInfo) -> Result<Node> {
        let node = self.browse(&path(n)?, access)?;
        if self.overlay.is_none() && access & 0x10156 != 0 {
            return Err(STATUS_MEDIA_WRITE_PROTECTED.into());
        }
        let f = node.read();
        *info.as_mut() = f.info();
        if access & 0x20 != 0
            && f.asset.is_some()
            && !f.modified
            && f.row.path.to_ascii_lowercase().ends_with(".exe")
        {
            self.preload(f.row.app, Some(&f.row.path));
        }
        drop(f);
        Ok(node)
    }
    fn close(&self, _: Node) {}
    fn get_file_info(&self, node: &Node, info: &mut FileInfo) -> Result<()> {
        *info = node.read().info();
        Ok(())
    }
    fn flush(&self, node: Option<&Node>, info: &mut FileInfo) -> Result<()> {
        if let Some(node) = node {
            *info = node.read().info()
        }
        Ok(())
    }
    fn get_volume_info(&self, out: &mut VolumeInfo) -> Result<()> {
        out.set_volume_label("SteamFS");
        out.free_size = self.overlay.as_ref().map_or(0, Overlay::free_space);
        out.total_size = out.free_size.saturating_add(self.usage().0);
        Ok(())
    }
    fn read_directory(
        &self,
        node: &Node,
        _: Option<&U16CStr>,
        marker: DirMarker,
        buf: &mut [u8],
    ) -> Result<u32> {
        let dir = node.read().full.clone();
        let marker = marker
            .inner_as_cstr()
            .map(|n| key(&n.to_string_lossy()))
            .unwrap_or_default();
        let mut pos = 0;
        let mut add = |file: &str, info: FileInfo| -> Result<bool> {
            let mut entry = DirInfo::<255>::new();
            entry.set_name(name(file))?;
            *entry.file_info_mut() = info;
            Ok(entry.append_to_buffer(buf, &mut pos))
        };
        let Some(marker) = directory_start(&dir, &marker, |entry, path| {
            let info = if entry == "." {
                node.read().info()
            } else {
                self.browse(path, 0x80)?.read().info()
            };
            add(entry, info)
        })?
        else {
            return Ok(pos);
        };
        let complete = if let Some((root, rel)) = self.root_for(&dir)
            && let Some(index) = self.index(root).map_err(io)?
        {
            let full;
            let list = if rel.is_empty() {
                &index.top
            } else {
                full = self.subtree(root.app, &index).map_err(io)?;
                &*full
            };
            let mut info = node.read().info();
            children(&list.0, &key(rel), marker, |child| {
                info.file_attributes = if child.dir { 16 } else { 32 };
                info.file_size = child.size;
                info.allocation_size = child.size.next_multiple_of(4096);
                info.index_number = child.id;
                add(&child.path, info.clone())
            })?
        } else {
            children(&self.tree.read(), &key(&dir), marker, |child| {
                let f = child.read();
                add(&f.full, f.info())
            })?
        };
        if complete {
            DirInfo::<255>::finalize_buffer(buf, &mut pos);
        }
        Ok(pos)
    }
    fn read(&self, node: &Node, buf: &mut [u8], offset: u64) -> Result<u32> {
        let f = node.read();
        if f.removed {
            return Err(STATUS_FILE_DELETED.into());
        }
        let r = &f.row;
        if r.kind == 1 {
            return Err(STATUS_FILE_IS_A_DIRECTORY.into());
        }
        if buf.is_empty() {
            return Ok(0);
        }
        if offset >= r.size {
            return Err(STATUS_END_OF_FILE.into());
        }
        let n = buf.len().min((r.size - offset) as usize);
        let buf = &mut buf[..n];
        if let Some(link) = &f.link {
            buf.copy_from_slice(&link[offset as usize..offset as usize + n]);
            return Ok(n as u32);
        }
        if r.app == 0 {
            return Err(STATUS_ACCESS_DENIED.into());
        }
        let end = offset + n as u64;
        let ranges = if f.modified {
            self.db()?.ranges(r, offset, end).map_err(io)?
        } else {
            vec![]
        };
        let base = |a: u64, b: u64, out: &mut [u8]| -> Result<()> {
            if b <= a {
                return Ok(());
            }
            let span = &mut out[(a - offset) as usize..(b - offset) as usize];
            let count = (b.min(r.base).saturating_sub(a)) as usize;
            if count > 0 {
                // Fully local ranges can still be read while a game finishes saving.
                if self.session.status.borrow().is_some() {
                    return Err(STATUS_NETWORK_SESSION_EXPIRED.into());
                }
                let asset = f.asset.as_ref().ok_or(STATUS_IO_DEVICE_ERROR)?;
                if !f.modified
                    && let Some(tx) = self
                        .preloads
                        .lock()
                        .get(&r.app)
                        .and_then(|p| p.record.clone())
                    && !tx.is_closed()
                {
                    let chunks = &asset.file.chunks;
                    let first = chunks
                        .partition_point(|c| c.offset + u64::from(c.uncompressed_length) <= a);
                    for c in chunks[first..]
                        .iter()
                        .take_while(|c| c.offset < a + count as u64)
                    {
                        if let Ok(id) = c.chunk_id.as_slice().try_into() {
                            let _ = tx.try_send(id);
                        }
                    }
                }
                self.runtime
                    .block_on(self.reader.read(asset, a, &mut span[..count]))
                    .map_err(io)?;
                if self.session.status.borrow().is_some() {
                    return Err(STATUS_NETWORK_SESSION_EXPIRED.into());
                }
            }
            span[count..].fill(0);
            Ok(())
        };
        let mut cursor = offset;
        for (start, bytes) in ranges {
            let from = start.max(cursor);
            let to = end.min(start + bytes.len() as u64);
            if to <= from {
                continue;
            }
            base(cursor, from, buf)?;
            buf[(from - offset) as usize..(to - offset) as usize]
                .copy_from_slice(&bytes[(from - start) as usize..(to - start) as usize]);
            cursor = to;
        }
        base(cursor, end, buf)?;
        Ok(n as u32)
    }

    fn create(
        &self,
        n: &U16CStr,
        opts: u32,
        _: u32,
        attrs: u32,
        _: Option<&[c_void]>,
        _: u64,
        _: Option<&[u8]>,
        _: bool,
        info: &mut OpenFileInfo,
    ) -> Result<Node> {
        let p = path(n)?;
        self.resolve(&p)?;
        let mut tree = self.tree.write();
        if tree.contains_key(&key(&p)) {
            return Err(STATUS_OBJECT_NAME_COLLISION.into());
        }
        let (app, rel, full) = Volume::dest(&tree, &p)?;
        let mut r = Row::empty(app, rel, (opts & 1) as i32);
        r.attrs = attributes(attrs | r.attrs, r.kind);
        self.db()?.update(&r, 0, None).map_err(io)?;
        let node = item(&full, r);
        node.write().modified = true;
        *info.as_mut() = node.read().info();
        tree.insert(key(&p), node.clone());
        Ok(node)
    }
    fn overwrite(
        &self,
        n: &Node,
        _: u32,
        _: bool,
        _: u64,
        _: Option<&[u8]>,
        info: &mut FileInfo,
    ) -> Result<()> {
        let mut f = n.write();
        self.change(&mut f, 0, None)?;
        *info = f.info();
        Ok(())
    }
    fn set_file_size(&self, n: &Node, size: u64, alloc: bool, info: &mut FileInfo) -> Result<()> {
        let mut f = n.write();
        if !alloc || size < f.row.size {
            self.change(&mut f, size, None)?
        }
        *info = f.info();
        Ok(())
    }
    fn set_basic_info(
        &self,
        n: &Node,
        attrs: u32,
        created: u64,
        accessed: u64,
        write: u64,
        changed: u64,
        info: &mut FileInfo,
    ) -> Result<()> {
        let mut f = n.write();
        f.writable()?;
        let mut r = f.row.clone();
        let old = f.info();
        let time = |value: u64, previous| match value {
            1..=0x7fff_ffff_ffff_ffff => value,
            _ => previous,
        };
        r.created = time(created, old.creation_time);
        r.accessed = time(accessed, old.last_access_time);
        r.time = time(write, r.time);
        r.changed = time(changed, old.change_time);
        if attrs != u32::MAX && attrs != 0 {
            r.attrs = attributes(attrs, r.kind);
        }
        self.db()?.update(&r, r.size, None).map_err(io)?;
        f.row = r;
        f.modified = true;
        *info = f.info();
        Ok(())
    }
    fn write(
        &self,
        n: &Node,
        bytes: &[u8],
        offset: u64,
        append: bool,
        constrained: bool,
        info: &mut FileInfo,
    ) -> Result<u32> {
        let mut f = n.write();
        let size = f.row.size;
        let pos = if append { size } else { offset };
        let count = if constrained {
            bytes.len().min(size.saturating_sub(pos) as usize)
        } else {
            bytes.len()
        };
        if count != 0 {
            let end = pos
                .checked_add(count as u64)
                .ok_or(STATUS_INVALID_PARAMETER)?;
            let same = end <= f.row.base
                && !f.modified
                && f.asset
                    .as_ref()
                    .is_some_and(|a| self.reader.matches(a, pos, &bytes[..count]));
            if !same {
                self.change(&mut f, size.max(end), Some((pos, &bytes[..count])))?;
            }
        }
        *info = f.info();
        Ok(count as u32)
    }
    fn set_delete(&self, n: &Node, _: &U16CStr, delete: bool) -> Result<()> {
        if !delete {
            return Ok(());
        }
        self.db()?;
        let tree = self.tree.read();
        let f = n.read();
        f.writable()?;
        if f.row.kind == 1 && has_children(&tree, &key(&f.full)) {
            return Err(STATUS_DIRECTORY_NOT_EMPTY.into());
        }
        Ok(())
    }
    fn cleanup(&self, n: &Node, _: Option<&U16CStr>, flags: u32) {
        if flags & 1 == 0 {
            return;
        }
        let Some(db) = &self.overlay else { return };
        let mut tree = self.tree.write();
        let mut f = n.write();
        let k = key(&f.full);
        if f.writable().is_err()
            || has_children(&tree, &k)
            || !tree.get(&k).is_some_and(|x| Arc::ptr_eq(x, n))
        {
            return;
        }
        if db.remove(&f.row, None).map_err(io).is_ok() {
            tree.remove(&k);
            self.resize(f.row.app, f.row.size, 0);
            f.removed = true
        }
    }
    fn rename(&self, n: &Node, _: &U16CStr, dest: &U16CStr, replace: bool) -> Result<()> {
        let p = path(dest)?;
        let mut tree = self.tree.write();
        let (app, rel, full) = Volume::dest(&tree, &p)?;
        let mut f = n.write();
        f.writable()?;
        let old = key(&f.full);
        let target = key(&p);
        let prefix = format!("{old}\\");
        if app != f.row.app || target.starts_with(&prefix) {
            return Err(STATUS_ACCESS_DENIED.into());
        }
        let other = tree.get(&target).filter(|x| !Arc::ptr_eq(x, n)).cloned();
        let mut victim = other.as_ref().map(|x| x.write());
        if let Some(v) = &victim {
            v.writable()?;
            if !replace {
                return Err(STATUS_OBJECT_NAME_COLLISION.into());
            }
            if v.row.kind != 0 || f.row.kind != 0 {
                return Err(STATUS_ACCESS_DENIED.into());
            }
        }
        let mut r = f.row.clone();
        r.path = rel;
        if f.row.kind == 1 {
            let children: Vec<_> = tree
                .range(prefix.clone()..)
                .take_while(|(k, _)| k.starts_with(&prefix))
                .map(|(k, node)| (k.clone(), node.clone()))
                .collect();
            let mut guards: Vec<_> = children.iter().map(|(_, node)| node.write()).collect();
            let mut moves = vec![(f.row.clone(), r.clone())];
            let depth = f.row.path.split('\\').count();
            for child in &guards {
                child.writable()?;
                let mut next = child.row.clone();
                let suffix = child.row.path.split('\\').skip(depth).collect::<Vec<_>>();
                next.path = format!(r"{}\{}", r.path, suffix.join("\\"));
                moves.push((child.row.clone(), next));
            }
            self.db()?.move_tree(&moves).map_err(io)?;
            let depth = f.full.split('\\').count();
            for ((k, node), child) in children.iter().zip(&mut guards) {
                tree.remove(k);
                let suffix = child.full.split('\\').skip(depth).collect::<Vec<_>>();
                let tail = suffix.join("\\");
                child.full = format!(r"{full}\{tail}");
                child.row.path = format!(r"{}\{tail}", r.path);
                tree.insert(key(&child.full), node.clone());
            }
        } else {
            self.db()?.remove(&f.row, Some(&r)).map_err(io)?;
        }
        if let Some(v) = victim.as_mut() {
            self.resize(v.row.app, v.row.size, 0);
            v.removed = true;
        }
        tree.remove(&old);
        tree.insert(target, n.clone());
        f.full = full;
        f.row = r;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn separate_only_tools_sharing_game_paths() {
        let games = [super::key("Shared")].into_iter().collect();
        assert!(super::separate_tool(true, "shared", &games));
        assert!(!super::separate_tool(false, "Shared", &games));
        assert!(!super::separate_tool(true, "Standalone", &games));
    }
    use super::*;
    #[test]
    fn empty_directory_entries_and_page_boundaries() {
        let mut entries = Vec::new();
        let mut page = |marker, capacity| {
            entries.clear();
            let next = directory_start(r"data\saves", marker, |entry, path| {
                if entries.len() == capacity {
                    return Ok(false);
                }
                entries.push(format!("{entry}={path}"));
                Ok(true)
            })
            .unwrap();
            (next, entries.clone())
        };
        assert_eq!(page("", 1), (None, vec![r".=data\saves".into()]));
        assert_eq!(page(".", 1), (Some(""), vec!["..=data".into()]));
        assert_eq!(page("..", 1), (Some(""), vec![]));
        assert_eq!(page("!first", 1), (Some("!first"), vec![]));
        assert_eq!(
            directory_start("", "", |_, _| unreachable!()).unwrap(),
            Some("")
        );
    }
    #[test]
    fn directory_pages_skip_subtrees_without_losing_siblings() {
        let map = [
            "",
            "A",
            "A.B",
            r"A\1",
            r"A\2",
            r"A\Z\child",
            "A]",
            "AB",
            "B",
        ]
        .into_iter()
        .map(|p| (p.to_owned(), p))
        .collect();
        let mut got = Vec::new();
        children(&map, "", "", |s| {
            got.push(*s);
            Ok(true)
        })
        .unwrap();
        assert_eq!(got, ["A", "A.B", "AB", "A]", "B"]);
        got.clear();
        children(&map, "", "A.B", |s| {
            got.push(*s);
            Ok(true)
        })
        .unwrap();
        assert_eq!(got, ["AB", "A]", "B"]);
        got.clear();
        children(&map, "A", "1", |s| {
            got.push(*s);
            Ok(true)
        })
        .unwrap();
        assert_eq!(got, [r"A\2"]);
    }
    #[test]
    fn manifest_failure_can_recover() {
        let mut state = LoadState::default();
        assert!(
            state
                .get(|| anyhow::bail!("temporarily unavailable"))
                .is_err()
        );
        assert!(state.get(|| panic!("repeated request")).is_err());
        state.failure.as_mut().unwrap().0 -= std::time::Duration::from_secs(4);
        let first = state.get(|| Ok(Details::default())).unwrap();
        let second = state.get(|| panic!("already loaded")).unwrap();
        assert!(Arc::ptr_eq(&first, &second));
    }

    #[test]
    #[ignore = "live SteamFS login, downloads a sample of CS2 game chunks"]
    fn cs2_launch_cache_probe() -> anyhow::Result<()> {
        use crate::reader::{LARGE_FILE, LOW_PRIORITY_FILE, MIB};
        let rt = tokio::runtime::Runtime::new()?;
        let session = Arc::new(rt.block_on(Session::connect(crate::steam::SignIn::Saved, None))?);
        let make = || {
            let _enter = rt.enter();
            Reader::new(crate::predict::Mode::Auto, 128, 16)
        };
        let reader = make();
        let title = "Counter-Strike 2";
        let volume = Volume::library(
            rt.handle().clone(),
            session,
            reader.clone(),
            vec![(730, title.into())],
            None,
        );
        volume.inspect(&folder(730, title))?;
        let assets: Vec<_> = volume
            .tree
            .read()
            .values()
            .filter_map(|n| n.read().asset.clone())
            .collect();
        // Replay offsets against actual compressed chunk boundaries without fetching game data.
        if let Some(trace) = std::env::var_os("STEAMFS_READ_TRACE") {
            let paths: std::collections::HashMap<_, _> = assets
                .iter()
                .map(|a| (a.file.file_name.replace('\\', "/").to_lowercase(), &a.file))
                .collect();
            let mut seen = std::collections::HashSet::new();
            let mut learned = Vec::<launch::Id>::new();
            let (mut requests, mut hits, mut skipped, mut old_wire, mut wire, mut ram) =
                (0, 0, 0, 0u64, 0u64, 0u64);
            for line in std::fs::read_to_string(trace)?.lines() {
                let mut fields = line.splitn(3, '\t');
                let offset = fields.next().context("offset")?.parse::<u64>()?;
                let end = offset.saturating_add(fields.next().context("length")?.parse::<u64>()?);
                let path = fields
                    .next()
                    .context("path")?
                    .replace('\\', "/")
                    .to_lowercase();
                let Some(f) = paths.get(&path) else {
                    skipped += 1;
                    continue;
                };
                let first = f
                    .chunks
                    .partition_point(|c| c.offset + u64::from(c.uncompressed_length) <= offset);
                let mut hit = true;
                for c in f.chunks[first..].iter().take_while(|c| c.offset < end) {
                    let fresh = seen.insert(&c.chunk_id);
                    if fresh || f.total_size >= LARGE_FILE {
                        old_wire += u64::from(c.compressed_length);
                    }
                    if fresh {
                        if f.total_size >= LARGE_FILE {
                            learned.push(c.chunk_id.as_slice().try_into()?);
                        }
                        hit = false;
                        wire += u64::from(c.compressed_length);
                        ram += u64::from(c.uncompressed_length);
                    }
                }
                requests += 1;
                hits += usize::from(hit);
            }
            println!(
                "Unlimited demand replay: {requests} matched, {skipped} unmatched, {hits} full hits, {} chunks, {old_wire} old bytes, {wire} new bytes, {ram} decoded bytes",
                seen.len()
            );
            ensure!(requests > 0 && !seen.is_empty());
            if std::env::var_os("STEAMFS_PROBE_HISTORY").is_some() {
                let archives: Vec<_> = assets
                    .iter()
                    .filter(|a| a.file.total_size >= LARGE_FILE)
                    .cloned()
                    .collect();
                let sample = &learned[..learned.len().min(1024)];
                let parallel = crate::number("STEAMFS_TRANSFERS", 32, 2, 64)?;
                let r = {
                    let _enter = rt.enter();
                    Reader::new(crate::predict::Mode::Auto, 2048, parallel)
                };
                let t = std::time::Instant::now();
                rt.block_on(r.warm(archives, sample, volume.index_stop.subscribe()));
                let elapsed = t.elapsed().as_secs_f64();
                let stats = r.snapshot();
                println!(
                    "History sample {:.1} MiB/s over {elapsed:.2}s, {}",
                    stats.wire as f64 / MIB as f64 / elapsed,
                    r.stats()
                );
                ensure!(
                    stats.issued == sample.len() as u64 && stats.errors == 0 && !sample.is_empty()
                );
                if std::env::var_os("STEAMFS_SEED_HISTORY").is_some() {
                    use std::io::Write;
                    let dir = crate::steam::home()?
                        .join("metadata")
                        .join(&volume.session.profile);
                    std::fs::create_dir_all(&dir)?;
                    let mut tmp = tempfile::NamedTempFile::new_in(&dir)?;
                    tmp.write_all(learned.as_flattened())?;
                    tmp.persist_noclobber(dir.join("730.launch"))?;
                    println!("Saved {} archive IDs", learned.len());
                }
            }
            return Ok(());
        }
        if std::env::var_os("STEAMFS_COMPARE_TRANSFERS").is_some() {
            use futures::{StreamExt, stream};
            let archive = assets
                .iter()
                .max_by_key(|f| f.file.total_size)
                .context("No archive")?;
            ensure!(archive.file.total_size >= LARGE_FILE);
            let tiny: Vec<_> = assets
                .iter()
                .filter(|a| (4096..=256 * 1024).contains(&a.file.total_size))
                .take(32)
                .collect();
            ensure!(tiny.len() == 32);
            for slots in [16, 32, 64, 64, 32, 16] {
                let r = {
                    let _enter = rt.enter();
                    Reader::new(crate::predict::Mode::Demand, 512, slots)
                };
                let mut out = vec![0; 64 * MIB];
                let start = std::time::Instant::now();
                let mut times = rt.block_on(async {
                    let bulk = r.read(archive, 0, &mut out);
                    let reads = stream::iter(&tiny)
                        .map(|file| async {
                            let mut buf = [0; 4096];
                            let t = std::time::Instant::now();
                            r.read(file, 0, &mut buf).await?;
                            Ok::<_, anyhow::Error>(t.elapsed())
                        })
                        .buffer_unordered(8)
                        .collect::<Vec<_>>();
                    let (result, samples) = tokio::join!(biased;bulk,reads);
                    result?;
                    samples.into_iter().collect::<anyhow::Result<Vec<_>>>()
                })?;
                let seconds = start.elapsed().as_secs_f64();
                times.sort();
                let stats = r.snapshot();
                println!(
                    "{slots} slots: {seconds:.3}s, {:.1} MiB/s wire, tiny median {:?} p95 {:?}, errors {}",
                    stats.wire as f64 / MIB as f64 / seconds,
                    times[16],
                    times[30],
                    stats.errors
                );
            }
        }
        let mut files: Vec<_> = assets
            .iter()
            .filter(|a| (262145..=2 * MIB as u64).contains(&a.file.total_size))
            .cloned()
            .collect();
        files.truncate(16);
        ensure!(files.len() >= 4);

        println!(
            "{} files, {} eligible, {} sample files",
            assets.len(),
            assets
                .iter()
                .filter(|a| a.file.total_size < LARGE_FILE)
                .count(),
            files.len()
        );
        let cold = make();
        let sample = |r: &Arc<Reader>| -> anyhow::Result<_> {
            let start = std::time::Instant::now();
            let mut data = Vec::new();
            for (i, f) in files.iter().rev().enumerate() {
                let mut buf = [0; 4096];
                rt.block_on(r.read(
                    f,
                    (i as u64 * 104729 + 7919) % (f.file.total_size - 4096),
                    &mut buf,
                ))?;
                data.push(buf);
            }
            println!("Sample {:?} {}", start.elapsed(), r.stats());
            Ok(data)
        };
        let expected = sample(&cold)?;
        rt.block_on(reader.warm(files.clone(), &[], volume.index_stop.subscribe()));
        let before = reader.snapshot();
        assert_eq!(expected, sample(&reader)?);
        assert_eq!(reader.snapshot().misses, before.misses);
        for range in [LARGE_FILE..LOW_PRIORITY_FILE, LOW_PRIORITY_FILE..u64::MAX] {
            let large = assets
                .iter()
                .find(|f| {
                    range.contains(&f.file.total_size)
                        && f.file.chunks.len() > 2
                        && f.file.chunks[0].uncompressed_length >= 5120
                        && f.file.chunks[1].uncompressed_length >= 2048
                        && f.file.chunks[0].chunk_id != f.file.chunks[1].chunk_id
                })
                .context("No archive in size class")?;
            let chunks = &large.file.chunks;
            for (offset, n) in [(1024, 1), (chunks[1].offset - 2048, 2)] {
                let r = make();
                let mut first = [0; 4096];
                let mut second = [0; 4096];
                let start = std::time::Instant::now();
                rt.block_on(r.read(large, offset, &mut first))?;
                let cold = start.elapsed();
                let once = r.snapshot();
                let start = std::time::Instant::now();
                rt.block_on(r.read(large, offset, &mut second))?;
                println!(
                    "Archive {} bytes: cold {cold:?}, repeat {:?}",
                    large.file.total_size,
                    start.elapsed()
                );
                let twice = r.snapshot();
                assert_eq!(first, second);
                assert_eq!(once.misses, n as u64);
                assert_eq!(
                    once.wire,
                    chunks[..n]
                        .iter()
                        .map(|c| u64::from(c.compressed_length))
                        .sum::<u64>()
                );
                assert_eq!(twice.hits, n as u64);
                println!(
                    "4096 bytes at {offset}, {n} of {} chunks, {} compressed bytes",
                    chunks.len(),
                    once.wire
                );
                assert_eq!(
                    (once.wire, once.misses, once.bytes),
                    (twice.wire, twice.misses, twice.bytes)
                );
            }
        }
        Ok(())
    }

    #[test]
    #[ignore = "requires a saved SteamFS login and CS2 access"]
    fn inspect_cs2_without_game_downloads() -> anyhow::Result<()> {
        let rt = tokio::runtime::Runtime::new()?;
        let session = Arc::new(rt.block_on(Session::connect(crate::steam::SignIn::Saved, None))?);
        let reader = {
            let _enter = rt.enter();
            Reader::new(crate::predict::Mode::NextChunk, 32, 8)
        };
        let title = "Counter-Strike 2";
        let dir = folder(730, title);
        let volume = Volume::library(
            rt.handle().clone(),
            session,
            reader.clone(),
            vec![(730, title.into())],
            None,
        );
        let (a, b) = std::thread::scope(|scope| {
            let other = scope.spawn(|| volume.inspect(&dir));
            (volume.inspect(&dir), other.join().unwrap())
        });
        let details = a?;
        assert!(Arc::ptr_eq(&details, &b?));
        println!(
            "{} restricted, {} virtual bytes, targets {:?}",
            details.restricted, details.size, details.executables
        );
        let target = details
            .executables
            .iter()
            .find(|p| p.to_ascii_lowercase().ends_with(r"\cs2.exe"))
            .context("Missing CS2 launch entry")?;
        volume.validate_launch(&dir, target)?;
        for invalid in [
            r"C:\local.exe",
            r"..\evil.exe",
            r"\\net\share\game.exe",
            "other.exe",
        ] {
            assert!(volume.validate_launch(&dir, invalid).is_err());
        }
        let node = volume.lookup(&format!(r"{dir}\Files\{target}"))?;
        node.write().modified = true;
        assert!(volume.validate_launch(&dir, target).is_err());
        let stats = reader.snapshot();
        assert_eq!((stats.misses, stats.issued, stats.wire), (0, 0, 0));
        Ok(())
    }
}
