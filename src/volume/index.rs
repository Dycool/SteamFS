//! Listing data only. No chunk descriptors, file contents, keys or tokens.
//! Reuse only within a signed-in account and a matching ordered manifest set.
use super::{IDS, clean, key, name, parent};
use anyhow::{Context, Result, ensure};
use flate2::{Compression, read::ZlibDecoder, write::ZlibEncoder};
use std::{
    collections::BTreeMap,
    io::{BufRead, BufReader, Read, Write},
    path::Path,
    sync::{Arc, atomic::Ordering},
};

#[derive(Clone)]
pub(super) struct Entry {
    pub path: String,
    pub size: u64,
    pub dir: bool,
    pub id: u64,
}

#[derive(Clone, Default)]
pub(super) struct List(pub BTreeMap<String, Entry>);
impl List {
    pub fn add(&mut self, path: &str, dir: bool, size: u64) -> Result<()> {
        ensure!(
            clean(path) && size <= i64::MAX as u64,
            "Invalid folder metadata"
        );
        let mut p = path;
        while !p.is_empty() {
            let directory = dir || p != path;
            let k = key(p);
            if let Some(old) = self.0.get(&k) {
                ensure!(old.dir == directory, "File/directory conflict");
                if directory {
                    break;
                }
            }
            self.0.insert(
                k,
                Entry {
                    path: p.into(),
                    dir: directory,
                    size: if directory { 0 } else { size },
                    id: 0,
                },
            );
            p = parent(p);
        }
        Ok(())
    }
    pub fn from_content(content: crate::steam::Content) -> Result<Self> {
        let mut list = Self::default();
        for (_, manifest) in content.depots {
            for file in manifest.files {
                if let Some((path, dir)) = super::manifest_path(&file) {
                    list.add(&path, dir, file.total_size)?;
                }
            }
        }
        Ok(list)
    }
    fn encode(&self, version: &[(u32, u64)]) -> Result<Vec<u8>> {
        let mut w = ZlibEncoder::new(Vec::new(), Compression::fast());
        let bytes = self
            .0
            .values()
            .try_fold(0u64, |sum, e| sum.checked_add(e.size))
            .context("Game size overflow")?;
        writeln!(w, "SteamFS1 {version:?}\n{bytes}\n{}", self.0.len())?;
        // Put Files\* first so a remount doesn't rebuild a tree of every file.
        for top in [true, false] {
            for entry in self.0.values().filter(|e| (name(&e.path) == e.path) == top) {
                // Control characters (including tabs and newlines) are invalid in clean().
                writeln!(w, "{}\t{}\t{}", u8::from(entry.dir), entry.size, entry.path)?;
            }
            if top {
                writeln!(w)?;
            }
        }
        Ok(w.finish()?)
    }
    fn decode(bytes: &[u8], version: &[(u32, u64)], base: Option<u64>) -> Result<(Self, u64, u64)> {
        let mut lines = BufReader::new(ZlibDecoder::new(bytes).take(256 * 1024 * 1024)).lines();
        ensure!(
            lines.next().transpose()?.as_deref() == Some(format!("SteamFS1 {version:?}").as_str()),
            "Manifest set changed"
        );
        let total = lines.next().context("Missing size")??.parse()?;
        let count: u32 = lines.next().context("Missing count")??.parse()?;
        let start = base.unwrap_or_else(|| IDS.fetch_add(count.into(), Ordering::Relaxed));
        let mut list = Self::default();
        for line in lines {
            let line = line?;
            if line.is_empty() {
                if base.is_none() {
                    return Ok((list, total, start));
                }
                continue;
            }
            let (dir, tail) = line.split_once('\t').context("Missing type")?;
            let (size, path) = tail.split_once('\t').context("Missing path")?;
            let size: u64 = size.parse()?;
            ensure!(
                clean(path) && size <= i64::MAX as u64 && matches!(dir, "0" | "1"),
                "Invalid entry"
            );
            let id = start + list.0.len() as u64;
            list.0.insert(
                key(path),
                Entry {
                    path: path.into(),
                    size,
                    dir: dir == "1",
                    id,
                },
            );
        }
        ensure!(
            base.is_some() && list.0.len() == count as usize,
            "Incomplete folder index"
        );
        Ok((list, total, start))
    }
}

