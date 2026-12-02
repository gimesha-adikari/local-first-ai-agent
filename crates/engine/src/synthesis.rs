//! Policy, resource admission, and truthful receipts for local speech jobs.

use std::{borrow::Cow, fs::File, time::Instant};

use agent_core::{
    capability::{
        Invocation, Languages, Locality, Offer, Resources, Retention, SYNTHESIZE, TEXT, Usage,
    },
    chat::{ConversationId, MessageId, assistant_answer},
    classification::{Classified, Labels, MODEL_OUTPUT, SYSTEM_TEXT, TRANSLATION},
    inference::{Cancellation, ErrorCode, InferenceError, Result},
    intelligence::{ContextSource, ProviderRecord, Receipt, SessionState, SourceKind, UsageBasis},
    synthesis::{
        ENGLISH_DIGITS, KOKORO_PCM, MAX_SEGMENT_CHARS, MAX_SPOKEN_CHARS, RateRange, SpeechSegment,
        SynthesisInput, SynthesisOffer, Synthesizer, Voice,
    },
    vision::ScreenText,
};
use pulldown_cmark::{Event, Options, Parser, Tag, TagEnd};
use zeroize::Zeroizing;

use crate::{
    Engine, OperationGuard, database,
    policy::{Operation, Permission, Session},
    voice_reply,
};

pub const KOKORO_THREADS: u32 = 4;
pub const KOKORO_VOICES: &[(Voice, i32)] = &[
    (
        Voice {
            id: "af_maple",
            name: "Maple",
            language: "en",
        },
        0,
    ),
    (
        Voice {
            id: "af_sol",
            name: "Sol",
            language: "en",
        },
        1,
    ),
];

pub fn kokoro_offer() -> SynthesisOffer {
    const VOICES: &[Voice] = &[KOKORO_VOICES[0].0, KOKORO_VOICES[1].0];
    SynthesisOffer {
        offer: Offer {
            capability: SYNTHESIZE,
            provider: Cow::Borrowed("local.kokoro/1"),
            locality: Locality::OnDevice,
            input_modalities: &[TEXT],
            output_modalities: &["audio"],
            input_languages: Languages::Listed(&["en"]),
            output_languages: Languages::Listed(&["en"]),
            streaming: false,
            structured_output: false,
            resources: Resources {
                cpu_threads: Some(KOKORO_THREADS),
                weight_bytes: Some(114_203_914),
                context: Some(Usage {
                    unit: "input_characters",
                    amount: MAX_SEGMENT_CHARS as u64,
                }),
            },
            usage_units: &["input_characters", "audio_milliseconds"],
            unit_prices: Vec::new(),
            provider_retention: Retention::None,
        },
        voices: VOICES,
        rate: Some(RateRange {
            min: 0.75,
            max: 1.5,
        }),
        output: KOKORO_PCM,
        minimum_free_bytes: 768 * 1024 * 1024,
    }
}

pub struct SpokenText {
    pub text: Classified<Zeroizing<String>>,
    pub source: ContextSource,
}

pub struct SynthesisModel {
    pub archive: File,
    _lease: OperationGuard,
}

pub struct LocalSynthesis<'a> {
    engine: &'a Engine,
    session: Session,
    source: ContextSource,
    receipt: Receipt,
    started: Instant,
    characters: u64,
    audio_ms: u64,
}

impl Engine {
    pub fn spoken_chat_answer(
        &self,
        conversation: ConversationId,
        message: MessageId,
    ) -> Result<SpokenText> {
        let (content, labels) =
            database(&self.database)?.completed_chat_answer(conversation, message)?;
        let content = Zeroizing::new(content);
        let text = render(assistant_answer(&content))?;
        Ok(SpokenText {
            text: Classified::derived(text, [&labels], MODEL_OUTPUT),
            source: ContextSource {
                kind: SourceKind::AssistantPrefix,
                record: Some(message),
                labels,
            },
        })
    }

    /// Render one sentence whose labels came from the fitted Chat context.
    pub fn spoken_voice_sentence(
        &self,
        sentence: &str,
        message: MessageId,
        labels: &Labels,
    ) -> Result<SpokenText> {
        Ok(SpokenText {
            text: Classified::derived(render(sentence)?, [labels], MODEL_OUTPUT),
            source: ContextSource {
                kind: SourceKind::AssistantPrefix,
                record: Some(message),
                labels: labels.clone(),
            },
        })
    }

