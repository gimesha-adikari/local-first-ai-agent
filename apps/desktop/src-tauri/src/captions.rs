//! Native caption-window ownership, ephemeral state and capture supervision.

use agent_core::inference::{ErrorCode, InferenceError, Result};
use tauri::WebviewWindow;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
use tauri::{Manager, WebviewUrl, WebviewWindowBuilder};

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
const LABEL: &str = "captions";

fn error(code: ErrorCode, message: &str) -> InferenceError {
    InferenceError::new(code, message)
}

#[tauri::command]
pub(crate) async fn captions_open(window: WebviewWindow) -> Result<()> {
    if window.label() != "main" {
        return Err(error(
            ErrorCode::PolicyDenied,
            "Open Live captions from the main window.",
        ));
    }
    #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
    return Err(error(
        ErrorCode::UnsupportedCapability,
        "Live captions are available on the Linux x86-64 desktop.",
    ));
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    {
        let app = window.app_handle().clone();
        let (send, receive) = tokio::sync::oneshot::channel();
        window
            .run_on_main_thread(move || {
                let result = if let Some(captions) = app.get_webview_window(LABEL) {
                    captions.show().and_then(|()| captions.set_focus())
                } else {
                    let pane = WebviewWindowBuilder::new(
                        &app,
                        LABEL,
                        WebviewUrl::App("index.html?captions=1".into()),
                    )
                    .title("Live captions")
                    .visible(false)
                    .inner_size(516.0, 456.0)
                    .min_inner_size(300.0, 320.0)
                    .on_navigation(|url| {
                        let local = url.scheme() == "tauri" && url.host_str() == Some("localhost");
                        let dev = cfg!(debug_assertions)
                            && url.scheme() == "http"
                            && url.host_str() == Some("127.0.0.1")
                            && url.port() == Some(1420);
                        (local || dev)
                            && matches!(url.path(), "/" | "/index.html")
                            && url.query() == Some("captions=1")
                    })
                    .on_new_window(|_, _| tauri::webview::NewWindowResponse::Deny)
                    .build();
                    pane.and_then(|pane| {
                        linux::observe_window(&pane)?;
                        pane.show()?;
                        pane.set_focus()
                    })
                };
                let _ = send.send(result);
            })
            .map_err(|_| {
                error(
                    ErrorCode::WorkerStopped,
                    "The caption window could not open.",
                )
            })?;
        receive
            .await
            .ok()
            .and_then(std::result::Result::ok)
            .ok_or_else(|| {
                error(
                    ErrorCode::WorkerStopped,
                    "The caption window could not open.",
                )
            })
    }
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub(crate) mod linux;
