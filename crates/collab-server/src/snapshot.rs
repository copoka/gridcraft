//! One compaction snapshot across several transport frames.
//!
//! A room whose document is larger than one WebSocket frame cannot be caught up with a single
//! `Snapshot` frame: the transport refuses a frame over its limit. The relay splits the encoded
//! snapshot into parts, each small enough for one frame, and names the snapshot version and the
//! part's place in a fixed binary header so the receiver can assemble the bytes again before it
//! hands them to the adapter. Every part of one snapshot carries the relay's compaction version,
//! so assembling them never moves a version: the snapshot still installs the document at the base
//! the relay assigned.

pub(crate) const MAGIC: [u8; 4] = *b"GCSP";

/// Magic, version, index and total, all big-endian.
const HEADER: usize = 4 + 8 + 4 + 4;

/// The default slice of one part. A part becomes base64 in a `BodyDto::Frame` inside a JSON reply,
/// so 4 MiB of snapshot is about 5.3 MiB on the wire, well under the 16 MiB frame limit.
pub(crate) const MAX_PART_BYTES: usize = 4 * 1024 * 1024;

/// One slice of a snapshot, read back from its frame.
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

/// Split one encoded snapshot into frames of at most `part` bytes of payload (plus the header).
/// The `version` travels in every header; the receiver's assembled bytes keep it.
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

/// Read a frame as a part. `None` means the bytes are not a part (an inline `Snapshot` or a change
/// set, for example), so the caller keeps the frame as it is.
pub(crate) fn parse(bytes: &[u8]) -> Option<Part> {
    if bytes.len() < HEADER || &bytes[..4] != MAGIC.as_slice() {
        return None;
    }
    let version = u64::from_be_bytes(bytes[4..12].try_into().ok()?);
    let index = u32::from_be_bytes(bytes[12..16].try_into().ok()?);
    let total = u32::from_be_bytes(bytes[16..20].try_into().ok()?);
    if total == 0 || index >= total {
        return None;
    }
    Some(Part { version, index, total, slice: bytes[HEADER..].to_vec() })
}

/// Join the parts of one snapshot back into the bytes the relay encoded. `None` means a part is
/// missing, duplicated, out of one version or not contiguous, so the receiver refuses instead of
/// installing a truncated document.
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_snapshot_splits_and_reassembles_to_the_same_bytes() {
        let bytes: Vec<u8> = (0..500u16).map(|value| (value % 251) as u8).collect();
        let frames = split(&bytes, 7, 64);
        assert!(frames.len() > 1, "the snapshot needs more than one part");
        let parts: Vec<Part> = frames.iter().filter_map(|frame| parse(frame)).collect();
        assert_eq!(parts.len(), frames.len(), "every frame parses as a part");
        assert!(parts.iter().all(|part| part.version == 7 && part.total == parts.len() as u32));
        assert_eq!(assemble(&parts).as_deref(), Some(bytes.as_slice()));
    }

    #[test]
    fn a_missing_or_foreign_part_refuses_to_assemble() {
        let frames = split(b"abcdefgh", 3, 2);
        let mut parts: Vec<Part> = frames.iter().filter_map(|frame| parse(frame)).collect();
        if let Some(held) = parts.pop() {
            assert!(assemble(&parts).is_none(), "a part is missing");
            parts.push(held);
        }
        if let Some(first) = parts.first_mut() {
            first.version = 4;
        }
        assert!(assemble(&parts).is_none(), "the parts are not one version");
    }

    #[test]
    fn a_change_set_frame_is_not_a_part() {
        assert!(parse(b"{\"version\":1}").is_none(), "a change set keeps its own frame");
    }
}
