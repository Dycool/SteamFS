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
impl Item {
    fn info(&self) -> FileInfo {
        let r = &self.row;
        FileInfo {
            file_attributes: if r.kind == 1 { 16 } else { 32 },
            file_size: r.size,
            allocation_size: r.size.next_multiple_of(4096),
            index_number: self.id,
            creation_time: r.time,
            last_access_time: r.time,
            last_write_time: r.time,
            change_time: r.time,
            ..Default::default()
        }
    }
    fn writable(&self) -> Result<()> {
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
    app: u32,
    prefix: String,
    loaded: parking_lot::Mutex<LoadState>,
}
pub struct Volume {
    runtime: Handle,
    session: Arc<Session>,
    reader: Arc<Reader>,
    overlay: Option<Overlay>,
    tree: RwLock<Tree>,
    roots: HashMap<String, Root>,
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
                    app,
                    prefix,
                    loaded: Default::default(),
                },
            );
        }
        Self {
            runtime,
            session,
            reader,
            overlay,
            tree: RwLock::new(tree),
            roots,
            closing: Default::default(),
        }
    }
    pub fn load(&self, app: u32, prefix: &str, only: Option<u32>) -> anyhow::Result<Details> {
        let crate::steam::Content {
            depots,
            restricted,
            executables,
        } = self.runtime.block_on(self.session.load(app, only))?;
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
                let relative = f.file_name.replace('/', r"\");
                if !clean(&relative)
                    || f.flags.contains(EDepotFileFlag::Symlink)
                    || f.link_target.as_ref().is_some_and(|p| !p.is_empty())
                {
                    continue;
                }
                let is_dir = f.flags.contains(EDepotFileFlag::Directory);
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
            let original = map.clone();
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
                let asset = if r.base > 0 {
                    let base = original
                        .get(&key(&full(&r.source)))
                        .context("Local changes require a missing base")?
                        .read();
                    ensure!(
                        base.row.hash == r.hash && r.base <= base.row.size,
                        "Base changed. Local writes preserved"
                    );
                    Some(base.asset.clone().context("Missing base")?)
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
            for p in map.keys() {
                if parent(p) != key(prefix) {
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
        for node in map.values() {
            let f = node.read();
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
        self.tree.write().extend(map);
        Ok(details)
    }
    fn ensure_loaded(&self, root: &Root) -> anyhow::Result<Arc<Details>> {
        root.loaded
            .lock()
            .get(|| self.load(root.app, &root.prefix, None))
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
        let p = key(&format!(r"{dir}\Files\{exe}"));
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
        let Some(root) = self.roots.get(&key(p.split('\\').next().unwrap_or(""))) else {
            return Ok(());
        };
        let k = key(p);
        if k != key(&root.prefix) && !k.starts_with(&format!("{}\\", key(&root.prefix))) {
            return Ok(());
        }
        self.ensure_loaded(root).map_err(io)?;
        Ok(())
    }
    fn lookup(&self, p: &str) -> Result<Node> {
        if p.matches('\\').count() >= 2 {
            self.resolve(p)?;
        }
        self.tree
            .read()
            .get(&key(p))
            .cloned()
            .ok_or(STATUS_OBJECT_NAME_NOT_FOUND.into())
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
        row.time = now();
        self.db()?
            .update(&row, write.map_or(size, |w| w.0), write.map(|w| w.1))
            .map_err(io)?;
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
        Ok((dir.row.app, rel, format!(r"{}\{n}", dir.full)))
    }
}
fn has_children(map: &Tree, k: &str) -> bool {
    let prefix = format!("{k}\\");
    map.range(prefix.clone()..)
        .next()
        .is_some_and(|(p, _)| p.starts_with(&prefix))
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
        let node = self.lookup(&path(n)?)?;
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
        let node = self.lookup(&path(n)?)?;
        if self.overlay.is_none() && access & 0x10006 != 0 {
            return Err(STATUS_MEDIA_WRITE_PROTECTED.into());
        }
        *info.as_mut() = node.read().info();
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
        out.total_size = out.free_size.saturating_add(
            self.tree
                .read()
                .values()
                .map(|entry| entry.read().row.size)
                .fold(0, u64::saturating_add),
        );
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
        self.resolve(&dir)?;
        let marker = marker
            .inner_as_cstr()
            .map(|n| key(&n.to_string_lossy()))
            .unwrap_or_default();
        let tree = self.tree.read();
        let folder = key(&dir);
        let prefix = if dir.is_empty() {
            String::new()
        } else {
            format!("{folder}\\")
        };
        let mut pos = 0;
        for (path, child) in tree.range(prefix.clone()..) {
            if !path.starts_with(&prefix) {
                break;
            }
            if path.is_empty() || parent(path) != folder || name(path) <= marker.as_str() {
                continue;
            }
            let f = child.read();
            let mut entry = DirInfo::<255>::new();
            entry.set_name(name(&f.full))?;
            *entry.file_info_mut() = f.info();
            if !entry.append_to_buffer(buf, &mut pos) {
                return Ok(pos);
            }
        }
        DirInfo::<255>::finalize_buffer(buf, &mut pos);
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
                self.runtime
                    .block_on(self.reader.read(
                        f.asset.as_ref().ok_or(STATUS_IO_DEVICE_ERROR)?,
                        a,
                        &mut span[..count],
                    ))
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
        _: u32,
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
        let r = Row::empty(app, rel, (opts & 1) as i32);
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
        _: u32,
        _: u64,
        _: u64,
        write: u64,
        _: u64,
        info: &mut FileInfo,
    ) -> Result<()> {
        let mut f = n.write();
        f.writable()?;
        if write != 0 && write <= i64::MAX as u64 {
            let mut r = f.row.clone();
            r.time = write;
            self.db()?.update(&r, r.size, None).map_err(io)?;
            f.row = r;
            f.modified = true;
        }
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
        if app != f.row.app || has_children(&tree, &old) {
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
        self.db()?.remove(&f.row, Some(&r)).map_err(io)?;
        if let Some(v) = victim.as_mut() {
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
    use super::*;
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
