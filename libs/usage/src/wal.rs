//! The thin edge-side journal: append-only segments of framed records.
//!
//! Frame layout: `[len: u32 LE][seq: u64 LE][payload: JSON Record]`.
//! The sequence is logical and monotone for the lifetime of the journal
//! directory; it lives only inside frames, so deleting old segments never
//! renumbers anything. A `generation` file pins the journal identity (the
//! `journalId` in [`Page`]): replacing the directory creates a new identity
//! and consumers replay from zero.
//!
//! Retention is ack-driven: consumers pass their committed cursor and
//! segments fully below it are deleted. A directory nobody acks is capped at
//! [`MAX_SEGMENTS`] — the oldest segments are dropped with a warning rather
//! than letting the disk fill.
use anyhow::{Context as _, Result, ensure};
use std::{
    collections::{BTreeMap, HashMap},
    fs::{File, OpenOptions},
    io::{Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use crate::{Page, Record};

/// Rotate the active segment once it grows past this size.
const SEGMENT_CAP: u64 = 8 * 1024 * 1024;
/// Hard cap on the number of retained segments; beyond it the oldest
/// un-acked segments are dropped with a warning (data loss, but the disk
/// must never fill).
const MAX_SEGMENTS: usize = 64;
const GENERATION_FILE: &str = "generation";
const STATE_FILE: &str = "state.json";
const UNACKED_LOSS_FILE: &str = "unacked-loss";

struct Segment {
    path: PathBuf,
    last_seq: u64,
}
struct Inner {
    dir: PathBuf,
    file: File,
    active: PathBuf,
    segments: Vec<Segment>,
    offset: u64,
    next_seq: u64,
    segment_cap: u64,
    max_segments: usize,
    /// Set when the segment cap forced dropping un-acked data: consumers see
    /// this as a page warning instead of a silent gap in their replay.
    unacked_loss: bool,
}

/// Append-only journal. Cheap clone; all I/O happens on a blocking thread.
#[derive(Clone)]
pub struct Wal {
    inner: Arc<Mutex<Inner>>,
    generation: Arc<str>,
}

impl Wal {
    pub fn open(dir: impl AsRef<Path>) -> Result<Self> {
        Self::open_with(dir, SEGMENT_CAP, MAX_SEGMENTS)
    }
    pub fn open_with(dir: impl AsRef<Path>, segment_cap: u64, max_segments: usize) -> Result<Self> {
        let max_segments = max_segments.max(1);
        let dir = dir.as_ref().to_path_buf();
        std::fs::create_dir_all(&dir)?;
        let gen_path = dir.join(GENERATION_FILE);
        let generation = match std::fs::read_to_string(&gen_path) {
            Ok(g) if !g.trim().is_empty() => g.trim().to_string(),
            _ => {
                let g = uuid::Uuid::new_v4().to_string();
                std::fs::write(&gen_path, &g)?;
                g
            }
        };
        let mut names: Vec<PathBuf> = std::fs::read_dir(&dir)?
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with("seg-") && n.ends_with(".log"))
            })
            .collect();
        names.sort();
        let mut segments = Vec::new();
        let mut max_seq = 0u64;
        let last = names.len().saturating_sub(1);
        for (i, path) in names.iter().enumerate() {
            let (good_len, seg_max) = scan(path, 0)?;
            max_seq = max_seq.max(seg_max);
            // Historical segments were fsynced; only the active one can have
            // a torn tail from an interrupted append.
            if i == last {
                let f = OpenOptions::new().read(true).write(true).open(path)?;
                if good_len < f.metadata()?.len() {
                    f.set_len(good_len)?;
                }
            } else {
                ensure!(
                    good_len == std::fs::metadata(path)?.len(),
                    "corrupt usage segment {}",
                    path.display()
                );
            }
            segments.push(Segment {
                path: path.clone(),
                last_seq: seg_max,
            });
        }
        let next_seq = max_seq + 1;
        let active = match segments.last() {
            Some(s) => s.path.clone(),
            None => {
                let p = segment_name(&dir, next_seq);
                File::create(&p)?;
                segments.push(Segment {
                    path: p.clone(),
                    last_seq: 0,
                });
                p
            }
        };
        let mut file = OpenOptions::new().append(true).open(&active)?;
        let offset = file.seek(SeekFrom::End(0))?;
        let unacked_loss = dir.join(UNACKED_LOSS_FILE).exists();
        let mut inner = Inner {
            dir,
            file,
            active,
            segments,
            offset,
            next_seq,
            segment_cap,
            max_segments,
            unacked_loss,
        };
        // Enforce the configured bound when reopening a journal created by an
        // older version or with a larger cap. This also preserves the loss
        // marker before any unacknowledged segment is removed.
        enforce_segment_cap(&mut inner)?;
        Ok(Self {
            inner: Arc::new(Mutex::new(inner)),
            generation: generation.into(),
        })
    }
    pub fn generation(&self) -> String {
        self.generation.to_string()
    }
    async fn run<T: Send + 'static>(
        &self,
        f: impl FnOnce(&mut Inner) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let inner = self.inner.clone();
        tokio::task::spawn_blocking(move || {
            f(&mut *inner
                .lock()
                .map_err(|_| anyhow::anyhow!("usage wal poisoned"))?)
        })
        .await?
    }
    /// Append records as new frames and fsync once per batch.
    pub async fn append(&self, records: Vec<Record>) -> Result<()> {
        if records.is_empty() {
            return Ok(());
        }
        self.run(move |inner| {
            let mut batch = Vec::new();
            for record in records {
                ensure!(
                    !record.id.is_empty() && record.revision > 0,
                    "invalid usage record identity"
                );
                record.context.validate()?;
                let payload = serde_json::to_vec(&record)?;
                batch.push((inner.next_seq, payload));
                inner.next_seq += 1;
            }
            for (seq, payload) in &batch {
                inner
                    .file
                    .write_all(&(payload.len() as u32).to_le_bytes())
                    .and_then(|()| inner.file.write_all(&(*seq).to_le_bytes()))
                    .and_then(|()| inner.file.write_all(payload))?;
            }
            inner.file.sync_data()?;
            inner.offset += batch.iter().map(|(_, p)| 12 + p.len() as u64).sum::<u64>();
            if let Some(active) = inner.segments.last_mut() {
                active.last_seq = batch.last().map(|(s, _)| *s).unwrap_or(0);
            }
            if inner.offset >= inner.segment_cap {
                rotate(inner)?;
                enforce_segment_cap(inner)?;
            }
            Ok(())
        })
        .await
    }
    /// Latest cumulative records (highest revision per id), in frame order.
    pub async fn page(&self, after: u64, limit: usize) -> Result<Page> {
        let limit = limit.clamp(1, 1000);
        let generation = self.generation();
        self.run(move |inner| {
            let (records, cursor, more) = fold(inner, after, limit)?;
            let warnings = if inner.unacked_loss {
                vec!["journal_truncated_unacked".to_string()]
            } else {
                Vec::new()
            };
            Ok(Page {
                records,
                cursor,
                has_more: more,
                journal_id: generation,
                warnings,
            })
        })
        .await
    }
    /// Latest-wins fold of the whole un-acked window, for startup recovery.
    pub async fn fold_all(&self) -> Result<Vec<Record>> {
        self.run(|inner| {
            let mut latest: HashMap<String, Record> = HashMap::new();
            fold_each(inner, 0, |_, record| {
                latest
                    .entry(record.id.clone())
                    .and_modify(|old| {
                        if record.revision > old.revision {
                            *old = record.clone();
                        }
                    })
                    .or_insert(record);
            })?;
            Ok(latest.into_values().collect())
        })
        .await
    }
    /// Delete inactive segments whose last sequence is at or below the ack;
    /// then enforce the segment cap regardless of acks.
    pub async fn truncate(&self, ack: u64) -> Result<usize> {
        self.run(move |inner| {
            let mut deleted = 0;
            let active = inner.active.clone();
            let segments = std::mem::take(&mut inner.segments);
            let mut kept = Vec::new();
            for seg in segments {
                if seg.last_seq <= ack && seg.path != active {
                    std::fs::remove_file(&seg.path)?;
                    deleted += 1;
                } else {
                    kept.push(seg);
                }
            }
            inner.segments = kept;
            Ok(deleted + enforce_segment_cap(inner)?)
        })
        .await
    }
    /// Persist a small key/value map (e.g. the companion's delivered cursor)
    /// next to the segments. The cursor only controls replay, so a missing
    /// state file after a crash safely causes an idempotent resend.
    pub async fn set_state(&self, key: &str, value: &str) -> Result<()> {
        let key = key.to_string();
        let value = value.to_string();
        self.run(move |inner| {
            let mut map = load_state(&inner.dir)?;
            map.insert(key, value);
            let tmp = inner.dir.join(format!("{STATE_FILE}.tmp"));
            std::fs::write(&tmp, serde_json::to_string(&map)?)?;
            OpenOptions::new().write(true).open(&tmp)?.sync_all()?;
            let state = inner.dir.join(STATE_FILE);
            #[cfg(windows)]
            if state.exists() {
                // std::fs::rename does not replace an existing destination on
                // Windows. Removing the cursor first is safe: if interrupted,
                // the sender replays already accepted snapshots idempotently.
                std::fs::remove_file(&state)?;
            }
            std::fs::rename(&tmp, state)?;
            Ok(())
        })
        .await
    }
    pub async fn states(&self, prefix: &str) -> Result<Vec<(String, String)>> {
        let prefix = prefix.to_string();
        self.run(move |inner| {
            Ok(load_state(&inner.dir)?
                .into_iter()
                .filter(|(k, _)| k.starts_with(&prefix))
                .collect())
        })
        .await
    }
    pub async fn cursor(&self, source: &str) -> Result<u64> {
        Ok(self
            .states(source)
            .await?
            .into_iter()
            .find(|(k, _)| k == source)
            .and_then(|(_, v)| v.parse().ok())
            .unwrap_or(0))
    }
}

