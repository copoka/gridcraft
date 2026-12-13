//! The relay's durable half: an append-only log of framed records and the snapshot that pairs a
//! document image with the version it was compacted at.
//!
//! RFC-0020 makes two promises here (conformance guarantees 2 and 3): an operation is durable once
//! the relay has sequenced it, and the relay's counter outlives the process. Nothing acknowledged
//! may be lost by a restart, and a room reopened after every peer left must read its join sequence
//! from the persistent counter rather than from a fresh in-memory zero. The log therefore records
//! every sequenced set with its version, and compaction writes a snapshot whose image carries the
//! same version, so a restart pairs the two exactly as a joining peer receives them.
//!
//! The file is `GCRL`, the format number, the room's document id and then records. A record is a
//! tag, a version, a payload length, the payload and a SHA-256 of those bytes. A crash between
//! writes can leave the last record incomplete; the reader stops at the first record that does not
//! frame and verify, reports how many bytes it ignored, and the log is rewritten without them. A
//! record is acknowledged only after its bytes are flushed, so an ignored tail is never a version
//! a client was told about.

use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};
use thiserror::Error;

const MAGIC: &[u8; 4] = b"GCRL";
const FORMAT: u16 = 1;
const HEADER_FIXED: usize = 4 + 2 + 2;
const FRAME_FIXED: usize = 1 + 8 + 4;
const DIGEST: usize = 32;

const SNAPSHOT: u8 = b'S';
const CHANGE: u8 = b'E';

/// Why a relay log could not be opened or written.
#[derive(Debug, Error)]
pub enum StoreError {
    /// The log path could not be read, created, written or renamed.
    #[error("the relay log at {path} could not be used: {source}")]
    Io {
        /// The path the relay was given.
        path: String,
        /// The underlying filesystem error.
        #[source]
        source: std::io::Error,
    },
    /// The bytes are not this relay's log, or not one this code can read.
    #[error("the relay log at {path} is not a usable GridCraft relay log: {why}")]
    Format {
        /// The path the relay was given.
        path: String,
        /// What is wrong with it.
        why: String,
    },
}

impl StoreError {
    fn io(path: &Path, source: std::io::Error) -> StoreError {
        StoreError::Io { path: path.display().to_string(), source }
    }

    pub(crate) fn format(path: &Path, why: impl Into<String>) -> StoreError {
        StoreError::Format { path: path.display().to_string(), why: why.into() }
    }
}

/// What a log held when it was opened: the newest snapshot and the change sets after it, oldest
/// first. The snapshot's version and the first entry's version are `base` and `base + 1`, so a
/// restored room continues the same sequence the last host acknowledged.
pub(crate) struct Restored {
    pub(crate) snapshot: Option<(u64, Vec<u8>)>,
    pub(crate) entries: Vec<(u64, Vec<u8>)>,
}

/// The open log. Appends are one record each; a rewrite is the compaction the journal does, and it
/// lands through a temporary file and a rename, so a crash leaves either the old log or the new
/// one, never half of either.
pub(crate) struct Store {
    path: PathBuf,
    document: Vec<u8>,
    file: File,
}

