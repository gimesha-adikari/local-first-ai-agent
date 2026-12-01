#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod agent;
mod attachments;
mod bundled_model;
mod camera;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod caption_windows;
mod captions;
mod capture;
mod chat_context;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod cloud_voice;
mod commands;
mod credentials;
mod database_keyring;
mod database_startup;
#[cfg(all(test, target_os = "linux"))]
mod desktop_acceptance;
mod downloads;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod interpreter;
mod knowledge;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod kokoro_process;
mod live;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod live_voice;
mod model_files;
mod panel;
mod platform;
mod portal_bus;
mod providers;
mod research;
mod screen_watch;
mod semantic;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod speech_output;
#[cfg(target_os = "linux")]
mod speech_process;
mod summon;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod translation;
#[cfg(all(test, target_os = "linux"))]
mod vision_download_acceptance;
#[cfg(target_os = "linux")]
mod voice;

use std::{path::Path, sync::Arc};

use agent::*;
use commands::*;
use engine::Engine;
use inference::{InferenceWorker, LlamaProvider};
use storage::SqliteStore;
use tauri::Manager;

fn main() {
    let instance = match summon::claim() {
        Ok(Some(instance)) => instance,
        Ok(None) => return,
        Err(error) => {
            eprintln!("Could not start the desktop application: {error}");
            std::process::exit(1)
        }
    };
    run_desktop_instance(
        tauri::Builder::default(),
        || InferenceWorker::spawn(LlamaProvider::default),
        Some(instance),
        database_startup::open_native,
    );
}

#[cfg(test)]
fn run_desktop(
    builder: tauri::Builder<tauri::Wry>,
    spawn_worker: impl FnOnce() -> agent_core::inference::Result<InferenceWorker> + Send + 'static,
) {
    run_desktop_instance(builder, spawn_worker, None, database_startup::open_fixture)
}

