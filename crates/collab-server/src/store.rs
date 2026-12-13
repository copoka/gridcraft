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
//!
//! Two surfaces move no version, and their records are independent of the change-set chain: a text
//! operation (`T`, version `0`) and a finished submission's name (`N`, the version its set took).
//! A chunked set that a client named is written as one `F` record carrying the name and the set,
//! so the flush that acknowledged the version is also the one that makes a retry recognisable.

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
/// A change set a client named when it submitted it. The name rides in the set's own record, so a
/// retry that lands after a crash is recognised from the same flush that made the version durable.
const NAMED_CHANGE: u8 = b'F';
/// One lock-free text record: a text's creation or one operation the relay merged into it.
const TEXT: u8 = b'T';
/// A finished submission's name paired with the version it landed on, carried by a compaction
/// that evicted the set the name belonged to.
const NAME: u8 = b'N';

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
    /// Something outside the relay wrote to the log after it was opened, so an append would land
    /// after bytes the next reader would take for a torn tail. The room refuses writes instead.
    #[error("the relay log at {path} changed under the relay: {expected} bytes were written, the file holds {actual}")]
    Changed {
        /// The path the relay was given.
        path: String,
        /// The byte length the relay itself last wrote.
        expected: u64,
        /// The byte length the file holds now.
        actual: u64,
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
/// restored room continues the same sequence the last host acknowledged. The text records and the
/// finished submission names are independent of that sequence: a text op moves no version, and a
/// name is remembered at the version its set landed on.
pub(crate) struct Restored {
    pub(crate) snapshot: Option<(u64, Vec<u8>)>,
    pub(crate) entries: Vec<(u64, Vec<u8>)>,
    /// Text records in the order the relay wrote them, so replaying them through the engine gives
    /// the same state the last host held.
    pub(crate) texts: Vec<Vec<u8>>,
    /// Finished submissions as `((sid, name), version)`, from the named records and the name
    /// records a compaction wrote for the sets it evicted.
    pub(crate) names: Vec<((String, String), u64)>,
    /// Bytes at the end of the file that did not form a complete, verified record. They were
    /// never acknowledged, so the room drops them; the number is kept for the health surface.
    pub(crate) torn_tail: u64,
}

/// The open log. Appends are one record each; a rewrite is the compaction the journal does, and it
/// lands through a temporary file and a rename, so a crash leaves either the old log or the new
/// one, never half of either.
pub(crate) struct Store {
    path: PathBuf,
    document: Vec<u8>,
    file: File,
    /// The byte length the relay itself wrote. An append compares the file against it first, so a
    /// writer the relay does not know about is a named refusal rather than a record the next
    /// reader would have to call torn.
    len: u64,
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
        let mut store = Store { path: path.to_path_buf(), document: document.clone(), file, len: 0 };
        if bytes.is_empty() {
            write_header(&mut store.file, &document).map_err(|source| StoreError::io(path, source))?;
            store.file.sync_all().map_err(|source| StoreError::io(path, source))?;
            store.len = record_header(&document);
            return Ok((store, Restored { snapshot: None, entries: Vec::new(), texts: Vec::new(), names: Vec::new(), torn_tail: 0 }));
        }
        let read = read_log(path, &bytes, &document)?;
        if read.ignored_tail > 0 {
            // Normalise the file now: an append after an incomplete record would be unreachable
            // for the next reader, and the version it carried was never acknowledged. The rewrite
            // also fixes the length the relay tracks, so the first append compares against the
            // log the reader actually kept.
            store.rewrite(read.snapshot.as_ref().map(|(version, bytes)| (*version, bytes.as_slice())), &read.entries, &read.texts, &read.names)?;
        } else {
            store.len = bytes.len() as u64;
        }
        Ok((
            store,
            Restored { snapshot: read.snapshot, entries: read.entries, texts: read.texts, names: read.names, torn_tail: read.ignored_tail as u64 },
        ))
    }

    /// How many bytes the log holds, header and records together. The health surface reports it.
    pub(crate) fn len(&self) -> u64 {
        self.len
    }

    /// Append one sequenced change set. The caller acknowledges its submission only after this
    /// returns, so a flushed record is exactly the durability the contract promises. A file whose
    /// length is not the one the relay wrote is refused before the write: appending after foreign
    /// bytes would leave the record behind a torn tail, so the room must restart instead.
    pub(crate) fn append(&mut self, version: u64, payload: &[u8]) -> Result<(), StoreError> {
        self.append_frame(CHANGE, version, payload)
    }

    /// Append one sequenced change set together with the name its client submitted it under. The
    /// name and the set share one record and one flush, so a retry the client sends after a crash
    /// is recognised from the same bytes that made the version durable.
    pub(crate) fn append_named(&mut self, version: u64, sid: &str, name: &str, payload: &[u8]) -> Result<(), StoreError> {
        self.append_frame(NAMED_CHANGE, version, &named_payload(sid, name, payload))
    }

    /// Append one lock-free text record. It carries no version — the text surface moves none — so
    /// the record is ordered by its place in the file, which is the order the relay merged it in.
    pub(crate) fn append_text(&mut self, payload: &[u8]) -> Result<(), StoreError> {
        self.append_frame(TEXT, 0, payload)
    }

    fn append_frame(&mut self, tag: u8, version: u64, payload: &[u8]) -> Result<(), StoreError> {
        let actual = std::fs::metadata(&self.path).map_err(|source| StoreError::io(&self.path, source))?.len();
        if actual != self.len {
            return Err(StoreError::Changed { path: self.path.display().to_string(), expected: self.len, actual });
        }
        write_frame(&mut self.file, tag, version, payload).map_err(|source| StoreError::io(&self.path, source))?;
        self.file.sync_data().map_err(|source| StoreError::io(&self.path, source))?;
        self.len = self.len.saturating_add(record_body(payload));
        Ok(())
    }

    /// Replace the log with a snapshot at `base`, the retained sets after it, every text record and
    /// the finished submission names. The journal calls this when it compacts, so the file stays
    /// bounded by one snapshot and the retained tail while the text state and the name table the
    /// contract does not version keep their own records across the rewrite.
    pub(crate) fn rewrite(
        &mut self,
        snapshot: Option<(u64, &[u8])>,
        entries: &[(u64, Vec<u8>)],
        texts: &[Vec<u8>],
        names: &[((String, String), u64)],
    ) -> Result<(), StoreError> {
        let temporary = self.path.with_extension("tmp");
        let mut out =
            OpenOptions::new().write(true).create(true).truncate(true).open(&temporary).map_err(|source| StoreError::io(&temporary, source))?;
        write_header(&mut out, &self.document).map_err(|source| StoreError::io(&temporary, source))?;
        let mut len = record_header(&self.document);
        if let Some((version, bytes)) = snapshot {
            write_frame(&mut out, SNAPSHOT, version, bytes).map_err(|source| StoreError::io(&temporary, source))?;
            len = len.saturating_add(record_body(bytes));
        }
        for (version, payload) in entries {
            write_frame(&mut out, CHANGE, *version, payload).map_err(|source| StoreError::io(&temporary, source))?;
            len = len.saturating_add(record_body(payload));
        }
        for payload in texts {
            write_frame(&mut out, TEXT, 0, payload).map_err(|source| StoreError::io(&temporary, source))?;
            len = len.saturating_add(record_body(payload));
        }
        for ((sid, name), sequence) in names {
            let payload = name_payload(sid, name);
            write_frame(&mut out, NAME, *sequence, &payload).map_err(|source| StoreError::io(&temporary, source))?;
            len = len.saturating_add(record_body(&payload));
        }
        out.sync_all().map_err(|source| StoreError::io(&temporary, source))?;
        drop(out);
        std::fs::rename(&temporary, &self.path).map_err(|source| StoreError::io(&self.path, source))?;
        self.file = OpenOptions::new().append(true).open(&self.path).map_err(|source| StoreError::io(&self.path, source))?;
        self.len = len;
        Ok(())
    }
}

