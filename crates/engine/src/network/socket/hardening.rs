//! Hardening tests for the WebSocket halves and the upgrade exchange
//! (Stage H2a). The frame decoder has its own tests in `frame_tests.rs`; these
//! cover what the sender, the receiver and the upgrade parser add to it.
//!
//! The real TLS exchanges (wrong status, redirects, slow replies and the rest
//! of the handshake) are in `socket_tests.rs`. Random cases honour
//! `AGENT_WS_SEED`, `AGENT_WS_ITERATIONS` and `AGENT_WS_CASE` as described in
//! `frame_tests.rs`.

use std::{
    pin::Pin,
    sync::atomic::AtomicUsize,
    task::{Context, Poll},
    time::Duration,
};

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

use super::{
    tests::{Pair, client_frame, nothing_arrives, pair, pair_over, run},
    *,
};
use crate::{
    network::{
        Endpoint,
        frame_tests::{Rng, cases},
    },
    policy::Denial,
};

const REVOKED: Failure = Failure::Denied(Denial::Revoked);

fn header_of(length: u64) -> Vec<u8> {
    let mut head = vec![0x81, 127];
    head.extend(length.to_be_bytes());
    head
}

#[test]
fn a_frame_cut_off_anywhere_ends_the_stream_and_is_never_delivered() {
    cases("cut frames", 300, |rng| {
        run(async {
            let mut pair = pair(1 << 20);
            let body = "é".repeat(rng.range(0, 3000));
            let whole = super::frame::encode(frame::TEXT, body.as_bytes(), [0; 4]);
            // The server's frame is the same bytes with no mask.
            let mut frame = vec![0x81];
            match body.len() {
                0..=125 => frame.push(body.len() as u8),
                126..=0xffff => {
                    frame.push(126);
                    frame.extend((body.len() as u16).to_be_bytes());
                }
                _ => unreachable!("kept short"),
            }
            frame.extend_from_slice(body.as_bytes());
            drop(whole);
            // A complete message, then part of the next one.
            let cut = rng.below(frame.len());
            pair.far.write_all(&[0x81, 2, b'o', b'k']).await.unwrap();
            pair.far.write_all(&frame[..cut]).await.unwrap();
            drop(pair.far);
            assert!(matches!(
                pair.receiver.receive().await,
                Ok(Incoming::Message(text)) if text.as_str() == "ok"
            ));
            assert_eq!(pair.receiver.receive().await.err(), Some(Failure::Io));
            // The stream stays finished.
            assert_eq!(pair.receiver.receive().await.err(), Some(Failure::Io));
        });
    });
}

#[test]
fn an_announced_length_over_the_bound_ends_the_stream_without_waiting_for_the_body() {
    run(async {
        for length in [
            MAX_MESSAGE as u64 + 1,
            1 << 32,
            (1 << 32) + 7,
            1 << 63,
            u64::MAX,
        ] {
            let mut pair = pair(4096);
            // The far end sends the header and then nothing at all.
            pair.far.write_all(&header_of(length)).await.unwrap();
            let outcome = tokio::time::timeout(Duration::from_secs(2), pair.receiver.receive())
                .await
                .expect("the refusal needs no body");
            assert_eq!(outcome.err(), Some(Failure::TooLarge), "{length}");
            assert!(pair.receiver.buffer.capacity() < 4096, "{length}");
        }
    });
}

#[test]
fn a_message_of_exactly_the_bound_arrives_and_one_byte_more_is_refused() {
    run(async {
        let mut pair = pair(1 << 16);
        let text = "a".repeat(MAX_MESSAGE);
        let mut wire = vec![0x81, 127];
        wire.extend((MAX_MESSAGE as u64).to_be_bytes());
        wire.extend_from_slice(text.as_bytes());
        let mut far = pair.far;
        let writer = async move {
            far.write_all(&wire).await.unwrap();
            far.write_all(&header_of(MAX_MESSAGE as u64 + 1))
                .await
                .unwrap();
            far
        };
        let reader = async {
            let first = pair.receiver.receive().await;
            assert!(matches!(first, Ok(Incoming::Message(m)) if m.len() == MAX_MESSAGE));
            assert_eq!(pair.receiver.receive().await.err(), Some(Failure::TooLarge));
        };
        let (far, ()) = tokio::join!(writer, reader);
        drop(far);
    });
}