fn run_desktop_instance(
    builder: tauri::Builder<tauri::Wry>,
    spawn_worker: impl FnOnce() -> agent_core::inference::Result<InferenceWorker> + Send + 'static,
    instance: Option<summon::Instance>,
    open_database: fn(&Path) -> Option<(SqliteStore, database_startup::DatabaseAccess)>,
) {
    builder
        .register_uri_scheme_protocol("glance-crop", panel::crop_protocol)
        .register_uri_scheme_protocol("attachment-preview", attachments::preview_protocol)
        .register_uri_scheme_protocol("camera-preview", camera::preview_protocol)
        .setup(move |app| {
            let path = app
                .path()
                .app_local_data_dir()?
                .join("chat/conversations.sqlite3");
            let Some((database, access)) = open_database(&path) else {
                app.handle().exit(1);
                return Ok(());
            };
            let worker = Arc::new(spawn_worker()?);
            let engine = Arc::new(Engine::with_network(
                Arc::new(platform::TauriPlatform(app.handle().clone())),
                worker,
                database,
                path,
                Arc::new(credentials::SecretServiceStore),
                engine::network::BoundaryConfig::default(),
            )?);
            let agent = Arc::new(
                AgentSession::new().map_err(|error| std::io::Error::other(error.message))?,
            );
            app.manage(Desktop { engine, agent });
            app.manage(panel::Panel::default());
            app.manage(live::LiveDesk::default());
            #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
            app.manage(live_voice::VoiceDesk::default());
            #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
            app.manage(cloud_voice::commands::CloudDesk::default());
            app.manage(camera::CameraDesk::default());
            #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
            app.manage(captions::linux::CaptionsDesk::default());
            #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
            app.manage(interpreter::InterpreterDesk::default());
            #[cfg(target_os = "linux")]
            app.manage(voice::VoiceDesk::default());
            #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
            app.manage(speech_output::SpeechDesk::default());
            app.manage(access);
            let main_config = app
                .config()
                .app
                .windows
                .iter()
                .find(|window| window.label == "main")
                .expect("main window configuration");
            let _main = tauri::WebviewWindowBuilder::from_config(app, main_config)?.build()?;
            #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
            live_voice::observe_window(&_main)?;
            #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
            cloud_voice::commands::observe_window(&_main)?;
            panel::prewarm(app.handle());
            summon::install(app.handle(), instance);
            Ok(())
        })
        .on_window_event(|window, event| {
            if window.label() == "main"
                && matches!(event, tauri::WindowEvent::Destroyed)
                && let Some(desk) = window.try_state::<live::LiveDesk>()
            {
                desk.cancel_owner();
            }
            #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
            if window.label() == "main"
                && let Some(source) = live_voice::window_event_loss(event)
                && let Some(desk) = window.try_state::<live_voice::VoiceDesk>()
            {
                desk.lose_indicator(source);
            }
            #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
            if window.label() == "main"
                && let Some(source) = live_voice::window_event_loss(event)
                && let Some(desk) = window.try_state::<cloud_voice::commands::CloudDesk>()
            {
                desk.window_lost(source);
            }
            #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
            if window.label() == "interpreter"
                && let Some(interpreter) = window.try_state::<interpreter::InterpreterDesk>()
            {
                match event {
                    tauri::WindowEvent::Focused(false) => interpreter.lose_focus(),
                    tauri::WindowEvent::Destroyed => {
                        interpreter.close(&window.state::<speech_output::SpeechDesk>())
                    }
                    _ => {}
                }
            }
            #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
            if window.label() == "main"
                && matches!(event, tauri::WindowEvent::Destroyed)
                && let Some(speech) = window.try_state::<speech_output::SpeechDesk>()
            {
                speech.cancel_owner("main");
            }
            #[cfg(target_os = "linux")]
            if window.label() == "main"
                && matches!(
                    event,
                    tauri::WindowEvent::Focused(false) | tauri::WindowEvent::Destroyed
                )
                && let Some(voice) = window.try_state::<voice::VoiceDesk>()
            {
                voice.cancel_active();
            }
        })
        .invoke_handler(tauri::generate_handler![
            summon::shortcut_status,
            summon::configure_shortcut,
            panel::glance_show,
            live::live_session_open,
            live::live_session_close,
            live::live_session_renew_screen,
            live::live_session_status,
            live::screen_ask,
            live::screen_ask_cancel,
            #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
            live_voice::voice_conversation_setup,
            #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
            live_voice::voice_conversation_start,
            #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
            live_voice::voice_conversation_update,
            #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
            live_voice::voice_conversation_control,
            #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
            cloud_voice::commands::cloud_voice_settings,
            #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
            cloud_voice::commands::cloud_voice_settings_save,
            #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
            cloud_voice::commands::cloud_voice_key_status,
            #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
            cloud_voice::commands::cloud_voice_key_enter,
            #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
            cloud_voice::commands::cloud_voice_key_delete,
            #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
            cloud_voice::commands::cloud_voice_propose,
            #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
            cloud_voice::commands::cloud_voice_discard,
            #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
            cloud_voice::commands::cloud_voice_approve,
            #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
            cloud_voice::commands::cloud_voice_start,
            #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
            cloud_voice::commands::cloud_voice_update,
            #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
            cloud_voice::commands::cloud_voice_control,
            #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
            cloud_voice::commands::cloud_voice_renew,
            #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
            cloud_voice::commands::cloud_voice_receipts,
            captions::captions_open,
            captions::interpreter_open,
            #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
            interpreter::interpreter_setup,
            #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
            interpreter::interpreter_start,
            #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
            interpreter::interpreter_update,
            #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
            interpreter::interpreter_control,
            #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
            speech_output::interpreter_play,
            #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
            translation::translation_offers,
            #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
            captions::linux::captions_translation,
            #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
            captions::linux::captions_setup,
            #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
            captions::linux::captions_pin,
            #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
            captions::linux::captions_start,
            #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
            captions::linux::captions_control,
            #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
            captions::linux::captions_update,
            panel::glance_state,
            panel::glance_clipboard,
            panel::glance_run,
            panel::glance_stop,
            panel::glance_copy,
            panel::glance_remember,
            panel::glance_dismiss,
            panel::glance_open_main,
            panel::screen::glance_capture,
            panel::screen::glance_capture_clear,
            panel::screen::glance_ocr,
            panel::screen::glance_estimate,
            panel::screen::glance_camera,
            panel::screen::glance_camera_confirm,
            panel::screen::glance_camera_discard,
            panel::screen::glance_search,
            panel::screen::glance_search_open,
            panel::screen::glance_visual_settings,
            bootstrap,
            database_startup::database_recovery_key,
            list_conversations,
            get_conversation,
            create_conversation,
            rename_conversation,
            set_system_prompt,
            delete_conversation,
            send_message,
            regenerate,
            continue_chat,
            chat_continuation_remaining,
            recommended_chat_settings,
            stop_generation,
            choose_model,
            list_models,
            downloads::model_catalog,
            downloads::start_model_download,
            downloads::cancel_model_download,
            downloads::finish_model_installation,
            downloads::remove_model_download,
            downloads::use_downloaded_embedding,
            load_model,
            save_model_settings,
            reset_model_settings,
            unload_model,
            save_preferences,
            inference_status,
            bundled_model::prepare_bundled_model,
            start_agent_task,
            start_agent_turn,
            agent::agent_conversation::get_unified_conversation,
            agent::agent_conversation::get_active_agent_turn,
            cancel_agent_task,
            respond_agent_approval,
            list_agent_tasks,
            get_agent_task,
            choose_agent_file,
            choose_agent_directory,
            list_agent_scopes,
            revoke_agent_scope,
            knowledge::knowledge_start_import,
            knowledge::knowledge_reimport,
            knowledge::knowledge_import_status,
            knowledge::knowledge_cancel_import,
            knowledge::knowledge_list_documents,
            chat_context::chat_supplied_evidence,
            chat_context::chat_resolve_evidence,
            chat_context::memory_page,
            knowledge::knowledge_library,
            knowledge::knowledge_get_document,
            knowledge::knowledge_delete_document,
            knowledge::knowledge_search,
            semantic::knowledge_embedding_status,
            semantic::knowledge_choose_embedding_model,
            semantic::knowledge_unload_embedding_model,
            semantic::knowledge_embedding_coverage,
            semantic::knowledge_reindex,
            semantic::knowledge_index_progress,
            semantic::knowledge_cancel_index,
            semantic::knowledge_retrieve,
            chat_context::chat_source_references,
            chat_context::chat_resolve_source,
            chat_context::memory_retrieval_enabled,
            chat_context::memory_set_retrieval_enabled,
            chat_context::memory_create,
            chat_context::memory_list,
            chat_context::memory_edit,
            chat_context::memory_delete,
            chat_context::memory_clear,
            providers::provider_list,
            providers::provider_save,
            providers::provider_delete,
            providers::provider_test,
            providers::provider_enter_credential,
            providers::provider_delete_credential,
            providers::intelligence_settings,
            providers::set_intelligence_settings,
            research::web_research_settings,
            research::web_research_save,
            research::web_research_enter_key,
            research::web_research_delete_key,
            research::chat_web_research,
            research::web_research_open,
            attachments::attachment_choose,
            attachments::attachment_list,
            attachments::attachment_cancel,
            attachments::attachment_remove,
            attachments::attachment_set_retention,
            attachments::chat_attachment_evidence,
            attachments::attachment_text,
            #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
            speech_output::speech_settings,
            #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
            speech_output::speech_play,
            #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
            speech_output::speech_control,
            #[cfg(target_os = "linux")]
            voice::voice_setup,
            #[cfg(target_os = "linux")]
            voice::voice_start,
            #[cfg(target_os = "linux")]
            voice::voice_heartbeat,
            #[cfg(target_os = "linux")]
            voice::voice_stop,
            #[cfg(target_os = "linux")]
            voice::voice_cancel,
            camera::camera_capture,
            camera::camera_cancel,
            camera::camera_discard,
            camera::camera_attach,
            camera::visual_settings,
            camera::visual_settings_save,
        ])
        .run(tauri::generate_context!())
        .expect("failed to run the desktop application");
}