/// A named record's payload: the cabinet session and the submission name, length-prefixed, then
/// the change set itself.
fn named_payload(sid: &str, name: &str, payload: &[u8]) -> Vec<u8> {
    let mut out = name_payload(sid, name);
    out.extend_from_slice(payload);
    out
}

/// The `(sid, name)` prefix both a named change set and a name record carry.
fn name_payload(sid: &str, name: &str) -> Vec<u8> {
    let sid = &sid.as_bytes()[..sid.len().min(usize::from(u16::MAX))];
    let name = &name.as_bytes()[..name.len().min(usize::from(u16::MAX))];
    let mut out = Vec::with_capacity(4 + sid.len() + name.len());
    out.extend_from_slice(&(sid.len() as u16).to_le_bytes());
    out.extend_from_slice(sid);
    out.extend_from_slice(&(name.len() as u16).to_le_bytes());
    out.extend_from_slice(name);
    out
}

/// Split a name prefix off a payload, leaving whatever follows it.
fn split_name(payload: &[u8]) -> Option<((String, String), &[u8])> {
    let sid_len = usize::from(u16::from_le_bytes(payload.get(..2)?.try_into().ok()?));
    let sid_at = 2usize;
    let sid = payload.get(sid_at..sid_at.checked_add(sid_len)?)?;
    let name_at = sid_at + sid_len;
    let name_len = usize::from(u16::from_le_bytes(payload.get(name_at..name_at.checked_add(2)?)?.try_into().ok()?));
    let rest_at = name_at + 2;
    let name = payload.get(rest_at..rest_at.checked_add(name_len)?)?;
    Some(((String::from_utf8_lossy(sid).into_owned(), String::from_utf8_lossy(name).into_owned()), payload.get(rest_at + name_len..)?))
}