#[test]
fn a_flood_of_small_frames_is_delivered_one_item_at_a_time_in_bounded_memory() {
    run(async {
        let mut pair = pair(1 << 20);
        let mut wire = Vec::new();
        for index in 0..20_000u32 {
            wire.extend_from_slice(&[0x89, 4]);
            wire.extend(index.to_be_bytes());
        }
        pair.far.write_all(&wire).await.unwrap();
        for index in 0..20_000u32 {
            match pair.receiver.receive().await {
                Ok(Incoming::Ping(payload)) => assert_eq!(payload, index.to_be_bytes()),
                other => panic!("ping {index}: {:?}", other.err()),
            }
        }
        assert!(pair.receiver.buffer.capacity() < 2 << 20);
    });
}

#[test]
fn nothing_is_delivered_after_a_close_frame() {
    run(async {
        let mut pair = pair(4096);
        pair.far
            .write_all(&[0x88, 2, 0x03, 0xe8, 0x81, 4, b'l', b'a', b't', b'e'])
            .await
            .unwrap();
        assert!(matches!(pair.receiver.receive().await, Ok(Incoming::Close)));
        // Data after a close frame is not the application's to see.
        assert_eq!(pair.receiver.receive().await.err(), Some(Failure::Io));
        assert_eq!(pair.receiver.receive().await.err(), Some(Failure::Io));
    });
}

#[test]
fn a_control_frame_is_never_written_with_more_than_125_bytes() {
    run(async {
        let mut pair = pair(1 << 16);
        pair.sender.pong(&[7; 125]).await.unwrap();
        let mut head = [0; 6];
        pair.far.read_exact(&mut head).await.unwrap();
        assert_eq!((head[0], head[1] & 0x7f), (0x8a, 125));
        let mut body = [0; 125];
        pair.far.read_exact(&mut body).await.unwrap();
        for length in [126, 127, 1000, 65_536] {
            assert_eq!(
                pair.sender.pong(&vec![7; length]).await,
                Err(Failure::TooLarge),
                "{length}"
            );
        }
        // A refusal is not a cut frame: the sender goes on working.
        pair.sender.ping().await.unwrap();
        assert_eq!(client_frame(&mut pair.far).await, (0x89, Vec::new()));
        assert!(nothing_arrives(&mut pair.far).await);
    });
}

#[test]
fn every_client_frame_is_masked_with_a_fresh_unpredictable_key() {
    run(async {
        let mut pair = pair(1 << 16);
        let mut masks = std::collections::HashSet::new();
        for _ in 0..200 {
            pair.sender.ping().await.unwrap();
            let mut head = [0; 6];
            pair.far.read_exact(&mut head).await.unwrap();
            assert_eq!(head[1], 0x80, "masked, no payload");
            masks.insert([head[2], head[3], head[4], head[5]]);
        }
        // 200 random 32-bit keys collide with probability about 5e-6.
        assert!(masks.len() >= 190, "only {} distinct keys", masks.len());
        assert!(!masks.contains(&[0; 4]));
    });
}

#[test]
fn after_revocation_no_data_ping_or_pong_frame_is_written() {
    run(async {
        for kind in 0..3 {
            let mut pair = pair(4096);
            pair.policy.revoke(pair.share).unwrap();
            let outcome = match kind {
                0 => pair.sender.text("late").await,
                1 => pair.sender.ping().await,
                _ => pair.sender.pong(b"p").await,
            };
            assert_eq!(outcome, Err(REVOKED), "kind {kind}");
            // Whatever it answers now, nothing is written.
            assert!(pair.sender.text("later").await.is_err());
            assert!(nothing_arrives(&mut pair.far).await, "kind {kind}");
        }
    });
}

/// The goodbye is deliberately not tied to the grants: a normal end revokes
/// them just before it. That a revoked or cancelled session is dropped without
/// it is the caller's rule, tested in `live::cloud::tests` (28 endings).
#[test]
fn the_goodbye_is_one_fixed_frame_tried_once() {
    run(async {
        let mut pair = pair(4096);
        pair.policy.revoke(pair.share).unwrap();
        pair.sender.close_now();
        pair.sender.close_now();
        assert_eq!(client_frame(&mut pair.far).await, (0x88, vec![0x03, 0xe8]));
        assert!(nothing_arrives(&mut pair.far).await);
        // Nothing follows it.
        assert_eq!(pair.sender.ping().await.err(), Some(Failure::Io));
    });
}

