//! The client side of RFC 6455 framing: text messages, ping, pong and close.
//! No extensions, compression or binary messages. Everything read is bounded
//! before it is buffered, and no input can panic the decoder.

use zeroize::Zeroizing;

use super::Failure;

const CONTINUATION: u8 = 0x0;
pub(super) const TEXT: u8 = 0x1;
pub(super) const CLOSE: u8 = 0x8;
pub(super) const PING: u8 = 0x9;
pub(super) const PONG: u8 = 0xa;
const FINAL: u8 = 0x80;
const RESERVED: u8 = 0x70;
const MASKED: u8 = 0x80;
pub(super) const MAX_CONTROL: usize = 125;

/// One final client frame. RFC 6455 requires every client frame to be masked
/// with a fresh key.
pub(super) fn encode(opcode: u8, payload: &[u8], mask: [u8; 4]) -> Zeroizing<Vec<u8>> {
    let mut frame = Zeroizing::new(Vec::with_capacity(payload.len() + 14));
    frame.push(FINAL | opcode);
    match payload.len() {
        length @ 0..=125 => frame.push(MASKED | length as u8),
        length @ 126..=0xffff => {
            frame.push(MASKED | 126);
            frame.extend_from_slice(&(length as u16).to_be_bytes());
        }
        length => {
            frame.push(MASKED | 127);
            frame.extend_from_slice(&(length as u64).to_be_bytes());
        }
    }
    frame.extend_from_slice(&mask);
    frame.extend(
        payload
            .iter()
            .zip(mask.iter().cycle())
            .map(|(byte, key)| byte ^ key),
    );
    frame
}

/// What the server sent. Close reasons are never read.
pub(crate) enum Incoming {
    Message(Zeroizing<String>),
    Ping(Vec<u8>),
    Pong,
    Close,
}

pub(super) struct Decoder {
    max: usize,
    /// A fragmented message in progress.
    message: Option<Zeroizing<Vec<u8>>>,
}

impl Decoder {
    pub fn new(max: usize) -> Self {
        Self { max, message: None }
    }

