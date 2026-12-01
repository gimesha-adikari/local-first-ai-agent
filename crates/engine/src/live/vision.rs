//! One question about one frame while the user allows screen watching. Pull
//! only: nothing here runs unless the host passes a fresh user gesture, and
//! nothing about the frame, the question or the answer is stored or logged.
//!
//! A job holds the engine's exclusive operation gate, so it never runs beside
//! a voice turn or another operation, and it holds the session's
//! vision-inference slot until it returns, even if the session closes first.

use agent_core::{
    capability::{CapabilityId, Invocation, Locality, Retention, SCREEN_VISION},
    classification::Classified,
    inference::{ErrorCode, InferenceError, Result},
    live::{LiveSessionId, LiveSessionKind, LiveSource},
    vision::{
        MAX_VISION_ANSWER_BYTES, ScreenQuestion, ScreenText, ScreenVision, VISION_ANSWER_TOKENS,
        VISION_LONGEST_SIDE, VisionReport, VisionRequest, VisionRuntime, screen_answer_labels,
        screen_input_labels,
    },
};
use serde::Serialize;
use zeroize::Zeroizing;

use super::{LiveSession, UserGesture};
use crate::{
    Engine,
    policy::{Operation, Permission},
};

pub(crate) const PURPOSE: &str = "screen-question";
/// Longest question about the screen.
pub const MAX_SCREEN_QUESTION_BYTES: usize = 2 * 1024;
const INSTRUCTION: &str = "Answer the question about this screenshot in a few words.\nQuestion: ";

/// What happened, without any pixel or text. Kept in memory only.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct VisionReceipt {
    pub session: LiveSessionId,
    pub capability: CapabilityId,
    pub grant: &'static str,
    pub locality: Locality,
    pub model: String,
    pub frame_width: u32,
    pub frame_height: u32,
    /// The longest side requested for the image the model saw.
    pub longest_side: u32,
    pub report: VisionReport,
}

pub struct ScreenAnswer {
    pub text: ScreenText,
    pub receipt: VisionReceipt,
}

