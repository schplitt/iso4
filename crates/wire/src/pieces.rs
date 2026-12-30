//! A large run message in pieces (`docs/protocol.md` §5.14): the header of
//! each piece, and the receiver that joins them. No IO.

use std::collections::HashMap;
use std::io;

use crate::frame::{
    Frame, RustToTsMessageType as ToTs, TsToRustMessageType as ToRust, DEFAULT_MAX_FRAME_LENGTH,
};
use iso4_types::STREAM_CHUNK_MAX_BYTES;

/// The longest frame length of a run message; a longer one goes in pieces,
/// except a `StreamChunk`.
pub const PIECE_MAX_FRAME: u32 = 65536;

/// The longest `StreamChunk` frame length: type, run id, stream id, data
/// length, data. A whole frame up to here never counts in the 64 MiB sum.
pub const STREAM_CHUNK_MAX_FRAME: u32 = 1 + 12 + STREAM_CHUNK_MAX_BYTES;

/// `u32 runId, u32 left` before a piece's data.
const PIECE_HEADER_BYTES: usize = 8;

/// The data of every piece but the last.
pub const PIECE_MAX_DATA: usize = PIECE_MAX_FRAME as usize - 1 - PIECE_HEADER_BYTES;

/// The TS -> Rust messages that go in pieces.
pub const TS_TO_RUST_SPLIT: &[u8] = &[
    ToRust::Run as u8,
    ToRust::PrefixRun as u8,
    ToRust::BridgeResponse as u8,
    ToRust::StreamEnd as u8,
    ToRust::StreamCancel as u8,
];

/// The Rust -> TS messages that go in pieces.
pub const RUST_TO_TS_SPLIT: &[u8] = &[
    ToTs::BridgeCall as u8,
    ToTs::Result as u8,
    ToTs::RunComplete as u8,
    ToTs::StreamEnd as u8,
    ToTs::StreamCancel as u8,
];

/// A piece's bytes before its data: envelope, run id, `left`. `piece_type`
/// is the direction's `Piece` byte.
pub fn encode_piece_header(piece_type: u8, run_id: u32, left: u32, data_len: usize) -> [u8; 13] {
    debug_assert!(data_len <= PIECE_MAX_DATA);
    let length = (1 + PIECE_HEADER_BYTES + data_len) as u32;
    let mut out = [0; 13];
    out[..4].copy_from_slice(&length.to_be_bytes());
    out[4] = piece_type;
    out[5..9].copy_from_slice(&run_id.to_be_bytes());
    out[9..].copy_from_slice(&left.to_be_bytes());
    out
}

/// What a piece did.
#[derive(Debug, PartialEq, Eq)]
pub enum Arrival {
    /// The first piece of a value: its message type and announced total.
    Begun {
        run_id: u32,
        message_type: u8,
        total: u32,
    },
    /// More of a value, not its end.
    More,
    /// The last piece: the message as one whole frame.
    Whole { run_id: u32, frame: Frame },
    /// The end of a value that was dropped or discarded.
    Gone { run_id: u32 },
}

struct Value {
    message_type: u8,
    total: u32,
    left: u32,
    /// What arrived, without the type byte; `None` once discarded.
    payload: Option<Vec<u8>>,
}

/// One direction of one connection: the values begun and not finished.
pub struct Assembler {
    split: &'static [u8],
    values: HashMap<u32, Value>,
    /// The announced totals of `values`, discarded ones included.
    announced: u64,
}

fn corrupt(message: String) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

impl Assembler {
    /// `split`: the message types this direction sends in pieces.
    pub fn new(split: &'static [u8]) -> Self {
        Self {
            split,
            values: HashMap::new(),
            announced: 0,
        }
    }

