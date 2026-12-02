//! Hardening tests for the client's frame decoder (Stage H2a).
//!
//! The decoder is project code, so it is checked three ways: exhaustively on
//! the first two header bytes, by a differential test against an independent
//! model of the design written here from RFC 6455 (`oracle`), and by seeded
//! random streams, valid and corrupted, fed in every chunking. Nothing is
//! downloaded and no reference WebSocket library is in the lockfile.
//!
//! Design stated by these tests (client side, text only):
//!
//! * Text messages may be fragmented over continuation frames, and control
//!   frames may be interleaved with the fragments. A new text frame while a
//!   message is open, a continuation with no message open, binary frames and
//!   every other opcode are protocol errors.
//! * Control frames must be final and carry at most 125 bytes. A close frame
//!   of exactly one byte is malformed. The close reason is never read.
//! * Server frames are never masked, and no reserved bit may be set.
//! * A length may be written in a wider form than needed; the decoder accepts
//!   that (RFC 6455 binds senders, not receivers, to the shortest form).
//! * The bound (message size, counting earlier fragments) is checked from the
//!   announced length of a data frame, before any of that frame is stored, and
//!   a 64-bit length is compared as a `u64`.
//!
//! Environment (all optional): `AGENT_WS_SEED` (the base seed),
//! `AGENT_WS_ITERATIONS` (random cases per randomized test) and
//! `AGENT_WS_CASE` (run only the one case seed a failure printed).

use std::{
    alloc::{GlobalAlloc, Layout, System},
    cell::Cell,
};

use super::{Failure, frame};

// ---------------------------------------------------------------------------
// Allocation tracking: the largest single request made on this thread while a
// measured region is armed.

struct Tracking;

thread_local! {
    static ARMED: Cell<bool> = const { Cell::new(false) };
    static LARGEST: Cell<usize> = const { Cell::new(0) };
}

fn note(size: usize) {
    if ARMED.with(Cell::get) {
        LARGEST.with(|largest| largest.set(largest.get().max(size)));
    }
}

// SAFETY: forwards every call to the system allocator unchanged; the
// bookkeeping touches only const-initialised thread-local `Cell`s, which
// neither allocate nor have destructors.
unsafe impl GlobalAlloc for Tracking {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        note(layout.size());
        unsafe { System.alloc(layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        note(layout.size());
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
        unsafe { System.dealloc(pointer, layout) }
    }

    unsafe fn realloc(&self, pointer: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        note(new_size);
        unsafe { System.realloc(pointer, layout, new_size) }
    }
}

#[global_allocator]
static ALLOCATOR: Tracking = Tracking;

/// Run `work` and return its result with the largest single allocation or
/// reallocation it made on this thread.
fn measured<T>(work: impl FnOnce() -> T) -> (T, usize) {
    LARGEST.with(|largest| largest.set(0));
    ARMED.with(|armed| armed.set(true));
    let result = work();
    ARMED.with(|armed| armed.set(false));
    (result, LARGEST.with(Cell::get))
}

// ---------------------------------------------------------------------------
// Repeatable noise.

pub(super) struct Rng(pub(super) u64);

impl Rng {
    pub(super) fn next(&mut self) -> u64 {
        // SplitMix64.
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    pub(super) fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }

    pub(super) fn range(&mut self, low: usize, high: usize) -> usize {
        low + self.below(high - low + 1)
    }

    pub(super) fn chance(&mut self, one_in: usize) -> bool {
        self.below(one_in) == 0
    }

    pub(super) fn byte(&mut self) -> u8 {
        self.next() as u8
    }

    pub(super) fn pick<T: Copy>(&mut self, items: &[T]) -> T {
        items[self.below(items.len())]
    }

    pub(super) fn bytes(&mut self, length: usize) -> Vec<u8> {
        (0..length).map(|_| self.byte()).collect()
    }
}

fn base_seed() -> u64 {
    std::env::var("AGENT_WS_SEED")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(0x0057_4562_536f_636b)
}

/// Run `case` for `default` seeded cases (or `AGENT_WS_ITERATIONS`), naming
/// the case seed in any failure so one case can be replayed.
pub(super) fn cases(name: &str, default: usize, mut case: impl FnMut(&mut Rng)) -> usize {
    let count = std::env::var("AGENT_WS_ITERATIONS")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(default);
    let only = std::env::var("AGENT_WS_CASE")
        .ok()
        .and_then(|value| value.parse::<u64>().ok());
    let base = base_seed();
    let mut ran = 0;
    for index in 0..count as u64 {
        let seed = only.unwrap_or_else(|| {
            base ^ index
                .wrapping_add(1)
                .wrapping_mul(0x2545_f491_4f6c_dd1d)
                .rotate_left(17)
        });
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            case(&mut Rng(seed));
        }));
        if let Err(panic) = outcome {
            eprintln!("{name}: case seed {seed} failed (replay with AGENT_WS_CASE={seed})");
            std::panic::resume_unwind(panic);
        }
        ran += 1;
        if only.is_some() {
            break;
        }
    }
    eprintln!("{name}: {ran} cases, base seed {base}");
    ran
}