impl Engine {
    /// Answer one question about one frame with the host's local vision
    /// model. `session` is the screen watching the user allowed; `gesture` is
    /// the user asking, and no model, provider event or stored permission can
    /// make one. Pieces of the answer are passed on as they arrive, with the
    /// answer's classes. Ending the session or cancelling stops the job and
    /// returns no answer.
    pub fn answer_screen_question(
        &self,
        session: &LiveSession,
        gesture: UserGesture,
        request: Invocation<ScreenVision>,
        runtime: &mut dyn VisionRuntime,
        on_text: &mut dyn FnMut(ScreenText) -> Result<()>,
    ) -> Result<ScreenAnswer> {
        // The gesture is spent on this one question.
        let UserGesture(_) = gesture;
        let Invocation {
            input: ScreenQuestion { frame, question },
            cancellation,
        } = request;
        let shared = &session.0;
        if shared.negotiation.kind != LiveSessionKind::Screen
            || shared.source != LiveSource::PortalScreen
            || !std::sync::Arc::ptr_eq(&self.policy, &shared.policy)
        {
            return Err(denied());
        }
        let asked = question.value().trim();
        if asked.is_empty() || asked.len() > MAX_SCREEN_QUESTION_BYTES {
            return Err(InferenceError::new(
                ErrorCode::InvalidConfig,
                "Ask a shorter question about the screen.",
            ));
        }
        let control = session.control();
        if !control.is_active() {
            return Err(ended());
        }
        let _operation = self.reserve()?;
        // Shared with the session, so it stays held until this job returns.
        let _slot = shared.vision.upgrade().ok_or_else(ended)?;
        let inputs = screen_input_labels(question.labels());
        let operation = Operation::local(
            &shared.session,
            SCREEN_VISION,
            PURPOSE,
            inputs.clone(),
            Retention::Session,
        );
        let grant = self
            .policy
            .authorize_local(Permission::Process, &operation)
            .map_err(|_| {
                if control.is_active() {
                    denied()
                } else {
                    ended()
                }
            })?;
        let mut check = || {
            if cancellation.is_cancelled() {
                return Err(InferenceError::new(
                    ErrorCode::Cancelled,
                    "Reading the screen was stopped.",
                ));
            }
            if !control.is_active()
                || self
                    .policy
                    .authorize_local(Permission::Process, &operation)
                    .is_err()
            {
                return Err(ended());
            }
            Ok(())
        };
        check()?;
        let prompt = Zeroizing::new(format!("{INSTRUCTION}{asked}"));
        let labels = screen_answer_labels(&inputs);
        let labelled = |text: &str| {
            Classified::derived(
                Zeroizing::new(text.to_owned()),
                [&labels],
                agent_core::classification::MODEL_OUTPUT,
            )
        };
        let mut answer = Answer::new();
        let report = runtime.observe(
            &VisionRequest {
                frame: &frame,
                prompt: &prompt,
                max_tokens: VISION_ANSWER_TOKENS,
                longest_side: VISION_LONGEST_SIDE,
            },
            &mut check,
            &mut |piece| {
                // The session may have ended since the last poll.
                if !control.is_active() || cancellation.is_cancelled() {
                    return Err(ended());
                }
                match answer.push(piece)? {
                    "" => Ok(()),
                    ready => on_text(labelled(ready)),
                }
            },
        )?;
        check()?;
        let rest = answer.rest();
        if !rest.is_empty() {
            on_text(labelled(rest))?;
        }
        let text = answer.text.trim();
        if text.is_empty() {
            return Err(InferenceError::new(
                ErrorCode::GenerationFailed,
                "The vision model gave no answer.",
            ));
        }
        Ok(ScreenAnswer {
            text: labelled(text),
            receipt: VisionReceipt {
                session: shared.id,
                capability: SCREEN_VISION,
                grant,
                locality: Locality::OnDevice,
                model: runtime.model_id().to_owned(),
                frame_width: frame.width(),
                frame_height: frame.height(),
                longest_side: VISION_LONGEST_SIDE,
                report,
            },
        })
    }
}

fn denied() -> InferenceError {
    InferenceError::new(
        ErrorCode::PolicyDenied,
        "Screen watching is not allowed for this question.",
    )
}

fn ended() -> InferenceError {
    InferenceError::new(ErrorCode::Cancelled, "Screen watching has ended.")
}

const REASONING_TAGS: [&str; 2] = ["<think>", "</think>"];

/// The answer as it arrives. Thinking is disabled in the helper; this checks
/// that it stayed so, holding back text that may be the start of a tag.
struct Answer {
    /// Never grows, so no unwiped copy is left behind.
    text: Zeroizing<String>,
    passed: usize,
}

impl Answer {
    fn new() -> Self {
        Self {
            text: Zeroizing::new(String::with_capacity(MAX_VISION_ANSWER_BYTES)),
            passed: 0,
        }
    }

    /// Add a piece and return the text that can now be passed on.
    fn push(&mut self, piece: &str) -> Result<&str> {
        let refused = |message| Err(InferenceError::new(ErrorCode::GenerationFailed, message));
        if piece.len() > MAX_VISION_ANSWER_BYTES - self.text.len() {
            return refused("The vision model's answer was too long.");
        }
        self.text.push_str(piece);
        if REASONING_TAGS.iter().any(|tag| self.text.contains(tag)) {
            return refused("The vision model answered with reasoning instead of an answer.");
        }
        let held = REASONING_TAGS
            .iter()
            .flat_map(|tag| (1..tag.len()).filter(|&length| self.text.ends_with(&tag[..length])))
            .max()
            .unwrap_or(0);
        // A tag is ASCII, so this is a character boundary. What was already
        // passed on stays passed.
        let end = (self.text.len() - held).max(self.passed);
        let from = std::mem::replace(&mut self.passed, end);
        Ok(&self.text[from..end])
    }

    /// Anything still held when the model has finished.
    fn rest(&mut self) -> &str {
        let from = std::mem::replace(&mut self.passed, self.text.len());
        &self.text[from..]
    }
}

