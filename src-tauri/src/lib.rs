pub mod commands;
pub mod scheduler;
pub mod tray;

// Re-exported so existing `crate::store::…` / `crate::rclone::…` paths in
// commands/scheduler/tray keep compiling unchanged — the actual modules now
// live in the trawl-core crate (shared with trawl-cli).
pub use trawl_core::{models, pcloud, rclone, store};

use commands::AppState;
use tauri::{Emitter, Manager};

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(tauri_plugin_process::init())
        .plugin(tauri_plugin_autostart::init(
            tauri_plugin_autostart::MacosLauncher::LaunchAgent,
            None,
        ))
        .setup(|app| {
            // Resolve the platform-appropriate app data directory.
            let app_data_dir = app
                .path()
                .app_data_dir()
                .expect("failed to resolve app data dir");

            let state = AppState::new(&app_data_dir);
            app.manage(state);

            // System tray (menu bar) icon + menu.
            if let Err(e) = tray::build_tray(app.handle()) {
                eprintln!("failed to build tray: {e}");
            }

            // Background auto-sync scheduler — ticks while the app is running
            // (window open or in the tray) and pulls due mappings.
            let handle = app.handle().clone();
            tauri::async_runtime::spawn(scheduler::run_scheduler(handle));

            // Drive folders saved before name lookup worked show as "Drive
            // folder": fetch their real names in the background, then refresh.
            let handle = app.handle().clone();
            std::thread::spawn(move || {
                let state = handle.state::<AppState>();
                let remote = state.remote.lock().unwrap().clone();
                let resolve = |id: &str| {
                    rclone::resolve_source_name(&remote, models::SourceKind::FolderId, Some(id))
                };
                if store::backfill_source_names(&state.mappings_file, resolve) {
                    let _ = handle.emit(models::STATE_CHANGED_EVENT, ());
                }
            });

            // Linux: if WebKit's renderer process dies (crash, killed), the
            // window goes blank and never recovers on its own. Reload instead,
            // unless it died again soon after the last reload: then it can't
            // start at all (e.g. no usable EGL/GPU), and reloading would only
            // crash-loop, leaving a core dump every few seconds.
            #[cfg(target_os = "linux")]
            if let Some(w) = app.get_webview_window("main") {
                let _ = w.with_webview(|wv| {
                    use std::{
                        cell::Cell,
                        time::{Duration, Instant},
                    };
                    use webkit2gtk::WebViewExt;
                    let last_reload: Cell<Option<Instant>> = Cell::new(None);
                    wv.inner().connect_web_process_terminated(move |view, reason| {
                        let now = Instant::now();
                        if last_reload
                            .get()
                            .is_some_and(|t| now.duration_since(t) < Duration::from_secs(30))
                        {
                            eprintln!(
                                "webview renderer terminated ({reason:?}) again within 30s; not reloading"
                            );
                            return;
                        }
                        eprintln!("webview renderer terminated ({reason:?}); reloading");
                        last_reload.set(Some(now));
                        view.reload();
                    });
                });
            }

            Ok(())
        })
        .on_window_event(|window, event| {
            // Close-to-tray: hide instead of quitting when enabled.
            tray::on_window_event(window, event);
        })
        .invoke_handler(tauri::generate_handler![
            commands::detect_connection,
            commands::connect_drive,
            commands::get_library_root,
            commands::pick_library_root,
            commands::list_source_folders,
            commands::resolve_source_name,
            commands::list_local_folders,
            commands::create_local_folder,
            commands::local_path_exists,
            commands::open_mapping_folder,
            commands::list_mapping_dir,
            commands::storage_usage,
            commands::get_open_at_login,
            commands::set_open_at_login,
            commands::load_mappings,
            commands::save_mappings,
            commands::delete_mapping,
            commands::set_mapping_auto_sync,
            commands::set_mapping_skip_shortcuts,
            commands::set_mapping_protect_local_edits,
            commands::get_settings,
            commands::set_settings,
            commands::start_sync,
            commands::cancel_sync,
            commands::read_clipboard_text,
        ])
        .build(tauri::generate_context!())
        .expect("error while building tauri application")
        .run(|_app_handle, _event| {
            // macOS: clicking the Dock icon after close-to-tray re-opens the
            // window (otherwise a hidden-only window is hard to get back).
            // `Reopen` is a macOS-only `RunEvent` variant, so this handler must
            // be gated — matching it unconditionally fails to compile elsewhere.
            #[cfg(target_os = "macos")]
            if let tauri::RunEvent::Reopen { .. } = _event {
                if let Some(w) = _app_handle.get_webview_window("main") {
                    let _ = w.show();
                    let _ = w.unminimize();
                    let _ = w.set_focus();
                }
            }
        });
}
