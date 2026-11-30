//! Operation-scoped microphone observation and local speech processing.

use std::{fs::File, time::Duration};

use agent_core::{
    audio::{
        AudioError, CapturedAudio, MAX_RECORDING_SECONDS, SpeechRecognizer, SpeechText,
        microphone_labels, transcript_labels,
    },
    capability::{AUDIO_CAPTURE, Retention, TRANSCRIBE},
    classification::Labels,
    inference::{Cancellation, ErrorCode, InferenceError, Result},
};

use crate::{
    Engine, OperationGuard,
    policy::{Operation, Permission, Session},
    visual::Observation,
};

pub const MICROPHONE_LEASE: Duration = Duration::from_secs(MAX_RECORDING_SECONDS as u64 + 4);

#[derive(Clone, Copy)]
pub enum SpeechPurpose {
    Dictation,
    Interpreter,
    LiveVoice,
}

impl SpeechPurpose {
    fn as_str(self) -> &'static str {
        match self {
            Self::Dictation => "chat-dictation",
            Self::Interpreter => "interpreter-turn",
            Self::LiveVoice => "live-voice",
        }
    }
}

pub struct MicrophoneObservation(Observation);

impl MicrophoneObservation {
    pub fn is_live(&self) -> bool {
        self.0.check()
    }
}

/// A verified model held under the shared inference gate. The Chat and
/// embedding models keep their existing selection and loaded state.
pub struct SpeechModel {
    pub file: File,
    _lease: OperationGuard,
}

impl Engine {
    pub fn authorize_microphone(
        &self,
        cancellation: Cancellation,
    ) -> Result<MicrophoneObservation> {
        self.authorize_microphone_for(cancellation, SpeechPurpose::Dictation)
    }

    pub fn authorize_microphone_for(
        &self,
        cancellation: Cancellation,
        purpose: SpeechPurpose,
    ) -> Result<MicrophoneObservation> {
        self.authorize_observation(
            cancellation,
            AUDIO_CAPTURE,
            purpose.as_str(),
            microphone_labels(),
            MICROPHONE_LEASE,
        )
        .map(MicrophoneObservation)
        .map_err(|_| {
            InferenceError::new(
                ErrorCode::PolicyDenied,
                "Microphone observation was not authorized.",
            )
        })
    }

    pub fn open_speech_model(&self, cancel: &Cancellation) -> Result<SpeechModel> {
        let lease = self.reserve()?;
        Ok(SpeechModel {
            file: self.verified_recognition_file(cancel)?,
            _lease: lease,
        })
    }

    pub(crate) fn verified_recognition_file(&self, cancel: &Cancellation) -> Result<File> {
        if self
            .platform
            .available_memory()
            .is_some_and(|bytes| bytes < 512 * 1024 * 1024)
        {
            return Err(InferenceError::new(
                ErrorCode::MemoryLimit,
                "Voice input needs more free memory. Close another application and try again.",
            ));
        }
        if !self.speech_model_installed()? {
            return Err(InferenceError::new(
                ErrorCode::NoModel,
                "Install Whisper Base in Models to use voice input.",
            ));
        }
        self.open_verified_speech_model(cancel)
    }

    pub fn transcribe(
        &self,
        recording: CapturedAudio,
        recognizer: &dyn SpeechRecognizer,
        language: Option<&str>,
        cancellation: Cancellation,
    ) -> Result<(SpeechText, Labels)> {
        self.transcribe_for(
            recording,
            recognizer,
            language,
            cancellation,
            SpeechPurpose::Dictation,
        )
    }

    pub fn transcribe_for(
        &self,
        recording: CapturedAudio,
        recognizer: &dyn SpeechRecognizer,
        language: Option<&str>,
        cancellation: Cancellation,
        purpose: SpeechPurpose,
    ) -> Result<(SpeechText, Labels)> {
        let session = Session::new(cancellation.clone());
        let operation = Operation::local(
            &session,
            TRANSCRIBE,
            purpose.as_str(),
            recording.labels.clone(),
            Retention::Session,
        );
        self.policy
            .authorize_local(Permission::Process, &operation)
            .map_err(|_| {
                InferenceError::new(
                    ErrorCode::PolicyDenied,
                    "Local speech processing was not authorized.",
                )
            })?;
        let normalized = recording.normalize().map_err(|error| {
            let message = match error {
                AudioError::Silence => "The recording was too quiet for speech recognition.",
                AudioError::Incomplete => {
                    "The microphone delivered too little audio. Record a longer phrase."
                }
                AudioError::UnsupportedFormat => {
                    "This microphone returned an unsupported audio format."
                }
                AudioError::TooLong => "The audio exceeded the recording limit.",
            };
            InferenceError::new(ErrorCode::InvalidConfig, message)
        })?;
        drop(recording);
        let result = recognizer.recognize(&normalized, language, &cancellation)?;
        if cancellation.is_cancelled() {
            return Err(InferenceError::new(
                ErrorCode::Cancelled,
                "Dictation was cancelled.",
            ));
        }
        if result.text.trim().is_empty() {
            return Err(InferenceError::new(
                ErrorCode::InvalidConfig,
                "No speech was recognized. Try again closer to the microphone.",
            ));
        }
        Ok((result, transcript_labels(&normalized.labels)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_core::classification::{AUDIO_MIC, TRANSCRIPT, TRANSCRIPT_OTHERS};

    #[test]
    fn microphone_observation_and_transcription_have_independent_authority() {
        let engine = crate::tests::harness().engine;
        let cancellation = Cancellation::default();
        let observation = engine.authorize_microphone(cancellation.clone()).unwrap();
        assert!(observation.is_live());
        cancellation.cancel();
        assert!(!observation.is_live());
        assert!(engine.authorize_microphone(cancellation).is_err());

        let session = Session::new(Cancellation::default());
        let operation = Operation::local(
            &session,
            TRANSCRIBE,
            "chat-dictation",
            microphone_labels(),
            Retention::Session,
        );
        let policy = engine.intelligence_policy();
        assert!(
            policy
                .authorize_local(Permission::Process, &operation)
                .is_ok()
        );
        assert!(
            policy
                .authorize_local(Permission::Retain, &operation)
                .is_err()
        );

        let labels = transcript_labels(&microphone_labels());
        for class in [AUDIO_MIC, TRANSCRIPT, TRANSCRIPT_OTHERS] {
            assert!(labels.contains(class));
        }
    }
}