impl Store {
    /// Open or create the log for `document` and read what it holds. An empty file is a fresh
    /// room; a log belonging to another document is refused, because a room key is a document id
    /// and two rooms must not share a counter.
    pub(crate) fn open(path: &Path, document: &str) -> Result<(Store, Restored), StoreError> {
        let document = document.as_bytes().to_vec();
        let mut file =
            OpenOptions::new().read(true).write(true).create(true).truncate(false).open(path).map_err(|source| StoreError::io(path, source))?;
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes).map_err(|source| StoreError::io(path, source))?;
        let mut store = Store { path: path.to_path_buf(), document: document.clone(), file };
        if bytes.is_empty() {
            write_header(&mut store.file, &document).map_err(|source| StoreError::io(path, source))?;
            store.file.sync_all().map_err(|source| StoreError::io(path, source))?;
            return Ok((store, Restored { snapshot: None, entries: Vec::new() }));
        }
        let read = read_log(path, &bytes, &document)?;
        if read.ignored_tail > 0 {
            // Normalise the file now: an append after an incomplete record would be unreachable
            // for the next reader, and the version it carried was never acknowledged.
            store.rewrite(read.snapshot.as_ref().map(|(version, bytes)| (*version, bytes.as_slice())), &read.entries)?;
        }
        Ok((store, Restored { snapshot: read.snapshot, entries: read.entries }))
    }

    /// Append one sequenced change set. The caller acknowledges its submission only after this
    /// returns, so a flushed record is exactly the durability the contract promises.
    pub(crate) fn append(&mut self, version: u64, payload: &[u8]) -> Result<(), StoreError> {
        write_frame(&mut self.file, CHANGE, version, payload).map_err(|source| StoreError::io(&self.path, source))?;
        self.file.sync_data().map_err(|source| StoreError::io(&self.path, source))
    }

    /// Replace the log with a snapshot at `base` and the retained sets after it. The journal calls
    /// this when it compacts, so the file stays bounded by one snapshot and the retained tail.
    pub(crate) fn rewrite(&mut self, snapshot: Option<(u64, &[u8])>, entries: &[(u64, Vec<u8>)]) -> Result<(), StoreError> {
        let temporary = self.path.with_extension("tmp");
        let mut out =
            OpenOptions::new().write(true).create(true).truncate(true).open(&temporary).map_err(|source| StoreError::io(&temporary, source))?;
        write_header(&mut out, &self.document).map_err(|source| StoreError::io(&temporary, source))?;
        if let Some((version, bytes)) = snapshot {
            write_frame(&mut out, SNAPSHOT, version, bytes).map_err(|source| StoreError::io(&temporary, source))?;
        }
        for (version, payload) in entries {
            write_frame(&mut out, CHANGE, *version, payload).map_err(|source| StoreError::io(&temporary, source))?;
        }
        out.sync_all().map_err(|source| StoreError::io(&temporary, source))?;
        drop(out);
        std::fs::rename(&temporary, &self.path).map_err(|source| StoreError::io(&self.path, source))?;
        self.file = OpenOptions::new().append(true).open(&self.path).map_err(|source| StoreError::io(&self.path, source))?;
        Ok(())
    }
}

fn write_header(out: &mut impl Write, document: &[u8]) -> std::io::Result<()> {
    out.write_all(MAGIC)?;
    out.write_all(&FORMAT.to_le_bytes())?;
    out.write_all(&(document.len() as u16).to_le_bytes())?;
    out.write_all(document)
}

fn write_frame(out: &mut impl Write, tag: u8, version: u64, payload: &[u8]) -> std::io::Result<()> {
    out.write_all(&[tag])?;
    out.write_all(&version.to_le_bytes())?;
    out.write_all(&(payload.len() as u32).to_le_bytes())?;
    out.write_all(payload)?;
    out.write_all(&digest(tag, version, payload))
}

fn digest(tag: u8, version: u64, payload: &[u8]) -> [u8; DIGEST] {
    let mut hasher = Sha256::new();
    hasher.update([tag]);
    hasher.update(version.to_le_bytes());
    hasher.update((payload.len() as u32).to_le_bytes());
    hasher.update(payload);
    hasher.finalize().into()
}

/// What the reader made of a log: the newest snapshot, the sets after it and the number of bytes
/// at the end that did not form a complete, verified record.
struct Parsed {
    snapshot: Option<(u64, Vec<u8>)>,
    entries: Vec<(u64, Vec<u8>)>,
    ignored_tail: usize,
}

