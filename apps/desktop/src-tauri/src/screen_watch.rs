//! What a screen watch needs from this host: the bundled vision helper, the
//! installed and verified vision model, and the local text recogniser.

use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use agent_core::{
    inference::{ErrorCode, InferenceError, Result},
    vision::{ScreenReader, VisionFrame, WatchedVision},
};
use agent_tools::{ocr::Tesseract, screen_text::ScreenOcr};
use agent_vision_worker::host::{ModelFiles, VisionWorker};
use engine::{Engine, live::watch::VisionLoader};
use zeroize::Zeroizing;

const HELPER: &str = "agent-vision-worker";

/// The helper beside `executable`, which is where a development build and an
/// installed package both put it. Nothing else is searched.
fn helper_beside(executable: &Path) -> Option<PathBuf> {
    let helper = executable.parent()?.join(HELPER);
    helper.is_file().then_some(helper)
}

fn executable() -> Result<PathBuf> {
    let app = std::env::current_exe().map_err(|_| missing())?;
    // A test program sits below the directory the helper is built into.
    #[cfg(test)]
    let app = {
        let built = app
            .ancestors()
            .find(|path| path.ends_with("release") || path.ends_with("debug"));
        built.map_or(app.clone(), |directory| directory.join("app"))
    };
    helper_beside(&app).ok_or_else(missing)
}

fn missing() -> InferenceError {
    InferenceError::new(
        ErrorCode::UnsupportedCapability,
        "The screen model's runtime is missing from this build.",
    )
}

/// Used when no recogniser is installed: every answer then says it rests on
/// the picture alone.
struct Unreadable;

impl ScreenReader for Unreadable {
    fn engine(&self) -> &str {
        "none"
    }

    fn read(&mut self, _: &VisionFrame, _: &dyn Fn() -> Result<()>) -> Result<Zeroizing<String>> {
        Err(InferenceError::new(
            ErrorCode::UnsupportedCapability,
            "No text recogniser is installed.",
        ))
    }
}

/// Prepare the model of one watch. Nothing is downloaded: the model must
/// already be installed, and its files are verified before the helper gets
/// them.
pub(crate) fn loader(engine: Arc<Engine>) -> VisionLoader {
    Box::new(move |cancellation| {
        let helper = executable()?;
        if !engine.screen_vision_installed()? {
            return Err(InferenceError::new(
                ErrorCode::UnsupportedCapability,
                "The screen vision model isn't installed. Download it under Models, then start \
                 watching again.",
            ));
        }
        let files = engine.open_verified_vision_model(cancellation)?;
        let model: Box<dyn WatchedVision> = Box::new(VisionWorker::new(
            helper,
            ModelFiles {
                id: files.id.to_owned(),
                model: files.model,
                projector: files.projector,
            },
        ));
        let reader: Box<dyn ScreenReader> = match Tesseract::discover() {
            Some(tesseract) => Box::new(ScreenOcr::new(tesseract)),
            None => Box::new(Unreadable),
        };
        Ok((model, reader))
    })
}
