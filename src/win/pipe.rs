//! Native Discord IPC named-pipe transport (`\\.\pipe\discord-ipc-0`..`9`).
//! Framing matches Discord's local IPC wire format: `[opcode: u32 LE][len: u32 LE][json_bytes]`.
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};

pub const OP_HANDSHAKE: u32 = 0;
pub const OP_FRAME: u32 = 1;
pub const OP_CLOSE: u32 = 2;
pub const OP_PING: u32 = 3;
pub const OP_PONG: u32 = 4;

/// Maximum Discord IPC frame payload we accept/send (64 KiB).
pub const MAX_FRAME_LEN: usize = 64 * 1024;
/// Discord scans pipe slots `discord-ipc-0` through `discord-ipc-9`.
pub const PIPE_SLOTS: std::ops::RangeInclusive<usize> = 0..=9;

pub fn pipe_path(slot: usize) -> String {
    format!(r"\\.\pipe\discord-ipc-{slot}")
}

/// Encodes one Discord IPC frame (`[opcode: u32 LE][len: u32 LE][payload]`).
pub fn encode_frame(opcode: u32, payload: &[u8]) -> io::Result<Vec<u8>> {
    if payload.len() > MAX_FRAME_LEN {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("Discord IPC payload exceeds {MAX_FRAME_LEN} bytes"),
        ));
    }
    let len = u32::try_from(payload.len())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "Discord IPC payload too large"))?;
    let mut out = Vec::with_capacity(8 + payload.len());
    out.extend_from_slice(&opcode.to_le_bytes());
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(payload);
    Ok(out)
}

/// Decodes the 8-byte Discord IPC frame header into `(opcode, payload_len)`.
pub fn decode_frame_header(header: [u8; 8]) -> (u32, usize) {
    let opcode = u32::from_le_bytes([header[0], header[1], header[2], header[3]]);
    let len = u32::from_le_bytes([header[4], header[5], header[6], header[7]]) as usize;
    (opcode, len)
}

/// Writes one framed message to `w` and flushes it.
pub fn write_frame<W: Write>(w: &mut W, opcode: u32, payload: &[u8]) -> io::Result<()> {
    let frame = encode_frame(opcode, payload)?;
    w.write_all(&frame)?;
    w.flush()
}

/// Reads one framed message from `r`, enforcing [`MAX_FRAME_LEN`].
pub fn read_frame<R: Read>(r: &mut R) -> io::Result<(u32, Vec<u8>)> {
    let mut header = [0u8; 8];
    r.read_exact(&mut header)?;
    let (opcode, len) = decode_frame_header(header);
    if len > MAX_FRAME_LEN {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("Discord IPC frame length {len} exceeds {MAX_FRAME_LEN}"),
        ));
    }
    let mut payload = vec![0u8; len];
    if len > 0 {
        r.read_exact(&mut payload)?;
    }
    Ok((opcode, payload))
}

/// Live named-pipe handle to a running Discord desktop client.
pub struct DiscordIpcPipe {
    pub slot: usize,
    file: fs::File,
}

impl DiscordIpcPipe {
    /// Tries `\\.\pipe\discord-ipc-0`..`9` via `OpenOptions::new().read(true).write(true)`.
    pub fn connect_first() -> Option<Self> {
        for slot in PIPE_SLOTS {
            let path = pipe_path(slot);
            if let Ok(file) = OpenOptions::new().read(true).write(true).open(&path) {
                return Some(Self { slot, file });
            }
        }
        None
    }

    pub fn write_frame(&mut self, opcode: u32, payload: &[u8]) -> io::Result<()> {
        write_frame(&mut self.file, opcode, payload)
    }

    pub fn read_frame(&mut self) -> io::Result<(u32, Vec<u8>)> {
        read_frame(&mut self.file)
    }

    /// Returns bytes immediately readable on the pipe without blocking (via `PeekNamedPipe`).
    pub fn bytes_available(&self) -> io::Result<u32> {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Foundation::HANDLE;
        use windows_sys::Win32::System::Pipes::PeekNamedPipe;
        let mut avail = 0u32;
        // SAFETY: `self.file` owns a live named-pipe handle; null pointers are permitted for unused outputs.
        let ok = unsafe {
            PeekNamedPipe(
                self.file.as_raw_handle() as HANDLE,
                std::ptr::null_mut(),
                0,
                std::ptr::null_mut(),
                &mut avail,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(avail)
    }

    /// Sends a best-effort CLOSE frame before dropping the handle.
    pub fn close(mut self) {
        let _ = write_frame(&mut self.file, OP_CLOSE, b"{}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn frame_encode_decode_roundtrip() {
        let cases = [
            (OP_HANDSHAKE, br#"{"v":1,"client_id":"1576268075815407706"}"#.as_slice()),
            (OP_FRAME, br#"{"cmd":"SET_ACTIVITY","args":{"pid":42},"nonce":"1"}"#.as_slice()),
            (OP_PING, br#"hello"#.as_slice()),
            (OP_PONG, br#"hello"#.as_slice()),
            (OP_CLOSE, br#""#.as_slice()),
        ];
        let mut wire = Vec::new();
        for (op, body) in cases {
            write_frame(&mut wire, op, body).unwrap();
        }
        let mut cur = Cursor::new(wire);
        for (op, body) in cases {
            let (got_op, got_body) = read_frame(&mut cur).unwrap();
            assert_eq!(got_op, op);
            assert_eq!(got_body, body);
        }
        assert!(read_frame(&mut cur).is_err(), "EOF after last frame");
    }

    #[test]
    fn rejects_oversized_frame_on_encode_and_decode() {
        let too_big = vec![b'x'; MAX_FRAME_LEN + 1];
        assert!(encode_frame(OP_FRAME, &too_big).is_err());

        let mut header = Vec::new();
        header.extend_from_slice(&OP_FRAME.to_le_bytes());
        header.extend_from_slice(&((MAX_FRAME_LEN as u32) + 1).to_le_bytes());
        let err = read_frame(&mut Cursor::new(header)).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn pipe_paths_cover_zero_to_nine() {
        let paths: Vec<String> = PIPE_SLOTS.map(pipe_path).collect();
        assert_eq!(paths.len(), 10);
        assert_eq!(paths[0], r"\\.\pipe\discord-ipc-0");
        assert_eq!(paths[9], r"\\.\pipe\discord-ipc-9");
    }
}