fn read_log(path: &Path, bytes: &[u8], document: &[u8]) -> Result<Parsed, StoreError> {
    if bytes.len() < HEADER_FIXED || &bytes[..4] != MAGIC {
        return Err(StoreError::format(path, "the magic is not GCRL"));
    }
    let format = u16::from_le_bytes([bytes[4], bytes[5]]);
    if format != FORMAT {
        return Err(StoreError::format(path, format!("format {format} is not one this code reads")));
    }
    let len = usize::from(u16::from_le_bytes([bytes[6], bytes[7]]));
    let Some(recorded) = bytes.get(HEADER_FIXED..HEADER_FIXED + len) else {
        return Err(StoreError::format(path, "the header names a document id the file does not hold"));
    };
    if recorded != document {
        return Err(StoreError::format(path, format!("the log belongs to another room (`{}`)", String::from_utf8_lossy(recorded))));
    }
    let mut at = HEADER_FIXED + len;
    let mut snapshot = None;
    let mut entries = Vec::new();
    let mut expected = 1;
    while at < bytes.len() {
        let Some((tag, version, payload)) = frame(bytes, at) else {
            return Ok(Parsed { snapshot, entries, ignored_tail: bytes.len() - at });
        };
        at += FRAME_FIXED + payload.len() + DIGEST;
        match tag {
            SNAPSHOT => {
                snapshot = Some((version, payload.to_vec()));
                entries.clear();
                expected = version.saturating_add(1);
            }
            CHANGE => {
                if version != expected {
                    return Err(StoreError::format(path, format!("version {version} does not follow {} in the log", expected - 1)));
                }
                entries.push((version, payload.to_vec()));
                expected = version.saturating_add(1);
            }
            other => return Err(StoreError::format(path, format!("record tag {other} is not one this code reads"))),
        }
    }
    Ok(Parsed { snapshot, entries, ignored_tail: 0 })
}

/// One frame's tag, version and payload, or `None` when the bytes are short or fail the digest: a
/// crash between writes can tear the last record, and only complete, verified records count.
fn frame(bytes: &[u8], at: usize) -> Option<(u8, u64, &[u8])> {
    let head = bytes.get(at..at + FRAME_FIXED)?;
    let tag = head[0];
    let version = u64::from_le_bytes(head[1..9].try_into().ok()?);
    let len = u32::from_le_bytes(head[9..13].try_into().ok()?) as usize;
    let start = at + FRAME_FIXED;
    let payload = bytes.get(start..start.checked_add(len)?)?;
    let recorded = bytes.get(start + len..start + len + DIGEST)?;
    (digest(tag, version, payload).as_slice() == recorded).then_some((tag, version, payload))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("gridcraft-store-{}-{name}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("a scratch directory");
        dir.join("room.log")
    }

    #[test]
    fn a_fresh_log_reads_empty_and_round_trips_records() {
        let path = scratch("roundtrip");
        let (mut store, restored) = Store::open(&path, "book").expect("a fresh log opens");
        assert!(restored.snapshot.is_none());
        assert!(restored.entries.is_empty());
        store.append(1, b"one").expect("the first record appends");
        store.append(2, b"two").expect("the second record appends");
        let (_, restored) = Store::open(&path, "book").expect("the log reopens");
        assert_eq!(restored.entries, vec![(1, b"one".to_vec()), (2, b"two".to_vec())]);
    }

    #[test]
    fn a_snapshot_supersedes_the_records_before_it() {
        let path = scratch("snapshot");
        let (mut store, _) = Store::open(&path, "book").expect("a fresh log opens");
        store.append(1, b"one").expect("a record appends");
        store.rewrite(Some((1, b"image")), &[(2, b"two".to_vec())]).expect("compaction rewrites the log");
        let (_, restored) = Store::open(&path, "book").expect("the compacted log reopens");
        assert_eq!(restored.snapshot, Some((1, b"image".to_vec())));
        assert_eq!(restored.entries, vec![(2, b"two".to_vec())]);
    }

    #[test]
    fn a_torn_tail_is_ignored_and_dropped() {
        let path = scratch("torn");
        let (mut store, _) = Store::open(&path, "book").expect("a fresh log opens");
        store.append(1, b"one").expect("a record appends");
        let complete = std::fs::read(&path).expect("the log reads");
        std::fs::write(&path, [complete, b"GCRL-torn".to_vec()].concat()).expect("a torn tail is planted");
        let (mut store, restored) = Store::open(&path, "book").expect("the torn log opens");
        assert_eq!(restored.entries, vec![(1, b"one".to_vec())]);
        store.append(2, b"two").expect("the log takes the next record");
        let (_, restored) = Store::open(&path, "book").expect("the rewritten log reopens");
        assert_eq!(restored.entries, vec![(1, b"one".to_vec()), (2, b"two".to_vec())]);
    }

    #[test]
    fn another_rooms_log_is_refused() {
        let path = scratch("room");
        Store::open(&path, "book").expect("a fresh log opens");
        let refused = Store::open(&path, "other");
        assert!(matches!(refused, Err(StoreError::Format { .. })), "a log cannot serve two rooms");
    }
}
