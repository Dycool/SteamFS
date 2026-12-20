use anyhow::{Result, ensure};
use parking_lot::Mutex;
use rusqlite::{Connection, Transaction, params};
use std::{
    fs::{self, File},
    os::windows::fs::OpenOptionsExt,
    path::Path,
    time::UNIX_EPOCH,
};

pub fn now() -> u64 {
    116444736000000000 + UNIX_EPOCH.elapsed().unwrap_or_default().as_nanos() as u64 / 100
}
#[derive(Clone, Debug)]
pub struct Row {
    pub app: u32,
    pub path: String,
    pub kind: i32,
    pub source: String,
    pub hash: String,
    pub base: u64,
    pub size: u64,
    pub time: u64,
    pub attrs: u32,
    pub created: u64,
    pub accessed: u64,
    pub changed: u64,
}
impl Row {
    pub fn empty(app: u32, path: String, kind: i32) -> Self {
        Self {
            app,
            path,
            kind,
            source: String::new(),
            hash: String::new(),
            base: 0,
            size: 0,
            time: now(),
            attrs: if kind == 1 { 16 } else { 32 },
            created: 0,
            accessed: 0,
            changed: 0,
        }
    }
    fn save(&self, t: &Transaction) -> Result<()> {
        t.execute(
            "INSERT OR REPLACE INTO files VALUES (?,?,?,?,?,?,?,?)",
            params![
                self.app,
                self.path,
                self.kind,
                self.source,
                self.hash,
                i64::try_from(self.base)?,
                i64::try_from(self.size)?,
                i64::try_from(self.time)?
            ],
        )?;
        t.execute(
            "INSERT OR REPLACE INTO metadata VALUES (?,?,?,?,?,?)",
            params![
                self.app,
                self.path,
                self.attrs,
                i64::try_from(self.created)?,
                i64::try_from(self.accessed)?,
                i64::try_from(self.changed)?
            ],
        )?;
        Ok(())
    }
}