    /// Take one `Piece` payload. An error is corrupt framing: the
    /// connection must close.
    pub fn push(&mut self, payload: &[u8]) -> io::Result<Arrival> {
        let (Some(run_id), Some(left)) = (read_u32(payload, 0), read_u32(payload, 4)) else {
            return Err(corrupt("truncated piece".to_string()));
        };
        let data = &payload[PIECE_HEADER_BYTES..];
        if data.is_empty() && left == 0 {
            if self.remove(run_id).is_none() {
                return Err(corrupt(format!(
                    "empty piece for run {run_id}, which has no value in pieces"
                )));
            }
            return Ok(Arrival::Gone { run_id });
        }
        let begun = self.values.get_mut(&run_id);
        if let Some(value) = &begun {
            if left != value.left {
                return Err(corrupt(format!(
                    "piece for run {run_id} says {left} bytes are left, expected {}",
                    value.left
                )));
            }
        }
        if data.len() > left as usize {
            return Err(corrupt(format!(
                "piece for run {run_id} carries {} bytes with {left} left",
                data.len()
            )));
        }
        let expected = PIECE_MAX_DATA.min(left as usize);
        if data.len() != expected {
            return Err(corrupt(format!(
                "piece for run {run_id} carries {} bytes instead of {expected}",
                data.len()
            )));
        }
        let Some(value) = begun else {
            return self.begin(run_id, left, data);
        };
        if let Some(payload) = &mut value.payload {
            append(payload, data, value.total as usize - 1)?;
        }
        value.left -= data.len() as u32;
        if value.left > 0 {
            return Ok(Arrival::More);
        }
        let value = self.remove(run_id);
        Ok(
            match value.and_then(|v| Some((v.message_type, v.payload?))) {
                Some((message_type, payload)) => Arrival::Whole {
                    run_id,
                    frame: Frame {
                        message_type,
                        payload,
                    },
                },
                None => Arrival::Gone { run_id },
            },
        )
    }

    fn begin(&mut self, run_id: u32, total: u32, data: &[u8]) -> io::Result<Arrival> {
        let message_type = data[0];
        if !self.split.contains(&message_type) {
            return Err(corrupt(format!(
                "message type {message_type:#04x} does not go in pieces"
            )));
        }
        if total <= PIECE_MAX_FRAME {
            return Err(corrupt(format!(
                "a message of {total} bytes does not go in pieces"
            )));
        }
        if total > DEFAULT_MAX_FRAME_LENGTH {
            return Err(corrupt(format!(
                "frame length {total} exceeds max frame length {DEFAULT_MAX_FRAME_LENGTH}"
            )));
        }
        let inner = read_u32(data, 1);
        if inner != Some(run_id) {
            return Err(corrupt(format!(
                "piece for run {run_id} begins a message of run {inner:?}"
            )));
        }
        let announced = self.announced + u64::from(total);
        if announced > u64::from(DEFAULT_MAX_FRAME_LENGTH) {
            return Err(corrupt(format!(
                "values in pieces add up to {announced} bytes, over {DEFAULT_MAX_FRAME_LENGTH}"
            )));
        }
        let mut payload = Vec::new();
        append(&mut payload, &data[1..], total as usize - 1)?;
        self.announced = announced;
        self.values.insert(
            run_id,
            Value {
                message_type,
                total,
                left: total - data.len() as u32,
                payload: Some(payload),
            },
        );
        Ok(Arrival::Begun {
            run_id,
            message_type,
            total,
        })
    }

    /// Free what arrived of `run_id`'s value and throw the rest away as it
    /// comes. It counts as begun until its end, as it does for the sender.
    pub fn discard(&mut self, run_id: u32) {
        if let Some(value) = self.values.get_mut(&run_id) {
            value.payload = None;
        }
    }

    /// The message type of `run_id`'s begun value.
    pub fn begun(&self, run_id: u32) -> Option<u8> {
        self.values.get(&run_id).map(|v| v.message_type)
    }

    /// The longest whole frame allowed beside the begun values.
    pub fn room(&self) -> u32 {
        let left = u64::from(DEFAULT_MAX_FRAME_LENGTH).saturating_sub(self.announced);
        STREAM_CHUNK_MAX_FRAME.max(left as u32)
    }

    /// The memory the begun values hold.
    pub fn held_bytes(&self) -> usize {
        let payloads = self.values.values().filter_map(|v| v.payload.as_ref());
        payloads.map(Vec::capacity).sum()
    }

    fn remove(&mut self, run_id: u32) -> Option<Value> {
        let value = self.values.remove(&run_id)?;
        self.announced -= u64::from(value.total);
        Some(value)
    }
}

fn read_u32(payload: &[u8], at: usize) -> Option<u32> {
    let bytes = payload.get(at..)?.first_chunk()?;
    Some(u32::from_be_bytes(*bytes))
}