#[cfg(test)]
mod tests {
    use std::{
        sync::{
            Arc,
            atomic::{AtomicU32, Ordering},
        },
        time::{Duration, Instant},
    };

    use agent_core::{
        classification::{
            AUDIO_MIC, MEMORY, MODEL_OUTPUT, SCREEN_IMAGE, SCREEN_TEXT, SYSTEM_TEXT, USER_INPUT,
        },
        inference::Cancellation,
        live::{ChannelBounds, LiveSessionOffer},
        vision::{LineTokens, VisionFrame, VisionPixels},
    };

    use agent_vision_worker::host::{ModelFiles, VisionWorker};

    use super::*;
    use crate::{
        live::{LiveOpenError, LiveRequest},
        policy::Session,
        tests::harness,
    };

    const QUESTION: &str = "  Which port is open?  ";

    type Step = Box<
        dyn FnMut(&mut dyn FnMut() -> Result<()>, &mut dyn FnMut(&str) -> Result<()>) -> Result<()>,
    >;

    /// A stand-in runtime that records what it was asked.
    struct Fake {
        calls: Arc<AtomicU32>,
        prompt: String,
        sizes: (u32, u32, u32, u32),
        step: Step,
    }

    impl Fake {
        fn new(
            step: impl FnMut(
                &mut dyn FnMut() -> Result<()>,
                &mut dyn FnMut(&str) -> Result<()>,
            ) -> Result<()>
            + 'static,
        ) -> Self {
            Self {
                calls: Arc::default(),
                prompt: String::new(),
                sizes: (0, 0, 0, 0),
                step: Box::new(step),
            }
        }

        fn saying(pieces: &'static [&'static str]) -> Self {
            Self::new(move |_, emit| pieces.iter().try_for_each(|piece| emit(piece)))
        }

