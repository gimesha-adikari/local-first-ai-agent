//! Shared IPC views for the two local translation surfaces.

use agent_core::{
    inference::{ErrorCode, InferenceError, Result},
    translation::{TranslationOffer, TranslationReceipt, TranslationResult},
};
use serde::Serialize;
use tauri::{State, WebviewWindow};

use crate::commands::Desktop;

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TranslationView {
    pub(crate) text: String,
    pub(crate) receipt: TranslationReceipt,
    latency_ms: u64,
}

impl TranslationView {
    pub(crate) fn new(result: TranslationResult, latency_ms: u64) -> Self {
        Self {
            text: result.text.into_parts().0,
            receipt: result.receipt,
            latency_ms,
        }
    }
}

#[tauri::command]
pub(crate) fn translation_offers(
    window: WebviewWindow,
    desktop: State<'_, Desktop>,
) -> Result<Vec<TranslationOffer>> {
    if !matches!(window.label(), "captions" | "interpreter") {
        return Err(InferenceError::new(
            ErrorCode::PolicyDenied,
            "Open a translation window first.",
        ));
    }
    desktop.engine.translation_offers()
}