fn num(row: &rusqlite::Row<'_>, idx: usize) -> rusqlite::Result<u64> {
    let n: i64 = row.get(idx)?;
    n.try_into()
        .map_err(|_| rusqlite::Error::IntegralValueOutOfRange(idx, n))
}
pub struct Overlay {
    db: Mutex<Connection>,
    _lease: File,
    root: std::path::PathBuf,
}
impl Overlay {
    pub fn open(dir: &Path) -> Result<Self> {
        fs::create_dir_all(dir)?;
        let lease = File::options()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .share_mode(0)
            .open(dir.join("changes.db.lock"))?;
        let db = Connection::open(dir.join("changes.db"))?;
        db.create_collation("WINPATH", |a, b| a.to_uppercase().cmp(&b.to_uppercase()))?;
        db.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=FULL;
    CREATE TABLE IF NOT EXISTS metadata(app INTEGER,path TEXT COLLATE WINPATH,attrs INTEGER,created INTEGER,accessed INTEGER,changed INTEGER,PRIMARY KEY(app,path));
    CREATE TABLE IF NOT EXISTS files(app INTEGER,path TEXT,kind INTEGER,source TEXT,hash TEXT,base INTEGER,size INTEGER,time INTEGER,PRIMARY KEY(app,path));
    CREATE TABLE IF NOT EXISTS writes(app INTEGER,path TEXT,start INTEGER,bytes BLOB,PRIMARY KEY(app,path,start));
    CREATE UNIQUE INDEX IF NOT EXISTS file_names ON files(app,path COLLATE WINPATH);")?;
        Ok(Self {
            db: Mutex::new(db),
            _lease: lease,
            root: dir.to_owned(),
        })
    }
    pub fn free_space(&self) -> u64 {
        fs2::available_space(&self.root).unwrap_or_default()
    }
    pub fn has_changes(&self, app: u32) -> bool {
        self.db
            .lock()
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM files WHERE app=?1)",
                [app],
                |r| r.get(0),
            )
            .unwrap_or(true)
    }
    pub fn rows(&self, app: u32) -> Result<Vec<Row>> {
        let db = self.db.lock();
        let mut q=db.prepare("SELECT f.path,kind,source,hash,base,size,time,coalesce(attrs,case kind when 1 then 16 else 32 end),coalesce(created,0),coalesce(accessed,0),coalesce(changed,0) FROM files f LEFT JOIN metadata m ON m.app=f.app AND m.path=f.path WHERE f.app=? ORDER BY length(f.path)")?;
        let rows = q.query_map([app], |r| {
            Ok(Row {
                app,
                path: r.get(0)?,
                kind: r.get(1)?,
                source: r.get(2)?,
                hash: r.get(3)?,
                base: num(r, 4)?,
                size: num(r, 5)?,
                time: num(r, 6)?,
                attrs: r.get(7)?,
                created: num(r, 8)?,
                accessed: num(r, 9)?,
                changed: num(r, 10)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }
    fn slices(db: &Connection, row: &Row, start: u64, end: u64) -> Result<Vec<(u64, Vec<u8>)>> {
        let mut q = db.prepare(
            "SELECT start,bytes FROM writes WHERE app=?1 AND path=?2
     AND start>=COALESCE((SELECT max(start) FROM writes WHERE app=?1 AND path=?2 AND start<=?3),?3)
     AND start<?4 AND start+length(bytes)>?3 ORDER BY start",
        )?;
        let rows = q.query_map(
            params![
                row.app,
                row.path,
                i64::try_from(start)?,
                i64::try_from(end)?
            ],
            |r| Ok((num(r, 0)?, r.get(1)?)),
        )?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }
    pub fn ranges(&self, row: &Row, start: u64, end: u64) -> Result<Vec<(u64, Vec<u8>)>> {
        Self::slices(&self.db.lock(), row, start, end)
    }
    // Only writes made by the caller go in the database. Truncation permanently
    // shortens the visible original prefix, including after a later extension.
    // Atomically reset a generated installation record, including any old tail.
    pub fn replace_record(&self, row: &Row, data: &[u8]) -> Result<()> {
        ensure!(row.app == u32::MAX && row.size == data.len() as u64 && row.base == 0);
        let mut db = self.db.lock();
        let t = db.transaction()?;
        t.execute(
            "DELETE FROM writes WHERE app=? AND path=? COLLATE WINPATH",
            params![row.app, row.path],
        )?;
        t.execute(
            "INSERT INTO writes VALUES(?,?,0,?)",
            params![row.app, row.path, data],
        )?;
        row.save(&t)?;
        t.commit()?;
        Ok(())
    }
    pub fn update(&self, row: &Row, start: u64, data: Option<&[u8]>) -> Result<()> {
        ensure!(
            row.size <= i64::MAX as u64 && row.base <= row.size,
            "Invalid length"
        );
        let mut db = self.db.lock();
        let t = db.transaction()?;
        let end = if let Some(d) = data {
            start
                .checked_add(d.len() as u64)
                .ok_or(anyhow::anyhow!("Write overflow"))?
        } else {
            t.execute(
                "DELETE FROM writes WHERE app=? AND path=? AND start>=?",
                params![row.app, row.path, i64::try_from(start)?],
            )?;
            i64::MAX as u64
        };
        let insert = |pos: u64, bytes: &[u8]| {
            t.execute(
                "INSERT INTO writes VALUES(?,?,?,?)",
                params![row.app, row.path, pos as i64, bytes],
            )
        };
        for (pos, old) in Self::slices(&t, row, start, end)? {
            t.execute(
                "DELETE FROM writes WHERE app=? AND path=? AND start=?",
                params![row.app, row.path, pos as i64],
            )?;
            if pos < start {
                insert(pos, &old[..(start - pos) as usize])?;
            }
            if pos + old.len() as u64 > end {
                insert(end, &old[(end - pos) as usize..])?;
            }
        }
        if let Some(d) = data
            && !d.is_empty()
        {
            insert(start, d)?;
        }
        row.save(&t)?;
        t.commit()?;
        Ok(())
    }
    pub fn remove(&self, row: &Row, replacement: Option<&Row>) -> Result<()> {
        let mut db = self.db.lock();
        let t = db.transaction()?;
        Self::move_row(&t, row, replacement)?;
        t.commit()?;
        Ok(())
    }
    pub fn move_tree(&self, moves: &[(Row, Row)]) -> Result<()> {
        let mut db = self.db.lock();
        let t = db.transaction()?;
        for (old, new) in moves {
            Self::move_row(&t, old, Some(new))?;
        }
        t.commit()?;
        Ok(())
    }
    fn move_row(t: &Transaction, row: &Row, replacement: Option<&Row>) -> Result<()> {
        let same = replacement.is_some_and(|r| r.path.to_uppercase() == row.path.to_uppercase());
        if let Some(new) = replacement {
            ensure!(new.app == row.app, "Cross-game rename");
            if !same {
                t.execute(
                    "DELETE FROM writes WHERE app=? AND path=? COLLATE WINPATH",
                    params![new.app, new.path],
                )?;
            }
            t.execute(
                "UPDATE writes SET path=? WHERE app=? AND path=?",
                params![new.path, row.app, row.path],
            )?;
            new.save(t)?;
        }
        if !same {
            t.execute(
                "DELETE FROM writes WHERE app=? AND path=?",
                params![row.app, row.path],
            )?;
            Row::empty(row.app, row.path.clone(), -1).save(t)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn save_rotation() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db = Overlay::open(dir.path())?;
        let mut r = Row::empty(12, "Save.tmp".into(), 0);
        r.size = 3;
        r.attrs = 34;
        r.created = 123;
        db.update(&r, 0, Some(b"new"))?;
        let mut dst = r.clone();
        dst.path = "save.tmp".into();
        db.remove(&r, Some(&dst))?;
        assert_eq!(db.ranges(&dst, 0, 3)?[0].1, b"new");
        r.path = "slot.dat".into();
        db.update(&r, 0, Some(b"old"))?;
        db.remove(&dst, Some(&r))?;
        let mut moved = r.clone();
        moved.path = r"backup\slot.dat".into();
        let mut bad = moved.clone();
        bad.app = 13;
        let batch = [(r.clone(), moved.clone()), (dst, bad)];
        assert!(db.move_tree(&batch).is_err());
        assert_eq!(db.ranges(&r, 0, 3)?[0].1, b"new");
        assert!(db.ranges(&moved, 0, 3)?.is_empty());
        db.move_tree(&[(r, moved.clone())])?;
        drop(db);
        let db = Overlay::open(dir.path())?;
        let row = db.rows(12)?.into_iter().find(|x| x.kind == 0).unwrap();
        assert_eq!(row.path, moved.path);
        assert_eq!((row.attrs, row.created), (34, 123));
        assert_eq!(db.ranges(&row, 0, 3)?[0].1, b"new");
        Ok(())
    }
    #[test]
    fn roundtrip() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db = Overlay::open(dir.path())?;
        assert!(Overlay::open(dir.path()).is_err());
        let mut r = Row::empty(12, "a".into(), 0);
        r.size = 8;
        db.update(&r, 0, Some(b"12345678"))?;
        db.update(&r, 2, Some(b"ab"))?;
        r.size = 5;
        db.update(&r, 5, None)?;
        let mut dst = r.clone();
        dst.path = "b".into();
        db.remove(&r, Some(&dst))?;
        drop(db);
        let db = Overlay::open(dir.path())?;
        assert_eq!(db.rows(12)?.len(), 2);
        assert_eq!(
            db.ranges(&dst, 0, 8)?
                .into_iter()
                .flat_map(|x| x.1)
                .collect::<Vec<_>>(),
            b"12ab5"
        );
        Ok(())
    }
}
