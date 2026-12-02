//! The account of one question about the screen: what became of it and how
//! long each step took, with no word of the question, the screen or the
//! answer and no pixel. Kept in memory only, for as long as the engine runs.

use std::{
    collections::VecDeque,
    sync::{Mutex, MutexGuard},
};

use agent_core::{
    inference::{ErrorCode, Result},
    live::LiveSessionId,
};
use serde::Serialize;

use super::{AskOrigin, AskRefusal};
use crate::live::vision::{AskTrace, ScreenAnswer, ScreenReading, SelectionMode};

/// The receipts kept, the oldest dropped first.
pub(crate) const MAX_RECEIPTS: usize = 64;

/// How a question ended. An answer that is both cut and from the picture
/// alone is `ImageOnly`; the receipt's flags say both.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AskOutcome {
    Answered,
    /// Answered, but the answer reached its token limit.
    Cut,
    /// Answered from the picture without any of the screen's text.
    ImageOnly,
    /// Not taken up, or not permitted.
    Refused,
    Failed,
    Cancelled,
    TimedOut,
}

/// Why a question that had been taken up was stopped, where the user did not
/// stop it and watching did not end.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CancelReason {
    VoiceStarted,
}

/// Whether the screen held still for the picture that was asked about.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FrameState {
    Settled,
    Changing,
}

/// What reading the screen's text came to.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum OcrStatus {
    /// The question never got as far as the result of reading.
    #[default]
    NotUsed,
    Read,
    /// Reading worked and found no text.
    NoText,
    Failed,
}

/// Durations in milliseconds. `None` is a step the question did not finish,
/// or one whose time is only known for a finished answer. Reading overlaps
/// taking in the picture, and `first_text_ms` is counted from the moment the
/// question reached the model.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AskPhases {
    pub ready_wait_ms: Option<u64>,
    pub settle_ms: Option<u64>,
    pub ocr_ms: Option<u64>,
    /// Waiting for the text after the picture had been taken in.
    pub waited_ms: Option<u64>,
    pub selection_ms: Option<u64>,
    pub load_ms: Option<u64>,
    pub image_ms: Option<u64>,
    pub prompt_ms: Option<u64>,
    pub first_text_ms: Option<u64>,
    pub total_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ScreenAskReceipt {
    /// Counts the questions of this engine from one.
    pub id: u64,
    /// The screen watch the question was put to, if any.
    pub lease: Option<LiveSessionId>,
    /// Whether it was typed, or the transcript of a voice turn.
    pub origin: AskOrigin,
    pub outcome: AskOutcome,
    pub error: Option<ErrorCode>,
    pub refusal: Option<AskRefusal>,
    pub cancel_reason: Option<CancelReason>,
    pub frame: Option<FrameState>,
    pub ocr: OcrStatus,
    pub ocr_error: Option<ErrorCode>,
    /// The answer reached its token limit.
    pub truncated: bool,
    pub image_only: bool,
    /// How the lines of screen text sent to the model were chosen.
    pub selection: Option<SelectionMode>,
    /// The model of the watch, once it is known.
    pub model: Option<String>,
    pub timings: AskPhases,
}

impl ScreenAskReceipt {
    pub(super) fn begun(lease: Option<LiveSessionId>, origin: AskOrigin) -> Self {
        Self {
            id: 0,
            lease,
            origin,
            outcome: AskOutcome::Failed,
            error: None,
            refusal: None,
            cancel_reason: None,
            frame: None,
            ocr: OcrStatus::NotUsed,
            ocr_error: None,
            truncated: false,
            image_only: false,
            selection: None,
            model: None,
            timings: AskPhases::default(),
        }
    }

    /// Take in what the question reached at the model.
    pub(super) fn traced(&mut self, trace: &AskTrace) {
        if trace.text_began {
            self.timings.first_text_ms = Some(trace.timings.first_text_ms);
        }
        let Some(screen_text) = &trace.screen_text else {
            return;
        };
        self.timings.ocr_ms = Some(trace.timings.ocr_ms);
        self.timings.waited_ms = Some(trace.timings.waited_ms);
        self.timings.selection_ms = Some(trace.timings.selection_ms);
        match screen_text {
            ScreenReading::Read(used) => {
                self.ocr = if used.lines_read == 0 {
                    OcrStatus::NoText
                } else {
                    OcrStatus::Read
                };
                self.selection = Some(used.mode);
            }
            ScreenReading::Unread(error) => {
                self.ocr = OcrStatus::Failed;
                self.ocr_error = Some(*error);
            }
        }
    }

    /// Say how it ended. `refusal` must be set first.
    pub(super) fn ended(&mut self, answer: &Result<ScreenAnswer>) {
        match answer {
            Ok(answer) => {
                self.truncated = answer.cut;
                self.image_only = answer.image_only;
                self.outcome = if answer.image_only {
                    AskOutcome::ImageOnly
                } else if answer.cut {
                    AskOutcome::Cut
                } else {
                    AskOutcome::Answered
                };
                let report = answer.receipt.report;
                self.timings.load_ms = Some(report.load_ms);
                self.timings.image_ms = Some(report.image_ms);
                self.timings.prompt_ms = Some(report.prompt_ms);
            }
            Err(error) => {
                self.error = Some(error.code);
                self.outcome = match error.code {
                    _ if self.refusal.is_some() => AskOutcome::Refused,
                    ErrorCode::PolicyDenied | ErrorCode::Busy => AskOutcome::Refused,
                    ErrorCode::Cancelled => AskOutcome::Cancelled,
                    ErrorCode::TimedOut => AskOutcome::TimedOut,
                    _ => AskOutcome::Failed,
                };
            }
        }
    }
}

#[derive(Default)]
pub(crate) struct Ledger(Mutex<(u64, VecDeque<ScreenAskReceipt>)>);

impl Ledger {
    fn held(&self) -> MutexGuard<'_, (u64, VecDeque<ScreenAskReceipt>)> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Number a finished receipt and keep it.
    pub(super) fn record(&self, mut receipt: ScreenAskReceipt) -> ScreenAskReceipt {
        let mut held = self.held();
        held.0 += 1;
        receipt.id = held.0;
        if held.1.len() == MAX_RECEIPTS {
            held.1.pop_front();
        }
        held.1.push_back(receipt.clone());
        receipt
    }

    pub(super) fn all(&self) -> Vec<ScreenAskReceipt> {
        self.held().1.iter().cloned().collect()
    }
}