// Top-level listings are always ready. Keep the much larger subtrees compressed
// until Explorer enters one. File opens still go through the real manifest.
pub(super) struct Index {
    pub top: List,
    pub bytes: u64,
    packed: Vec<u8>,
    start: u64,
    pub(super) version: Vec<(u32, u64)>,
}
impl Index {
    fn build(packed: Vec<u8>, version: Vec<(u32, u64)>) -> Result<Self> {
        let (top, bytes, start) = List::decode(&packed, &version, None)?;
        Ok(Self {
            top,
            bytes,
            packed,
            start,
            version,
        })
    }
    // A depot ID of zero is reserved. The marker makes a partial listing
    // ineligible for ACF generation even when all public versions match.
    pub fn partial_version(mut public: Vec<(u32, u64)>) -> Vec<(u32, u64)> {
        public.push((0, 0));
        public
    }
    pub fn listing(path: &Path, public: &[(u32, u64)]) -> Result<Self> {
        if let Ok(complete) = Self::read(path, public) {
            return Ok(complete);
        }
        ensure!(
            path.metadata()?.modified()?.elapsed()?.as_secs() < 86400,
            "Refresh partial listing"
        );
        Self::read(path, &Self::partial_version(public.to_vec()))
    }
    pub fn memory(list: List, version: Vec<(u32, u64)>) -> Result<Self> {
        Self::build(list.encode(&version)?, version)
    }
    pub fn read(path: &Path, version: &[(u32, u64)]) -> Result<Self> {
        let bytes = std::fs::read(path)?;
        ensure!(bytes.len() >= 32, "Incomplete index");
        let (digest, packed) = bytes.split_at(32);
        use sha2::{Digest, Sha256};
        ensure!(
            Sha256::digest(packed)[..] == *digest,
            "Invalid index checksum"
        );
        Self::build(packed.to_vec(), version.to_vec())
    }
    pub fn new(path: &Path, version: Vec<(u32, u64)>, list: List) -> Result<Self> {
        let packed = list.encode(&version)?;
        // An unwritable index must not prevent browsing.
        let save = || -> Result<()> {
            use sha2::{Digest, Sha256};
            let dir = path.parent().context("Index location")?;
            std::fs::create_dir_all(dir)?;
            let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
            tmp.write_all(&Sha256::digest(&packed))?;
            tmp.write_all(&packed)?;
            tmp.persist(path)?;
            Ok(())
        };
        if let Err(e) = save() {
            eprintln!("Could not save folder metadata: {e}");
        }
        Self::build(packed, version)
    }
    pub fn full(&self) -> Result<Arc<List>> {
        Ok(Arc::new(
            List::decode(&self.packed, &self.version, Some(self.start))?.0,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn partial_listing_cannot_claim_a_complete_version() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("partial.idx");
        let v = vec![(3, 4), (5, 6)];
        let mut list = List::default();
        list.add(r"bin\game.exe", false, 123)?;
        Index::new(&path, Index::partial_version(v.clone()), list)?;
        let cached = Index::listing(&path, &v)?;
        assert_ne!(cached.version, v);
        assert_eq!(cached.bytes, 123);
        assert!(Index::listing(&path, &[(3, 4), (5, 7)]).is_err());
        assert!(Index::read(&path, &v).is_err());
        Ok(())
    }
    #[test]
    fn compact_index_roundtrip_and_invalidation() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("42.idx");
        let mut list = List::default();
        list.add(r"Bin\game.exe", false, 123)?;
        list.add(r"bin\GAME.exe", false, 150)?;
        list.add(r"Bin\Sub\a.bin", false, 10)?;
        list.add("Empty", true, 0)?;
        assert!(list.add("bin", false, 100).is_err());
        assert!(list.add(r"..\oops", false, 1).is_err());
        let index = Index::new(&path, vec![(2, 3)], list)?;
        assert_eq!(index.bytes, 160);
        assert_eq!(index.top.0.len(), 2);
        let restored = Index::read(&path, &[(2, 3)])?;
        assert_eq!(restored.bytes, 160);
        assert_eq!(restored.full()?.0[r"BIN\GAME.EXE"].size, 150);
        assert!(Index::read(&path, &[(2, 4)]).is_err());
        assert!(Index::read(&path, &[]).is_err());
        std::fs::write(&path, b"broken")?;
        assert!(Index::read(&path, &[(2, 3)]).is_err());
        Ok(())
    }
}
