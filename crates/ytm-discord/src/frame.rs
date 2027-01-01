//! Discord IPC frame encoding and decoding.
//!
//! A frame is `int32le opcode`, `int32le length`, then `length` bytes of UTF-8 JSON
//! (spec §14.1, F283). The opcodes are pinned by Discord's local IPC protocol.

use std::io::{self, Read};

/// Handshake opcode, sent right after connecting.
pub const OPCODE_HANDSHAKE: i32 = 0;
/// Frame opcode, used for every command.
pub const OPCODE_FRAME: i32 = 1;
/// Close opcode.
pub const OPCODE_CLOSE: i32 = 2;
/// Ping opcode, echoed back as [`OPCODE_PONG`].
pub const OPCODE_PING: i32 = 3;
/// Pong opcode.
pub const OPCODE_PONG: i32 = 4;

/// Largest frame payload accepted from Discord.
///
/// The original had no bound and would allocate whatever the header claimed; a frame
/// bigger than this is treated as a broken connection instead.
pub const MAX_FRAME_BYTES: usize = 1024 * 1024;

/// Encodes a frame: opcode and length as little-endian `i32`, then the payload bytes.
pub fn encode_frame(opcode: i32, payload: &[u8]) -> Vec<u8> {
    let mut buffer = Vec::with_capacity(8 + payload.len());
    buffer.extend_from_slice(&opcode.to_le_bytes());
    buffer.extend_from_slice(&(payload.len() as i32).to_le_bytes());
    buffer.extend_from_slice(payload);
    buffer
}

/// Encodes a frame whose payload is a UTF-8 JSON string.
pub fn encode_json_frame(opcode: i32, json: &str) -> Vec<u8> {
    encode_frame(opcode, json.as_bytes())
}

/// Reads one frame from `reader`.
///
/// Returns `Ok(None)` on a clean end of stream at a frame boundary, and an
/// [`io::ErrorKind::UnexpectedEof`] error when the stream ends in the middle of a frame.
/// A negative or oversized length is reported as [`io::ErrorKind::InvalidData`].
pub fn read_frame<R: Read>(reader: &mut R) -> io::Result<Option<(i32, Vec<u8>)>> {
    let mut header = [0u8; 8];
    if !read_exact_or_eof(reader, &mut header)? {
        return Ok(None);
    }
    let opcode = i32::from_le_bytes([header[0], header[1], header[2], header[3]]);
    let length = i32::from_le_bytes([header[4], header[5], header[6], header[7]]);
    let length = usize::try_from(length).map_err(|_| {
        io::Error::new(io::ErrorKind::InvalidData, format!("negative frame length {length}"))
    })?;
    if length > MAX_FRAME_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("frame of {length} bytes exceeds {MAX_FRAME_BYTES}"),
        ));
    }
    let mut payload = vec![0u8; length];
    reader.read_exact(&mut payload)?;
    Ok(Some((opcode, payload)))
}

/// Fills `buffer`; returns `Ok(false)` only when EOF happens before the first byte.
fn read_exact_or_eof<R: Read>(reader: &mut R, buffer: &mut [u8]) -> io::Result<bool> {
    let mut read = 0;
    while read < buffer.len() {
        match reader.read(&mut buffer[read..]) {
            Ok(0) if read == 0 => return Ok(false),
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "stream ended in the middle of a frame header",
                ));
            }
            Ok(count) => read += count,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_layout_is_int32le_opcode_then_int32le_length_then_utf8_json() {
        let frame = encode_json_frame(OPCODE_HANDSHAKE, "{\"v\":1,\"client_id\":\"abc\"}");
        let payload = b"{\"v\":1,\"client_id\":\"abc\"}";
        let mut expected = Vec::new();
        expected.extend_from_slice(&[0, 0, 0, 0]);
        expected.extend_from_slice(&(payload.len() as i32).to_le_bytes());
        expected.extend_from_slice(payload);
        assert_eq!(frame, expected);
        assert_eq!(frame[0..4], [0, 0, 0, 0]);
        assert_eq!(frame[4..8], [25, 0, 0, 0]);
        assert_eq!(&frame[8..], payload);
    }

    #[test]
    fn frames_round_trip_and_ignore_nothing_about_unicode() {
        let json = "{\"state\":\"Björk — 🎵 日本語\"}";
        let frame = encode_json_frame(OPCODE_FRAME, json);
        let mut cursor = std::io::Cursor::new(frame);
        let (opcode, payload) = read_frame(&mut cursor).unwrap().unwrap();
        assert_eq!(opcode, OPCODE_FRAME);
        assert_eq!(String::from_utf8(payload).unwrap(), json);
        assert!(read_frame(&mut cursor).unwrap().is_none());
    }

    #[test]
    fn reads_frames_split_across_reads() {
        let frame = encode_json_frame(OPCODE_PING, "{\"nonce\":1}");
        let mut joined = frame.clone();
        joined.extend_from_slice(&encode_json_frame(OPCODE_CLOSE, "{}"));
        let mut reader = OneByteReader { data: joined, position: 0 };
        let (op1, p1) = read_frame(&mut reader).unwrap().unwrap();
        let (op2, p2) = read_frame(&mut reader).unwrap().unwrap();
        assert_eq!(op1, OPCODE_PING);
        assert_eq!(p1, b"{\"nonce\":1}");
        assert_eq!(op2, OPCODE_CLOSE);
        assert_eq!(p2, b"{}");
        assert!(read_frame(&mut reader).unwrap().is_none());
    }

    #[test]
    fn truncated_frames_and_bad_lengths_are_errors() {
        let mut truncated = encode_json_frame(OPCODE_FRAME, "{\"a\":1}");
        truncated.truncate(12);
        let error = read_frame(&mut std::io::Cursor::new(truncated)).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::UnexpectedEof);

        let mut negative = vec![0u8; 8];
        negative[4..8].copy_from_slice(&(-1i32).to_le_bytes());
        let error = read_frame(&mut std::io::Cursor::new(negative)).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);

        let mut huge = vec![0u8; 8];
        huge[4..8].copy_from_slice(&((MAX_FRAME_BYTES as i32) + 1).to_le_bytes());
        let error = read_frame(&mut std::io::Cursor::new(huge)).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    }

    struct OneByteReader {
        data: Vec<u8>,
        position: usize,
    }

    impl Read for OneByteReader {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if self.position >= self.data.len() || buf.is_empty() {
                return Ok(0);
            }
            buf[0] = self.data[self.position];
            self.position += 1;
            Ok(1)
        }
    }
}