/// Keep the retained WAL within its hard segment bound even when no consumer
/// ever sends an ack. The durable marker is written before deleting data so
/// the loss remains visible after restart.
fn enforce_segment_cap(inner: &mut Inner) -> Result<usize> {
    let mut deleted = 0;
    while inner.segments.len() > inner.max_segments {
        let idx = if inner.segments[0].path == inner.active {
            1
        } else {
            0
        };
        if !inner.unacked_loss {
            let marker = inner.dir.join(UNACKED_LOSS_FILE);
            let mut file = OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .open(marker)?;
            file.write_all(b"unacknowledged usage data was dropped\n")?;
            file.sync_data()?;
            inner.unacked_loss = true;
        }
        let old_path = inner.segments[idx].path.clone();
        std::fs::remove_file(&old_path)?;
        let old = inner.segments.remove(idx);
        tracing::warn!(
            "usage wal exceeds {} segments; dropping un-acked {}",
            inner.max_segments,
            old.path.display()
        );
        deleted += 1;
    }
    Ok(deleted)
}

fn load_state(dir: &Path) -> Result<BTreeMap<String, String>> {
    match std::fs::read_to_string(dir.join(STATE_FILE)) {
        Ok(s) => Ok(serde_json::from_str(&s)?),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(BTreeMap::new()),
        Err(e) => Err(e.into()),
    }
}