    /// Render the screen model's answer to a spoken question. One that reached
    /// its token limit is spoken through its last complete sentence, as a
    /// capped voice reply is. Nothing of it is saved, so it names no record.
    pub fn spoken_screen_answer(&self, answer: &ScreenText, cut: bool) -> Result<SpokenText> {
        let said = answer.value().as_str();
        let end = if cut {
            voice_reply::spoken_prefix(said)
        } else {
            said.len()
        };
        let labels = answer.labels();
        Ok(SpokenText {
            text: Classified::derived(render(&said[..end])?, [labels], MODEL_OUTPUT),
            source: ContextSource {
                kind: SourceKind::AssistantPrefix,
                record: None,
                labels: labels.clone(),
            },
        })
    }

    pub fn spoken_translation(&self, text: &str, labels: &Labels) -> Result<SpokenText> {
        let text = clean_for_speech(text)?;
        Ok(SpokenText {
            text: Classified::derived(text, [labels], TRANSLATION),
            source: ContextSource {
                kind: SourceKind::Transcript,
                record: None,
                labels: labels.clone(),
            },
        })
    }

    pub fn speech_preview(&self) -> SpokenText {
        let text = "Hello. This is a preview of how this voice reads a response aloud.";
        let text = Classified::from_source(Zeroizing::new(text.into()), SYSTEM_TEXT);
        let source = ContextSource {
            kind: SourceKind::ManualText,
            record: None,
            labels: text.labels().clone(),
        };
        SpokenText { text, source }
    }

    pub fn open_synthesis_model(&self, cancel: &Cancellation) -> Result<SynthesisModel> {
        let lease = self.reserve()?;
        Ok(SynthesisModel {
            archive: self.verified_synthesis_archive(cancel)?,
            _lease: lease,
        })
    }

    pub(crate) fn verified_synthesis_archive(&self, cancel: &Cancellation) -> Result<File> {
        if self
            .platform
            .available_memory()
            .is_some_and(|bytes| bytes < kokoro_offer().minimum_free_bytes)
        {
            return Err(InferenceError::new(
                ErrorCode::MemoryLimit,
                "Read aloud needs more free memory.",
            ));
        }
        self.open_synthesis_archive(cancel)
    }

    pub fn local_synthesis(
        &self,
        source: ContextSource,
        cancel: Cancellation,
    ) -> LocalSynthesis<'_> {
        LocalSynthesis {
            engine: self,
            session: Session::new(cancel),
            source,
            started: Instant::now(),
            characters: 0,
            audio_ms: 0,
            receipt: Receipt {
                version: 1,
                capability: SYNTHESIZE,
                state: SessionState::Failed,
                elapsed_ms: 0,
                provider: None,
                local_authorization: None,
                used: Vec::new(),
                withheld: Vec::new(),
                output_labels: Labels::default(),
                application_retention: Retention::Session,
                external: Vec::new(),
                usage: Vec::new(),
                usage_basis: Some(UsageBasis::None),
            },
        }
    }
}

impl LocalSynthesis<'_> {
    pub fn segment(
        &mut self,
        provider: &mut dyn Synthesizer,
        input: SynthesisInput,
    ) -> Result<SpeechSegment> {
        let offer = provider.offer();
        if offer.offer.locality != Locality::OnDevice
            || offer.offer.capability != SYNTHESIZE
            || offer.offer.provider_retention != Retention::None
            || !self
                .source
                .labels
                .ids()
                .all(|id| input.text.labels().ids().any(|other| other == id))
        {
            return Err(InferenceError::new(
                ErrorCode::PolicyDenied,
                "This speech provider or source is outside the local session.",
            ));
        }
        offer.validate(&input)?;
        let operation = Operation::local(
            &self.session,
            SYNTHESIZE,
            "speech-synthesis",
            input.text.labels().clone(),
            Retention::Session,
        );
        let rule = self
            .engine
            .policy
            .authorize_local(Permission::Process, &operation)
            .map_err(|_| {
                InferenceError::new(
                    if self.session.is_closed() {
                        ErrorCode::Cancelled
                    } else {
                        ErrorCode::PolicyDenied
                    },
                    "Local speech processing is unavailable for this request.",
                )
            })?;
        let labels = input.text.labels().clone();
        let characters = input.text.value().chars().count() as u64;
        let format = offer.output;
        self.receipt.local_authorization = Some(rule);
        self.receipt.provider = Some(ProviderRecord {
            id: offer.offer.provider.clone(),
            locality: offer.offer.locality,
            retention: offer.offer.provider_retention,
        });
        if self.receipt.used.is_empty() {
            self.receipt.used.push(self.source.clone());
        }
        let audio =
            provider.synthesize(Invocation::new(input, self.session.cancellation().clone()))?;
        if self.session.is_closed() {
            return Err(InferenceError::new(
                ErrorCode::Cancelled,
                "Speech synthesis was stopped.",
            ));
        }
        let segment = audio.classify(format, &labels)?;
        self.characters += characters;
        self.audio_ms +=
            (segment.pcm.samples.len() as u64 * 1_000).div_ceil(format.sample_rate as u64);
        self.receipt.output_labels.inherit(&segment.labels);
        Ok(segment)
    }

    pub fn finish(mut self, state: SessionState) -> Receipt {
        self.session.close();
        self.receipt.state = state;
        self.receipt.elapsed_ms =
            self.started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64;
        if self.characters > 0 {
            self.receipt.usage = vec![
                Usage {
                    unit: "input_characters",
                    amount: self.characters,
                },
                Usage {
                    unit: "audio_milliseconds",
                    amount: self.audio_ms,
                },
            ];
            self.receipt.usage_basis = Some(UsageBasis::Measured);
        }
        self.receipt
    }
}

