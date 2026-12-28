mod application;
mod commands;
pub mod domain;
pub mod error;
pub mod integration;
mod persistence;
mod platform;
mod window;

use std::sync::Arc;

use tauri::{
    Manager,
    http::{Response, StatusCode, header},
};

pub fn run() {
    tauri::Builder::default()
        // A second copy would claim the same queued downloads and mark the running
        // ones interrupted, so launching again focuses the open window instead.
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
            if let Some(window) = app.get_webview_window("main") {
                let _ = window.unminimize();
                let _ = window.show();
                let _ = window.set_focus();
            }
        }))
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        // Saved thumbnails, addressed by job ID: thumb://localhost/<id>
        // (http://thumb.localhost/<id> on Windows).
        .register_asynchronous_uri_scheme_protocol("thumb", |context, request, responder| {
            let app = context.app_handle().clone();
            let job_id = request.uri().path().trim_start_matches('/').to_owned();
            tauri::async_runtime::spawn(async move {
                let image = match app.try_state::<Arc<application::AppService>>() {
                    Some(service) => service.thumbnail(&job_id).await,
                    None => None,
                };
                let response = match image {
                    Some((bytes, mime)) => Response::builder()
                        .header(header::CONTENT_TYPE, mime)
                        .header(header::CACHE_CONTROL, "max-age=31536000, immutable")
                        .body(bytes),
                    None => Response::builder()
                        .status(StatusCode::NOT_FOUND)
                        .body(Vec::new()),
                };
                responder.respond(response.expect("static thumbnail response"));
            });
        })
        .setup(|app| {
            let data_dir = app
                .path()
                .app_data_dir()
                .map_err(|error| Box::<dyn std::error::Error>::from(error.to_string()))?;
            let service = tauri::async_runtime::block_on(application::AppService::new(
                app.handle().clone(),
                data_dir,
            ))
            .map_err(|error| Box::<dyn std::error::Error>::from(error.to_string()))?;
            tauri::async_runtime::block_on(service.start())
                .map_err(|error| Box::<dyn std::error::Error>::from(error.to_string()))?;
            let settings = tauri::async_runtime::block_on(service.settings());
            app.manage(service);
            window::open(app.handle(), &settings)?;
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            commands::initialize_app,
            commands::probe_media,
            commands::cancel_probe,
            commands::enqueue_download,
            commands::cancel_job,
            commands::retry_job,
            commands::remove_queue_job,
            commands::remove_unstopped_jobs,
            commands::clear_completed_jobs,
            commands::reorder_job,
            commands::set_queue_paused,
            commands::save_settings,
            commands::remember_download_directory,
            commands::refresh_dependencies,
            commands::update_engine,
            commands::check_app_update,
            commands::install_app_update,
            commands::refresh_hardware_acceleration,
            commands::job_diagnostics,
            commands::remove_history_entry,
            commands::trash_job_output,
            commands::open_job_output,
            commands::reveal_job_output,
        ])
        .build(tauri::generate_context!())
        .expect("error while building yt-dlp Desktop")
        .run(|app, event| {
            // Stop downloads and conversions so none outlive the window.
            if let tauri::RunEvent::Exit = event
                && let Some(service) = app.try_state::<Arc<application::AppService>>()
            {
                tauri::async_runtime::block_on(service.shutdown());
            }
        });
}
