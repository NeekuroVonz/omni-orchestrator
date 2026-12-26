pub mod agents;
mod commands;
mod error;
pub mod memory;
pub mod models;
pub mod orchestrator;
pub mod perception;
pub mod security;

use tauri::menu::{MenuBuilder, MenuItemBuilder};
use tauri::tray::TrayIconBuilder;
use tauri::{App, AppHandle, Emitter, Manager, WindowEvent};
use tauri_plugin_global_shortcut::{GlobalShortcutExt, ShortcutState};
use tokio::sync::mpsc;

use commands::AppState;
use memory::db::Db;
use perception::RecorderState;
use security::permission_gate::{APPROVAL_TIMEOUT, GateEvent, PermissionGate};
use security::workspace::Workspace;

const PALETTE_SHORTCUT: &str = "CmdOrCtrl+Shift+Space";

pub fn run() -> tauri::Result<()> {
    let app = tauri::Builder::default()
        // Must be first, so a second launch stops before it does anything else.
        .plugin(tauri_plugin_single_instance::init(|app, _, _| {
            show_window(app)
        }))
        .plugin(tauri_plugin_dialog::init())
        .plugin(
            tauri_plugin_global_shortcut::Builder::new()
                .with_handler(|app, _, event| {
                    if event.state == ShortcutState::Pressed {
                        open_palette(app);
                    }
                })
                .build(),
        )
        .setup(setup)
        .on_window_event(|window, event| {
            // Closing keeps the app in the tray. Quit is in the tray menu.
            if let WindowEvent::CloseRequested { api, .. } = event {
                api.prevent_close();
                let _ = window.hide();
            }
        })
        .invoke_handler(tauri::generate_handler![
            commands::list_agents,
            commands::refresh_agents,
            commands::submit_request,
            commands::cancel_run,
            commands::list_runs,
            commands::get_run,
            commands::list_namespaces,
            commands::create_namespace,
            commands::delete_namespace,
            commands::search_memory,
            commands::list_facts,
            commands::memory_status,
            commands::set_memory_agent,
            commands::list_models,
            commands::download_model,
            commands::cancel_download,
            commands::recorder_state,
            commands::start_recording,
            commands::stop_recording,
            commands::cancel_transcription,
            commands::start_voice,
            commands::stop_voice,
            commands::list_meetings,
            commands::delete_meeting,
            commands::list_recordings,
            commands::transcribe_recording,
            commands::delete_recording,
            commands::scan_folder,
            commands::list_allowed_dirs,
            commands::add_allowed_dir,
            commands::remove_allowed_dir,
            commands::pick_folder,
            commands::list_pending_approvals,
            commands::resolve_approval,
            commands::list_audit_log,
            commands::rollback,
            commands::list_mcp_servers,
            commands::add_mcp_server,
            commands::remove_mcp_server,
            commands::list_skills,
            commands::draft_skill,
            commands::cancel_draft,
            commands::save_skill,
            commands::dry_run_skill,
            commands::activate_skill,
            commands::retire_skill,
            commands::observer_status,
            commands::set_observer,
            commands::list_running_apps,
            commands::list_patterns,
            commands::forget_observations,
            commands::list_permissions,
            commands::request_permission,
        ])
        .build(tauri::generate_context!())?;

    app.run(|_app, _event| {
        #[cfg(target_os = "macos")]
        if let tauri::RunEvent::Reopen { .. } = _event {
            show_window(_app);
        }
    });
    Ok(())
}