/// Append, growing by doubling up to `max`: the announced size alone
/// reserves nothing.
fn append(payload: &mut Vec<u8>, data: &[u8], max: usize) -> io::Result<()> {
    let needed = payload.len() + data.len();
    if needed > payload.capacity() {
        let capacity = (payload.capacity() * 2).clamp(needed, max);
        payload
            .try_reserve_exact(capacity - payload.len())
            .map_err(|e| io::Error::new(io::ErrorKind::OutOfMemory, e))?;
    }
    payload.extend_from_slice(data);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const PIECE: u8 = ToRust::Piece as u8;
    const RUN: u8 = ToRust::Run as u8;
    const MAX: usize = DEFAULT_MAX_FRAME_LENGTH as usize;

    /// The payload of one piece.
    fn piece(run_id: u32, left: usize, data: &[u8]) -> Vec<u8> {
        let mut out = encode_piece_header(PIECE, run_id, left as u32, data.len())[5..].to_vec();
        out.extend_from_slice(data);
        out
    }

    /// The first piece of a `total`-byte value of `message_type`.
    fn first(run_id: u32, message_type: u8, total: usize) -> Vec<u8> {
        let mut data = vec![0; PIECE_MAX_DATA];
        data[0] = message_type;
        data[1..5].copy_from_slice(&run_id.to_be_bytes());
        piece(run_id, total, &data)
    }

    fn receiver() -> Assembler {
        Assembler::new(TS_TO_RUST_SPLIT)
    }

    fn error(result: io::Result<Arrival>) -> String {
        let e = result.expect_err("corrupt");
        assert_eq!(e.kind(), io::ErrorKind::InvalidData);
        e.to_string()
    }

    #[test]
    fn piece_bytes_match_protocol_spec() {
        assert_eq!(ToTs::Piece as u8, 0x11);
        assert_eq!(ToRust::Piece as u8, 0x12);
        assert_eq!(PIECE_MAX_DATA, 65527);
        assert_eq!(
            encode_piece_header(PIECE, 7, 0x0102_0304, PIECE_MAX_DATA),
            [0, 1, 0, 0, 0x12, 0, 0, 0, 7, 1, 2, 3, 4]
        );
    }

    #[test]
    fn a_value_split_and_joined_is_unchanged() {
        for total in [65537, PIECE_MAX_DATA * 2, PIECE_MAX_DATA * 2 + 1, MAX] {
            let mut body: Vec<u8> = (0..total).map(|i| (i * 31 / 7) as u8).collect();
            body[0] = RUN;
            body[1..5].copy_from_slice(&5u32.to_be_bytes());
            let mut receiver = receiver();
            let mut left = total;
            let mut joined = None;
            for (i, data) in body.chunks(PIECE_MAX_DATA).enumerate() {
                match receiver.push(&piece(5, left, data)).unwrap() {
                    Arrival::Begun {
                        run_id: 5,
                        message_type: RUN,
                        total: announced,
                    } => assert_eq!((i, announced as usize), (0, total)),
                    Arrival::More => assert_ne!(i, 0),
                    Arrival::Whole { run_id: 5, frame } => joined = Some(frame),
                    other => panic!("{other:?}"),
                }
                left -= data.len();
            }
            let joined = joined.expect("whole after the last piece");
            assert_eq!(joined.message_type, RUN);
            assert!(joined.payload == body[1..], "{total} bytes changed");
            assert_eq!(receiver.held_bytes(), 0);
            assert_eq!(receiver.announced, 0);
        }
    }

    #[test]
    fn a_message_that_fits_one_frame_is_refused_in_pieces() {
        for total in [65535, 65536] {
            let e = error(receiver().push(&first(1, RUN, total)));
            assert!(e.contains("does not go in pieces"), "{e}");
        }
        receiver().push(&first(1, RUN, 65537)).unwrap();
        // One piece that is the whole value.
        let e = error(receiver().push(&piece(1, 100, &[RUN; 100])));
        assert!(e.contains("does not go in pieces"), "{e}");
    }

    #[test]
    fn a_first_piece_with_another_run_id_inside_is_corrupt() {
        let mut piece = first(1, RUN, 200_000);
        piece[..4].copy_from_slice(&2u32.to_be_bytes());
        let mut receiver = receiver();
        let e = error(receiver.push(&piece));
        assert!(e.contains("begins a message of run"), "{e}");
        assert_eq!((receiver.begun(2), receiver.announced), (None, 0));
    }

    #[test]
    fn a_total_over_the_frame_ceiling_is_corrupt() {
        let e = error(receiver().push(&first(1, RUN, MAX + 1)));
        assert!(e.contains("exceeds max frame length"), "{e}");
        let e = error(receiver().push(&first(1, RUN, u32::MAX as usize)));
        assert!(e.contains("exceeds max frame length"), "{e}");
    }

    #[test]
    fn a_piece_shorter_than_its_header_is_corrupt() {
        for len in 0..PIECE_HEADER_BYTES {
            let e = error(receiver().push(&vec![0; len]));
            assert!(e.contains("truncated piece"), "{e}");
        }
    }

    #[test]
    fn a_message_type_that_is_never_split_is_corrupt() {
        for byte in 0..=u8::MAX {
            let result = receiver().push(&first(1, byte, 100_000));
            if [0x02, 0x04, 0x06, 0x0A, 0x0C].contains(&byte) {
                result.unwrap();
            } else {
                assert!(error(result).contains("does not go in pieces"));
            }
        }
        let mut caller_side = Assembler::new(RUST_TO_TS_SPLIT);
        for byte in [0x01, 0x02, 0x07, 0x09, 0x0B] {
            caller_side
                .push(&first(byte.into(), byte, 100_000))
                .unwrap();
        }
        error(caller_side.push(&first(99, ToTs::StreamChunk as u8, 100_000)));
    }

    #[test]
    fn a_piece_that_does_not_continue_its_value_is_corrupt() {
        let full = vec![0; PIECE_MAX_DATA];
        for wrong in [
            200_000,
            200_000 - PIECE_MAX_DATA - 1,
            200_000 - PIECE_MAX_DATA + 1,
        ] {
            let mut receiver = receiver();
            receiver.push(&first(1, RUN, 200_000)).unwrap();
            let e = error(receiver.push(&piece(1, wrong, &full)));
            assert!(e.contains("bytes are left"), "{e}");
        }
    }

    #[test]
    fn a_piece_with_more_data_than_is_left_is_corrupt() {
        let mut receiver = receiver();
        receiver.push(&first(1, RUN, 65537)).unwrap();
        let e = error(receiver.push(&piece(1, 65537 - PIECE_MAX_DATA, &[0; 11])));
        assert!(e.contains("carries 11 bytes with 10 left"), "{e}");
    }

    #[test]
    fn a_short_piece_that_is_not_the_last_is_corrupt() {
        let e = error(receiver().push(&piece(1, 200_000, &[RUN; PIECE_MAX_DATA - 1])));
        assert!(e.contains("instead of 65527"), "{e}");
        for len in [0, 1, PIECE_MAX_DATA - 1] {
            let mut receiver = receiver();
            receiver.push(&first(1, RUN, 200_000)).unwrap();
            let e = error(receiver.push(&piece(1, 200_000 - PIECE_MAX_DATA, &vec![0; len])));
            assert!(e.contains("instead of 65527"), "{e}");
        }
    }

    #[test]
    fn a_piece_over_the_piece_size_is_corrupt() {
        // As long as the whole value: its header alone looks like a last piece.
        let mut long = vec![RUN; PIECE_HEADER_BYTES];
        long[..4].copy_from_slice(&1u32.to_be_bytes());
        long[4..].copy_from_slice(&100_000u32.to_be_bytes());
        long.resize(PIECE_HEADER_BYTES + 100_000, RUN);
        let e = error(receiver().push(&long));
        assert!(e.contains("instead of 65527"), "{e}");
    }

    #[test]
    fn an_empty_piece_for_nothing_begun_is_corrupt() {
        let mut receiver = receiver();
        receiver.push(&first(1, RUN, 200_000)).unwrap();
        let e = error(receiver.push(&piece(2, 0, &[])));
        assert!(e.contains("no value in pieces"), "{e}");
    }

    #[test]
    fn the_announced_totals_of_all_values_stay_under_the_ceiling() {
        let mut receiver = receiver();
        receiver.push(&first(1, RUN, MAX - 200_000)).unwrap();
        receiver.push(&first(2, RUN, 100_000)).unwrap();
        // A discarded value still counts.
        receiver.discard(1);
        receiver.push(&first(3, RUN, 100_000)).unwrap();
        let e = error(receiver.push(&first(4, RUN, 65537)));
        assert!(e.contains("add up to"), "{e}");
        // One that ended no longer does.
        receiver.push(&piece(1, 0, &[])).unwrap();
        receiver.push(&first(4, RUN, MAX - 200_000)).unwrap();
    }

    #[test]
    fn room_is_what_the_begun_values_leave_and_never_less_than_a_stream_chunk() {
        let mut receiver = receiver();
        assert_eq!(receiver.room() as usize, MAX);
        receiver.push(&first(1, RUN, MAX - 200_000)).unwrap();
        assert_eq!(receiver.room(), 200_000);
        // More pieces and a discard change nothing.
        let more = piece(1, MAX - 200_000 - PIECE_MAX_DATA, &[0; PIECE_MAX_DATA]);
        receiver.push(&more).unwrap();
        receiver.discard(1);
        assert_eq!(receiver.room(), 200_000);
        receiver.push(&first(2, RUN, 200_000)).unwrap();
        assert_eq!(STREAM_CHUNK_MAX_FRAME, 65549);
        assert_eq!(receiver.room(), STREAM_CHUNK_MAX_FRAME);
        receiver.push(&piece(1, 0, &[])).unwrap();
        assert_eq!(receiver.room() as usize, MAX - 200_000);
        receiver.push(&piece(2, 0, &[])).unwrap();
        assert_eq!(receiver.room() as usize, MAX);
    }

    #[test]
    fn a_first_piece_holds_only_what_arrived() {
        let mut receiver = receiver();
        receiver.push(&first(1, RUN, MAX)).unwrap();
        assert!(receiver.held_bytes() <= PIECE_MAX_FRAME as usize);
        receiver
            .push(&piece(1, MAX - PIECE_MAX_DATA, &[0; PIECE_MAX_DATA]))
            .unwrap();
        assert!(receiver.held_bytes() <= 2 * PIECE_MAX_FRAME as usize);
    }

    #[test]
    fn a_value_never_holds_more_than_it_announced() {
        // The third piece doubles past the end: only the announced size is taken.
        let total = 4 * PIECE_MAX_DATA - 10;
        let mut receiver = receiver();
        receiver.push(&first(1, RUN, total)).unwrap();
        for sent in 1..3 {
            let left = total - sent * PIECE_MAX_DATA;
            receiver
                .push(&piece(1, left, &[0; PIECE_MAX_DATA]))
                .unwrap();
        }
        assert_eq!(receiver.held_bytes(), total - 1);
    }

    #[test]
    fn an_empty_piece_frees_the_value_and_its_run_id() {
        let mut receiver = receiver();
        receiver.push(&first(1, RUN, MAX)).unwrap();
        assert_eq!(receiver.begun(1), Some(RUN));
        assert_eq!(
            receiver.push(&piece(1, 0, &[])).unwrap(),
            Arrival::Gone { run_id: 1 }
        );
        assert_eq!((receiver.held_bytes(), receiver.begun(1)), (0, None));
        receiver.push(&first(1, RUN, MAX)).unwrap();
    }

    #[test]
    fn a_discarded_value_is_freed_and_still_followed() {
        let mut receiver = receiver();
        let total = PIECE_MAX_DATA * 2 + 5;
        receiver.push(&first(1, RUN, total)).unwrap();
        receiver.discard(1);
        assert_eq!(receiver.held_bytes(), 0);
        let full = vec![0; PIECE_MAX_DATA];
        let next = piece(1, total - PIECE_MAX_DATA, &full);
        assert_eq!(receiver.push(&next).unwrap(), Arrival::More);
        assert_eq!(receiver.held_bytes(), 0);
        assert!(error(receiver.push(&next)).contains("bytes are left"));
        assert_eq!(
            receiver.push(&piece(1, 5, &[0; 5])).unwrap(),
            Arrival::Gone { run_id: 1 }
        );
        assert_eq!(receiver.begun(1), None);
    }
}