fn segment_name(dir: &Path, first_seq: u64) -> PathBuf {
    dir.join(format!("seg-{first_seq:016x}.log"))
}

fn rotate(inner: &mut Inner) -> Result<()> {
    inner.file.sync_all()?;
    let path = segment_name(&inner.dir, inner.next_seq);
    inner.file = File::create(&path)?;
    inner.offset = 0;
    inner.active = path.clone();
    inner.segments.push(Segment { path, last_seq: 0 });
    Ok(())
}

/// Scan one segment. Returns (length of the good prefix, max sequence seen).
fn scan(path: &Path, after: u64) -> Result<(u64, u64)> {
    let mut file = File::open(path)?;
    let mut buf = Vec::new();
    file.read_to_end(&mut buf)?;
    let mut pos = 0usize;
    let mut max_seq = after;
    while pos + 12 <= buf.len() {
        let len = u32::from_le_bytes(buf[pos..pos + 4].try_into()?) as usize;
        let seq = u64::from_le_bytes(buf[pos + 4..pos + 12].try_into()?);
        if pos + 12 + len > buf.len() {
            break;
        }
        max_seq = max_seq.max(seq);
        pos += 12 + len;
    }
    Ok((pos as u64, max_seq))
}

fn fold_each(inner: &Inner, after: u64, mut f: impl FnMut(u64, Record)) -> Result<()> {
    for seg in &inner.segments {
        let mut buf = Vec::new();
        File::open(&seg.path)?.read_to_end(&mut buf)?;
        let mut pos = 0usize;
        // The active segment's torn tail was already truncated by `open`, so
        // every frame here is either complete or garbage from a write that
        // never fsynced — break at the first malformed frame.
        while pos + 12 <= buf.len() {
            let len = u32::from_le_bytes(buf[pos..pos + 4].try_into()?) as usize;
            let seq = u64::from_le_bytes(buf[pos + 4..pos + 12].try_into()?);
            if pos + 12 + len > buf.len() {
                break;
            }
            let record: Record =
                serde_json::from_slice(&buf[pos + 12..pos + 12 + len]).context("invalid frame")?;
            pos += 12 + len;
            if seq > after {
                f(seq, record);
            }
        }
    }
    Ok(())
}

