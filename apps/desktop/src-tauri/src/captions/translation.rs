//! One running caption translation and one latest waiting segment per session.

use std::{
    collections::BTreeMap,
    sync::Arc,
    time::{Duration, Instant},
};

use agent_core::{
    classification::{Classified, TRANSCRIPT},
    inference::{Cancellation, ErrorCode, InferenceError, Result},
    translation::{Language, TranslationPurpose, TranslationRequest, TranslationSelection},
};
use engine::{
    Engine,
    captions::{CaptionSegment, TRANSCRIPT_LIMIT},
};
use serde::Serialize;

use super::linux::{CaptionsDesk, elapsed_ms};
use crate::translation::TranslationView;

const WAIT_LIMIT: Duration = Duration::from_secs(12);

#[derive(Default)]
pub(super) struct CaptionTranslations {
    selection: Option<TranslationSelection>,
    epoch: u64,
    revision: u64,
    running: bool,
    active: Option<(u64, Cancellation)>,
    starting: Option<Job>,
    admission_delayed: bool,
    waiting: Option<Job>,
    skipped: u64,
    last_error: Option<InferenceError>,
    rows: BTreeMap<u64, Row>,
}

struct Job {
    segment: CaptionSegment,
    queued: Instant,
}

#[derive(Clone, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
enum Row {
    Cancelled,
    Skipped,
    AlreadyInTarget,
    Translated { result: TranslationView },
    Failed { error: InferenceError },
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Snapshot {
    revision: u64,
    active_id: Option<u64>,
    waiting_id: Option<u64>,
    delayed: bool,
    skipped: u64,
    last_error: Option<InferenceError>,
    rows: Option<BTreeMap<u64, Row>>,
}

impl CaptionTranslations {
    pub(super) fn configure(&mut self, selection: Option<TranslationSelection>) {
        if self.selection != selection {
            self.cancel();
            self.selection = selection;
            self.rows.clear();
            self.skipped = 0;
            self.last_error = None;
        }
    }

    pub(super) fn cancel(&mut self) {
        self.epoch += 1;
        self.revision += 1;
        self.admission_delayed = false;
        if let Some((id, cancellation)) = self.active.take() {
            cancellation.cancel();
            self.row(id, Row::Cancelled);
        }
        if let Some(job) = self.starting.take() {
            self.row(job.segment.id, Row::Cancelled);
        }
        if let Some(job) = self.waiting.take() {
            self.row(job.segment.id, Row::Cancelled);
        }
    }

    pub(super) fn reject(&mut self, error: InferenceError) {
        self.last_error = Some(error);
    }

    fn row(&mut self, id: u64, row: Row) {
        self.rows.insert(id, row);
        while self.rows.len() > TRANSCRIPT_LIMIT {
            self.rows.pop_first();
        }
        self.revision += 1;
    }

    fn skip(&mut self, id: u64) {
        self.skipped += 1;
        self.row(id, Row::Skipped);
    }

    pub(super) fn snapshot(&self, after: Option<u64>) -> Snapshot {
        Snapshot {
            revision: self.revision,
            active_id: self
                .active
                .as_ref()
                .map(|(id, _)| *id)
                .or_else(|| self.starting.as_ref().map(|job| job.segment.id)),
            waiting_id: self.waiting.as_ref().map(|job| job.segment.id),
            delayed: self.waiting.is_some() || self.admission_delayed,
            skipped: self.skipped,
            last_error: self.last_error.clone(),
            rows: (after != Some(self.revision)).then(|| self.rows.clone()),
        }
    }