pub fn speech_input(
    text: &str,
    source: &SpokenText,
    language: &str,
    voice: &str,
    rate: f32,
) -> SynthesisInput {
    SynthesisInput {
        text: Classified::derived(
            Zeroizing::new(text.into()),
            [source.text.labels()],
            MODEL_OUTPUT,
        ),
        language: language.into(),
        voice: voice.into(),
        rate,
    }
}

pub fn segments(mut text: &str) -> impl Iterator<Item = &str> {
    std::iter::from_fn(move || {
        let (segment, consumed) = ready_sentence(text, true)?;
        text = &text[consumed..];
        Some(segment)
    })
}

/// Return a bounded sentence and its consumed byte count. While streaming,
/// hold an incomplete tail until the next delta or end of generation.
pub fn ready_sentence(text: &str, finished: bool) -> Option<(&str, usize)> {
    let trimmed = text.trim_start();
    if trimmed.is_empty() {
        return None;
    }
    let leading = text.len() - trimmed.len();
    let mut boundary = None;
    for (index, (byte, ch)) in trimmed.char_indices().enumerate() {
        if index == MAX_SEGMENT_CHARS {
            let end = boundary.unwrap_or(byte);
            return Some((trimmed[..end].trim_end(), leading + end));
        }
        let end = byte + ch.len_utf8();
        if matches!(ch, '。' | '！' | '？' | '\n')
            || (matches!(ch, '.' | '!' | '?') && trimmed[end..].starts_with(char::is_whitespace))
        {
            return Some((trimmed[..end].trim_end(), leading + end));
        }
        if ch.is_whitespace() && index > MAX_SEGMENT_CHARS / 2 {
            boundary = Some(end);
        }
    }
    finished.then(|| (trimmed.trim_end(), text.len()))
}

fn render(markdown: &str) -> Result<Zeroizing<String>> {
    if markdown.len() > MAX_SPOKEN_CHARS * 4 {
        return Err(InferenceError::new(
            ErrorCode::ContextLimit,
            "This response is too long to read aloud.",
        ));
    }
    let mut result = Zeroizing::new(String::new());
    let mut in_code = false;
    for event in Parser::new_ext(
        markdown,
        Options::ENABLE_TABLES | Options::ENABLE_GFM | Options::ENABLE_STRIKETHROUGH,
    ) {
        match event {
            Event::Start(Tag::CodeBlock(_)) => {
                in_code = true;
                result.push_str("\nCode block. See the response for the code.\n");
            }
            Event::End(TagEnd::CodeBlock) => in_code = false,
            Event::Start(Tag::Table(_)) => result.push_str("\nTable.\n"),
            Event::End(TagEnd::TableCell) => result.push_str(", "),
            Event::End(
                TagEnd::Paragraph
                | TagEnd::TableHead
                | TagEnd::TableRow
                | TagEnd::Heading(_)
                | TagEnd::Item
                | TagEnd::Table,
            ) => result.push('\n'),
            Event::Text(text) if !in_code => result.push_str(&text),
            Event::Code(text) => result.push_str(&text),
            Event::SoftBreak => result.push(' '),
            Event::HardBreak => result.push('\n'),
            _ => {}
        }
    }
    clean_for_speech(&result)
}