fn fold(inner: &Inner, after: u64, limit: usize) -> Result<(Vec<Record>, u64, bool)> {
    let mut latest: HashMap<String, (u64, Record)> = HashMap::new();
    let mut cursor = after;
    let mut more = false;
    let mut stop = false;
    for seg in &inner.segments {
        if stop {
            break;
        }
        let mut buf = Vec::new();
        File::open(&seg.path)?.read_to_end(&mut buf)?;
        let mut pos = 0usize;
        while pos + 12 <= buf.len() {
            let len = u32::from_le_bytes(buf[pos..pos + 4].try_into()?) as usize;
            let seq = u64::from_le_bytes(buf[pos + 4..pos + 12].try_into()?);
            if pos + 12 + len > buf.len() {
                break;
            }
            let record: Record =
                serde_json::from_slice(&buf[pos + 12..pos + 12 + len]).context("invalid frame")?;
            pos += 12 + len;
            if seq <= after {
                continue;
            }
            // A new id beyond the page limit: defer it and everything after
            // to the next page; the cursor must not advance past it.
            if latest.len() >= limit && !latest.contains_key(&record.id) {
                more = true;
                stop = true;
                break;
            }
            cursor = seq;
            latest
                .entry(record.id.clone())
                .and_modify(|old| {
                    if record.revision > old.1.revision {
                        *old = (seq, record.clone());
                    }
                })
                .or_insert((seq, record));
        }
    }
    let mut records: Vec<(u64, Record)> = latest.into_values().collect();
    records.sort_by_key(|(seq, _)| *seq);
    Ok((records.into_iter().map(|(_, r)| r).collect(), cursor, more))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(id: &str, revision: u64) -> Record {
        Record {
            id: id.into(),
            revision,
            status: "active".into(),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn append_fold_restart_and_supersede() {
        let tmp = tempfile::tempdir().unwrap();
        let wal = Wal::open(tmp.path()).unwrap();
        let generation = wal.generation();
        wal.append(vec![record("a", 1), record("b", 1)])
            .await
            .unwrap();
        let mut newer = record("a", 2);
        newer.measurements.insert("bytes".into(), 9);
        wal.append(vec![newer]).await.unwrap();
        let page = wal.page(0, 10).await.unwrap();
        assert_eq!(page.records.len(), 2);
        // Page order follows the winning frame's sequence: b@1 (seq 2) came
        // before a@2 (seq 3).
        assert_eq!(page.records[0].id, "b");
        assert_eq!(page.records[1].id, "a");
        assert_eq!(page.records[1].revision, 2);
        assert_eq!(page.records[1].measurements["bytes"], 9);
        assert_eq!(page.cursor, 3);
        assert!(!page.has_more);
        assert_eq!(page.journal_id, generation);
        // Reopen: sequences continue, no duplicate first seq.
        drop(wal);
        let wal = Wal::open(tmp.path()).unwrap();
        assert_eq!(wal.generation(), generation);
        wal.append(vec![record("c", 1)]).await.unwrap();
        let page = wal.page(0, 10).await.unwrap();
        assert_eq!(page.records.len(), 3);
        assert_eq!(page.cursor, 4);
    }

    #[tokio::test]
    async fn append_caps_unacked_growth_and_truncate_deletes_acked_segments() {
        let tmp = tempfile::tempdir().unwrap();
        // Tiny segments so rotation is exercised quickly.
        let wal = Wal::open_with(tmp.path(), 128, 4).unwrap();
        for i in 1..=3u64 {
            let mut r = record(&format!("s{i}"), 1);
            r.measurements.insert("bytes".into(), i);
            wal.append(vec![r]).await.unwrap();
        }
        let deleted = wal.truncate(1).await.unwrap();
        assert!(deleted >= 1);
        // Fold still works across the truncation boundary: sequence 1 was
        // acked, so only later frames remain visible after the cursor.
        let page = wal.page(1, 100).await.unwrap();
        assert!(!page.records.is_empty());
        // A producer with no consumer must still stay under the hard cap.
        for i in 4..=16u64 {
            wal.append(vec![record(&format!("s{i}"), 1)]).await.unwrap();
        }
        let segments = std::fs::read_dir(tmp.path())
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| {
                entry
                    .file_name()
                    .to_str()
                    .is_some_and(|name| name.starts_with("seg-") && name.ends_with(".log"))
            })
            .count();
        assert!(segments <= 4);
        // Forced drops are visible immediately and remain visible after a
        // restart, rather than depending on a later ack request.
        let page = wal.page(0, 100).await.unwrap();
        assert_eq!(page.warnings, ["journal_truncated_unacked"]);
        drop(wal);
        let reopened = Wal::open_with(tmp.path(), 128, 4).unwrap();
        let page = reopened.page(0, 100).await.unwrap();
        assert_eq!(page.warnings, ["journal_truncated_unacked"]);
    }

    #[tokio::test]
    async fn torn_tail_is_truncated_on_reopen() {
        let tmp = tempfile::tempdir().unwrap();
        let wal = Wal::open(tmp.path()).unwrap();
        wal.append(vec![record("a", 1)]).await.unwrap();
        let seg = tmp.path().join("seg-0000000000000001.log");
        // Garbage appended after a clean frame (interrupted write).
        std::fs::write(&seg, {
            let mut b = std::fs::read(&seg).unwrap();
            b.extend_from_slice(&[7u8, 0, 1]);
            b
        })
        .unwrap();
        drop(wal);
        let wal = Wal::open(tmp.path()).unwrap();
        let page = wal.page(0, 10).await.unwrap();
        assert_eq!(page.records.len(), 1);
        wal.append(vec![record("b", 1)]).await.unwrap();
        let page = wal.page(0, 10).await.unwrap();
        assert_eq!(page.records.len(), 2);
    }

    #[tokio::test]
    async fn state_cursor_can_be_created_and_replaced() {
        let tmp = tempfile::tempdir().unwrap();
        let wal = Wal::open(tmp.path()).unwrap();
        wal.set_state("delivered", "1").await.unwrap();
        wal.set_state("delivered", "2").await.unwrap();
        assert_eq!(wal.cursor("delivered").await.unwrap(), 2);
    }

    #[tokio::test]
    async fn page_limit_defers_new_ids_without_losing_them() {
        let tmp = tempfile::tempdir().unwrap();
        let wal = Wal::open(tmp.path()).unwrap();
        wal.append(vec![record("a", 1), record("b", 1)])
            .await
            .unwrap();
        wal.append(vec![record("c", 1)]).await.unwrap();
        let first = wal.page(0, 2).await.unwrap();
        assert_eq!(first.records.len(), 2);
        assert!(first.has_more);
        assert_eq!(first.cursor, 2);
        let second = wal.page(first.cursor, 2).await.unwrap();
        assert_eq!(second.records.len(), 1);
        assert_eq!(second.records[0].id, "c");
        assert!(!second.has_more);
    }
}