/// A stream that counts every write and flush poll.
struct Tap {
    inner: tokio::io::DuplexStream,
    polls: Arc<AtomicUsize>,
}

impl AsyncRead for Tap {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl AsyncWrite for Tap {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        self.polls.fetch_add(1, Ordering::SeqCst);
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        self.polls.fetch_add(1, Ordering::SeqCst);
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

#[test]
fn the_transport_is_not_touched_once_revoke_has_returned() {
    cases("revocation race", 3000, |rng| {
        let polls = Arc::new(AtomicUsize::new(0));
        let tap = Arc::clone(&polls);
        let Pair {
            mut sender,
            policy,
            share,
            far,
            ..
        } = pair_over(1 << 20, move |near| {
            Box::new(Tap {
                inner: near,
                polls: tap,
            })
        });
        let writer = std::thread::spawn(move || {
            run(async move {
                let mut written = 0u32;
                loop {
                    let outcome = if written.is_multiple_of(3) {
                        sender.text("x").await
                    } else {
                        sender.ping().await
                    };
                    match outcome {
                        Ok(()) => written += 1,
                        Err(failure) => return (failure, written),
                    }
                    if written > 100_000 {
                        panic!("the writer was never stopped");
                    }
                }
            })
        });
        std::thread::sleep(Duration::from_micros(rng.range(0, 3000) as u64));
        policy.revoke(share).unwrap();
        let at_revoke = polls.load(Ordering::SeqCst);
        let (failure, written) = writer.join().unwrap();
        assert_eq!(failure, REVOKED);
        assert!(written > 0 || at_revoke == 0);
        assert_eq!(
            polls.load(Ordering::SeqCst),
            at_revoke,
            "the transport was polled after revoke returned"
        );
        drop(far);
    });
}

// ----- The upgrade reply ---------------------------------------------------

const KEY: &str = "dGhlIHNhbXBsZSBub25jZQ==";
const ACCEPT: &str = "s3pPLMBiTxaQ9kYGzzhZRbK+xOo=";

fn reply(status: &str, lines: &[String]) -> Vec<u8> {
    let mut out = format!("{status}\r\n");
    for line in lines {
        out.push_str(line);
        out.push_str("\r\n");
    }
    out.push_str("\r\n");
    out.into_bytes()
}

fn good_lines() -> Vec<String> {
    vec![
        "Upgrade: websocket".into(),
        "Connection: Upgrade".into(),
        format!("Sec-WebSocket-Accept: {ACCEPT}"),
    ]
}

fn parsed(status: &str, lines: &[String]) -> Result<Option<usize>, SocketFailure> {
    parse_upgrade(&reply(status, lines), 8192, KEY)
}

fn protocol() -> Result<Option<usize>, SocketFailure> {
    Err(SocketFailure::Network(Failure::Protocol))
}

#[test]
fn the_reply_must_be_http_1_1() {
    let accepted = reply("HTTP/1.1 101 Switching Protocols", &good_lines()).len();
    assert_eq!(
        parsed("HTTP/1.1 101 Switching Protocols", &good_lines()),
        Ok(Some(accepted))
    );
    // No reason phrase is fine; an older protocol version cannot upgrade.
    assert!(matches!(parsed("HTTP/1.1 101", &good_lines()), Ok(Some(_))));
    assert_eq!(
        parsed("HTTP/1.0 101 Switching Protocols", &good_lines()),
        protocol()
    );
}

#[test]
fn an_accept_value_must_be_present_once_and_right() {
    let accept = |value: &str| format!("Sec-WebSocket-Accept: {value}");
    let base = || -> Vec<String> { good_lines()[..2].to_vec() };
    let status = "HTTP/1.1 101 Switching Protocols";
    let none = base();
    let wrong = [base(), vec![accept("AAAAAAAAAAAAAAAAAAAAAAAAAAA=")]].concat();
    let empty = [base(), vec![accept("")]].concat();
    let twice = [base(), vec![accept(ACCEPT), accept(ACCEPT)]].concat();
    let right_then_wrong = [base(), vec![accept(ACCEPT), accept("x")]].concat();
    let wrong_then_right = [base(), vec![accept("x"), accept(ACCEPT)]].concat();
    let lowercase = [base(), vec![accept(&ACCEPT.to_lowercase())]].concat();
    let padded = [base(), vec![accept(&format!("{ACCEPT}A"))]].concat();
    let truncated = [base(), vec![accept(&ACCEPT[..ACCEPT.len() - 1])]].concat();
    for (name, lines) in [
        ("none", none),
        ("wrong", wrong),
        ("empty", empty),
        ("twice", twice),
        ("right then wrong", right_then_wrong),
        ("wrong then right", wrong_then_right),
        ("lower case", lowercase),
        ("padded", padded),
        ("truncated", truncated),
    ] {
        assert_eq!(parsed(status, &lines), protocol(), "{name}");
    }
    // The name is case-insensitive and the value may be padded with blanks.
    let spaced = [base(), vec![format!("sec-websocket-accept:   {ACCEPT}  ")]].concat();
    assert!(matches!(parsed(status, &spaced), Ok(Some(_))));
}

#[test]
fn upgrade_and_connection_headers_are_judged_whatever_their_order() {
    let status = "HTTP/1.1 101 Switching Protocols";
    let accept = good_lines()[2].clone();
    let upgrade = |lines: &[&str]| {
        let mut all: Vec<String> = lines.iter().map(|line| (*line).into()).collect();
        all.push("Connection: Upgrade".into());
        all.push(accept.clone());
        parsed(status, &all)
    };
    // Any Upgrade header naming another protocol refuses the reply, first or last.
    for lines in [
        vec!["Upgrade: h2c", "Upgrade: websocket"],
        vec!["Upgrade: websocket", "Upgrade: h2c"],
        vec!["Upgrade: websocket, h2c"],
        vec!["Upgrade: h2c"],
        vec![],
    ] {
        assert_eq!(upgrade(&lines), protocol(), "{lines:?}");
    }
    assert!(matches!(upgrade(&["Upgrade: WebSocket"]), Ok(Some(_))));
    assert!(matches!(
        upgrade(&["Upgrade: websocket", "Upgrade: websocket"]),
        Ok(Some(_))
    ));

    let connection = |lines: &[&str]| {
        let mut all: Vec<String> = vec!["Upgrade: websocket".into(), accept.clone()];
        all.extend(lines.iter().map(|line| (*line).to_owned()));
        parsed(status, &all)
    };
    // Several Connection headers are one list: Upgrade anywhere in it counts.
    for lines in [
        vec!["Connection: close", "Connection: Upgrade"],
        vec!["Connection: Upgrade", "Connection: close"],
        vec!["Connection: keep-alive, Upgrade"],
        vec!["connection:UPGRADE"],
    ] {
        assert!(matches!(connection(&lines), Ok(Some(_))), "{lines:?}");
    }
    for lines in [
        vec!["Connection: close"],
        vec!["Connection: keep-alive", "Connection: close"],
        vec!["Connection: Upgrader"],
        vec![],
    ] {
        assert_eq!(connection(&lines), protocol(), "{lines:?}");
    }
}

#[test]
fn nothing_may_be_negotiated_that_was_not_offered() {
    let status = "HTTP/1.1 101 Switching Protocols";
    for extra in [
        "Sec-WebSocket-Extensions: permessage-deflate",
        "sec-websocket-extensions:",
        "Sec-WebSocket-Protocol: chat",
        "SEC-WEBSOCKET-PROTOCOL: ",
    ] {
        let mut lines = good_lines();
        lines.push(extra.to_owned());
        assert_eq!(parsed(status, &lines), protocol(), "{extra}");
    }
}

#[test]
fn a_status_other_than_101_is_reported_as_that_status_and_nothing_else() {
    for code in [
        100u16, 102, 200, 204, 301, 302, 303, 307, 308, 400, 401, 403, 404, 426, 429, 500, 502,
        503, 599,
    ] {
        let mut lines = good_lines();
        lines.push("Location: https://elsewhere.example/".into());
        let status = format!("HTTP/1.1 {code} Reason");
        assert_eq!(
            parsed(&status, &lines),
            Err(SocketFailure::Status(code)),
            "{code}"
        );
    }
    // A code httparse cannot read is a protocol error.
    for status in [
        "HTTP/1.1 1000 X",
        "HTTP/1.1 10 X",
        "HTTP/1.1 abc X",
        "HTTP/1.1  101 X",
        "101",
    ] {
        assert_eq!(parsed(status, &good_lines()), protocol(), "{status}");
    }
}

#[test]
fn malformed_replies_are_refused_without_panic() {
    let good = reply("HTTP/1.1 101 Switching Protocols", &good_lines());
    let mut cases: Vec<(&str, Vec<u8>)> = vec![
        ("empty", Vec::new()),
        ("line feed only", b"\n\n".to_vec()),
        ("not http", b"SSH-2.0-OpenSSH\r\n\r\n".to_vec()),
        ("nul bytes", vec![0; 64]),
        (
            "space in a header name",
            b"HTTP/1.1 101 X\r\nUp grade: websocket\r\n\r\n".to_vec(),
        ),
        (
            "space before the colon",
            b"HTTP/1.1 101 X\r\nUpgrade : websocket\r\n\r\n".to_vec(),
        ),
        (
            "folded header",
            b"HTTP/1.1 101 X\r\nUpgrade: web\r\n socket\r\nConnection: Upgrade\r\n\r\n".to_vec(),
        ),
    ];
    let mut bad_value = good.clone();
    let at = bad_value.windows(8).position(|w| w == b"websocke").unwrap();
    bad_value[at] = 0xff;
    cases.push(("a header value that is not UTF-8", bad_value));
    let mut other = reply("HTTP/1.1 101 X", &good_lines());
    other.splice(other.len() - 2..other.len() - 2, *b"X-Name: caf\xe9\r\n");
    cases.push(("an unrelated header that is not UTF-8", other));
    for (name, bytes) in cases {
        let outcome = parse_upgrade(&bytes, 4096, KEY);
        assert!(
            !matches!(outcome, Ok(Some(_))),
            "{name}: accepted as a WebSocket upgrade"
        );
    }
}

#[test]
fn a_head_over_the_limit_or_with_too_many_headers_is_refused_as_too_large() {
    let status = "HTTP/1.1 101 Switching Protocols";
    let too_large = Err(SocketFailure::Network(Failure::TooLarge));
    let many: Vec<String> = (0..70).map(|index| format!("X-{index}: v")).collect();
    assert_eq!(
        parse_upgrade(&reply(status, &many), 1 << 20, KEY),
        too_large
    );
    // Complete but beyond the limit, and partial beyond the limit.
    let mut long = good_lines();
    long.push(format!("X-Long: {}", "a".repeat(600)));
    let wire = reply(status, &long);
    assert_eq!(parse_upgrade(&wire, 512, KEY), too_large);
    assert_eq!(parse_upgrade(&wire[..wire.len() - 4], 512, KEY), too_large);
    // Just under the limit is only a wait for the rest.
    assert_eq!(parse_upgrade(&wire[..500], 512, KEY), Ok(None));
    assert!(matches!(parse_upgrade(&wire, wire.len(), KEY), Ok(Some(_))));
    assert_eq!(parse_upgrade(&wire, wire.len() - 1, KEY), too_large);
}

/// The upgrade parser against a model of its design: a reply is accepted only
/// if it is `HTTP/1.1 101`, every Upgrade header says `websocket`, the
/// Connection headers together name `upgrade`, exactly one correct accept
/// value is present, and no extension or subprotocol is named.
#[test]
fn random_replies_are_accepted_exactly_when_the_model_accepts_them() {
    cases("upgrade replies", 4000, |rng| {
        let status_line = rng.pick(&[
            "HTTP/1.1 101 Switching Protocols",
            "HTTP/1.1 101",
            "HTTP/1.0 101 Switching Protocols",
            "HTTP/1.1 200 OK",
            "HTTP/1.1 301 Moved",
        ]);
        let pool = [
            ("Upgrade: websocket", 0),
            ("upgrade: WebSocket", 0),
            ("Upgrade: h2c", 1),
            ("Connection: Upgrade", 2),
            ("connection: keep-alive, upgrade", 2),
            ("Connection: close", 3),
            ("Sec-WebSocket-Accept: s3pPLMBiTxaQ9kYGzzhZRbK+xOo=", 4),
            ("sec-websocket-accept: nope", 5),
            ("Sec-WebSocket-Extensions: x", 6),
            ("Sec-WebSocket-Protocol: x", 6),
            ("Server: fixture", 7),
            ("X-Anything: 1", 7),
        ];
        let mut lines = Vec::new();
        let (mut upgrades, mut bad_upgrade, mut connection) = (0, false, false);
        let (mut accepts, mut bad_accept, mut negotiated) = (0, false, false);
        for _ in 0..rng.range(0, 8) {
            let (line, kind) = pool[rng.below(pool.len())];
            lines.push(line.to_owned());
            match kind {
                0 => upgrades += 1,
                1 => {
                    upgrades += 1;
                    bad_upgrade = true;
                }
                2 => connection = true,
                4 => accepts += 1,
                5 => bad_accept = true,
                6 => negotiated = true,
                _ => {}
            }
        }
        let model = status_line.starts_with("HTTP/1.1 101")
            && upgrades > 0
            && !bad_upgrade
            && connection
            && accepts == 1
            && !bad_accept
            && !negotiated;
        let outcome = parsed(status_line, &lines);
        match outcome {
            Ok(Some(_)) => assert!(model, "accepted {status_line} {lines:?}"),
            Err(SocketFailure::Status(_)) => assert!(!status_line.contains(" 101")),
            Err(SocketFailure::Network(Failure::Protocol)) => {
                assert!(!model, "refused {status_line} {lines:?}")
            }
            other => panic!("{status_line} {lines:?}: {other:?}"),
        }
    });
}

// ----- The upgrade request ---------------------------------------------------

#[test]
fn targets_that_could_end_the_request_line_or_start_a_header_are_never_valid() {
    for target in [
        "",
        "x",
        "v1/realtime",
        "/a b",
        "/a\tb",
        "/a\r\nHost: evil",
        "/a\nb",
        "/a\rb",
        "/\0",
        "/\u{7f}",
        "/é",
        "/\u{85}",
        "/\u{2028}",
        "?a b",
        "?a=b\r\n\r\nGET / HTTP/1.1",
    ] {
        assert!(!valid_target(target), "{target:?}");
    }
    assert!(!valid_target(&format!("/{}", "a".repeat(MAX_TARGET))));
    assert!(valid_target(&format!("/{}", "a".repeat(MAX_TARGET - 1))));
    for target in ["/", "?model=m", "/v1?model=m&x=%0d%0a", "?"] {
        assert!(valid_target(target), "{target:?}");
    }
    let mut valid = 0usize;
    let ran = cases("targets", 3000, |rng| {
        let alphabet: [&str; 22] = [
            "a", "Z", "0", "/", "?", "&", "=", "%", "%0d%0a", "\r", "\n", " ", "\t", "\0",
            "\u{7f}", "é", "\u{2028}", "#", "\\", ":", "@", "\"",
        ];
        let mut target = String::from(rng.pick(&["/", "?", "x", ""]));
        for _ in 0..rng.range(0, 12) {
            target.push_str(alphabet[rng.below(alphabet.len())]);
        }
        if valid_target(&target) {
            valid += 1;
            assert!(target.bytes().all(|b| b.is_ascii_graphic()), "{target:?}");
            assert!(target.starts_with(['/', '?']));
        }
    });
    eprintln!("targets: {valid} of {ran} generated targets were valid");
    assert!(valid * 50 >= ran && valid < ran, "{valid} of {ran}");
}

/// Whatever the person's URL, the target and the key are, the request is one
/// well-formed GET with exactly the headers the client means to send.
#[test]
fn the_upgrade_request_is_always_one_request_with_exactly_its_own_headers() {
    let mut exercised = 0usize;
    let ran = cases("upgrade requests", 4000, |rng| {
        // Mostly sound pieces, with hostile ones mixed in now and then.
        let hostile: [&str; 14] = [
            "%0d%0a", "%0D", "\r\n", " ", "\t", "@", "#", "?", "\\", "é", "\0", "..", "//", "%20",
        ];
        let host = rng.pick(&[
            "voice.example",
            "VOICE.Example",
            "voice.example.",
            "a.b.example",
            "xn--bcher-kva.example",
            "api-1.example.co",
            "[2001:db8::1]",
            "203.0.113.9",
        ]);
        let port = rng.pick(&["", "", ":443", ":8443", ":65535", ":0", ":99999"]);
        let mut path = String::new();
        for _ in 0..rng.range(0, 4) {
            path.push('/');
            path.push_str(rng.pick(&["v1", "realtime", "a-b", "~x", "_y", "A.b", "."]));
            if rng.chance(8) {
                path.push_str(hostile[rng.below(hostile.len())]);
            }
        }
        let scheme = if rng.chance(12) { "http" } else { "https" };
        let host = if rng.chance(10) {
            format!("{host}{}", hostile[rng.below(hostile.len())])
        } else {
            host.to_owned()
        };
        let url = format!("{scheme}://{host}{port}{path}");
        let Ok(endpoint) = Endpoint::parse(&url) else {
            return;
        };
        let mut target = String::from(rng.pick(&["/", "?", "/realtime?model=", "?model=m&x="]));
        for _ in 0..rng.below(6) {
            if rng.chance(6) {
                target.push_str(hostile[rng.below(hostile.len())]);
            } else {
                target.push_str(rng.pick(&["a", "Z", "9", "-", "_", "=", "&", "%41", "/", "."]));
            }
        }
        if !valid_target(&target) {
            return;
        }
        let mut raw = String::new();
        for _ in 0..rng.range(1, 24) {
            raw.push(if rng.chance(40) {
                char::from(rng.below(256) as u8)
            } else {
                char::from(b'!' + rng.below(94) as u8)
            });
        }
        let Some(secret) = Secret::new(Zeroizing::new(raw)) else {
            return;
        };
        let destination = Destination::new(
            CLOUD_VOICE_DESTINATION,
            endpoint.clone(),
            agent_core::capability::Locality::ThirdParty,
        );
        let Ok(destination) = destination else { return };
        exercised += 1;
        let path = request_path(&destination, &target);
        let head = encode_upgrade(&endpoint.authority(), &path, KEY, &secret);

        let mut headers = [httparse::EMPTY_HEADER; 16];
        let mut request = httparse::Request::new(&mut headers);
        let consumed = match request.parse(&head) {
            Ok(httparse::Status::Complete(consumed)) => consumed,
            other => panic!("{url} {target:?}: {other:?}"),
        };
        assert_eq!(
            consumed,
            head.len(),
            "{url} {target:?}: bytes after the head"
        );
        assert_eq!(request.method, Some("GET"));
        assert_eq!(request.path, Some(path.as_str()));
        assert_eq!(request.version, Some(1));
        let names: Vec<&str> = request.headers.iter().map(|header| header.name).collect();
        assert_eq!(
            names,
            [
                "Host",
                "User-Agent",
                "Upgrade",
                "Connection",
                "Sec-WebSocket-Version",
                "Sec-WebSocket-Key",
                "Authorization"
            ],
            "{url} {target:?}"
        );
        assert_eq!(request.headers[0].value, endpoint.authority().as_bytes());
        let bearer = format!("Bearer {}", secret.expose());
        assert_eq!(request.headers[6].value, bearer.as_bytes());
        assert!(head.windows(4).filter(|w| w == b"\r\n\r\n").count() == 1);
        // Every byte before the credential is the client's own text.
        assert!(
            !head.iter().any(|&b| b == 0 || b > 0x7e),
            "{url} {target:?}"
        );
    });
    // The generator must reach the assertions often enough to mean something.
    eprintln!("upgrade requests: {exercised} of {ran} cases reached the checks");
    assert!(
        exercised * 50 >= ran,
        "only {exercised} of {ran} cases were usable"
    );
}

#[test]
fn the_rng_is_repeatable() {
    let first: Vec<usize> = (0..4).map(|_| Rng(7).below(1000)).collect();
    assert!(first.windows(2).all(|pair| pair[0] == pair[1]));
}
