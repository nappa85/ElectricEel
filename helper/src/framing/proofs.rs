//! Kani proofs for the message framing (run with `cargo kani`, see
//! `docs/verification.md`): the blocks come from the radio, so nothing is
//! assumed about them.
use super::{frame, next, Next, Reassembly, BLOCK_GAP, MAX_MESSAGE};
use crate::phone_key::proofs::Clock;
use std::time::Duration;

/// More than the longest message and the length of the next.
const STREAM: usize = MAX_MESSAGE + 8;

/// Any stream of up to `STREAM` bytes, so every length a message can have:
/// never a panic, a message is exactly the bytes its length announces, and
/// what is kept waiting is always shorter than one message.
#[kani::proof]
fn next_message_is_what_the_length_says() {
    let bytes: [u8; STREAM] = kani::any();
    let size: usize = kani::any();
    kani::assume(size <= STREAM);
    let stream = &bytes[..size];
    let announced = usize::from(bytes[0]) * 256 + usize::from(bytes[1]);
    match next(stream) {
        Next::Message(message) => {
            assert!(size >= 2 + announced && announced <= MAX_MESSAGE);
            assert!(message.len() == announced);
            assert!(message.as_ptr() == bytes[2..].as_ptr());
        }
        Next::Incomplete => {
            assert!(size < 2 || (announced <= MAX_MESSAGE && size < 2 + announced));
            assert!(size < 2 + MAX_MESSAGE);
        }
        Next::OutOfStep => assert!(size >= 2 && announced > MAX_MESSAGE),
    }
    kani::cover!(next(stream) == Next::Incomplete && size == MAX_MESSAGE + 1);
    kani::cover!(matches!(next(stream), Next::Message(m) if m.len() == MAX_MESSAGE));
    kani::cover!(matches!(next(stream), Next::Message([])));
    kani::cover!(next(stream) == Next::OutOfStep);
}

const START: Clock = Clock(Duration::ZERO);

/// Two framed messages with any content come back whole, once and in order,
/// wherever the stream is split in two, with the longest gap allowed.
#[kani::proof]
#[kani::unwind(9)]
fn split_messages_come_back() {
    let (one, two): ([u8; 2], [u8; 1]) = (kani::any(), kani::any());
    let mut stream = frame(&one).unwrap();
    stream.extend(frame(&two).unwrap());
    assert!(stream.len() == 7);
    for cut in 0..=7 {
        let mut state = Reassembly::default();
        let mut received = state.push(&stream[..cut], START);
        received.extend(state.push(&stream[cut..], START + BLOCK_GAP));
        assert!(received.len() == 2);
        assert!(received[0] == one && received[1] == two);
        assert!(state.buffer.is_empty());
    }
}

/// After the shortest gap that is too long, whatever was waiting has no
/// effect on what follows.
#[kani::proof]
#[kani::unwind(6)]
fn a_gap_starts_over() {
    let mut state = Reassembly {
        buffer: kani::any::<[u8; 3]>().to_vec(),
        last: Some(START),
    };
    let message: [u8; 2] = kani::any();
    let late = START + BLOCK_GAP + Duration::from_nanos(1);
    let received = state.push(&frame(&message).unwrap(), late);
    assert!(received.len() == 1 && received[0] == message);
    assert!(state.buffer.is_empty());
}