fn setup(app: &mut App) -> Result<(), Box<dyn std::error::Error>> {
    let home = std::env::home_dir().ok_or("could not find the home folder")?;
    let data_dir = commands::prepare_data_dir(&home)?;
    let db = Db::open(&data_dir.join("omni.db"))?;
    let (events, mut gate_events) = mpsc::unbounded_channel();
    let gate = tauri::async_runtime::block_on(PermissionGate::new(
        db.clone(),
        &data_dir,
        APPROVAL_TIMEOUT,
        events,
    ))?;
    tauri::async_runtime::block_on(orchestrator::runs::close_interrupted(&db))?;
    let workspace = Workspace::new(db.clone(), &data_dir);
    // Left by tool servers if the app was closed while they ran.
    let _ = std::fs::remove_dir_all(data_dir.join("tmp"));
    app.manage(AppState::new(db, gate, workspace, &data_dir));

    let handle = app.handle().clone();
    tauri::async_runtime::spawn(async move {
        while let Some(event) = gate_events.recv().await {
            let _ = match event {
                GateEvent::Requested(request) => {
                    show_window(&handle);
                    handle.emit("approval-requested", request)
                }
                GateEvent::Resolved { request_id } => handle.emit("approval-resolved", request_id),
            };
        }
    });

    let open = MenuItemBuilder::with_id("open", "Open OmniOrchestrator").build(app)?;
    let request = MenuItemBuilder::with_id("request", "New Request…").build(app)?;
    let quit = MenuItemBuilder::with_id("quit", "Quit OmniOrchestrator").build(app)?;
    let menu = MenuBuilder::new(app)
        .items(&[&open, &request])
        .separator()
        .item(&quit)
        .build()?;
    let mut tray = TrayIconBuilder::new()
        .menu(&menu)
        .tooltip("OmniOrchestrator")
        .on_menu_event(|app, event| match event.id().as_ref() {
            "open" => show_window(app),
            "request" => open_palette(app),
            "quit" => app.exit(0),
            _ => {}
        });
    if let Some(icon) = app.default_window_icon() {
        tray = tray.icon(icon.clone());
    }
    let tray = tray.build(app)?;

    let state = app.state::<AppState>();
    let (mut recorder, mut memory) = (state.recorder().state(), state.organizer().changes());
    let mut observing = state.observing();
    let handle = app.handle().clone();
    tauri::async_runtime::spawn(async move {
        let mut shown = None;
        loop {
            let changed = tokio::select! {
                changed = recorder.changed() => {
                    let _ = handle.emit("recorder-changed", recorder.borrow_and_update().clone());
                    changed
                }
                changed = observing.changed() => {
                    let _ = handle.emit("observer-changed", ());
                    changed
                }
            };
            if changed.is_err() {
                break;
            }
            // Both go on while the window is hidden, so the tray has to show them.
            let now = if matches!(*recorder.borrow(), RecorderState::Recording { .. }) {
                Some("Recording")
            } else {
                observing.borrow_and_update().then_some("Observing")
            };
            if now != shown {
                shown = now;
                let _ = tray.set_tooltip(Some(match now {
                    Some(what) => format!("OmniOrchestrator: {what}"),
                    None => "OmniOrchestrator".into(),
                }));
                // Windows has no text beside tray icons.
                #[cfg(target_os = "macos")]
                let _ = tray.set_title(now);
            }
        }
    });
    let handle = app.handle().clone();
    tauri::async_runtime::spawn(async move {
        while memory.changed().await.is_ok() {
            let _ = handle.emit("memory-changed", ());
        }
    });
    let handle = app.handle().clone();
    tauri::async_runtime::spawn(async move {
        let state = handle.state::<AppState>();
        if let Err(error) = state.observe_as_chosen().await {
            eprintln!("could not start observing: {error}");
        }
        state.organize_in_background().await;
    });

    // Another app may own the shortcut. The palette still opens from the window and tray.
    if let Err(error) = app.global_shortcut().register(PALETTE_SHORTCUT) {
        eprintln!("could not register {PALETTE_SHORTCUT}: {error}");
    }
    Ok(())
}

fn show_window(app: &AppHandle) {
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.show();
        let _ = window.unminimize();
        let _ = window.set_focus();
    }
}

fn open_palette(app: &AppHandle) {
    show_window(app);
    let _ = app.emit("open-palette", ());
}