fn clean_for_speech(text: &str) -> Result<Zeroizing<String>> {
    if text.len() > MAX_SPOKEN_CHARS * 4 {
        return Err(InferenceError::new(
            ErrorCode::ContextLimit,
            "This text is too long to read aloud.",
        ));
    }
    let mut cleaned = Zeroizing::new(String::with_capacity(text.len()));
    for line in text.lines() {
        let without_citations = Zeroizing::new(omit_citations(line));
        for word in without_citations.split_whitespace() {
            if word.contains("https://") || word.contains("http://") || word.starts_with("www.") {
                // CommonMark has already kept descriptive link labels.
                if let Some((prefix, _)) = word.split_once("http") {
                    cleaned.push_str(prefix);
                }
                cleaned.push_str("link");
                if let Some(punctuation) =
                    word.chars().last().filter(|ch| ".!?。！？".contains(*ch))
                {
                    cleaned.push(punctuation);
                }
            } else if !speak_digits(&mut cleaned, word) {
                cleaned.push_str(word);
            }
            cleaned.push(' ');
        }
        if !cleaned.ends_with('\n') {
            cleaned.push('\n');
        }
    }
    if cleaned.trim().is_empty() || cleaned.contains('\0') {
        return Err(InferenceError::new(
            ErrorCode::InvalidConfig,
            "This response has no readable speech.",
        ));
    }
    if cleaned.chars().count() > MAX_SPOKEN_CHARS {
        return Err(InferenceError::new(
            ErrorCode::ContextLimit,
            "This response is too long to read aloud.",
        ));
    }
    Ok(cleaned)
}

// The lexicon's English words are available for digits, but decimal strings
// have no entries. Preserve each digit, the point, sign and percent instead
// of letting the runtime omit the numeral.
fn speak_digits(output: &mut String, word: &str) -> bool {
    let literal = word.trim_end_matches(['.', ',', ';', ':', '!', '?']);
    let trailing = &word[literal.len()..];
    let (literal, sign) = match literal.as_bytes().first() {
        Some(b'-') => (&literal[1..], "minus "),
        Some(b'+') => (&literal[1..], "plus "),
        _ => (literal, ""),
    };
    let (number, percent) = literal
        .strip_suffix('%')
        .map_or((literal, false), |bare| (bare, true));
    let (whole, fraction) = number
        .split_once('.')
        .map_or((number, None), |(left, right)| (left, Some(right)));
    let digits = |text: &str| !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit());
    if !digits(whole) || fraction.is_some_and(|text| !digits(text)) {
        return false;
    }
    output.push_str(sign);
    for digit in whole.bytes() {
        output.push_str(ENGLISH_DIGITS[(digit - b'0') as usize]);
        output.push(' ');
    }
    if let Some(fraction) = fraction {
        output.push_str("point ");
        for digit in fraction.bytes() {
            output.push_str(ENGLISH_DIGITS[(digit - b'0') as usize]);
            output.push(' ');
        }
    }
    if percent {
        output.push_str("percent ");
    }
    output.pop();
    output.push_str(trailing);
    true
}

