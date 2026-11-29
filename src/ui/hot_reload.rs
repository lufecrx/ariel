//! Debounced theme file watcher and live reload orchestration for `--hot-reload`.

use std::cell::RefCell;
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use notify::{EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use slint_interpreter::{ComponentHandle, ComponentInstance};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};
use tracing::{error, info, warn};

use crate::strings;
use crate::ui::UiError;
use crate::ui::bridge::{UiCommand, UiHandle, apply_snapshot, bind_callbacks_with_handle};
use crate::ui::loader::load_external_theme_dir;

const RELOAD_DEBOUNCE: Duration = Duration::from_millis(150);

const RELEVANT_EXTENSIONS: &[&str] = &[
    "slint", "toml", "png", "jpg", "jpeg", "svg", "webp", "ttf", "otf", "woff", "woff2",
];

thread_local! {
    // `ComponentInstance` is `!Send`/`!Sync`; store the active window on the main UI thread
    // so `invoke_from_event_loop` closures can cleanly show the replacement before hiding the old window.
    static ACTIVE_UI: RefCell<Option<ComponentInstance>> = const { RefCell::new(None) };
}

/// Registers the active main-thread `ComponentInstance` for hot-reload management.
pub fn set_active_ui_instance(instance: Option<ComponentInstance>) {
    ACTIVE_UI.with(|slot| {
        *slot.borrow_mut() = instance;
    });
}

/// Returns `true` when `path` is a `.slint`, manifest, or asset file rather than editor swap noise.
pub fn is_relevant_theme_path(path: &Path) -> bool {
    if path
        .components()
        .any(|component| matches!(component, Component::Normal(seg) if seg == ".git"))
    {
        return false;
    }

    let Some(file_name) = path.file_name().and_then(|name| name.to_str()) else {
        return false;
    };

    if file_name.starts_with('.')
        || file_name.ends_with('~')
        || file_name.ends_with(".swp")
        || file_name.ends_with(".swo")
        || file_name.ends_with(".swx")
        || file_name.ends_with(".tmp")
    {
        return false;
    }

    let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
        return false;
    };

    RELEVANT_EXTENSIONS
        .iter()
        .any(|candidate| ext.eq_ignore_ascii_case(candidate))
}

/// Starts a recursive filesystem watcher on `watch_dir`, forwarding relevant changes over `reload_tx`.
pub fn start_theme_watcher(
    watch_dir: PathBuf,
    reload_tx: UnboundedSender<()>,
) -> Result<RecommendedWatcher, UiError> {
    let mut watcher = notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
        match res {
            Ok(event) => {
                // Ignore pure Access events so compiling `.slint` files never re-triggers reload.
                if matches!(event.kind, EventKind::Access(_)) {
                    return;
                }
                if event.paths.iter().any(|path| is_relevant_theme_path(path)) {
                    let _ = reload_tx.send(());
                }
            }
            Err(err) => {
                warn!(error = %err, "filesystem watch error during hot-reload");
            }
        }
    })
    .map_err(|err| UiError::Watcher(err.to_string()))?;

    watcher
        .watch(&watch_dir, RecursiveMode::Recursive)
        .map_err(|err| UiError::Watcher(err.to_string()))?;

    info!(dir = %watch_dir.display(), "watching theme directory for hot-reload");
    Ok(watcher)
}

/// Debounces burst filesystem notifications (~150ms) and triggers UI reloads on the main thread.
pub async fn run_hot_reload_loop(
    mut reload_rx: UnboundedReceiver<()>,
    watch_dir: PathBuf,
    cmd_tx: UnboundedSender<UiCommand>,
    ui_handle: UiHandle,
) {
    while reload_rx.recv().await.is_some() {
        // Coalesce atomic editor writes (`temp -> rename`) until 150ms of quiet.
        loop {
            tokio::select! {
                maybe_more = reload_rx.recv() => {
                    if maybe_more.is_none() {
                        return;
                    }
                }
                () = tokio::time::sleep(RELOAD_DEBOUNCE) => {
                    break;
                }
            }
        }

        let dir = watch_dir.clone();
        let tx = cmd_tx.clone();
        let handle = ui_handle.clone();
        let _ = slint::invoke_from_event_loop(move || {
            reload_theme_on_ui_thread(&dir, &tx, &handle);
        });
    }
}

fn reload_theme_on_ui_thread(
    watch_dir: &Path,
    cmd_tx: &UnboundedSender<UiCommand>,
    ui_handle: &UiHandle,
) {
    match load_external_theme_dir(watch_dir) {
        Ok(new_instance) => {
            let mut snapshot = ui_handle.snapshot();
            snapshot.fallback_notice.clear();

            if let Err(err) = apply_snapshot(&new_instance, &snapshot) {
                report_reload_error(ui_handle, &err.to_string());
                return;
            }
            if let Err(err) =
                bind_callbacks_with_handle(&new_instance, cmd_tx.clone(), ui_handle.clone())
            {
                report_reload_error(ui_handle, &err.to_string());
                return;
            }

            // Show replacement window BEFORE hiding the previous window so `run_event_loop`
            // never sees zero open windows and exits prematurely.
            if let Err(err) = new_instance.show() {
                report_reload_error(ui_handle, &err.to_string());
                return;
            }

            ui_handle.swap_instance(new_instance.as_weak(), String::new());
            let old_instance = ACTIVE_UI.with(|slot| slot.borrow_mut().replace(new_instance));
            if let Some(old) = old_instance {
                let _ = old.hide();
            }

            info!(dir = %watch_dir.display(), "hot-reloaded theme successfully");
        }
        Err(err) => {
            report_reload_error(ui_handle, &err.to_string());
        }
    }
}

/// Extracts a concise single-line summary from a multi-line compilation or validation error.
pub fn format_reload_error_notice(full_error: &str) -> String {
    let detail = full_error
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .find(|line| !line.ends_with(':'))
        .or_else(|| {
            full_error
                .lines()
                .map(str::trim)
                .find(|line| !line.is_empty())
        })
        .unwrap_or(strings::ui::DEFAULT_RELOAD_ERROR_DETAIL);
    strings::ui::format_reload_error_notice(detail)
}

fn report_reload_error(ui_handle: &UiHandle, full_error: &str) {
    error!(error = %full_error, "hot-reload compilation/validation failed; keeping preview alive");
    ui_handle.push_fallback_notice(format_reload_error_notice(full_error));
}