    /// Returns true when the caller must start the session pump.
    pub(super) fn submit(&mut self, segment: &CaptionSegment) -> bool {
        let Some(selection) = &self.selection else {
            return false;
        };
        if segment.language == selection.target_language {
            self.row(segment.id, Row::AlreadyInTarget);
            return false;
        }
        let job = Job {
            segment: segment.clone(),
            queued: Instant::now(),
        };
        if !self.running {
            self.running = true;
            self.starting = Some(job);
            return true;
        }
        if let Some(old) = self.waiting.replace(job) {
            self.skip(old.segment.id);
        }
        false
    }
}

pub(super) fn spawn(desk: CaptionsDesk, engine: Arc<Engine>, session: u64) {
    tauri::async_runtime::spawn(async move {
        loop {
            let mut next = None;
            desk.update(session, |state| {
                let translations = &mut state.translations;
                if let Some(job) = translations
                    .starting
                    .take()
                    .or_else(|| translations.waiting.take())
                    && let Some(selection) = &translations.selection
                {
                    let cancel = Cancellation::default();
                    translations.active = Some((job.segment.id, cancel.clone()));
                    next = Some((job, translations.epoch, selection.clone(), cancel));
                } else {
                    translations.running = false;
                }
            });
            let Some((job, epoch, selection, cancel)) = next else {
                break;
            };
            let id = job.segment.id;
            #[cfg(test)]
            {
                let delay = Duration::from_millis(desk.translation_delay());
                let started = Instant::now();
                while !cancel.is_cancelled() && started.elapsed() < delay {
                    tokio::time::sleep(Duration::from_millis(15)).await;
                }
            }
            let result = translate(&engine, job, selection, cancel, || {
                desk.update(session, |state| {
                    if state.translations.epoch == epoch {
                        state.translations.admission_delayed = true;
                    }
                });
            })
            .await;
            desk.update(session, |state| {
                let translations = &mut state.translations;
                if state.phase.observing() && translations.epoch == epoch {
                    translations.active = None;
                    translations.admission_delayed = false;
                    match result {
                        Ok(result) => {
                            translations.last_error = None;
                            translations.row(id, Row::Translated { result });
                        }
                        Err(error) if error.code == ErrorCode::Busy => translations.skip(id),
                        Err(error) => {
                            translations.last_error = Some(error.clone());
                            translations.row(id, Row::Failed { error });
                        }
                    }
                }
            });
        }
    });
}

async fn translate(
    engine: &Engine,
    job: Job,
    selection: TranslationSelection,
    cancellation: Cancellation,
    on_busy: impl Fn(),
) -> Result<TranslationView> {
    let source_language =
        Language::find(&job.segment.language).ok_or_else(engine::translation::unsupported)?;
    let request = TranslationRequest {
        text: Classified::derived(job.segment.text, [&job.segment.labels], TRANSCRIPT),
        source_language,
        selection,
        purpose: TranslationPurpose::LiveCaptions,
        cancellation,
    };
    loop {
        if job.queued.elapsed() >= WAIT_LIMIT {
            return Err(InferenceError::new(
                ErrorCode::Busy,
                "The caption waited too long for translation.",
            ));
        }
        match engine.translate_text(&request).await {
            Err(error) if error.code == ErrorCode::Busy => {
                on_busy();
                tokio::time::sleep(Duration::from_millis(125)).await;
            }
            other => {
                return other
                    .map(|result| TranslationView::new(result, elapsed_ms(job.queued.elapsed())));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_core::audio::{LiveAudioKind, transcript_labels};

    fn segment(id: u64) -> CaptionSegment {
        CaptionSegment {
            id,
            start_ms: id,
            end_ms: id + 1,
            text: id.to_string(),
            language: "en".into(),
            finalized: true,
            labels: transcript_labels(&LiveAudioKind::SystemAudio.labels()),
        }
    }

    #[test]
    fn overload_keeps_only_latest_waiting_segment_and_switch_revokes_old_work() {
        let mut translations = CaptionTranslations::default();
        let select = |model_id| {
            Some(TranslationSelection {
                model_id,
                target_language: "es".into(),
            })
        };
        translations.configure(select(1));
        assert!(translations.submit(&segment(1)));
        translations.starting.take();
        let cancellation = Cancellation::default();
        translations.active = Some((1, cancellation.clone()));
        assert_eq!(translations.snapshot(None).active_id, Some(1));
        assert!(!translations.submit(&segment(2)));
        assert!(!translations.submit(&segment(3)));
        assert_eq!(translations.snapshot(None).waiting_id, Some(3));
        assert_eq!(translations.skipped, 1);
        assert!(matches!(translations.rows.get(&2), Some(Row::Skipped)));
        translations.configure(select(2));
        assert!(cancellation.is_cancelled());
        assert!(translations.waiting.is_none());
        assert!(translations.rows.is_empty());
        assert!(translations.running);
    }
}