fn omit_citations(mut text: &str) -> String {
    let mut result = String::with_capacity(text.len());
    while let Some((before, after)) = text.split_once('[') {
        result.push_str(before);
        if let Some((ids, rest)) = after.split_once(']')
            && ids.split([',', ';']).all(|id| {
                id.trim().strip_prefix('S').is_some_and(|number| {
                    (1..=2).contains(&number.len()) && number.bytes().all(|b| b.is_ascii_digit())
                })
            })
        {
            text = rest;
        } else {
            result.push('[');
            text = after;
        }
    }
    result.push_str(text);
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    struct FixtureProvider(SynthesisOffer);

    impl Synthesizer for FixtureProvider {
        fn offer(&self) -> &SynthesisOffer {
            &self.0
        }

        fn synthesize(
            &mut self,
            _: Invocation<agent_core::synthesis::Synthesize>,
        ) -> Result<agent_core::synthesis::Pcm> {
            Ok(agent_core::synthesis::Pcm {
                samples: Zeroizing::new(vec![1; 24_000]),
                format: KOKORO_PCM,
            })
        }
    }

    #[test]
    fn receipt_preserves_classification_and_local_usage_and_denies_remote() {
        use agent_core::classification::{HISTORY, MEMORY, SYNTHESIZED_AUDIO};

        let engine = crate::tests::harness().engine;
        let mut labels = Labels::from_source(HISTORY);
        labels.insert(MEMORY);
        let text = SpokenText {
            text: Classified::derived(
                Zeroizing::new("A saved answer.".into()),
                [&labels],
                MODEL_OUTPUT,
            ),
            source: ContextSource {
                kind: SourceKind::AssistantPrefix,
                labels,
                record: Some(18),
            },
        };
        let mut session = engine.local_synthesis(text.source.clone(), Cancellation::default());
        let mut provider = FixtureProvider(kokoro_offer());
        let input = || speech_input(text.text.value(), &text, "en", "af_maple", 1.0);
        provider.0.offer.locality = Locality::ThirdParty;
        assert!(
            matches!(session.segment(&mut provider, input()), Err(error) if error.code == ErrorCode::PolicyDenied)
        );
        provider.0.offer.locality = Locality::OnDevice;
        let audio = session.segment(&mut provider, input()).unwrap();
        let receipt = session.finish(SessionState::Completed);
        for class in [HISTORY, MEMORY, MODEL_OUTPUT, SYNTHESIZED_AUDIO] {
            assert!(audio.labels.contains(class));
            assert!(receipt.output_labels.contains(class));
        }
        assert_eq!(receipt.used, [text.source]);
        assert!(receipt.external.is_empty());
        assert_eq!(receipt.application_retention, Retention::Session);
        assert_eq!(receipt.provider.unwrap().retention, Retention::None);
        assert_eq!(
            receipt.usage,
            [
                Usage {
                    unit: "input_characters",
                    amount: 15
                },
                Usage {
                    unit: "audio_milliseconds",
                    amount: 1_000
                },
            ]
        );
    }

    #[test]
    fn a_screen_answer_is_spoken_whole_unless_it_was_cut() {
        use agent_core::classification::{SCREEN_TEXT, SYNTHESIZED_AUDIO};

        let engine = crate::tests::harness().engine;
        let mut labels = Labels::from_source(SCREEN_TEXT);
        labels.insert(MODEL_OUTPUT);
        let answer =
            |text: &str| Classified::derived(Zeroizing::new(text.into()), [&labels], MODEL_OUTPUT);
        let said = |text: &str, cut| {
            engine
                .spoken_screen_answer(&answer(text), cut)
                .unwrap()
                .text
                .value()
                .trim()
                .to_owned()
        };
        assert_eq!(
            said("**Port** is open. It sits on the", true),
            "Port is open."
        );
        assert_eq!(
            said("Port is open. It sits on the", false),
            "Port is open. It sits on the"
        );
        assert_eq!(said("The open port on", true), "The open port on");

        let spoken = engine
            .spoken_screen_answer(&answer("Port is open."), false)
            .unwrap();
        assert_eq!(spoken.source.kind, SourceKind::AssistantPrefix);
        assert_eq!(spoken.source.record, None, "no saved message");
        let mut session = engine.local_synthesis(spoken.source.clone(), Cancellation::default());
        let input = speech_input(spoken.text.value(), &spoken, "en", "af_maple", 1.0);
        session
            .segment(&mut FixtureProvider(kokoro_offer()), input)
            .unwrap();
        let receipt = session.finish(SessionState::Completed);
        for class in [SCREEN_TEXT, MODEL_OUTPUT, SYNTHESIZED_AUDIO] {
            assert!(receipt.output_labels.contains(class));
        }
        assert_eq!(receipt.application_retention, Retention::Session);
        assert!(receipt.external.is_empty());
    }

    #[test]
    fn preserves_prose_and_table_cells_and_announces_unspoken_code() {
        let text = render("# Hello **there** [S1, S2]\n\n[read this](https://example.org) https://example.org.\n\n| Name | Count |\n| --- | --- |\n| Apple | 3 |\n\n```sh\nprivate-script\n```").unwrap();
        for content in [
            "Hello there",
            "read this link.",
            "Name",
            "Apple",
            "three",
            "Code block.",
        ] {
            assert!(text.contains(content), "{text:?} lacks {content}");
        }
        for marker in ["**", "https", "private-script", "[S1", "|"] {
            assert!(!text.contains(marker), "{text:?} carries {marker}");
        }
    }

    #[test]
    fn ordinary_numerals_keep_their_digits_and_sign() {
        let text = render("The value is -3.20%. It changed by +1.").unwrap();
        assert!(text.contains("minus three point two zero percent."));
        assert!(text.contains("plus one."));
    }

    #[test]
    fn segments_never_split_utf8_or_drop_long_unpunctuated_text() {
        let text = "讲".repeat(MAX_SEGMENT_CHARS * 3 + 1);
        let pieces: Vec<_> = segments(&text).collect();
        assert_eq!(pieces.len(), 4);
        assert!(
            pieces
                .iter()
                .all(|part| part.chars().count() <= MAX_SEGMENT_CHARS)
        );
        assert_eq!(pieces.concat(), text);
        assert_eq!(
            segments("First. Next! 再见。").collect::<Vec<_>>(),
            ["First.", "Next!", "再见。"]
        );
    }
}
