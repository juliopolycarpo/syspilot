//! Length-prefixed `postcard` framing.
//!
//! A frame is a little-endian `u32` payload length followed by the payload.
//! The length is checked against [`MAX_FRAME_LEN`] before anything is
//! allocated, so a hostile peer cannot make the service reserve memory.
//!
//! The payload is decoded as one value from its start. Bytes after the value
//! inside the frame are ignored, not refused, so a peer that appends a field
//! to a message is still understood as far as the fields both sides know.

use std::fmt;
use std::io::{self, Read, Write};

use serde::Serialize;
use serde::de::DeserializeOwned;

/// Largest accepted payload, in bytes. The biggest legitimate message is the
/// tweak catalog with all its texts, which is well under this.
pub const MAX_FRAME_LEN: u32 = 1024 * 1024;

/// Why a frame could not be read or written.
#[derive(Debug)]
pub enum FrameError {
    /// The peer closed the connection cleanly between frames.
    Closed,
    /// The connection ended in the middle of a frame.
    Truncated {
        /// Bytes the frame header announced.
        expected: usize,
        /// Bytes that actually arrived.
        received: usize,
    },
    /// The announced payload length exceeds [`MAX_FRAME_LEN`].
    Oversized {
        /// Announced length.
        len: u32,
    },
    /// The payload is not a valid encoding of the expected type.
    Malformed(postcard::Error),
    /// The transport failed.
    Io(io::Error),
}

impl fmt::Display for FrameError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Closed => f.write_str("(frame): connection closed"),
            Self::Truncated { expected, received } => {
                write!(f, "(frame): expected {expected} payload bytes | received: {received}")
            }
            Self::Oversized { len } => {
                write!(f, "(frame): expected length <= {MAX_FRAME_LEN} | received: {len}")
            }
            Self::Malformed(error) => write!(f, "(frame): payload does not decode: {error}"),
            Self::Io(error) => write!(f, "(frame): transport failed: {error}"),
        }
    }
}

impl std::error::Error for FrameError {}

impl From<io::Error> for FrameError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

/// Encodes `message` and writes it as one frame.
pub fn write_frame<W: Write, T: Serialize>(writer: &mut W, message: &T) -> Result<(), FrameError> {
    // Encode after four placeholder bytes, so the frame is built in one
    // buffer and the length is filled in once the payload size is known.
    let mut frame = postcard::to_extend(message, vec![0u8; 4]).map_err(FrameError::Malformed)?;
    let payload_len = frame.len() - 4;
    let len = u32::try_from(payload_len)
        .ok()
        .filter(|len| *len <= MAX_FRAME_LEN)
        .ok_or(FrameError::Oversized { len: u32::try_from(payload_len).unwrap_or(u32::MAX) })?;
    frame[..4].copy_from_slice(&len.to_le_bytes());
    // One write per frame keeps a frame atomic on a pipe.
    writer.write_all(&frame)?;
    writer.flush()?;
    Ok(())
}

/// Reads one frame and decodes it.
pub fn read_frame<R: Read, T: DeserializeOwned>(reader: &mut R) -> Result<T, FrameError> {
    let mut header = [0u8; 4];
    match read_up_to(reader, &mut header)? {
        0 => return Err(FrameError::Closed),
        4 => {}
        received => return Err(FrameError::Truncated { expected: 4, received }),
    }
    let len = u32::from_le_bytes(header);
    if len > MAX_FRAME_LEN {
        return Err(FrameError::Oversized { len });
    }
    let mut payload = vec![0u8; len as usize];
    let received = read_up_to(reader, &mut payload)?;
    if received != payload.len() {
        return Err(FrameError::Truncated { expected: payload.len(), received });
    }
    postcard::from_bytes(&payload).map_err(FrameError::Malformed)
}

