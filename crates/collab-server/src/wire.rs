//! The byte layer shared by both sides: the HTTP upgrade head and unmasked/masked RFC 6455
//! frames. The server reads masked client frames and writes unmasked replies; the client does
//! the reverse.

use std::io::{self, Read, Write};
use std::net::TcpStream;

pub(crate) const MAX_FRAME: usize = 16 * 1024 * 1024;

pub(crate) fn read_head(stream: &mut TcpStream) -> io::Result<String> {
    let mut head = Vec::new();
    let mut chunk = [0u8; 512];
    while !head.windows(4).any(|window| window == b"\r\n\r\n") {
        let read = stream.read(&mut chunk)?;
        if read == 0 || head.len() > 16 * 1024 {
            return Err(io::Error::other("the handshake is incomplete"));
        }
        head.extend_from_slice(&chunk[..read]);
    }
    String::from_utf8(head).map_err(|_| io::Error::other("the handshake is not UTF-8"))
}

pub(crate) fn read_frame(stream: &mut TcpStream, masked: bool) -> io::Result<Option<(u8, Vec<u8>)>> {
    let mut head = [0u8; 2];
    match stream.read_exact(&mut head) {
        Ok(()) => {}
        Err(error) if matches!(error.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => return Ok(None),
        Err(error) => return Err(error),
    }
    if head[0] & 0x80 == 0 {
        return Err(io::Error::other("a frame is one message"));
    }
    if (head[1] & 0x80 != 0) != masked {
        return Err(io::Error::other(if masked { "a client frame is masked" } else { "a server frame is not masked" }));
    }
    let mut length = u64::from(head[1] & 0x7F);
    if length == 126 {
        let mut bytes = [0u8; 2];
        stream.read_exact(&mut bytes)?;
        length = u64::from(u16::from_be_bytes(bytes));
    } else if length == 127 {
        let mut bytes = [0u8; 8];
        stream.read_exact(&mut bytes)?;
        length = u64::from_be_bytes(bytes);
    }
    if length > MAX_FRAME as u64 {
        return Err(io::Error::other("the frame is too large"));
    }
    let mut mask = [0u8; 4];
    if masked {
        stream.read_exact(&mut mask)?;
    }
    let mut payload = vec![0u8; length as usize];
    stream.read_exact(&mut payload)?;
    if masked {
        for (index, byte) in payload.iter_mut().enumerate() {
            *byte ^= mask[index % 4];
        }
    }
    Ok(Some((head[0] & 0x0F, payload)))
}

pub(crate) fn write_frame(stream: &mut TcpStream, opcode: u8, payload: &[u8], masked: bool) -> io::Result<()> {
    let mut frame = Vec::with_capacity(payload.len() + 14);
    frame.push(0x80 | opcode);
    let mask_bit = if masked { 0x80 } else { 0 };
    if payload.len() < 126 {
        frame.push(mask_bit | payload.len() as u8);
    } else if payload.len() <= usize::from(u16::MAX) {
        frame.push(mask_bit | 126);
        frame.extend_from_slice(&(payload.len() as u16).to_be_bytes());
    } else {
        frame.push(mask_bit | 127);
        frame.extend_from_slice(&(payload.len() as u64).to_be_bytes());
    }
    if masked {
        let mask = mask();
        frame.extend_from_slice(&mask);
        frame.extend(payload.iter().enumerate().map(|(index, byte)| byte ^ mask[index % 4]));
    } else {
        frame.extend_from_slice(payload);
    }
    stream.write_all(&frame)
}

pub(crate) fn mask() -> [u8; 4] {
    static COUNTER: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0x9E37_79B9);
    let value = COUNTER.fetch_add(0x6D2B_79F5, std::sync::atomic::Ordering::Relaxed).to_le_bytes();
    [value[0] | 1, value[1] | 1, value[2] | 1, value[3] | 1]
}