/// The header's byte length: magic, format, the document id length and the id itself.
fn record_header(document: &[u8]) -> u64 {
    (HEADER_FIXED + document.len()) as u64
}

/// One record's byte length on top of its payload: the tag, the version, the length and the digest.
fn record_body(payload: &[u8]) -> u64 {
    (FRAME_FIXED + payload.len() + DIGEST) as u64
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

/// What the reader made of a log: the newest snapshot, the sets after it, the text records, the
/// finished submission names and the number of bytes at the end that did not form a complete,
/// verified record.
struct Parsed {
    snapshot: Option<(u64, Vec<u8>)>,
    entries: Vec<(u64, Vec<u8>)>,
    texts: Vec<Vec<u8>>,
    names: Vec<((String, String), u64)>,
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
    let mut texts = Vec::new();
    let mut names = Vec::new();
    let mut expected = 1;
    while at < bytes.len() {
        let Some((tag, version, payload)) = frame(bytes, at) else {
            return Ok(Parsed { snapshot, entries, texts, names, ignored_tail: bytes.len() - at });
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
            NAMED_CHANGE => {
                if version != expected {
                    return Err(StoreError::format(path, format!("version {version} does not follow {} in the log", expected - 1)));
                }
                let Some((key, change)) = split_name(payload) else {
                    return Err(StoreError::format(path, format!("the named set at version {version} has no readable name")));
                };
                entries.push((version, change.to_vec()));
                names.push((key, version));
                expected = version.saturating_add(1);
            }
            // A text record and a name record are independent of the version chain: the text
            // surface moves no version, and a name is only a memory of one, so neither advances
            // what the next set must follow.
            TEXT => texts.push(payload.to_vec()),
            NAME => {
                let Some((key, rest)) = split_name(payload) else {
                    return Err(StoreError::format(path, format!("the name record at version {version} does not decode")));
                };
                if !rest.is_empty() {
                    return Err(StoreError::format(path, format!("the name record at version {version} carries trailing bytes")));
                }
                names.push((key, version));
            }
            other => return Err(StoreError::format(path, format!("record tag {other} is not one this code reads"))),
        }
    }
    Ok(Parsed { snapshot, entries, texts, names, ignored_tail: 0 })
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
        store.rewrite(Some((1, b"image")), &[(2, b"two".to_vec())], &[], &[]).expect("compaction rewrites the log");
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

    #[test]
    fn the_length_tracks_the_bytes_the_relay_writes() {
        let path = scratch("length");
        let (mut store, _) = Store::open(&path, "book").expect("a fresh log opens");
        assert_eq!(store.len(), std::fs::metadata(&path).expect("the log exists").len(), "the header is the whole file");
        store.append(1, b"one").expect("a record appends");
        assert_eq!(store.len(), std::fs::metadata(&path).expect("the log exists").len(), "an append moves the length by its record");
        store.rewrite(Some((1, b"image")), &[(2, b"two".to_vec())], &[], &[]).expect("compaction rewrites the log");
        assert_eq!(store.len(), std::fs::metadata(&path).expect("the log exists").len(), "a rewrite reports the new file");
    }

    #[test]
    fn text_records_and_finished_names_round_trip_around_a_version_chain() {
        let path = scratch("texts");
        let (mut store, _) = Store::open(&path, "book").expect("a fresh log opens");
        store.append(1, b"one").expect("a record appends");
        store.append_text(b"{\"Create\":{\"text\":\"gridcraft:cell/0/A1\"}}").expect("a text record appends");
        store.append_named(2, "sid-ann", "1-abc", b"two").expect("a named set appends");
        store.append_text(b"{\"Delete\":{\"text\":\"gridcraft:cell/0/A1\",\"replica\":1,\"counter\":0}}").expect("a second text record appends");
        let (_, restored) = Store::open(&path, "book").expect("the log reopens");
        assert_eq!(restored.entries, vec![(1, b"one".to_vec()), (2, b"two".to_vec())], "a named set reads as its change bytes");
        assert_eq!(restored.texts.len(), 2, "both text records come back in order");
        assert_eq!(restored.names, vec![(("sid-ann".to_owned(), "1-abc".to_owned()), 2)], "the name keeps the version it landed on");
    }

    #[test]
    fn a_compacted_log_keeps_the_texts_and_the_evicted_names() {
        let path = scratch("compact-texts");
        let (mut store, _) = Store::open(&path, "book").expect("a fresh log opens");
        store.append_named(1, "sid-ann", "1-abc", b"one").expect("a named set appends");
        store.append_text(b"create").expect("a text record appends");
        let names = vec![(("sid-ann".to_owned(), "1-abc".to_owned()), 1)];
        store.rewrite(Some((1, b"image")), &[], &[b"create".to_vec()], &names).expect("compaction rewrites the log");
        let (_, restored) = Store::open(&path, "book").expect("the compacted log reopens");
        assert_eq!(restored.snapshot, Some((1, b"image".to_vec())));
        assert!(restored.entries.is_empty(), "the set the compaction evicted is not retained");
        assert_eq!(restored.texts, vec![b"create".to_vec()], "the text state survives the rewrite");
        assert_eq!(restored.names, names, "the finished name survives the set it named");
    }

    #[test]
    fn a_foreign_write_under_an_open_log_is_refused_before_the_next_append() {
        let path = scratch("foreign");
        let (mut store, _) = Store::open(&path, "book").expect("a fresh log opens");
        store.append(1, b"one").expect("a record appends");
        let mut file = OpenOptions::new().append(true).open(&path).expect("a second writer opens the log");
        file.write_all(b"GCRL-torn").expect("a foreign tail lands");
        drop(file);
        let refused = store.append(2, b"two");
        match &refused {
            Err(StoreError::Changed { expected, actual, .. }) => {
                assert_eq!(*expected, std::fs::metadata(&path).expect("the log exists").len() - 9, "the relay reports what it wrote");
                assert_eq!(*actual, *expected + 9, "the relay reports what the file holds");
            }
            other => panic!("a foreign write must be a named refusal: {other:?}"),
        }
        // A restart drops the foreign tail and continues from the acknowledged record.
        let (_, restored) = Store::open(&path, "book").expect("the torn log reopens");
        assert_eq!(restored.entries, vec![(1, b"one".to_vec())]);
        assert_eq!(restored.torn_tail, 9, "the ignored tail is reported");
    }
}
