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

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    struct Layout(PathBuf);

    impl Layout {
        fn new(name: &str) -> Self {
            let root =
                std::env::temp_dir().join(format!("screen-helper-{name}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&root);
            fs::create_dir_all(&root).expect("layout directory");
            Self(root)
        }

        fn file(&self, path: &str) -> PathBuf {
            let path = self.0.join(path);
            fs::create_dir_all(path.parent().expect("parent")).expect("directory");
            fs::write(&path, b"").expect("file");
            path
        }
    }

    impl Drop for Layout {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn the_helper_is_found_beside_the_app_in_development_and_installed_layouts() {
        let layout = Layout::new("found");
        for directory in ["target/debug", "target/release", "usr/bin"] {
            let app = layout.file(&format!("{directory}/local-first-ai-agent"));
            let helper = layout.file(&format!("{directory}/{HELPER}"));
            assert_eq!(helper_beside(&app), Some(helper), "{directory}");
        }
    }

    #[test]
    fn nothing_but_a_file_beside_the_app_is_taken_as_the_helper() {
        let layout = Layout::new("missing");
        let app = layout.file("target/debug/local-first-ai-agent");
        // Another profile's helper, one in a subdirectory and a directory.
        layout.file(&format!("target/release/{HELPER}"));
        layout.file(&format!("target/debug/deps/{HELPER}"));
        assert_eq!(helper_beside(&app), None);
        fs::create_dir(app.with_file_name(HELPER)).expect("directory");
        assert_eq!(helper_beside(&app), None);
    }

    #[test]
    fn development_and_release_builds_put_the_helper_beside_the_app() {
        let config: serde_json::Value =
            serde_json::from_str(include_str!("../tauri.conf.json")).expect("configuration");
        for (command, build) in [
            (
                "beforeDevCommand",
                "cargo build --locked -p agent-vision-worker",
            ),
            (
                "beforeBuildCommand",
                "cargo build --release --locked -p agent-vision-worker",
            ),
        ] {
            let command = config["build"][command].as_str().expect("command");
            assert!(command.contains(build), "{command}");
        }
    }

    #[test]
    fn the_debian_package_installs_every_helper_where_the_resolvers_look() {
        let config: serde_json::Value =
            serde_json::from_str(include_str!("../tauri.deb.conf.json")).expect("configuration");
        let files = config["bundle"]["linux"]["deb"]["files"]
            .as_object()
            .expect("files");
        for (installed, built) in [
            ("/usr/bin/agent-vision-worker", "agent-vision-worker"),
            ("/usr/bin/agent-speech-worker", "agent-speech-worker"),
            (
                "/usr/bin/agent-kokoro-runtime/agent-kokoro-worker",
                "agent-kokoro-runtime/agent-kokoro-worker",
            ),
            (
                "/usr/bin/agent-kokoro-runtime/libsherpa-onnx-c-api.so",
                "agent-kokoro-runtime/libsherpa-onnx-c-api.so",
            ),
            (
                "/usr/bin/agent-kokoro-runtime/libonnxruntime.so",
                "agent-kokoro-runtime/libonnxruntime.so",
            ),
        ] {
            let source = files[installed].as_str().expect(installed);
            assert_eq!(source, format!("../../../target/release/{built}"));
        }
        // Resolvers look beside the installed executable, as in /usr/bin.
        let app = Path::new("/usr/bin/local-first-ai-agent");
        assert_eq!(
            app.parent(),
            Path::new("/usr/bin/agent-vision-worker").parent()
        );
        // No model weights travel in the package.
        assert!(
            files
                .keys()
                .all(|path| !path.contains("model") && !path.ends_with(".gguf"))
        );
    }
}