/// Fills `buffer` as far as the stream allows and returns the byte count.
/// A broken pipe counts as end of stream: that is how a named pipe reports
/// that the peer has gone.
fn read_up_to<R: Read>(reader: &mut R, buffer: &mut [u8]) -> Result<usize, FrameError> {
    let mut filled = 0;
    while filled < buffer.len() {
        match reader.read(&mut buffer[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) if error.kind() == io::ErrorKind::BrokenPipe => break,
            Err(error) => return Err(FrameError::Io(error)),
        }
    }
    Ok(filled)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::message::Request;
    use crate::test_pipe;
    use crate::win::PipeStream;
    use std::io::Cursor;
    use std::sync::mpsc;
    use std::time::Duration;

    /// A sink that counts `write` calls, to pin one write per frame.
    #[derive(Default)]
    struct CountingWriter {
        calls: usize,
    }

    impl Write for CountingWriter {
        fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
            self.calls += 1;
            Ok(buffer.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn frame_round_trips() {
        let mut wire = Vec::new();
        write_frame(&mut wire, &("hello".to_owned(), 42u32)).unwrap();
        let decoded: (String, u32) = read_frame(&mut Cursor::new(wire)).unwrap();
        assert_eq!(decoded, ("hello".to_owned(), 42));
    }

    /// The wire format is a contract with every released app and service:
    /// a little-endian length, then the postcard payload.
    #[test]
    fn frame_bytes_are_the_length_then_the_payload() {
        let mut wire = Vec::new();
        write_frame(&mut wire, &"hi".to_owned()).unwrap();
        assert_eq!(wire, [3, 0, 0, 0, 2, b'h', b'i'], "(frame bytes)");
    }

    /// One `write` call per frame keeps it atomic on a pipe.
    #[test]
    fn a_frame_is_written_with_one_call() {
        let mut writer = CountingWriter::default();
        write_frame(&mut writer, &("hello".to_owned(), 42u32)).unwrap();
        assert_eq!(
            writer.calls, 1,
            "(write calls per frame): expected 1 | received: {}",
            writer.calls
        );
    }

    #[test]
    fn end_of_stream_between_frames_is_a_clean_close() {
        let result: Result<u32, _> = read_frame(&mut Cursor::new(Vec::new()));
        assert!(matches!(result, Err(FrameError::Closed)), "{result:?}");
    }

    #[test]
    fn truncated_header_is_rejected() {
        let result: Result<u32, _> = read_frame(&mut Cursor::new(vec![1, 0]));
        assert!(
            matches!(result, Err(FrameError::Truncated { expected: 4, received: 2 })),
            "{result:?}"
        );
    }

    #[test]
    fn truncated_payload_is_rejected() {
        let mut wire = Vec::new();
        write_frame(&mut wire, &"a longer payload".to_owned()).unwrap();
        wire.truncate(wire.len() - 3);
        let result: Result<String, _> = read_frame(&mut Cursor::new(wire));
        assert!(
            matches!(result, Err(FrameError::Truncated { expected: 17, received: 14 })),
            "{result:?}"
        );
    }

    #[test]
    fn oversized_frame_is_rejected_before_allocating() {
        let wire = (MAX_FRAME_LEN + 1).to_le_bytes().to_vec();
        let result: Result<String, _> = read_frame(&mut Cursor::new(wire));
        assert!(matches!(result, Err(FrameError::Oversized { len }) if len == MAX_FRAME_LEN + 1));
    }

    #[test]
    fn oversized_message_is_not_written() {
        let mut wire = Vec::new();
        // postcard prefixes the bytes with a 3-byte varint length.
        let result = write_frame(&mut wire, &vec![0u8; MAX_FRAME_LEN as usize + 1]);
        assert!(
            matches!(result, Err(FrameError::Oversized { len }) if len == MAX_FRAME_LEN + 4),
            "(oversized message): expected Oversized {{ len: {} }} | received: {result:?}",
            MAX_FRAME_LEN + 4
        );
        assert!(wire.is_empty(), "(bytes written): expected none | received: {}", wire.len());
    }

    /// Bytes whose postcard payload is exactly `payload_len` long: a 3-byte
    /// varint length (for lengths from 16384 to 2097151), then the bytes.
    fn bytes_with_payload_len(payload_len: u32) -> Vec<u8> {
        vec![0u8; payload_len as usize - 3]
    }

    #[test]
    fn a_payload_of_exactly_the_limit_is_written_and_read() {
        let message = bytes_with_payload_len(MAX_FRAME_LEN);
        let mut wire = Vec::new();
        write_frame(&mut wire, &message).unwrap();
        assert_eq!(
            wire[..4],
            MAX_FRAME_LEN.to_le_bytes(),
            "(frame header): expected the length {MAX_FRAME_LEN}"
        );
        let decoded: Vec<u8> = read_frame(&mut Cursor::new(wire)).unwrap();
        assert_eq!(decoded.len(), message.len(), "(decoded bytes)");
    }

    #[test]
    fn a_payload_one_byte_over_the_limit_is_refused_both_ways() {
        let message = bytes_with_payload_len(MAX_FRAME_LEN + 1);
        let mut wire = Vec::new();
        let written = write_frame(&mut wire, &message);
        assert!(
            matches!(written, Err(FrameError::Oversized { len }) if len == MAX_FRAME_LEN + 1),
            "(write of limit + 1): expected Oversized {{ len: {} }} | received: {written:?}",
            MAX_FRAME_LEN + 1
        );
        let mut header = (MAX_FRAME_LEN + 1).to_le_bytes().to_vec();
        header.extend_from_slice(&vec![0u8; MAX_FRAME_LEN as usize + 1]);
        let read: Result<Vec<u8>, _> = read_frame(&mut Cursor::new(header));
        assert!(
            matches!(read, Err(FrameError::Oversized { len }) if len == MAX_FRAME_LEN + 1),
            "(read of limit + 1): expected Oversized {{ len: {} }} | received: {read:?}",
            MAX_FRAME_LEN + 1
        );
    }

    /// Serves its bytes, then fails with `kind` where a `Cursor` would
    /// report the end of the stream: a named pipe says `BrokenPipe` when the
    /// peer goes away.
    struct FailsAfterItsBytes {
        bytes: Cursor<Vec<u8>>,
        kind: io::ErrorKind,
    }

    impl FailsAfterItsBytes {
        fn new(bytes: Vec<u8>, kind: io::ErrorKind) -> Self {
            Self { bytes: Cursor::new(bytes), kind }
        }
    }

    impl Read for FailsAfterItsBytes {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            match self.bytes.read(buffer)? {
                0 => Err(io::Error::from(self.kind)),
                served => Ok(served),
            }
        }
    }

    /// Answers every other `read` with `Interrupted`, as a signal-hit call
    /// would, and serves one byte on the rest.
    struct InterruptedBetweenBytes {
        bytes: Cursor<Vec<u8>>,
        interrupt_next: bool,
    }

    impl Read for InterruptedBetweenBytes {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            self.interrupt_next = !self.interrupt_next;
            if self.interrupt_next {
                return Err(io::Error::from(io::ErrorKind::Interrupted));
            }
            let one = buffer.len().min(1);
            self.bytes.read(&mut buffer[..one])
        }
    }

    #[test]
    fn a_broken_pipe_before_any_byte_is_a_clean_close() {
        let mut reader = FailsAfterItsBytes::new(Vec::new(), io::ErrorKind::BrokenPipe);
        let result: Result<u32, _> = read_frame(&mut reader);
        assert!(
            matches!(result, Err(FrameError::Closed)),
            "(read after the peer left): expected Closed | received: {result:?}"
        );
    }

    #[test]
    fn a_broken_pipe_inside_the_header_reports_the_bytes_received() {
        let mut reader = FailsAfterItsBytes::new(vec![9, 0], io::ErrorKind::BrokenPipe);
        let result: Result<u32, _> = read_frame(&mut reader);
        assert!(
            matches!(result, Err(FrameError::Truncated { expected: 4, received: 2 })),
            "(broken pipe after 2 header bytes): expected Truncated {{ expected: 4, received: 2 }} | received: {result:?}"
        );
    }

    #[test]
    fn a_broken_pipe_inside_the_payload_reports_the_bytes_received() {
        let mut wire = Vec::new();
        write_frame(&mut wire, &"a longer payload".to_owned()).unwrap();
        wire.truncate(4 + 5);
        let mut reader = FailsAfterItsBytes::new(wire, io::ErrorKind::BrokenPipe);
        let result: Result<String, _> = read_frame(&mut reader);
        assert!(
            matches!(result, Err(FrameError::Truncated { expected: 17, received: 5 })),
            "(broken pipe after 5 payload bytes): expected Truncated {{ expected: 17, received: 5 }} | received: {result:?}"
        );
    }

    #[test]
    fn another_transport_error_mid_frame_is_reported_as_io() {
        let mut reader = FailsAfterItsBytes::new(vec![9, 0], io::ErrorKind::ConnectionReset);
        let result: Result<u32, _> = read_frame(&mut reader);
        assert!(
            matches!(&result, Err(FrameError::Io(error)) if error.kind() == io::ErrorKind::ConnectionReset),
            "(reset after 2 header bytes): expected Io(ConnectionReset) | received: {result:?}"
        );
    }

    #[test]
    fn interrupted_reads_are_retried_until_the_frame_is_whole() {
        let mut wire = Vec::new();
        write_frame(&mut wire, &("hello".to_owned(), 42u32)).unwrap();
        let mut reader =
            InterruptedBetweenBytes { bytes: Cursor::new(wire), interrupt_next: false };
        let decoded: (String, u32) = read_frame(&mut reader).unwrap();
        assert_eq!(decoded, ("hello".to_owned(), 42), "(frame read through Interrupted)");
    }

    #[test]
    fn garbage_payload_is_malformed() {
        // Length 1, payload 0xFF: not a valid `bool`.
        let result: Result<bool, _> = read_frame(&mut Cursor::new(vec![1, 0, 0, 0, 0xFF]));
        assert!(matches!(result, Err(FrameError::Malformed(_))), "{result:?}");
    }

    /// A frame around `payload`, as a peer that doesn't go through
    /// `write_frame` writes it.
    fn frame_around(payload: &[u8]) -> Vec<u8> {
        let mut wire = (payload.len() as u32).to_le_bytes().to_vec();
        wire.extend_from_slice(payload);
        wire
    }

    #[test]
    fn a_zero_length_frame_holds_a_value_only_when_that_value_has_no_bytes() {
        let unit: Result<(), _> = read_frame(&mut Cursor::new(frame_around(&[])));
        assert!(unit.is_ok(), "(zero-length frame read as ()): expected Ok | received: {unit:?}");
        // Every message has at least its variant index, so a request or a
        // response never fits in no bytes.
        let request: Result<Request, _> = read_frame(&mut Cursor::new(frame_around(&[])));
        assert!(
            matches!(request, Err(FrameError::Malformed(_))),
            "(zero-length frame read as a Request): expected Malformed | received: {request:?}"
        );
    }

    /// The value is decoded from the start of the payload and what follows it
    /// inside the frame is dropped, not refused: a peer that appends a field
    /// to a message is still read as far as the fields both know. The next
    /// frame starts after the length that was announced.
    #[test]
    fn bytes_after_the_value_inside_a_frame_are_ignored() {
        let value = ("hello".to_owned(), 42u32);
        let mut payload = postcard::to_extend(&value, Vec::new()).unwrap();
        payload.extend_from_slice(&[7, 7, 7]);
        let mut wire = frame_around(&payload);
        write_frame(&mut wire, &9u32).unwrap();

        let mut reader = Cursor::new(wire);
        let first: (String, u32) = read_frame(&mut reader).unwrap();
        assert_eq!(first, value, "(value read from a payload with 3 extra bytes)");
        let second: u32 = read_frame(&mut reader).unwrap();
        assert_eq!(second, 9, "(frame after one with extra bytes): expected the next frame whole");
    }

    /// Reads one frame of `T` on a thread and waits at most 10 s for it, so
    /// that a read that waits for bytes that never come fails the test
    /// instead of hanging it.
    fn read_within_ten_seconds<T: DeserializeOwned + Send + 'static>(
        mut client: PipeStream,
    ) -> Result<Result<T, FrameError>, mpsc::RecvTimeoutError> {
        let (done, outcome) = mpsc::channel();
        std::thread::spawn(move || {
            let _ = done.send(read_frame::<_, T>(&mut client));
        });
        outcome.recv_timeout(Duration::from_secs(10))
    }

    #[test]
    fn a_peer_that_closes_in_the_middle_of_a_frame_over_a_pipe_leaves_a_truncated_one() {
        let name = test_pipe::unique_name("frame-truncated");
        let mut server = test_pipe::server_instance(&name, 1).unwrap();
        let client = PipeStream::connect(&name, 1000).unwrap();
        let mut wire = Vec::new();
        write_frame(&mut wire, &"a longer payload".to_owned()).unwrap();
        server.write_all(&wire[..4 + 5]).unwrap();
        drop(server);
        let result = read_within_ten_seconds::<String>(client);
        assert!(
            matches!(result, Ok(Err(FrameError::Truncated { expected: 17, received: 5 }))),
            "(pipe closed after 5 payload bytes): expected Truncated {{ expected: 17, received: 5 }} | received: {result:?}"
        );
    }

    #[test]
    fn a_peer_that_closes_between_frames_over_a_pipe_is_a_clean_close() {
        let name = test_pipe::unique_name("frame-closed");
        let mut server = test_pipe::server_instance(&name, 1).unwrap();
        let client = PipeStream::connect(&name, 1000).unwrap();
        write_frame(&mut server, &9u32).unwrap();
        drop(server);
        let (mut client, mut frames) = (client, Vec::new());
        for _ in 0..2 {
            frames.push(read_frame::<_, u32>(&mut client));
        }
        assert!(
            matches!(frames.as_slice(), [Ok(9), Err(FrameError::Closed)]),
            "(a frame, then the pipe closed): expected [Ok(9), Closed] | received: {frames:?}"
        );
    }

    #[test]
    fn a_zero_length_frame_over_a_pipe_is_read_without_waiting_for_more() {
        let name = test_pipe::unique_name("frame-empty");
        let mut server = test_pipe::server_instance(&name, 1).unwrap();
        let client = PipeStream::connect(&name, 1000).unwrap();
        server.write_all(&frame_around(&[])).unwrap();
        // The server stays open: nothing more is coming, but the pipe is not
        // closed either, so a read that waits for a byte blocks.
        let result = read_within_ten_seconds::<()>(client);
        assert!(
            matches!(result, Ok(Ok(()))),
            "(zero-length frame on an open pipe): expected Ok(()) at once | received: {result:?}"
        );
        drop(server);
    }
}