// ---------------------------------------------------------------------------
// What the decoder is expected to say, and how a stream is fed to it.

#[derive(Debug, Clone, PartialEq, Eq)]
enum Ev {
    Msg(String),
    Ping(Vec<u8>),
    Pong,
    Close,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum End {
    /// All input was consumed and more would be needed.
    More,
    Protocol,
    TooLarge,
}

struct Run {
    events: Vec<Ev>,
    end: End,
    /// The largest single allocation made inside the decoder.
    largest: usize,
    /// Bytes the decoder left unread when it stopped.
    unread: usize,
}

/// Feed `wire` to a fresh decoder, `chunk()` bytes at a time.
fn drive(wire: &[u8], max: usize, mut chunk: impl FnMut() -> usize) -> Run {
    let mut decoder = frame::Decoder::new(max);
    let mut buffer = Vec::new();
    let mut events = Vec::new();
    let mut largest = 0;
    let mut offset = 0;
    loop {
        let (step, peak) = measured(|| decoder.next(&mut buffer));
        largest = largest.max(peak);
        match step {
            Ok(Some(item)) => events.push(match item {
                frame::Incoming::Message(text) => Ev::Msg(text.to_string()),
                frame::Incoming::Ping(payload) => Ev::Ping(payload),
                frame::Incoming::Pong => Ev::Pong,
                frame::Incoming::Close => Ev::Close,
            }),
            Ok(None) if offset == wire.len() => {
                return Run {
                    events,
                    end: End::More,
                    largest,
                    unread: buffer.len(),
                };
            }
            Ok(None) => {
                let size = chunk().max(1).min(wire.len() - offset);
                buffer.extend_from_slice(&wire[offset..offset + size]);
                offset += size;
            }
            Err(failure) => {
                let end = match failure {
                    Failure::Protocol => End::Protocol,
                    Failure::TooLarge => End::TooLarge,
                    other => panic!("the decoder returned {other:?}"),
                };
                return Run {
                    events,
                    end,
                    largest,
                    unread: buffer.len(),
                };
            }
        }
    }
}

fn whole(wire: &[u8], max: usize) -> Run {
    drive(wire, max, || usize::MAX)
}

// ---------------------------------------------------------------------------
// The independent model. It reads the whole stream at once, from the RFC and
// the design in the module notes, and shares no code with the decoder.

fn oracle(wire: &[u8], max: usize) -> (Vec<Ev>, End) {
    let mut events = Vec::new();
    let mut open: Option<Vec<u8>> = None;
    let mut at = 0;
    loop {
        let rest = &wire[at..];
        if rest.len() < 2 {
            return (events, End::More);
        }
        let (b0, b1) = (rest[0], rest[1]);
        if b0 & 0x70 != 0 || b1 & 0x80 != 0 {
            return (events, End::Protocol);
        }
        let fin = b0 & 0x80 != 0;
        let opcode = b0 & 0x0f;
        let (head, length): (usize, u64) = match b1 & 0x7f {
            126 if rest.len() >= 4 => (4, u64::from(u16::from_be_bytes([rest[2], rest[3]]))),
            127 if rest.len() >= 10 => {
                let mut eight = [0; 8];
                eight.copy_from_slice(&rest[2..10]);
                (10, u64::from_be_bytes(eight))
            }
            126 | 127 => return (events, End::More),
            short => (2, u64::from(short)),
        };
        let allowed = match opcode {
            0x1 => open.is_none(),
            0x0 => open.is_some(),
            0x8..=0xa => fin && length <= 125,
            _ => false,
        };
        if !allowed {
            return (events, End::Protocol);
        }
        let data = opcode <= 1;
        if data {
            let held = open.as_ref().map_or(0, Vec::len) as u64;
            if length > max as u64 - held {
                return (events, End::TooLarge);
            }
        }
        if (rest.len() as u64) < head as u64 + length {
            return (events, End::More);
        }
        let payload = &rest[head..head + length as usize];
        at += head + length as usize;
        match opcode {
            0x9 => events.push(Ev::Ping(payload.to_vec())),
            0xa => events.push(Ev::Pong),
            0x8 if length == 1 => return (events, End::Protocol),
            0x8 => events.push(Ev::Close),
            _ => {
                open.get_or_insert_with(Vec::new).extend_from_slice(payload);
                if fin {
                    let bytes = open.take().unwrap();
                    match String::from_utf8(bytes) {
                        Ok(text) => events.push(Ev::Msg(text)),
                        Err(_) => return (events, End::Protocol),
                    }
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Building streams.

#[derive(Clone, Copy, PartialEq, Eq)]
enum Form {
    Minimal,
    /// The 16-bit form, when the length fits.
    Wide16,
    /// The 64-bit form.
    Wide64,
}

#[derive(Clone)]
struct Raw {
    fin: bool,
    rsv: u8,
    opcode: u8,
    masked: bool,
    form: Form,
    payload: Vec<u8>,
    /// What the header announces when it is not the payload's length.
    announced: Option<u64>,
}

impl Raw {
    fn new(opcode: u8, fin: bool, payload: Vec<u8>) -> Self {
        Self {
            fin,
            rsv: 0,
            opcode,
            masked: false,
            form: Form::Minimal,
            payload,
            announced: None,
        }
    }

    fn encode(&self) -> Vec<u8> {
        let length = self.announced.unwrap_or(self.payload.len() as u64);
        let mut out = vec![u8::from(self.fin) << 7 | (self.rsv & 7) << 4 | (self.opcode & 0x0f)];
        let mask = if self.masked { 0x80 } else { 0 };
        let form = match self.form {
            Form::Minimal if length <= 125 => 0,
            Form::Minimal if length <= 0xffff => 16,
            Form::Wide16 if length <= 0xffff => 16,
            _ => 64,
        };
        match form {
            0 => out.push(mask | length as u8),
            16 => {
                out.push(mask | 126);
                out.extend((length as u16).to_be_bytes());
            }
            _ => {
                out.push(mask | 127);
                out.extend(length.to_be_bytes());
            }
        }
        out.extend_from_slice(&self.payload);
        out
    }
}

fn join(frames: &[Raw]) -> Vec<u8> {
    frames.iter().flat_map(Raw::encode).collect()
}

/// A valid server frame, minimally encoded.
fn server(first: u8, payload: &[u8]) -> Vec<u8> {
    Raw::new(first & 0x0f, first & 0x80 != 0, payload.to_vec()).encode()
}

fn text_of(rng: &mut Rng, length: usize) -> String {
    let mut text = String::with_capacity(length);
    while text.len() < length {
        let room = length - text.len();
        let character = match rng.below(8) {
            0 if room >= 4 => char::from_u32(0x1_f600 + rng.below(0x50) as u32).unwrap(),
            1 | 2 if room >= 3 => char::from_u32(0x4e00 + rng.below(0x400) as u32).unwrap(),
            3 | 4 if room >= 2 => char::from_u32(0xc0 + rng.below(0x300) as u32).unwrap(),
            _ => char::from(b' ' + rng.below(95) as u8),
        };
        text.push(character);
    }
    text
}

fn size_near(rng: &mut Rng, max: usize) -> usize {
    // Megabyte messages are rare, to keep the random runs fast.
    let large = max <= 100_000 || rng.chance(30);
    match if large { rng.below(12) } else { 11 } {
        0 => 0,
        1 => 1,
        2 => 125.min(max),
        3 => 126.min(max),
        4 => 127.min(max),
        5 => 65_535.min(max),
        6 => 65_536.min(max),
        7 => max,
        8 => max.saturating_sub(1),
        _ => rng.below(max.min(2_000) + 1),
    }
}

/// A valid stream and what a correct decoder reports for it.
fn valid_stream(rng: &mut Rng, max: usize) -> (Vec<Raw>, Vec<Ev>) {
    let mut frames = Vec::new();
    let mut expected = Vec::new();
    let control = |rng: &mut Rng, frames: &mut Vec<Raw>, expected: &mut Vec<Ev>| {
        let size = rng.pick(&[0, 0, 1, 2, 10, 124, 125]);
        let payload = rng.bytes(size);
        match rng.below(3) {
            0 => {
                frames.push(Raw::new(frame::PING, true, payload.clone()));
                expected.push(Ev::Ping(payload));
            }
            1 => {
                frames.push(Raw::new(frame::PONG, true, payload));
                expected.push(Ev::Pong);
            }
            _ => {
                // Zero or at least two bytes, so it is not malformed.
                let payload = if payload.len() == 1 {
                    Vec::new()
                } else {
                    payload
                };
                frames.push(Raw::new(frame::CLOSE, true, payload));
                expected.push(Ev::Close);
            }
        }
    };
    for _ in 0..rng.range(1, 6) {
        if rng.chance(4) {
            control(rng, &mut frames, &mut expected);
            continue;
        }
        let size = size_near(rng, max);
        let text = text_of(rng, size);
        let bytes = text.as_bytes();
        // Cut anywhere, also inside a character.
        let mut cuts: Vec<usize> = (0..rng.below(4))
            .map(|_| rng.below(bytes.len() + 1))
            .collect();
        cuts.sort_unstable();
        let mut parts = Vec::new();
        let mut from = 0;
        for cut in cuts.into_iter().chain([bytes.len()]) {
            parts.push(&bytes[from..cut]);
            from = cut;
        }
        let last = parts.len() - 1;
        for (index, part) in parts.iter().enumerate() {
            let opcode = if index == 0 { frame::TEXT } else { 0 };
            frames.push(Raw::new(opcode, index == last, part.to_vec()));
            if index != last {
                for _ in 0..rng.below(3) {
                    control(rng, &mut frames, &mut expected);
                }
            }
        }
        expected.push(Ev::Msg(text));
    }
    for raw in &mut frames {
        raw.form = match rng.below(5) {
            0 => Form::Wide16,
            1 => Form::Wide64,
            _ => Form::Minimal,
        };
    }
    (frames, expected)
}

/// Break a stream, by frame or by byte.
fn corrupt(rng: &mut Rng, frames: &mut Vec<Raw>) -> Vec<u8> {
    for _ in 0..rng.range(1, 3) {
        if frames.is_empty() {
            break;
        }
        let at = rng.below(frames.len());
        match rng.below(14) {
            0 => frames[at].rsv = 1 << rng.below(3),
            1 => frames[at].masked = true,
            2 => frames[at].opcode = rng.byte() & 0x0f,
            3 => frames[at].fin = !frames[at].fin,
            4 => {
                let lie = match rng.below(5) {
                    0 => u64::MAX,
                    1 => 1 << 63,
                    2 => (1 << 32) + rng.below(200) as u64,
                    3 => rng.next(),
                    _ => (frames[at].payload.len() as u64).wrapping_add(rng.below(3) as u64),
                };
                frames[at].announced = Some(lie);
                frames[at].form = Form::Wide64;
            }
            5 => {
                let copy = frames[at].clone();
                frames.insert(at, copy);
            }
            6 => {
                frames.remove(at);
            }
            7 if frames.len() > 1 => {
                let other = rng.below(frames.len());
                frames.swap(at, other);
            }
            8 if !frames[at].payload.is_empty() => {
                let inside = rng.below(frames[at].payload.len());
                frames[at].payload[inside] = rng.pick(&[0xff, 0xfe, 0xc0, 0x80, 0xed, 0xf8]);
            }
            9 => {
                let extra = rng.below(130);
                frames[at].payload.extend(rng.bytes(extra));
            }
            10 => frames[at].form = Form::Wide64,
            _ => {}
        }
    }
    let mut wire = join(frames);
    for _ in 0..rng.below(3) {
        if wire.is_empty() {
            break;
        }
        let at = rng.below(wire.len());
        match rng.below(5) {
            0 => wire[at] ^= 1 << rng.below(8),
            1 => wire[at] = rng.byte(),
            2 => wire.truncate(at),
            3 => {
                let count = rng.range(1, 12);
                let noise = rng.bytes(count);
                wire.splice(at..at, noise);
            }
            _ => {}
        }
    }
    wire
}

fn chunking(rng: &mut Rng) -> impl FnMut() -> usize + use<> {
    let mut inner = Rng(rng.next());
    let style = rng.below(3);
    move || match style {
        0 => 1,
        1 => inner.range(1, 9),
        _ => inner.range(1, 70_000),
    }
}

// ---------------------------------------------------------------------------
// Tests.

/// The two stream states the first bytes are tried in.
fn states() -> [Vec<u8>; 2] {
    [Vec::new(), server(0x01, b"open")]
}

#[test]
fn every_first_two_header_bytes_are_judged_as_the_model_judges_them() {
    // 65,536 pairs, each in two states: nothing open, and a message open.
    // The length forms are announced with a short body so that all of them
    // resolve; the bound is small so that some data frames exceed it.
    for prefix in states() {
        for b0 in 0..=255u8 {
            for b1 in 0..=255u8 {
                let mut wire = prefix.clone();
                wire.extend([b0, b1]);
                match b1 & 0x7f {
                    126 => wire.extend([0, 3]),
                    127 => wire.extend([0, 0, 0, 0, 0, 0, 0, 3]),
                    _ => {}
                }
                let announced = match b1 & 0x7f {
                    126 | 127 => 3,
                    short => usize::from(short),
                };
                wire.extend(std::iter::repeat_n(b'z', announced));
                let (events, end) = oracle(&wire, 64);
                for run in [whole(&wire, 64), drive(&wire, 64, || 1)] {
                    assert_eq!(
                        (run.events, run.end),
                        (events.clone(), end),
                        "bytes {b0:#04x} {b1:#04x} after {} prefix bytes",
                        prefix.len()
                    );
                }
            }
        }
    }
}

#[test]
fn reserved_bits_masked_frames_and_unknown_opcodes_are_always_protocol_errors() {
    for max in [8, 1 << 20] {
        for opcode in 0..16u8 {
            let known = matches!(opcode, 0x0 | 0x1 | 0x8 | 0x9 | 0xa);
            for rsv in 0..8u8 {
                let mut raw = Raw::new(opcode, true, Vec::new());
                raw.rsv = rsv;
                let run = whole(&raw.encode(), max);
                // Fresh state: a continuation has nothing to continue, so
                // only the other known opcodes may pass, and only unflagged.
                let expected_ok = rsv == 0 && matches!(opcode, 0x1 | 0x8 | 0x9 | 0xa);
                assert_eq!(
                    run.end == End::More,
                    expected_ok,
                    "opcode {opcode:#x} rsv {rsv} known {known}"
                );
                if !expected_ok {
                    assert_eq!(run.end, End::Protocol, "opcode {opcode:#x} rsv {rsv}");
                    assert!(run.events.is_empty());
                }
            }
            // A masked server frame, of every opcode and length form.
            for form in [Form::Minimal, Form::Wide16, Form::Wide64] {
                let mut raw = Raw::new(opcode, true, b"abc".to_vec());
                raw.masked = true;
                raw.form = form;
                let run = whole(&raw.encode(), max);
                assert_eq!(run.end, End::Protocol, "masked opcode {opcode:#x}");
                assert!(run.events.is_empty());
            }
        }
    }
}

#[test]
fn a_masked_or_reserved_header_is_refused_before_its_length_is_complete() {
    // Two bytes are enough to refuse, whatever length form they announce.
    for second in [0x80 | 126, 0x80 | 127, 0x80 | 5] {
        assert_eq!(whole(&[0x81, second], 1024).end, End::Protocol);
    }
    for first in [0xc1, 0xa1, 0x91] {
        assert_eq!(whole(&[first, 126], 1024).end, End::Protocol);
        assert_eq!(whole(&[first, 127], 1024).end, End::Protocol);
    }
}

#[test]
fn every_length_form_is_read_exactly_at_its_boundaries() {
    let max = 1 << 20;
    for length in [
        0, 1, 124, 125, 126, 127, 65_534, 65_535, 65_536, 70_000, max,
    ] {
        for form in [Form::Minimal, Form::Wide16, Form::Wide64] {
            let text = "é".repeat(length / 2) + &"a".repeat(length % 2);
            let mut raw = Raw::new(frame::TEXT, true, text.clone().into_bytes());
            raw.form = form;
            let wire = raw.encode();
            let want = (vec![Ev::Msg(text)], End::More);
            for run in [whole(&wire, max), drive(&wire, max, || 4093)] {
                assert_eq!((run.events, run.end), want, "{length} bytes");
                assert_eq!(run.unread, 0);
            }
            // One byte short is still waiting, never an item or an error.
            let run = whole(&wire[..wire.len().saturating_sub(1)], max);
            if length > 0 {
                assert_eq!((run.events.len(), run.end), (0, End::More), "{length}");
            }
        }
    }
    // A control frame in a wider form is read the same.
    for form in [Form::Wide16, Form::Wide64] {
        let mut raw = Raw::new(frame::PING, true, vec![9; 125]);
        raw.form = form;
        assert_eq!(whole(&raw.encode(), 8).events, [Ev::Ping(vec![9; 125])]);
    }
}

#[test]
fn a_length_over_the_bound_is_refused_from_the_header_before_anything_is_allocated() {
    let max = 4096;
    let announce = |opcode: u8, length: u64, form: Form| {
        let mut raw = Raw::new(opcode, true, Vec::new());
        raw.announced = Some(length);
        raw.form = form;
        raw.encode()
    };
    let lengths = [
        max as u64 + 1,
        65_535,
        65_536,
        (1 << 20) + 1,
        u64::from(u32::MAX),
        1 << 32,
        (1 << 32) + 5,
        (1 << 32) + max as u64,
        (1 << 63) - 1,
        1 << 63,
        (1 << 63) + 1,
        u64::MAX - 1,
        u64::MAX,
    ];
    for length in lengths {
        for form in [Form::Wide64, Form::Minimal] {
            // A first text frame, and a continuation of a part already held.
            let header = announce(frame::TEXT, length, form);
            let run = whole(&header, max);
            assert_eq!((run.end, run.events.len()), (End::TooLarge, 0), "{length}");
            assert!(run.largest <= 256, "{length}: allocated {}", run.largest);

            let mut wire = server(0x01, &[b'a'; 100]);
            wire.extend(announce(0, length, form));
            let run = whole(&wire, max);
            assert_eq!(run.end, End::TooLarge, "continuation {length}");
            assert!(
                run.largest <= 8 * 1024,
                "{length}: allocated {}",
                run.largest
            );
        }
    }
    // The same for the bound itself: the last byte that fits is waited for,
    // and nothing is stored for it yet.
    for held in [0usize, 1, 100, max - 1] {
        let mut wire = if held == 0 {
            Vec::new()
        } else {
            server(0x01, &vec![b'a'; held])
        };
        let room = (max - held) as u64;
        wire.extend(announce(
            if held == 0 { frame::TEXT } else { 0 },
            room,
            Form::Wide64,
        ));
        let run = whole(&wire, max);
        assert_eq!((run.end, run.events.len()), (End::More, 0), "held {held}");
        // The 64-bit length is the last eight bytes: one more is over.
        let mut over = wire[..wire.len() - 8].to_vec();
        over.extend((room + 1).to_be_bytes());
        assert_eq!(whole(&over, max).end, End::TooLarge, "held {held} plus one");
    }
    // A full message of exactly the bound is delivered.
    let full = [server(0x01, &vec![b'a'; max - 1]), server(0x80, b"b")].concat();
    assert_eq!(whole(&full, max).events.len(), 1);
    // A half-sent 64-bit length cannot be judged yet and costs nothing.
    let run = whole(&[0x81, 127, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff], max);
    assert_eq!((run.end, run.largest <= 16), (End::More, true));
}

#[test]
fn a_header_alone_that_fits_the_bound_is_not_stored_before_its_body_arrives() {
    let max = 1 << 20;
    let run = whole(&[0x81, 127, 0, 0, 0, 0, 0, 0x0f, 0xff, 0xff], max);
    assert_eq!((run.end, run.events.len(), run.largest), (End::More, 0, 0));
}

#[test]
fn control_frames_over_125_bytes_or_fragmented_or_malformed_are_refused() {
    for length in [126usize, 127, 200, 65_535, 65_536] {
        for opcode in [frame::PING, frame::PONG, frame::CLOSE] {
            for form in [Form::Minimal, Form::Wide16, Form::Wide64] {
                let mut raw = Raw::new(opcode, true, vec![0; length]);
                raw.form = form;
                let run = whole(&raw.encode(), 1 << 20);
                assert_eq!(run.end, End::Protocol, "{opcode:#x} of {length}");
                // Refused from the header, not after the body.
                let header_only = &raw.encode()[..if form == Form::Wide64 || length > 65_535 {
                    10
                } else {
                    4
                }];
                assert_eq!(whole(header_only, 1 << 20).end, End::Protocol);
            }
        }
    }
    for opcode in [frame::PING, frame::PONG, frame::CLOSE] {
        // Not final, also in the middle of a message and with no payload.
        for prefix in states() {
            let mut wire = prefix.clone();
            wire.extend(Raw::new(opcode, false, Vec::new()).encode());
            assert_eq!(whole(&wire, 64).end, End::Protocol, "{opcode:#x}");
        }
    }
    // A close of one byte is malformed; zero and two are not.
    assert_eq!(whole(&server(0x88, &[1]), 64).end, End::Protocol);
    assert_eq!(whole(&server(0x88, &[]), 64).events, [Ev::Close]);
    assert_eq!(whole(&server(0x88, &[3, 232]), 64).events, [Ev::Close]);
    assert_eq!(whole(&server(0x88, &[255; 125]), 64).events, [Ev::Close]);
}

#[test]
fn fragmentation_follows_the_design_and_misuse_is_refused() {
    let max = 1024;
    // Reassembled, with control frames in between and empty fragments.
    let wire = [
        server(0x01, b""),
        server(0x89, b"p"),
        server(0x00, b"ab"),
        server(0x8a, b""),
        server(0x00, b""),
        server(0x80, b"cd"),
        server(0x81, b"next"),
    ]
    .concat();
    let run = whole(&wire, max);
    assert_eq!(
        run.events,
        [
            Ev::Ping(b"p".to_vec()),
            Ev::Pong,
            Ev::Msg("abcd".into()),
            Ev::Msg("next".into())
        ]
    );
    for (name, wire) in [
        ("continuation with nothing open", server(0x80, b"x")),
        (
            "non-final continuation with nothing open",
            server(0x00, b"x"),
        ),
        (
            "text inside a message",
            [server(0x01, b"a"), server(0x81, b"b")].concat(),
        ),
        (
            "text inside a message, non-final",
            [server(0x01, b"a"), server(0x01, b"b")].concat(),
        ),
        (
            "continuation after a complete message",
            [server(0x81, b"a"), server(0x80, b"b")].concat(),
        ),
        ("binary", server(0x82, b"a")),
        ("binary fragment", server(0x02, b"a")),
        (
            "binary continuation",
            [server(0x01, b"a"), server(0x02, b"b")].concat(),
        ),
        ("opcode 3", server(0x83, b"a")),
        ("opcode 7", server(0x87, b"a")),
        ("opcode 11", server(0x8b, b"a")),
        ("opcode 15", server(0x8f, b"a")),
    ] {
        assert_eq!(whole(&wire, max).end, End::Protocol, "{name}");
    }
    // The bound counts every fragment of one message.
    let held = [server(0x01, &[b'a'; 1000]), server(0x00, &[b'b'; 24])].concat();
    assert_eq!(whole(&held, max).end, End::More);
    let over = [server(0x01, &[b'a'; 1000]), server(0x00, &[b'b'; 25])].concat();
    assert_eq!(whole(&over, max).end, End::TooLarge);
    // After a close frame the decoder itself keeps reading; the receiver stops.
    let after = [server(0x88, &[3, 232]), server(0x81, b"late")].concat();
    assert_eq!(
        whole(&after, max).events,
        [Ev::Close, Ev::Msg("late".into())]
    );
}

#[test]
fn text_must_be_well_formed_utf8_across_fragment_boundaries() {
    let max = 1024;
    let valid: [&[u8]; 6] = [
        "é".as_bytes(),
        "€".as_bytes(),
        "😀".as_bytes(),
        &[0xef, 0xbb, 0xbf],
        &[0xf4, 0x8f, 0xbf, 0xbf],
        &[0],
    ];
    for bytes in valid {
        for cut in 0..=bytes.len() {
            let wire = [server(0x01, &bytes[..cut]), server(0x80, &bytes[cut..])].concat();
            let text = String::from_utf8(bytes.to_vec()).unwrap();
            assert_eq!(
                whole(&wire, max).events,
                [Ev::Msg(text)],
                "{bytes:?} at {cut}"
            );
        }
    }
    let invalid: [&[u8]; 14] = [
        &[0xff],
        &[0xfe, 0xfd],
        &[0x80],
        &[0xc0, 0x80],
        &[0xc1, 0xbf],
        &[0xe0, 0x80, 0x80],
        &[0xed, 0xa0, 0x80],
        &[0xed, 0xbf, 0xbf],
        &[0xf0, 0x80, 0x80, 0x80],
        &[0xf4, 0x90, 0x80, 0x80],
        &[0xf5, 0x80, 0x80, 0x80],
        &[0xc3],
        &[0xe2, 0x82],
        &[b'a', 0xf0, 0x9f, 0x98],
    ];
    for bytes in invalid {
        for cut in 0..=bytes.len() {
            let wire = [server(0x01, &bytes[..cut]), server(0x80, &bytes[cut..])].concat();
            assert_eq!(whole(&wire, max).end, End::Protocol, "{bytes:?} at {cut}");
        }
        assert_eq!(
            whole(&server(0x81, bytes), max).end,
            End::Protocol,
            "{bytes:?}"
        );
    }
    // A truncated character at the end of an unfinished message is waiting,
    // not an error: the next fragment may complete it.
    assert_eq!(whole(&server(0x01, &[0xe2, 0x82]), max).end, End::More);
}

#[test]
fn every_prefix_of_a_valid_stream_yields_only_a_prefix_of_its_items() {
    cases("prefixes", 400, |rng| {
        let max = rng.pick(&[64usize, 4096]);
        let (frames, expected) = valid_stream(rng, max);
        let wire = join(&frames);
        let full = whole(&wire, max);
        assert_eq!(
            (full.events.clone(), full.end),
            (expected.clone(), End::More)
        );
        assert_eq!(full.unread, 0);
        for _ in 0..24 {
            let cut = rng.below(wire.len() + 1);
            let run = whole(&wire[..cut], max);
            assert_eq!(run.end, End::More, "a cut stream is only incomplete");
            assert!(expected.starts_with(&run.events), "{cut}");
        }
    });
}

#[test]
fn valid_streams_decode_to_exactly_their_items_in_any_chunking() {
    cases("valid streams", 1500, |rng| {
        let max = rng.pick(&[64usize, 1024, 4096, 1 << 20]);
        let (frames, expected) = valid_stream(rng, max);
        let wire = join(&frames);
        assert_eq!(
            oracle(&wire, max),
            (expected.clone(), End::More),
            "the model"
        );
        for run in [
            whole(&wire, max),
            drive(&wire, max, || 1),
            drive(&wire, max, chunking(rng)),
        ] {
            assert_eq!((run.events, run.end), (expected.clone(), End::More));
            assert_eq!(run.unread, 0);
            assert!(run.largest <= 2 * max + 256, "allocated {}", run.largest);
        }
    });
}

#[test]
fn corrupted_streams_match_the_model_in_any_chunking_and_stay_bounded() {
    cases("corrupted streams", 4000, |rng| {
        let max = rng.pick(&[8usize, 64, 1024, 4096]);
        let (mut frames, _) = valid_stream(rng, max);
        let wire = corrupt(rng, &mut frames);
        let (events, end) = oracle(&wire, max);
        for run in [
            whole(&wire, max),
            drive(&wire, max, || 1),
            drive(&wire, max, chunking(rng)),
        ] {
            assert_eq!((run.events, run.end), (events.clone(), end));
            assert!(run.largest <= 2 * max + 256, "allocated {}", run.largest);
        }
    });
}

#[test]
fn arbitrary_bytes_never_panic_and_match_the_model() {
    cases("arbitrary bytes", 6000, |rng| {
        let max = rng.pick(&[1usize, 16, 4096]);
        let length = rng.pick(&[0usize, 1, 2, 3, 11, 40, 300]);
        // Biased towards headers that mean something.
        let mut wire = rng.bytes(length);
        if let Some(first) = wire.first_mut()
            && rng.chance(2)
        {
            *first = rng.pick(&[0x81, 0x01, 0x00, 0x80, 0x88, 0x89, 0x8a]);
        }
        if let Some(second) = wire.get_mut(1)
            && rng.chance(2)
        {
            *second = rng.pick(&[0, 1, 2, 125, 126, 127]);
        }
        let (events, end) = oracle(&wire, max);
        for run in [whole(&wire, max), drive(&wire, max, chunking(rng))] {
            assert_eq!((run.events, run.end), (events.clone(), end));
            assert!(run.largest <= 2 * max + 256, "allocated {}", run.largest);
        }
    });
}

#[test]
fn a_decoder_with_no_room_refuses_every_data_frame_but_not_control_frames() {
    let run = whole(&server(0x81, b"x"), 0);
    assert_eq!(run.end, End::TooLarge);
    assert_eq!(
        whole(&server(0x81, b""), 0).events,
        [Ev::Msg(String::new())]
    );
    assert_eq!(
        whole(&server(0x89, b"x"), 0).events,
        [Ev::Ping(b"x".to_vec())]
    );
}
