//! Message framing on the GATT link: a 2-byte length (big endian), then the
//! message, split into blocks.
use std::time::{Duration, Instant};

use crate::phone_key::Moment;

#[cfg(kani)]
mod proofs;

/// Largest message, as in Tesla's `pkg/connector/ble`.
const MAX_MESSAGE: usize = 1024;
/// A longer gap between blocks means the rest of a message was lost.
const BLOCK_GAP: Duration = Duration::from_secs(1);

/// What a stream of framed messages starts with.
#[derive(Debug, PartialEq)]
enum Next<'a> {
    Message(&'a [u8]),
    /// The rest has not come yet.
    Incomplete,
    /// Not a length: drop everything.
    OutOfStep,
}

fn next(stream: &[u8]) -> Next<'_> {
    let [high, low, rest @ ..] = stream else {
        return Next::Incomplete;
    };
    let length = usize::from(u16::from_be_bytes([*high, *low]));
    if length > MAX_MESSAGE {
        return Next::OutOfStep;
    }
    rest.get(..length).map_or(Next::Incomplete, Next::Message)
}

/// Puts messages back together from notifications.
pub(crate) struct Reassembly<T = Instant> {
    /// The start of a message whose rest has not come yet.
    buffer: Vec<u8>,
    last: Option<T>,
}

impl<T> Default for Reassembly<T> {
    fn default() -> Self {
        Self {
            buffer: Vec::new(),
            last: None,
        }
    }
}

impl<T: Moment> Reassembly<T> {
    /// Adds a block; returns the messages it completes.
    pub(crate) fn push(&mut self, block: &[u8], now: T) -> Vec<Vec<u8>> {
        if self
            .last
            .is_some_and(|last| now.duration_since(last) > BLOCK_GAP)
        {
            self.buffer.clear();
        }
        self.last = Some(now);
        self.buffer.extend_from_slice(block);
        let mut messages = Vec::new();
        let mut used = 0;
        loop {
            match next(&self.buffer[used..]) {
                Next::Message(message) => {
                    used += 2 + message.len();
                    messages.push(message.to_vec());
                }
                Next::Incomplete => break,
                Next::OutOfStep => {
                    used = self.buffer.len();
                    break;
                }
            }
        }
        self.buffer.drain(..used);
        messages
    }
}

/// A message with its length in front.
pub(crate) fn frame(message: &[u8]) -> Option<Vec<u8>> {
    let length = u16::try_from(message.len()).ok()?;
    let mut framed = Vec::with_capacity(message.len() + 2);
    framed.extend_from_slice(&length.to_be_bytes());
    framed.extend_from_slice(message);
    Some(framed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn messages_are_put_back_together() {
        const NOTHING: [Vec<u8>; 0] = [];
        let now = Instant::now();
        let mut rx = Reassembly::default();
        assert_eq!(rx.push(&[0], now), NOTHING);
        assert_eq!(rx.push(&[3, 1, 2], now), NOTHING);
        // The end of one, a whole one, and the start of the next.
        assert_eq!(rx.push(&[3, 0, 1, 9, 0], now), vec![vec![1, 2, 3], vec![9]]);
        assert_eq!(rx.push(&[0, 0, 1, 7], now), vec![vec![], vec![7]]);

        // After a gap the rest of a message is not coming.
        assert_eq!(rx.push(&[0, 5, 1], now), NOTHING);
        let later = now + Duration::from_millis(1001);
        assert_eq!(rx.push(&[0, 1, 8], later), vec![vec![8]]);

        // Too long to be a length: drop it all and start over.
        assert_eq!(rx.push(&[0x04, 0x01, 1, 2], later), NOTHING);
        assert_eq!(rx.push(&[0, 1, 4], later), vec![vec![4]]);
        assert_eq!(frame(&[1, 2]).unwrap(), [0, 2, 1, 2]);
        assert!(frame(&vec![0; 65_536]).is_none());
    }
}
