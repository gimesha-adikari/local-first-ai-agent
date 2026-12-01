//! Native caption-window ownership, ephemeral state and capture supervision.

use agent_core::inference::{ErrorCode, InferenceError, Result};
use tauri::WebviewWindow;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
use tauri::{Manager, WebviewUrl, WebviewWindowBuilder};

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
const LABEL: &str = "captions";

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod x11;

fn error(code: ErrorCode, message: &str) -> InferenceError {
    InferenceError::new(code, message)
}

#[tauri::command]
pub(crate) async fn captions_open(window: WebviewWindow) -> Result<()> {
    // A new window would take the focus a cloud voice session depends on.
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    window
        .state::<crate::speech_output::SpeechDesk>()
        .cloud_free()?;
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    return open_audio_window(
        window,
        LABEL,
        "Live captions",
        (516.0, 510.0),
        linux::observe_window,
    )
    .await;
    #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
    return unsupported_window(window);
}

#[tauri::command]
pub(crate) async fn interpreter_open(window: WebviewWindow) -> Result<()> {
    // A new window would take the focus a cloud voice session depends on.
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    window
        .state::<crate::speech_output::SpeechDesk>()
        .cloud_free()?;
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    return open_audio_window(
        window,
        "interpreter",
        "Interpreter",
        (558.0, 620.0),
        |pane| {
            pane.state::<crate::interpreter::InterpreterDesk>().open();
            Ok(())
        },
    )
    .await;
    #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
    return unsupported_window(window);
}

#[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
fn unsupported_window(_: WebviewWindow) -> Result<()> {
    Err(error(
        ErrorCode::UnsupportedCapability,
        "This audio window is available on the Linux x86-64 desktop.",
    ))
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
async fn open_audio_window(
    window: WebviewWindow,
    label: &'static str,
    title: &'static str,
    size: (f64, f64),
    initialize: impl FnOnce(&WebviewWindow) -> tauri::Result<()> + Send + 'static,
) -> Result<()> {
    if window.label() != "main" {
        return Err(error(
            ErrorCode::PolicyDenied,
            "Open the audio window from the main window.",
        ));
    }
    let app = window.app_handle().clone();
    let (send, receive) = tokio::sync::oneshot::channel();
    let failed = || error(ErrorCode::WorkerStopped, "The audio window could not open.");
    window
        .run_on_main_thread(move || {
            let result = if let Some(pane) = app.get_webview_window(label) {
                pane.show().and_then(|()| pane.set_focus())
            } else {
                let query = format!("{label}=1");
                WebviewWindowBuilder::new(
                    &app,
                    label,
                    WebviewUrl::App(format!("index.html?{query}").into()),
                )
                .title(title)
                .visible(false)
                .inner_size(size.0, size.1)
                .min_inner_size(300.0, 320.0)
                .on_navigation(move |url| {
                    let local = url.scheme() == "tauri" && url.host_str() == Some("localhost");
                    let dev = cfg!(debug_assertions)
                        && url.scheme() == "http"
                        && url.host_str() == Some("127.0.0.1")
                        && url.port() == Some(1420);
                    (local || dev)
                        && matches!(url.path(), "/" | "/index.html")
                        && url.query() == Some(query.as_str())
                })
                .on_new_window(|_, _| tauri::webview::NewWindowResponse::Deny)
                .build()
                .and_then(|pane| {
                    initialize(&pane)?;
                    pane.show()?;
                    pane.set_focus()
                })
            };
            let _ = send.send(result);
        })
        .map_err(|_| failed())?;
    receive
        .await
        .ok()
        .and_then(std::result::Result::ok)
        .ok_or_else(failed)
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub(crate) mod linux;

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod translation;
