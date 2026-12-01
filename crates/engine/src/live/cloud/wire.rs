//! **Unverified against the live provider.** The mapping between this
//! application's events and OpenAI-style realtime messages, written from
//! documentation without any connection to a provider. Event names, fields and
//! the session settings may need correction. No other file knows them.
//!
//! Server messages are untrusted: each is bounded, unknown types are reported
//! as [`ServerEvent::Unknown`], and nothing here can panic on them.

use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde_json::Value;
use zeroize::Zeroizing;

use super::protocol::{
    ClientEvent, MAX_AUDIO, MAX_ID, MAX_TEXT, ServerError, ServerEvent, WireError,
};

const CONFIGURE: &str = r#"{"type":"session.update","session":{"modalities":["audio","text"],"input_audio_format":"pcm16","output_audio_format":"pcm16","turn_detection":{"type":"server_vad"}}}"#;
const APPEND_HEAD: &str = r#"{"type":"input_audio_buffer.append","audio":""#;
const APPEND_TAIL: &str = r#""}"#;
const CLEAR: &str = r#"{"type":"input_audio_buffer.clear"}"#;
const CANCEL: &str = r#"{"type":"response.cancel"}"#;

/// What is appended to the person's URL. The model identifier was already
/// restricted to characters that need no escaping in a query.
pub(super) fn target(model: &str) -> String {
    format!("?model={model}")
}

pub(super) fn encode(event: &ClientEvent<'_>) -> Zeroizing<String> {
    Zeroizing::new(match event {
        ClientEvent::Configure => CONFIGURE.to_owned(),
        ClientEvent::AppendAudio(samples) => {
            let mut bytes = Zeroizing::new(Vec::with_capacity(samples.len() * 2));
            for sample in samples.iter() {
                bytes.extend_from_slice(&sample.to_le_bytes());
            }
            // Reserved in full so the audio is never copied by a reallocation.
            let mut message = String::with_capacity(
                APPEND_HEAD.len() + bytes.len().div_ceil(3) * 4 + APPEND_TAIL.len(),
            );
            message.push_str(APPEND_HEAD);
            STANDARD.encode_string(&bytes[..], &mut message);
            message.push_str(APPEND_TAIL);
            message
        }
        ClientEvent::ClearAudio => CLEAR.to_owned(),
        ClientEvent::CancelResponse => CANCEL.to_owned(),
    })
}

fn text<'a>(value: &'a Value, name: &str) -> Result<&'a str, WireError> {
    value
        .get(name)
        .and_then(Value::as_str)
        .ok_or(WireError::Malformed)
}

/// An identifier that may be absent, and is bounded when present.
fn identifier(value: Option<&Value>) -> Result<Option<String>, WireError> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(id)) if !id.is_empty() && id.len() <= MAX_ID => Ok(Some(id.clone())),
        Some(_) => Err(WireError::Malformed),
    }
}

fn audio(encoded: &str) -> Result<Zeroizing<Vec<i16>>, WireError> {
    if encoded.len() > MAX_AUDIO.div_ceil(3) * 4 {
        return Err(WireError::Oversized);
    }
    let bytes = Zeroizing::new(STANDARD.decode(encoded).map_err(|_| WireError::Malformed)?);
    if bytes.len() > MAX_AUDIO {
        return Err(WireError::Oversized);
    }
    let (samples, rest) = bytes.as_chunks::<2>();
    if !rest.is_empty() {
        return Err(WireError::Malformed);
    }
    Ok(Zeroizing::new(
        samples
            .iter()
            .map(|&pair| i16::from_le_bytes(pair))
            .collect(),
    ))
}

fn error(value: &Value) -> Result<ServerError, WireError> {
    let error = value
        .get("error")
        .filter(|error| error.is_object())
        .ok_or(WireError::Malformed)?;
    let field = |name| error.get(name).and_then(Value::as_str).unwrap_or_default();
    let (code, kind) = (field("code"), field("type"));
    Ok(
        if code == "rate_limit_exceeded" || kind == "rate_limit_error" {
            ServerError::RateLimited
        } else if code == "invalid_api_key" || kind == "authentication_error" {
            ServerError::Authentication
        } else if code == "response_cancel_not_active" {
            ServerError::NothingToCancel
        } else {
            ServerError::Other
        },
    )
}