    /// Take the next item from the front of `buffer`. `Ok(None)` means more
    /// bytes are needed.
    pub fn next(&mut self, buffer: &mut Vec<u8>) -> Result<Option<Incoming>, Failure> {
        loop {
            let [first, second, ..] = buffer[..] else {
                return Ok(None);
            };
            // A server never masks.
            if first & RESERVED != 0 || second & MASKED != 0 {
                return Err(Failure::Protocol);
            }
            let (opcode, last) = (first & 0x0f, first & FINAL != 0);
            let (header, length) = match second {
                126 => match buffer.get(2..4) {
                    Some(&[a, b]) => (4, u64::from(u16::from_be_bytes([a, b]))),
                    _ => return Ok(None),
                },
                127 => match buffer.get(2..10).map(<[u8; 8]>::try_from) {
                    Some(Ok(bytes)) => (10, u64::from_be_bytes(bytes)),
                    _ => return Ok(None),
                },
                short => (2, u64::from(short)),
            };
            let control = opcode & 0x8 != 0;
            let buffered = self.message.as_ref().map_or(0, |message| message.len());
            match opcode {
                TEXT if self.message.is_none() => {}
                CONTINUATION if self.message.is_some() => {}
                CLOSE | PING | PONG if last && length <= MAX_CONTROL as u64 => {}
                _ => return Err(Failure::Protocol),
            }
            // Refused from the announced length, before any of it is kept.
            if !control && length > (self.max - buffered) as u64 {
                return Err(Failure::TooLarge);
            }
            let end = header + length as usize;
            if buffer.len() < end {
                return Ok(None);
            }
            if control {
                let item = match opcode {
                    PING => Incoming::Ping(buffer[header..end].to_vec()),
                    PONG => Incoming::Pong,
                    // A status code is two bytes: one byte is malformed.
                    _ if length == 1 => return Err(Failure::Protocol),
                    _ => Incoming::Close,
                };
                buffer.drain(..end);
                return Ok(Some(item));
            }
            let message = self.message.get_or_insert_with(Default::default);
            message.extend_from_slice(&buffer[header..end]);
            buffer.drain(..end);
            if last {
                let mut bytes = self.message.take().unwrap_or_default();
                return match String::from_utf8(std::mem::take(&mut *bytes)) {
                    Ok(text) => Ok(Some(Incoming::Message(Zeroizing::new(text)))),
                    Err(error) => {
                        drop(Zeroizing::new(error.into_bytes()));
                        Err(Failure::Protocol)
                    }
                };
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An unmasked server frame.
    pub(crate) fn server(first: u8, payload: &[u8]) -> Vec<u8> {
        let mut frame = vec![first];
        match payload.len() {
            length @ 0..=125 => frame.push(length as u8),
            length @ 126..=0xffff => {
                frame.push(126);
                frame.extend((length as u16).to_be_bytes());
            }
            length => {
                frame.push(127);
                frame.extend((length as u64).to_be_bytes());
            }
        }
        frame.extend_from_slice(payload);
        frame
    }

    fn text(item: Option<Incoming>) -> String {
        match item {
            Some(Incoming::Message(text)) => text.to_string(),
            _ => panic!("expected a text message"),
        }
    }

    #[test]
    fn client_frames_are_final_and_masked_at_every_length_form() {
        let mask = [1, 2, 3, 4];
        for (length, header) in [(0, 2), (125, 2), (126, 4), (65_535, 4), (65_536, 10)] {
            let payload = vec![0x5a; length];
            let frame = encode(TEXT, &payload, mask);
            assert_eq!(frame[0], 0x81);
            assert_eq!(frame[1] & 0x80, 0x80);
            assert_eq!(frame.len(), header + 4 + length);
            assert_eq!(frame[header..header + 4], mask);
            assert!(
                frame[header + 4..]
                    .iter()
                    .enumerate()
                    .all(|(index, byte)| byte ^ mask[index % 4] == 0x5a)
            );
        }
        assert_eq!(
            encode(TEXT, b"ab", [0; 4])[..],
            [0x81, 0x82, 0, 0, 0, 0, b'a', b'b']
        );
    }

    #[test]
    fn messages_are_reassembled_around_control_frames_from_any_chunking() {
        let mut wire = Vec::new();
        wire.extend(server(0x81, b"whole"));
        wire.extend(server(0x01, b"frag"));
        wire.extend(server(0x89, b"hi"));
        wire.extend(server(0x00, b"men"));
        wire.extend(server(0x8a, b""));
        wire.extend(server(0x80, b"ted"));
        wire.extend(server(0x81, &[b'x'; 70_000]));
        wire.extend(server(0x88, &[3, 232]));

        for step in [1, 7, wire.len()] {
            let mut decoder = Decoder::new(100_000);
            let mut buffer = Vec::new();
            let mut seen = Vec::new();
            for piece in wire.chunks(step) {
                buffer.extend_from_slice(piece);
                while let Some(item) = decoder.next(&mut buffer).unwrap() {
                    seen.push(match item {
                        Incoming::Message(text) if text.len() > 100 => {
                            format!("long {}", text.len())
                        }
                        Incoming::Message(text) => text.to_string(),
                        Incoming::Ping(payload) => format!("ping {}", payload.len()),
                        Incoming::Pong => "pong".into(),
                        Incoming::Close => "close".into(),
                    });
                }
            }
            assert_eq!(
                seen,
                [
                    "whole",
                    "ping 2",
                    "pong",
                    "fragmented",
                    "long 70000",
                    "close"
                ]
            );
            assert!(buffer.is_empty());
        }
    }

    #[test]
    fn malformed_frames_are_protocol_errors() {
        let mut masked = server(0x81, b"a");
        masked[1] |= 0x80;
        for wire in [
            masked,
            server(0xc1, b"reserved bit"),
            server(0x82, b"binary"),
            server(0x83, b"unknown data opcode"),
            server(0x8b, b""),
            server(0x80, b"continuation without a start"),
            server(0x09, b"fragmented ping"),
            server(0x89, &[0; 126]),
            server(0x88, &[1]),
            server(0x81, &[0xff, 0xfe]),
            [server(0x01, b"a"), server(0x81, b"b")].concat(),
        ] {
            let mut buffer = wire.clone();
            let outcome = Decoder::new(1024).next(&mut buffer);
            assert!(matches!(outcome, Err(Failure::Protocol)), "{wire:?}");
        }
    }

    #[test]
    fn oversized_messages_are_refused_before_they_arrive() {
        // Only the header is present.
        for header in [
            vec![0x81, 126, 4, 1],
            vec![0x81, 127, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff],
        ] {
            let mut buffer = header;
            assert!(matches!(
                Decoder::new(1024).next(&mut buffer),
                Err(Failure::TooLarge)
            ));
        }
        // Fragments count toward one bound.
        let mut decoder = Decoder::new(1024);
        let mut buffer = server(0x01, &[b'a'; 600]);
        assert!(decoder.next(&mut buffer).unwrap().is_none());
        buffer = server(0x80, &[b'b'; 425]);
        assert!(matches!(decoder.next(&mut buffer), Err(Failure::TooLarge)));
        let mut decoder = Decoder::new(1024);
        buffer = [server(0x01, &[b'a'; 600]), server(0x80, &[b'b'; 424])].concat();
        assert_eq!(text(decoder.next(&mut buffer).unwrap()).len(), 1024);
    }

    #[test]
    fn random_bytes_never_panic() {
        // A fixed linear congruential sequence: repeatable noise.
        let mut seed = 0x2545_f491_u64;
        for round in 0..2000 {
            let mut buffer: Vec<u8> = (0..round % 64)
                .map(|_| {
                    seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
                    (seed >> 33) as u8
                })
                .collect();
            let mut decoder = Decoder::new(32);
            while let Ok(Some(_)) = decoder.next(&mut buffer) {}
        }
    }
}
