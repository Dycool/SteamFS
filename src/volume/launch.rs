//! Ordered content IDs only. Resolve against the mounted game's current assets.
use std::{
    collections::HashSet,
    io::{Read, Write},
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::sync::{mpsc, watch};

const MAX: usize = 16384;
pub type Id = [u8; 20];

pub fn load(path: &Path) -> Vec<Id> {
    let mut bytes = Vec::new();
    if let Ok(file) = std::fs::File::open(path)
        && file.take((MAX * 20) as u64).read_to_end(&mut bytes).is_ok()
        && bytes.len().is_multiple_of(20)
    {
        return bytes.as_chunks::<20>().0.to_vec();
    }
    Vec::new()
}

fn save(path: &Path, ids: &[Id]) -> anyhow::Result<()> {
    let dir = path.parent().unwrap();
    std::fs::create_dir_all(dir)?;
    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    tmp.write_all(ids.as_flattened())?;
    tmp.persist(path)?;
    Ok(())
}

pub async fn record(path: PathBuf, mut rx: mpsc::Receiver<Id>, mut stop: watch::Receiver<bool>) {
    let prior_path = path.clone();
    let prior = tokio::task::spawn_blocking(move || load(&prior_path))
        .await
        .unwrap_or_default();
    let mut ids = Vec::new();
    let mut seen = HashSet::new();
    let mut saved = 0;
    let mut tick = tokio::time::interval(Duration::from_secs(5));
    let end = tokio::time::sleep(Duration::from_secs(90));
    tokio::pin!(end);
    loop {
        let finish = tokio::select! {
            _=stop.changed()=>true,
            _=&mut end=>true,
            _=tick.tick()=>false,
            id=rx.recv()=>match id{
                Some(id)=>{
                    if seen.insert(id){ids.push(id);}
                    if ids.len()<MAX {continue;}
                    true
                }
                None=>true
            },
        };
        if ids.len() > saved {
            let p = path.clone();
            let mut snapshot = ids.clone();
            // An early exit must not erase the remainder of an established launch.
            if !finish || ids.len() < prior.len() / 2 {
                snapshot.extend(
                    prior
                        .iter()
                        .filter(|id| !seen.contains(*id))
                        .take(MAX - ids.len())
                        .copied(),
                );
            }
            if matches!(
                tokio::task::spawn_blocking(move || save(&p, &snapshot)).await,
                Ok(Ok(()))
            ) {
                saved = ids.len();
            }
        }
        if finish {
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn remembers_distinct_chunks_in_order() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("test.launch");
        let (tx, rx) = mpsc::channel(10);
        let (_stop, watch) = watch::channel(false);
        for id in [3, 1, 3, 7] {
            tx.try_send([id; 20])?;
        }
        drop(tx);
        record(path.clone(), rx, watch).await;
        assert_eq!(load(&path), vec![[3; 20], [1; 20], [7; 20]]);
        std::fs::write(&path, [0; 21])?;
        assert!(load(&path).is_empty());
        Ok(())
    }
}