pub(super) fn decode(message: &str) -> Result<ServerEvent, WireError> {
    // The parser bounds nesting; the socket bounds the length.
    let value: Value = serde_json::from_str(message).map_err(|_| WireError::Malformed)?;
    let response_id = || identifier(value.get("response_id"));
    let own_id = || {
        identifier(
            value
                .get("response")
                .and_then(|response| response.get("id")),
        )
    };
    Ok(match text(&value, "type")? {
        "session.created" => ServerEvent::SessionCreated,
        "input_audio_buffer.committed" => ServerEvent::InputCommitted,
        "response.created" => ServerEvent::ResponseStarted { id: own_id()? },
        "response.done" => ServerEvent::ResponseDone { id: own_id()? },
        "response.audio.delta" | "response.output_audio.delta" => ServerEvent::AudioDelta {
            id: response_id()?,
            samples: audio(text(&value, "delta")?)?,
        },
        "response.audio_transcript.delta"
        | "response.output_audio_transcript.delta"
        | "response.text.delta"
        | "response.output_text.delta" => {
            let delta = text(&value, "delta")?;
            if delta.len() > MAX_TEXT {
                return Err(WireError::Oversized);
            }
            ServerEvent::TextDelta {
                id: response_id()?,
                text: Zeroizing::new(delta.to_owned()),
            }
        }
        "error" => ServerEvent::Error(error(&value)?),
        _ => ServerEvent::Unknown,
    })
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;
    use crate::live::cloud::protocol::{MAX_AUDIO, MAX_TEXT, ServerError};

    fn sent(event: ClientEvent<'_>) -> Value {
        serde_json::from_str(&encode(&event)).unwrap()
    }

    fn read(message: Value) -> Result<ServerEvent, WireError> {
        decode(&message.to_string())
    }

    #[test]
    fn client_events_have_the_documented_shapes() {
        assert_eq!(target("some-model:v1"), "?model=some-model:v1");
        assert_eq!(
            sent(ClientEvent::Configure),
            json!({"type": "session.update", "session": {
                "modalities": ["audio", "text"],
                "input_audio_format": "pcm16",
                "output_audio_format": "pcm16",
                "turn_detection": {"type": "server_vad"},
            }})
        );
        // Little endian samples 1, -2 and 256.
        assert_eq!(
            sent(ClientEvent::AppendAudio(&[1, -2, 256])),
            json!({"type": "input_audio_buffer.append", "audio": "AQD+/wAB"})
        );
        assert_eq!(
            sent(ClientEvent::ClearAudio),
            json!({"type": "input_audio_buffer.clear"})
        );
        assert_eq!(
            sent(ClientEvent::CancelResponse),
            json!({"type": "response.cancel"})
        );
    }

    #[test]
    fn server_events_become_typed_events() {
        assert!(matches!(
            read(json!({"type": "session.created", "session": {"anything": 1}})),
            Ok(ServerEvent::SessionCreated)
        ));
        assert!(matches!(
            read(json!({"type": "input_audio_buffer.committed", "item_id": "i"})),
            Ok(ServerEvent::InputCommitted)
        ));
        assert!(matches!(
            read(json!({"type": "response.created", "response": {"id": "r1"}})),
            Ok(ServerEvent::ResponseStarted { id: Some(id) }) if id == "r1"
        ));
        assert!(matches!(
            read(json!({"type": "response.done"})),
            Ok(ServerEvent::ResponseDone { id: None })
        ));
        for name in ["response.audio.delta", "response.output_audio.delta"] {
            assert!(matches!(
                read(json!({"type": name, "response_id": "r1", "delta": "AQD+/wAB"})),
                Ok(ServerEvent::AudioDelta { id: Some(id), samples })
                    if id == "r1" && samples[..] == [1, -2, 256]
            ));
        }
        for name in [
            "response.audio_transcript.delta",
            "response.output_audio_transcript.delta",
            "response.text.delta",
            "response.output_text.delta",
        ] {
            assert!(matches!(
                read(json!({"type": name, "delta": "hé"})),
                Ok(ServerEvent::TextDelta { id: None, text }) if text.as_str() == "hé"
            ));
        }
        for unknown in [
            "rate_limits.updated",
            "response.audio.done",
            "",
            "session.update",
        ] {
            assert!(matches!(
                read(json!({"type": unknown, "delta": 7})),
                Ok(ServerEvent::Unknown)
            ));
        }
    }

    #[test]
    fn errors_keep_only_their_meaning() {
        for (error, expected) in [
            (
                json!({"code": "rate_limit_exceeded"}),
                ServerError::RateLimited,
            ),
            (
                json!({"type": "rate_limit_error"}),
                ServerError::RateLimited,
            ),
            (
                json!({"code": "invalid_api_key"}),
                ServerError::Authentication,
            ),
            (
                json!({"type": "authentication_error"}),
                ServerError::Authentication,
            ),
            (
                json!({"code": "response_cancel_not_active"}),
                ServerError::NothingToCancel,
            ),
            (
                json!({"type": "server_error", "message": "secret words"}),
                ServerError::Other,
            ),
            (json!({}), ServerError::Other),
        ] {
            let event = read(json!({"type": "error", "error": error})).unwrap();
            assert!(!format!("{event:?}").contains("secret"));
            assert!(matches!(event, ServerEvent::Error(kind) if kind == expected));
        }
    }

    #[test]
    fn malformed_and_oversized_messages_are_refused() {
        let deep = "[".repeat(100_000);
        for message in [
            "",
            "not json",
            "[]",
            "7",
            "{}",
            r#"{"type":7}"#,
            r#"{"type":"error"}"#,
            r#"{"type":"error","error":"text"}"#,
            r#"{"type":"response.audio.delta"}"#,
            r#"{"type":"response.audio.delta","delta":7}"#,
            r#"{"type":"response.audio.delta","delta":"***"}"#,
            // Three bytes are not whole samples.
            r#"{"type":"response.audio.delta","delta":"AAAA"}"#,
            r#"{"type":"response.text.delta"}"#,
            r#"{"type":"response.text.delta","delta":"a","response_id":7}"#,
            r#"{"type":"response.created","response":{"id":[]}}"#,
            r#"{"type":"response.text.delta","delta":"unterminated}"#,
            deep.as_str(),
        ] {
            assert!(
                matches!(decode(message), Err(WireError::Malformed)),
                "{message:.80}"
            );
        }
        let long_id = "i".repeat(129);
        assert!(matches!(
            read(json!({"type": "response.done", "response": {"id": long_id}})),
            Err(WireError::Malformed)
        ));
        assert!(matches!(
            read(json!({"type": "response.text.delta", "delta": "a".repeat(MAX_TEXT)})),
            Ok(ServerEvent::TextDelta { .. })
        ));
        assert!(matches!(
            read(json!({"type": "response.text.delta", "delta": "a".repeat(MAX_TEXT + 1)})),
            Err(WireError::Oversized)
        ));
        // Four base64 characters are three bytes.
        let audio = "A".repeat((MAX_AUDIO / 3 + 2) * 4);
        assert!(matches!(
            read(json!({"type": "response.audio.delta", "delta": audio})),
            Err(WireError::Oversized)
        ));
    }
}
