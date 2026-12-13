//! One change set across several transport messages.
//!
//! A set that carries a whole `DocumentImage` (a structural undo or redo) is far larger than one
//! WebSocket frame: the ten-thousand-row workbook's undo is 19 863 419 bytes against a 16 MiB
//! frame limit. Snapshots already split; change sets did not, so such a set was either lost or
//! took the connection down. Both directions frame it here instead, under a magic of their own:
//! the relay hands an oversized journal entry to a peer as parts that all keep the entry's
//! version, and a client submits an oversized set as parts the relay joins before it applies
//! anything. A truncated run is refused by name, never installed and never silently dropped.
//!
//! The header is the snapshot's: magic, version, index, total, all big-endian.

pub(crate) const MAGIC: [u8; 4] = *b"GCCS";

/// Magic, version, index and total, all big-endian.
const HEADER: usize = 4 + 8 + 4 + 4;

/// The default slice of one part. A part becomes base64 inside one JSON message, so 4 MiB is about
/// 5.3 MiB on the wire, well under the 16 MiB frame limit.
pub(crate) const MAX_PART_BYTES: usize = 4 * 1024 * 1024;

/// The most bytes one submitted set may assemble to. A set above this is refused with a named
/// error before a connection is at risk, not by dropping the socket.
pub(crate) const MAX_SUBMISSION_BYTES: usize = 64 * 1024 * 1024;

/// The most parts one submission may have.
pub(crate) const MAX_PARTS: u32 = 64;

/// One slice of a change set, read back from its frame.
#[derive(Clone)]
pub(crate) struct Part {
    pub version: u64,
    pub index: u32,
    pub total: u32,
    pub slice: Vec<u8>,
}

fn header(out: &mut Vec<u8>, version: u64, index: u32, total: u32) {
    out.extend_from_slice(&MAGIC);
    out.extend_from_slice(&version.to_be_bytes());
    out.extend_from_slice(&index.to_be_bytes());
    out.extend_from_slice(&total.to_be_bytes());
}

/// Split one encoded change set into frames of at most `part` bytes of payload plus the header.
/// The set's version travels in every header, so the assembled bytes keep it.
pub(crate) fn split(bytes: &[u8], version: u64, part: usize) -> Vec<Vec<u8>> {
    let part = part.max(1);
    let total = u32::try_from(bytes.len().div_ceil(part).max(1)).unwrap_or(u32::MAX);
    if bytes.is_empty() {
        let mut frame = Vec::with_capacity(HEADER);
        header(&mut frame, version, 0, 1);
        return vec![frame];
    }
    bytes
        .chunks(part)
        .enumerate()
        .map(|(index, slice)| {
            let mut frame = Vec::with_capacity(HEADER + slice.len());
            header(&mut frame, version, u32::try_from(index).unwrap_or(u32::MAX), total);
            frame.extend_from_slice(slice);
            frame
        })
        .collect()
}

/// Read a frame as a part. `None` means the bytes are not a part (an inline change set, for
/// example), so the caller keeps the frame as it is.
pub(crate) fn parse(bytes: &[u8]) -> Option<Part> {
    if bytes.len() < HEADER || &bytes[..4] != MAGIC.as_slice() {
        return None;
    }
    let version = u64::from_be_bytes(bytes[4..12].try_into().ok()?);
    let index = u32::from_be_bytes(bytes[12..16].try_into().ok()?);
    let total = u32::from_be_bytes(bytes[16..20].try_into().ok()?);
    if total == 0 || total > MAX_PARTS || index >= total {
        return None;
    }
    Some(Part { version, index, total, slice: bytes[HEADER..].to_vec() })
}

/// Join the parts of one change set back into the bytes the relay encoded. `None` means a part is
/// missing, duplicated, out of one version or not contiguous, so the receiver refuses instead of
/// applying a truncated image.
pub(crate) fn assemble(parts: &[Part]) -> Option<Vec<u8>> {
    let first = parts.first()?;
    let (version, total) = (first.version, first.total);
    if parts.len() != total as usize {
        return None;
    }
    let mut ordered: Vec<&Part> = parts.iter().collect();
    ordered.sort_by_key(|part| part.index);
    let mut bytes = Vec::new();
    for (expected, part) in ordered.into_iter().enumerate() {
        if part.index != u32::try_from(expected).ok()? || part.version != version || part.total != total {
            return None;
        }
        bytes.extend_from_slice(&part.slice);
    }
    Some(bytes)
}

/// What accepting one part did.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Step {
    /// More parts are needed; nothing is applied.
    Pending,
    /// The set is whole; the caller applies these bytes once and assigns one version.
    Done(Vec<u8>),
}

/// The parts of one submitted change set as the relay collects them. Parts may arrive in any
/// order and may repeat: a repeat with the same bytes is a no-op, a repeat with other bytes is
/// refused by name, and a missing part keeps the set incomplete, so a truncated image never
/// reaches the replica and no version moves.
pub(crate) struct Assembler {
    total: u32,
    parts: Vec<Option<Vec<u8>>>,
    filled: usize,
    bytes: usize,
}