        fn calls(&self) -> u32 {
            self.calls.load(Ordering::SeqCst)
        }
    }

    impl VisionRuntime for Fake {
        fn model_id(&self) -> &str {
            "stand-in-vision"
        }

        fn count_line_tokens(
            &mut self,
            lines: &str,
            _: &mut dyn FnMut() -> Result<()>,
        ) -> Result<LineTokens> {
            Ok(LineTokens {
                counts: lines.lines().map(|_| 1).collect(),
                load_ms: 0,
            })
        }

        fn observe(
            &mut self,
            request: &VisionRequest<'_>,
            check: &mut dyn FnMut() -> Result<()>,
            on_text: &mut dyn FnMut(&str) -> Result<()>,
        ) -> Result<VisionReport> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.prompt = request.prompt.to_owned();
            self.sizes = (
                request.frame.width(),
                request.frame.height(),
                request.longest_side,
                request.max_tokens,
            );
            check()?;
            (self.step)(check, on_text)?;
            Ok(VisionReport {
                sent_width: 512,
                sent_height: 288,
                output_tokens: 3,
                ..Default::default()
            })
        }
    }

    fn watch(engine: &Engine, lifetime: Duration) -> LiveSession {
        open(
            engine,
            LiveSessionKind::Screen,
            LiveSource::PortalScreen,
            lifetime,
        )
        .unwrap()
    }

    fn open(
        engine: &Engine,
        kind: LiveSessionKind,
        source: LiveSource,
        lifetime: Duration,
    ) -> std::result::Result<LiveSession, LiveOpenError> {
        engine.open_session(
            LiveRequest {
                offer: LiveSessionOffer {
                    kind,
                    bounds: ChannelBounds::LOOPBACK,
                },
                source,
                lifetime,
            },
            UserGesture::confirmed(),
            || true,
        )
    }

    fn question(text: &str) -> ScreenQuestion {
        ScreenQuestion {
            frame: VisionFrame::new(
                640,
                360,
                2560,
                VisionPixels::Bgrx,
                Zeroizing::new(vec![3; 2560 * 360]),
            )
            .unwrap(),
            question: Classified::from_source(Zeroizing::new(text.into()), USER_INPUT),
        }
    }

    /// The outcome and every piece of text passed on.
    fn ask_with(
        engine: &Engine,
        session: &LiveSession,
        runtime: &mut Fake,
        input: ScreenQuestion,
        cancel: Cancellation,
    ) -> (Result<ScreenAnswer>, Vec<ScreenText>) {
        let mut pieces = Vec::new();
        let answer = engine.answer_screen_question(
            session,
            UserGesture::confirmed(),
            Invocation::new(input, cancel),
            runtime,
            &mut |piece| {
                pieces.push(piece);
                Ok(())
            },
        );
        (answer, pieces)
    }

    fn ask(
        engine: &Engine,
        session: &LiveSession,
        runtime: &mut Fake,
    ) -> (Result<ScreenAnswer>, Vec<ScreenText>) {
        ask_with(
            engine,
            session,
            runtime,
            question(QUESTION),
            Cancellation::default(),
        )
    }

    fn joined(pieces: &[ScreenText]) -> String {
        pieces.iter().map(|piece| piece.value().as_str()).collect()
    }

    fn code(result: (Result<ScreenAnswer>, Vec<ScreenText>)) -> ErrorCode {
        result.0.err().expect("refused").code
    }

    #[test]
    fn an_answer_is_screen_text_with_a_receipt_that_holds_no_content() {
        let engine = harness().engine;
        let session = watch(&engine, Duration::from_secs(60));
        let mut runtime = Fake::saying(&[" Port ", "5817.", "\n"]);
        let (answer, pieces) = ask(&engine, &session, &mut runtime);
        let answer = answer.unwrap();
        assert_eq!(answer.text.value().as_str(), "Port 5817.");
        assert_eq!(joined(&pieces), " Port 5817.\n");
        for labels in std::iter::once(answer.text.labels()).chain(pieces.iter().map(|p| p.labels()))
        {
            for class in [
                SCREEN_IMAGE,
                SCREEN_TEXT,
                USER_INPUT,
                SYSTEM_TEXT,
                MODEL_OUTPUT,
            ] {
                assert!(labels.contains(class), "{}", class.id);
            }
        }
        assert_eq!(
            runtime.prompt,
            "Answer the question about this screenshot in a few words.\nQuestion: Which port is open?"
        );
        assert_eq!(
            runtime.sizes,
            (640, 360, VISION_LONGEST_SIDE, VISION_ANSWER_TOKENS)
        );
        let receipt = &answer.receipt;
        assert_eq!(receipt.session, session.status().id);
        assert_eq!(receipt.capability, SCREEN_VISION);
        assert_eq!(receipt.grant, "builtin.screen-question/1");
        assert_eq!(receipt.locality, Locality::OnDevice);
        assert_eq!(receipt.model, "stand-in-vision");
        assert_eq!((receipt.frame_width, receipt.frame_height), (640, 360));
        assert_eq!(receipt.longest_side, VISION_LONGEST_SIDE);
        assert_eq!(receipt.report.output_tokens, 3);
        let recorded = serde_json::to_string(receipt).unwrap() + &format!("{receipt:?}");
        for content in ["Which", "Port 5817", "5817", "screenshot"] {
            assert!(!recorded.contains(content), "{content}");
        }
        // The gate and the slot are free again, and watching goes on.
        assert!(engine.reserve().is_ok());
        assert!(session.control().is_active());
        assert!(ask(&engine, &session, &mut runtime).0.is_ok());
    }

    #[test]
    fn a_job_never_runs_beside_another_operation() {
        let engine = Arc::new(harness().engine);
        let session = watch(&engine, Duration::from_secs(60));
        let mut runtime = Fake::saying(&["yes"]);
        let other = engine.reserve().unwrap();
        assert_eq!(code(ask(&engine, &session, &mut runtime)), ErrorCode::Busy);
        drop(other);
        // A voice turn holds the same gate.
        let voice = engine
            .open_voice_session(UserGesture::confirmed(), Duration::from_secs(60), || true)
            .unwrap();
        let turn = engine.reserve_voice_turn(&voice).unwrap();
        assert_eq!(code(ask(&engine, &session, &mut runtime)), ErrorCode::Busy);
        drop(turn);
        assert_eq!(runtime.calls(), 0);
        // And while a job runs, nothing else can start.
        let inside = Arc::clone(&engine);
        let voice = Arc::new(voice);
        let held = Arc::clone(&voice);
        let mut runtime = Fake::new(move |_, emit| {
            assert!(inside.reserve().is_err());
            assert!(inside.reserve_voice_turn(&held).is_err());
            emit("alone")
        });
        ask(&engine, &session, &mut runtime).0.unwrap();
        assert!(engine.reserve_voice_turn(&voice).is_ok());
    }

    #[test]
    fn the_vision_slot_stays_held_until_a_job_returns() {
        let engine = Arc::new(harness().engine);
        let session = watch(&engine, Duration::from_secs(60));
        let control = session.control();
        let inside = Arc::clone(&engine);
        let screen = |engine: &Engine| {
            open(
                engine,
                LiveSessionKind::Screen,
                LiveSource::PortalScreen,
                Duration::from_secs(5),
            )
            .map(drop)
        };
        let mut runtime = Fake::new(move |_, _| {
            control.cancel();
            // The session has finished, but its job has not.
            let until = Instant::now() + Duration::from_millis(300);
            while Instant::now() < until {
                assert_eq!(screen(&inside), Err(LiveOpenError::Busy));
                std::thread::sleep(Duration::from_millis(10));
            }
            Ok(())
        });
        assert_eq!(
            code(ask(&engine, &session, &mut runtime)),
            ErrorCode::Cancelled
        );
        let until = Instant::now() + Duration::from_secs(2);
        while screen(&engine).is_err() {
            assert!(Instant::now() < until, "the slot was never released");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn only_an_active_portal_screen_session_allows_a_question() {
        let engine = harness().engine;
        let mut runtime = Fake::saying(&["yes"]);
        for (kind, source) in [
            (LiveSessionKind::Screen, LiveSource::Synthetic),
            (LiveSessionKind::Camera, LiveSource::Synthetic),
            (LiveSessionKind::Audio, LiveSource::Synthetic),
        ] {
            let session = open(&engine, kind, source, Duration::from_secs(5)).unwrap();
            assert_eq!(
                code(ask(&engine, &session, &mut runtime)),
                ErrorCode::PolicyDenied
            );
            session.close();
            wait_for_slot(&session);
        }
        let voice = engine
            .open_voice_session(UserGesture::confirmed(), Duration::from_secs(60), || true)
            .unwrap();
        assert_eq!(
            code(ask(&engine, &voice, &mut runtime)),
            ErrorCode::PolicyDenied
        );
        // A session of another engine carries no authority here.
        let elsewhere = harness().engine;
        let foreign = watch(&elsewhere, Duration::from_secs(60));
        assert_eq!(
            code(ask(&engine, &foreign, &mut runtime)),
            ErrorCode::PolicyDenied
        );
        type End = fn(&LiveSession);
        let ends: [End; 3] = [
            |session| assert!(session.close()),
            |session| assert!(session.control().revoke()),
            |_| std::thread::sleep(Duration::from_millis(80)),
        ];
        for (index, end) in ends.into_iter().enumerate() {
            let lifetime = Duration::from_millis(if index == 2 { 50 } else { 5000 });
            let session = open_when_free(&engine, lifetime);
            end(&session);
            assert_eq!(
                code(ask(&engine, &session, &mut runtime)),
                ErrorCode::Cancelled,
                "{index}"
            );
        }
        assert_eq!(runtime.calls(), 0);
        assert!(engine.reserve().is_ok());
    }

    /// Sessions release their slot on their own thread after ending.
    fn open_when_free(engine: &Engine, lifetime: Duration) -> LiveSession {
        let until = Instant::now() + Duration::from_secs(2);
        loop {
            match open(
                engine,
                LiveSessionKind::Screen,
                LiveSource::PortalScreen,
                lifetime,
            ) {
                Ok(session) => return session,
                Err(LiveOpenError::Busy) if Instant::now() < until => {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(error) => panic!("{error:?}"),
            }
        }
    }

    fn wait_for_slot(session: &LiveSession) {
        let until = Instant::now() + Duration::from_secs(2);
        while session.0.vision.upgrade().is_some() {
            assert!(Instant::now() < until, "the slot was never released");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn ending_the_session_or_cancelling_stops_the_job_and_returns_nothing() {
        let engine = harness().engine;
        for how in 0..3 {
            let session = open_when_free(
                &engine,
                Duration::from_millis(if how == 2 { 150 } else { 5000 }),
            );
            let control = session.control();
            let cancel = Cancellation::default();
            let user = cancel.clone();
            let mut runtime = Fake::new(move |check, emit| {
                emit("before ")?;
                match how {
                    0 => assert!(control.revoke()),
                    1 => user.cancel(),
                    _ => std::thread::sleep(Duration::from_millis(250)),
                }
                // Text arriving after the end is not passed on.
                assert!(emit("after").is_err());
                check()
            });
            let (answer, pieces) =
                ask_with(&engine, &session, &mut runtime, question(QUESTION), cancel);
            assert_eq!(answer.err().unwrap().code, ErrorCode::Cancelled, "{how}");
            assert_eq!(joined(&pieces), "before ", "{how}");
            assert!(engine.reserve().is_ok());
        }
    }

    #[test]
    fn an_answer_that_arrives_after_the_session_ended_is_discarded() {
        let engine = harness().engine;
        let session = watch(&engine, Duration::from_secs(60));
        let control = session.control();
        // The runtime finishes successfully without polling again.
        let mut runtime = Fake::new(move |_, emit| {
            emit("late")?;
            control.revoke();
            Ok(())
        });
        assert_eq!(
            code(ask(&engine, &session, &mut runtime)),
            ErrorCode::Cancelled
        );
    }

    #[test]
    fn reasoning_empty_and_oversized_answers_are_not_answers() {
        let engine = harness().engine;
        let session = watch(&engine, Duration::from_secs(60));
        for pieces in [
            &["<think>", "the port"][..],
            &["<thi", "nk> hmm"],
            &["done</", "think>"],
            &["  ", "\n"],
            &[],
        ] {
            let mut runtime = Fake::saying(Box::leak(pieces.to_vec().into_boxed_slice()));
            let (answer, passed) = ask(&engine, &session, &mut runtime);
            assert_eq!(
                answer.err().unwrap().code,
                ErrorCode::GenerationFailed,
                "{pieces:?}"
            );
            assert!(!joined(&passed).contains('<'), "{pieces:?}");
        }
        // Angle brackets that are not a reasoning tag pass, whole.
        let mut runtime = Fake::saying(&["Vec<", "u8> and <thin"]);
        let (answer, passed) = ask(&engine, &session, &mut runtime);
        assert_eq!(answer.unwrap().text.value().as_str(), "Vec<u8> and <thin");
        assert_eq!(joined(&passed), "Vec<u8> and <thin");
        let mut runtime = Fake::new(|_, emit| {
            for _ in 0..=MAX_VISION_ANSWER_BYTES / 100 {
                emit(&"x".repeat(100))?;
            }
            Ok(())
        });
        assert_eq!(
            code(ask(&engine, &session, &mut runtime)),
            ErrorCode::GenerationFailed
        );
    }

    #[test]
    fn unusable_questions_and_undeclared_classes_are_refused() {
        let engine = harness().engine;
        let session = watch(&engine, Duration::from_secs(60));
        let mut runtime = Fake::saying(&["yes"]);
        let long = "x".repeat(MAX_SCREEN_QUESTION_BYTES + 1);
        for text in ["", "   ", long.as_str()] {
            let result = ask_with(
                &engine,
                &session,
                &mut runtime,
                question(text),
                Cancellation::default(),
            );
            assert_eq!(code(result), ErrorCode::InvalidConfig);
        }
        // Only a typed question is admitted in this stage.
        for extra in [MEMORY, AUDIO_MIC] {
            let mut input = question(QUESTION);
            let mut labels = input.question.labels().clone();
            labels.insert(extra);
            input.question =
                Classified::derived(Zeroizing::new(QUESTION.into()), [&labels], USER_INPUT);
            let result = ask_with(
                &engine,
                &session,
                &mut runtime,
                input,
                Cancellation::default(),
            );
            assert_eq!(code(result), ErrorCode::PolicyDenied);
        }
        assert_eq!(runtime.calls(), 0);
    }

    #[test]
    fn screen_vision_is_local_processing_for_this_session_only() {
        let engine = harness().engine;
        let policy = engine.intelligence_policy();
        let session = Session::new(Cancellation::default());
        let labels = screen_input_labels(question(QUESTION).question.labels());
        let operation = |retention| {
            Operation::local(&session, SCREEN_VISION, PURPOSE, labels.clone(), retention)
        };
        assert_eq!(
            policy.authorize_local(Permission::Process, &operation(Retention::Session)),
            Ok("builtin.screen-question/1")
        );
        // Never saved, never observed or shared by this grant.
        for permission in [Permission::Observe, Permission::Retain, Permission::Share] {
            assert!(
                policy
                    .authorize_local(permission, &operation(Retention::Session))
                    .is_err()
            );
        }
        assert!(
            policy
                .authorize_local(Permission::Retain, &operation(Retention::SavedLocally))
                .is_err()
        );
        session.close();
        assert!(
            policy
                .authorize_local(Permission::Process, &operation(Retention::Session))
                .is_err()
        );
    }

    /// A rendered screen as a capture would deliver it: BGRx with row padding.
    fn captured(path: &std::path::Path) -> VisionFrame {
        let bytes = std::fs::read(path).unwrap();
        let header: Vec<_> = bytes.splitn(5, u8::is_ascii_whitespace).take(4).collect();
        assert_eq!(header[0], b"P6");
        let number =
            |at: usize| -> u32 { std::str::from_utf8(header[at]).unwrap().parse().unwrap() };
        let (width, height) = (number(1), number(2));
        let start = header.iter().map(|field| field.len() + 1).sum();
        let rgb: &[u8] = &bytes[start..];
        assert_eq!(rgb.len() as u32, width * height * 3);
        let stride = width * 4 + 64;
        let mut pixels = Zeroizing::new(vec![0; (stride * height) as usize]);
        for (row, line) in rgb.chunks_exact(width as usize * 3).enumerate() {
            for (column, pixel) in line.as_chunks::<3>().0.iter().enumerate() {
                let at = row * stride as usize + column * 4;
                pixels[at..at + 3].copy_from_slice(&[pixel[2], pixel[1], pixel[0]]);
            }
        }
        VisionFrame::new(width, height, stride, VisionPixels::Bgrx, pixels).unwrap()
    }

    fn median(mut values: Vec<u64>) -> u64 {
        values.sort_unstable();
        values[values.len() / 2]
    }

    fn peak_memory(process: u32) -> String {
        std::fs::read_to_string(format!("/proc/{process}/status"))
            .ok()
            .and_then(|status| {
                status
                    .lines()
                    .find(|line| line.starts_with("VmHWM:"))
                    .map(str::to_owned)
            })
            .unwrap_or_else(|| "VmHWM unavailable".into())
    }

    #[test]
    #[ignore = "needs the built vision helper, the vision model files and rendered large-text screens"]
    fn the_real_model_answers_questions_about_synthetic_screens() {
        let path = |name: &str| {
            std::path::PathBuf::from(std::env::var_os(name).unwrap_or_else(|| panic!("{name}")))
        };
        let open_file = |name: &str| std::fs::File::open(path(name)).unwrap();
        let frames = path("AGENT_VISION_FRAMES");
        let screens: serde_json::Value =
            serde_json::from_slice(&std::fs::read(frames.join("manifest.json")).unwrap()).unwrap();
        let mut worker = VisionWorker::new(
            path("AGENT_VISION_WORKER"),
            ModelFiles {
                id: "lfm2.5-vl-1.6b-q4_k_m".into(),
                model: open_file("AGENT_VISION_MODEL"),
                projector: open_file("AGENT_VISION_MMPROJ"),
            },
        );
        let engine = harness().engine;
        let session = watch(&engine, Duration::from_secs(600));
        let (mut first, mut total, mut correct, mut asked) = (Vec::new(), Vec::new(), 0, 0);
        for run in 1..=3 {
            for screen in screens.as_array().unwrap() {
                let id = screen["id"].as_str().unwrap();
                for item in screen["questions"].as_array().unwrap() {
                    let text = item["q"].as_str().unwrap();
                    let input = ScreenQuestion {
                        frame: captured(&frames.join(format!("{id}.ppm"))),
                        question: Classified::from_source(Zeroizing::new(text.into()), USER_INPUT),
                    };
                    let began = Instant::now();
                    let answer = engine
                        .answer_screen_question(
                            &session,
                            UserGesture::confirmed(),
                            Invocation::new(input, Cancellation::default()),
                            &mut worker,
                            &mut |_| Ok(()),
                        )
                        .unwrap();
                    let wall = began.elapsed().as_millis();
                    let said = answer.text.value().to_lowercase();
                    let right = item["accept"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|accept| said.contains(&accept.as_str().unwrap().to_lowercase()));
                    let report = answer.receipt.report;
                    println!(
                        "VISION run={run} screen={id} wall_ms={wall} correct={right} \
                         answer={:?} {report:?}",
                        answer.text.value().as_str()
                    );
                    asked += 1;
                    correct += u32::from(right);
                    // The first job also loads the model.
                    if report.load_ms == 0 {
                        first.push(report.first_token_ms);
                        total.push(report.total_ms);
                    } else {
                        println!("VISION cold load_ms={}", report.load_ms);
                    }
                }
            }
        }
        let process = worker.process_id().unwrap();
        println!(
            "VISION summary side={VISION_LONGEST_SIDE} correct={correct}/{asked} warm_jobs={} \
             median_first_token_ms={} median_total_ms={} {}",
            first.len(),
            median(first),
            median(total),
            peak_memory(process)
        );

        // The 06-C0 spike timed 64 tokens about its error dialog, which is
        // the first screen of its set; ask the same.
        let first_screen = screens[0]["id"].as_str().unwrap();
        let frame = captured(&frames.join(format!("{first_screen}.ppm")));
        let request = VisionRequest {
            frame: &frame,
            prompt: "Describe what this screenshot shows, including the error code and the button labels.",
            max_tokens: 64,
            longest_side: VISION_LONGEST_SIDE,
        };
        for run in 1..=3 {
            let report = worker
                .observe(&request, &mut || Ok(()), &mut |_| Ok(()))
                .unwrap();
            println!("VISION long run={run} {report:?}");
        }

        // Cancellation while the picture is encoded, then while text arrives.
        let stopped = || InferenceError::new(ErrorCode::Cancelled, "stopped");
        let began = Instant::now();
        let after = Duration::from_millis(700);
        let result = worker.observe(
            &request,
            &mut || (began.elapsed() < after).then_some(()).ok_or_else(stopped),
            &mut |_| Ok(()),
        );
        assert_eq!(result.unwrap_err().code, ErrorCode::Cancelled);
        println!(
            "VISION cancel_while_encoding returned_after_ms={} helper_kept={}",
            (began.elapsed() - after).as_millis(),
            worker.process_id().is_some()
        );
        let mut cancelled_at = None;
        let result = worker.observe(&request, &mut || Ok(()), &mut |_| {
            cancelled_at = Some(Instant::now());
            Err(stopped())
        });
        assert_eq!(result.unwrap_err().code, ErrorCode::Cancelled);
        println!(
            "VISION cancel_while_answering returned_after_ms={} helper_kept={}",
            cancelled_at.unwrap().elapsed().as_millis(),
            worker.process_id().is_some()
        );
        let process = worker.process_id();
        worker.unload();
        assert!(process.is_none_or(|id| !std::path::Path::new(&format!("/proc/{id}")).exists()));
        assert!(correct * 5 >= asked * 4, "{correct}/{asked}");
    }
}
