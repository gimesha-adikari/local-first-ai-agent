//! Classified, request-based text translation.

use serde::{Deserialize, Serialize};

use crate::{
    capability::{Locality, Retention},
    chat::ModelId,
    classification::{Classified, Labels},
    inference::Cancellation,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct Language {
    pub code: &'static str,
    pub name: &'static str,
}

pub const LANGUAGES: &[Language] = &[
    Language {
        code: "en",
        name: "English",
    },
    Language {
        code: "es",
        name: "Spanish",
    },
    Language {
        code: "fr",
        name: "French",
    },
    Language {
        code: "de",
        name: "German",
    },
    Language {
        code: "it",
        name: "Italian",
    },
    Language {
        code: "pt",
        name: "Portuguese",
    },
    Language {
        code: "ar",
        name: "Arabic",
    },
    Language {
        code: "hi",
        name: "Hindi",
    },
    Language {
        code: "ja",
        name: "Japanese",
    },
    Language {
        code: "ko",
        name: "Korean",
    },
    Language {
        code: "zh",
        name: "Chinese",
    },
];

impl Language {
    pub fn find(code: &str) -> Option<Self> {
        LANGUAGES
            .iter()
            .copied()
            .find(|language| language.code == code)
    }
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TranslationOffer {
    pub model_id: ModelId,
    pub model: &'static str,
    pub name: &'static str,
    pub provider: &'static str,
    pub locality: Locality,
    /// Any two distinct languages in this list form a declared direction.
    /// Generating an answer does not establish its accuracy.
    pub languages: Vec<Language>,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TranslationSelection {
    pub model_id: ModelId,
    pub target_language: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TranslationPurpose {
    LiveCaptions,
    Interpreter,
    Text,
}

impl TranslationPurpose {
    pub fn policy_purpose(self) -> &'static str {
        match self {
            Self::LiveCaptions => "caption-translation",
            Self::Interpreter => "interpreter-translation",
            Self::Text => "text-translation",
        }
    }
}

pub struct TranslationRequest {
    pub text: Classified<String>,
    /// Resolved explicitly by the caller or supplied by the recognizer.
    pub source_language: Language,
    pub selection: TranslationSelection,
    pub purpose: TranslationPurpose,
    pub cancellation: Cancellation,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TranslationReceipt {
    pub provider: &'static str,
    pub model: &'static str,
    pub model_id: ModelId,
    pub locality: Locality,
    pub purpose: TranslationPurpose,
    pub source_language: Language,
    pub target_language: Language,
    pub labels: Labels,
    pub authorization: &'static str,
    pub retention: Retention,
    pub input_tokens: usize,
    pub output_tokens: u32,
    pub generation_ms: u64,
    pub output_tokens_per_second: f64,
}

pub struct TranslationResult {
    pub text: Classified<String>,
    pub receipt: TranslationReceipt,
}