impl Assembler {
    pub(crate) fn new(total: u32) -> Result<Assembler, String> {
        if total == 0 || total > MAX_PARTS {
            return Err(format!("a change set is 1..={MAX_PARTS} parts, not {total}"));
        }
        Ok(Assembler { total, parts: vec![None; total as usize], filled: 0, bytes: 0 })
    }

    pub(crate) fn total(&self) -> u32 {
        self.total
    }

    pub(crate) fn accept(&mut self, index: u32, slice: Vec<u8>) -> Result<Step, String> {
        if index >= self.total {
            return Err(format!("part {index} is outside 0..{}", self.total));
        }
        match &self.parts[index as usize] {
            Some(held) if *held == slice => {}
            Some(_) => return Err(format!("two parts claim index {index}")),
            None => {
                let bytes = self.bytes.saturating_add(slice.len());
                if bytes > MAX_SUBMISSION_BYTES {
                    return Err(format!("a change set is above the {MAX_SUBMISSION_BYTES}-byte submission budget"));
                }
                self.bytes = bytes;
                self.parts[index as usize] = Some(slice);
                self.filled += 1;
            }
        }
        if self.filled == self.total as usize {
            Ok(Step::Done(self.parts.iter().flatten().flat_map(|slice| slice.iter().copied()).collect()))
        } else {
            Ok(Step::Pending)
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn a_change_set_splits_and_reassembles_to_the_same_bytes_in_any_arrival_order() {
        let bytes: Vec<u8> = (0..500u16).map(|value| (value % 251) as u8).collect();
        let frames = split(&bytes, 7, 64);
        assert!(frames.len() > 1, "the set needs more than one part");
        let mut parts: Vec<Part> = frames.iter().filter_map(|frame| parse(frame)).collect();
        assert_eq!(parts.len(), frames.len(), "every frame parses as a part");
        assert!(parts.iter().all(|part| part.version == 7 && part.total == parts.len() as u32));
        assert_eq!(assemble(&parts).as_deref(), Some(bytes.as_slice()));
        parts.reverse();
        assert_eq!(assemble(&parts).as_deref(), Some(bytes.as_slice()), "the arrival order does not matter");
    }

    #[test]
    fn a_missing_duplicated_or_foreign_part_refuses_to_assemble() {
        let part = |version: u64, index: u32, slice: &[u8]| Part { version, index, total: 4, slice: slice.to_vec() };
        let full = vec![part(3, 0, b"ab"), part(3, 1, b"cd"), part(3, 2, b"ef"), part(3, 3, b"gh")];
        assert_eq!(assemble(&full).as_deref(), Some(b"abcdefgh".as_slice()));
        assert!(assemble(&full[..3]).is_none(), "a part is missing");
        let mut duplicate = full.clone();
        duplicate.push(part(3, 1, b"cd"));
        assert!(assemble(&duplicate).is_none(), "a duplicated part makes five of four");
        let mut foreign = full.clone();
        foreign[0] = part(4, 0, b"ab");
        assert!(assemble(&foreign).is_none(), "the parts are not one version");
        let mut gap = full.clone();
        gap[2] = part(3, 4, b"ef");
        assert!(assemble(&gap).is_none(), "a part outside the run is refused");
    }

    #[test]
    fn a_submission_assembles_out_of_order_and_ignores_a_repeated_slice() {
        let mut assembler = Assembler::new(3).expect("three parts are within the budget");
        assert_eq!(assembler.accept(2, b"ef".to_vec()), Ok(Step::Pending));
        assert_eq!(assembler.accept(0, b"ab".to_vec()), Ok(Step::Pending));
        assert_eq!(assembler.accept(0, b"ab".to_vec()), Ok(Step::Pending), "a repeat is a no-op");
        assert!(assembler.accept(0, b"zz".to_vec()).is_err(), "a second slice cannot claim index 0");
        assert_eq!(assembler.accept(1, b"cd".to_vec()), Ok(Step::Done(b"abcdef".to_vec())), "the slices join in index order, not arrival order");
        assert!(Assembler::new(0).is_err(), "a set has at least one part");
        assert!(Assembler::new(MAX_PARTS + 1).is_err(), "a set stays within the part budget");
        let mut held = Assembler::new(2).expect("two parts are within the budget");
        assert!(held.accept(2, b"x".to_vec()).is_err(), "an index outside the run is refused");
    }

    #[test]
    fn a_snapshot_part_is_not_a_change_set_part() {
        assert!(parse(b"GCSP\x00\x00\x00\x00\x00\x00\x00\x07\x00\x00\x00\x00\x00\x00\x00\x01").is_none());
        assert!(parse(b"{\"version\":1}").is_none(), "an inline set keeps its own frame");
    }
}
