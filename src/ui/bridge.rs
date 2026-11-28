//! Thread-safe bridge between the main-thread Slint `ComponentInstance` and the Tokio backend.

use std::fmt;
use std::sync::{Arc, Mutex};

use chrono::{DateTime, Local, Locale};
use slint::{ModelRc, VecModel, Weak};
use slint_interpreter::{ComponentHandle, ComponentInstance, Image, SharedString, Struct, Value};
use tokio::sync::mpsc::UnboundedSender;
use tracing::warn;
use zeroize::Zeroizing;

use crate::config::BehaviorConfig;
use crate::greetd::state_machine::AuthUpdate;
use crate::system::power::PowerCapabilities;
use crate::system::sessions::SessionEntry;
use crate::system::users::SystemUser;
use crate::ui::UiError;

/// Commands dispatched from Slint UI callbacks to the dedicated Tokio backend thread.
pub enum UiCommand {
    /// Initiate a login attempt for `username` with an optional 1-step secret.
    SubmitLogin {
        /// Target UNIX username.
        username: String,
        /// Initial password/secret captured from the primary input field.
        initial_secret: Zeroizing<String>,
        /// Selected index inside the `sessions` model.
        session_index: i32,
    },
    /// Submit an interactive response for a multi-step PAM prompt.
    SubmitAuthResponse {
        /// User response to the current PAM prompt.
        response: Zeroizing<String>,
    },
    /// Cancel any active PAM session.
    CancelLogin,
    /// Update the active user selection index.
    SelectUser {
        /// Selected index inside the `users` model.
        index: i32,
    },
    /// Update the active session selection index.
    SelectSession {
        /// Selected index inside the `sessions` model.
        index: i32,
    },
    /// Execute a requested system power action (`"shutdown"` | `"reboot"` | `"suspend"` | `"hibernate"`).
    PowerAction {
        /// Canonical power action identifier.
        action: String,
    },
}

impl fmt::Debug for UiCommand {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::SubmitLogin {
                username,
                session_index,
                ..
            } => f
                .debug_struct("SubmitLogin")
                .field("username", username)
                .field("initial_secret", &"[REDACTED]")
                .field("session_index", session_index)
                .finish(),
            Self::SubmitAuthResponse { .. } => f
                .debug_struct("SubmitAuthResponse")
                .field("response", &"[REDACTED]")
                .finish(),
            Self::CancelLogin => f.write_str("CancelLogin"),
            Self::SelectUser { index } => {
                f.debug_struct("SelectUser").field("index", index).finish()
            }
            Self::SelectSession { index } => f
                .debug_struct("SelectSession")
                .field("index", index)
                .finish(),
            Self::PowerAction { action } => f
                .debug_struct("PowerAction")
                .field("action", action)
                .finish(),
        }
    }
}

/// Initial non-secret state pushed to a newly instantiated `GreeterWindow`.
#[derive(Debug, Clone)]
pub struct InitialUiState {
    /// Discovered UNIX users.
    pub users: Vec<SystemUser>,
    /// Discovered Wayland/X11 sessions.
    pub sessions: Vec<SessionEntry>,
    /// Initial user index (`-1` when list is empty).
    pub selected_user_index: i32,
    /// Initial session index (`-1` when list is empty).
    pub selected_session_index: i32,
    /// Whether manual username input is enabled.
    pub allow_manual_user: bool,
    /// Formatted initial clock text.
    pub time_text: String,
    /// Formatted initial date text.
    pub date_text: String,
    /// System hostname displayed in the top bar.
    pub hostname: String,
    /// Initial Caps Lock LED state from sysfs.
    pub caps_lock: bool,
    /// Initial `systemd-logind` power capabilities.
    pub power: PowerCapabilities,
    /// Optional warning shown when falling back from a broken external theme.
    pub fallback_notice: Option<String>,
}

/// Non-secret snapshot of UI properties preserved across `--hot-reload` swaps.
///
/// Intentionally omits `input_value` and any credentials.
#[derive(Debug, Clone)]
pub struct UiStateSnapshot {
    /// Discovered UNIX users.
    pub users: Arc<Vec<SystemUser>>,
    /// Discovered Wayland/X11 sessions.
    pub sessions: Arc<Vec<SessionEntry>>,
    /// Active user index (`-1` when empty).
    pub selected_user_index: i32,
    /// Active session index (`-1` when empty).
    pub selected_session_index: i32,
    /// Whether manual username input is allowed.
    pub allow_manual_user: bool,
    /// Formatted clock text.
    pub time_text: String,
    /// Formatted date text.
    pub date_text: String,
    /// System hostname.
    pub hostname: String,
    /// Caps Lock LED state.
    pub caps_lock: bool,
    /// Authentication state (`"idle"` | `"prompting"` | `"authenticating"` | `"error"` | `"success"`).
    pub auth_state: String,
    /// Prompt mode (`"none"` | `"visible"` | `"secret"` | `"info"`).
    pub prompt_mode: String,
    /// Active PAM prompt label.
    pub prompt_label: String,
    /// PAM or diagnostic status message.
    pub status_message: String,
    /// Error highlight flag.
    pub is_error: bool,
    /// Authentication spinner flag.
    pub is_authenticating: bool,
    /// Power capability flags.
    pub can_shutdown: bool,
    /// Power capability flags.
    pub can_reboot: bool,
    /// Power capability flags.
    pub can_suspend: bool,
    /// Power capability flags.
    pub can_hibernate: bool,
    /// Fallback or hot-reload error notice banner text.
    pub fallback_notice: String,
}

impl From<&InitialUiState> for UiStateSnapshot {
    fn from(initial: &InitialUiState) -> Self {
        Self {
            users: Arc::new(initial.users.clone()),
            sessions: Arc::new(initial.sessions.clone()),
            selected_user_index: initial.selected_user_index,
            selected_session_index: initial.selected_session_index,
            allow_manual_user: initial.allow_manual_user,
            time_text: initial.time_text.clone(),
            date_text: initial.date_text.clone(),
            hostname: initial.hostname.clone(),
            caps_lock: initial.caps_lock,
            auth_state: "idle".to_string(),
            prompt_mode: "none".to_string(),
            prompt_label: "Password".to_string(),
            status_message: String::new(),
            is_error: false,
            is_authenticating: false,
            can_shutdown: initial.power.can_shutdown,
            can_reboot: initial.power.can_reboot,
            can_suspend: initial.power.can_suspend,
            can_hibernate: initial.power.can_hibernate,
            fallback_notice: initial.fallback_notice.clone().unwrap_or_default(),
        }
    }
}

struct UiSlot {
    weak: Weak<ComponentInstance>,
    snapshot: UiStateSnapshot,
}

impl std::fmt::Debug for UiSlot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UiSlot")
            .field("weak", &"<Weak<ComponentInstance>>")
            .field("snapshot", &self.snapshot)
            .finish()
    }
}

/// Thread-safe handle pointing to the currently active Slint `ComponentInstance`
/// and caching non-secret UI state across `--hot-reload` instance swaps.
#[derive(Clone)]
pub struct UiHandle {
    slot: Arc<Mutex<UiSlot>>,
}

impl std::fmt::Debug for UiHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UiHandle")
            .field("slot", &self.slot)
            .finish()
    }
}

impl UiHandle {
    /// Creates a new handle wrapping `instance` and `initial` state.
    pub fn new(instance: &ComponentInstance, initial: &InitialUiState) -> Self {
        Self {
            slot: Arc::new(Mutex::new(UiSlot {
                weak: instance.as_weak(),
                snapshot: UiStateSnapshot::from(initial),
            })),
        }
    }

    /// Returns a cloned snapshot of the current non-secret UI state.
    pub fn snapshot(&self) -> UiStateSnapshot {
        match self.slot.lock() {
            Ok(guard) => guard.snapshot.clone(),
            Err(poisoned) => poisoned.into_inner().snapshot.clone(),
        }
    }

    /// Returns the latest `Weak<ComponentInstance>` target.
    pub fn current_weak(&self) -> Weak<ComponentInstance> {
        match self.slot.lock() {
            Ok(guard) => guard.weak.clone(),
            Err(poisoned) => poisoned.into_inner().weak.clone(),
        }
    }

    /// Swaps the active `Weak<ComponentInstance>` and resets `fallback_notice` after a clean reload.
    pub fn swap_instance(&self, next_weak: Weak<ComponentInstance>, fallback_notice: String) {
        let mut guard = match self.slot.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        guard.weak = next_weak;
        guard.snapshot.fallback_notice = fallback_notice;
    }

    /// Updates the cached `fallback_notice` and pushes it to the live UI window.
    pub fn push_fallback_notice(&self, notice: String) {
        {
            let mut guard = match self.slot.lock() {
                Ok(guard) => guard,
                Err(poisoned) => poisoned.into_inner(),
            };
            guard.snapshot.fallback_notice = notice.clone();
        }

        let handle = self.clone();
        let _ = slint::invoke_from_event_loop(move || {
            let weak = handle.current_weak();
            if let Some(inst) = weak.upgrade() {
                let _ =
                    inst.set_property("fallback_notice", Value::String(SharedString::from(notice)));
            }
        });
    }

    fn mutate_snapshot(&self, mutator: impl FnOnce(&mut UiStateSnapshot)) {
        let mut guard = match self.slot.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        mutator(&mut guard.snapshot);
    }
}

/// Populates all Contract v1 startup properties on the main UI thread.
pub fn apply_initial_state(
    instance: &ComponentInstance,
    initial: &InitialUiState,
) -> Result<(), UiError> {
    let snapshot = UiStateSnapshot::from(initial);
    apply_snapshot(instance, &snapshot)
}

/// Applies a full [`UiStateSnapshot`] onto `instance` on the main UI thread.
pub fn apply_snapshot(
    instance: &ComponentInstance,
    snapshot: &UiStateSnapshot,
) -> Result<(), UiError> {
    set_prop(
        instance,
        "users",
        Value::Model(build_users_model(&snapshot.users)),
    )?;
    set_prop(
        instance,
        "sessions",
        Value::Model(build_sessions_model(&snapshot.sessions)),
    )?;
    set_prop(
        instance,
        "selected_user_index",
        Value::Number(f64::from(snapshot.selected_user_index)),
    )?;
    set_prop(
        instance,
        "selected_session_index",
        Value::Number(f64::from(snapshot.selected_session_index)),
    )?;
    set_prop(
        instance,
        "allow_manual_user",
        Value::Bool(snapshot.allow_manual_user),
    )?;
    set_prop(
        instance,
        "time_text",
        Value::String(SharedString::from(snapshot.time_text.as_str())),
    )?;
    set_prop(
        instance,
        "date_text",
        Value::String(SharedString::from(snapshot.date_text.as_str())),
    )?;
    set_prop(
        instance,
        "hostname",
        Value::String(SharedString::from(snapshot.hostname.as_str())),
    )?;
    set_prop(instance, "caps_lock", Value::Bool(snapshot.caps_lock))?;
    set_prop(
        instance,
        "auth_state",
        Value::String(SharedString::from(snapshot.auth_state.as_str())),
    )?;
    set_prop(
        instance,
        "prompt_mode",
        Value::String(SharedString::from(snapshot.prompt_mode.as_str())),
    )?;
    set_prop(
        instance,
        "prompt_label",
        Value::String(SharedString::from(snapshot.prompt_label.as_str())),
    )?;
    set_prop(
        instance,
        "status_message",
        Value::String(SharedString::from(snapshot.status_message.as_str())),
    )?;
    set_prop(instance, "is_error", Value::Bool(snapshot.is_error))?;
    set_prop(
        instance,
        "is_authenticating",
        Value::Bool(snapshot.is_authenticating),
    )?;
    set_prop(instance, "can_shutdown", Value::Bool(snapshot.can_shutdown))?;
    set_prop(instance, "can_reboot", Value::Bool(snapshot.can_reboot))?;
    set_prop(instance, "can_suspend", Value::Bool(snapshot.can_suspend))?;
    set_prop(
        instance,
        "can_hibernate",
        Value::Bool(snapshot.can_hibernate),
    )?;
    set_prop(
        instance,
        "fallback_notice",
        Value::String(SharedString::from(snapshot.fallback_notice.as_str())),
    )?;
    set_prop(instance, "input_value", Value::String(SharedString::new()))?;

    Ok(())
}

/// Registers all Contract v1 callbacks on `instance`, forwarding commands over `tx`.
pub fn bind_callbacks(
    instance: &ComponentInstance,
    tx: UnboundedSender<UiCommand>,
) -> Result<(), UiError> {
    let dummy_initial = InitialUiState {
        users: Vec::new(),
        sessions: Vec::new(),
        selected_user_index: -1,
        selected_session_index: -1,
        allow_manual_user: true,
        time_text: String::new(),
        date_text: String::new(),
        hostname: String::new(),
        caps_lock: false,
        power: PowerCapabilities::default(),
        fallback_notice: None,
    };
    let handle = UiHandle::new(instance, &dummy_initial);
    bind_callbacks_with_handle(instance, tx, handle)
}

/// Registers all Contract v1 callbacks on `instance`, keeping `handle`'s snapshot synchronized.
///
/// Every closure captures only a [`Weak<ComponentInstance>`] (`as_weak()`) to avoid
/// reference cycles with the Slint runtime.
pub fn bind_callbacks_with_handle(
    instance: &ComponentInstance,
    tx: UnboundedSender<UiCommand>,
    handle: UiHandle,
) -> Result<(), UiError> {
    {
        let weak = instance.as_weak();
        let tx = tx.clone();
        let handle = handle.clone();
        set_cb(instance, "submit_login", move |args| {
            let username = extract_string(args.first());
            let initial_secret = Zeroizing::new(extract_string(args.get(1)));
            let session_index = extract_i32(args.get(2));

            handle.mutate_snapshot(|snap| {
                snap.selected_session_index = session_index;
                snap.is_error = false;
                snap.is_authenticating = true;
                snap.auth_state = "authenticating".to_string();
                snap.status_message.clear();
            });

            if let Some(inst) = weak.upgrade() {
                // Immediately clear UI input buffer and show authenticating indicator.
                let _ = inst.set_property("input_value", Value::String(SharedString::new()));
                let _ = inst.set_property("is_error", Value::Bool(false));
                let _ = inst.set_property("is_authenticating", Value::Bool(true));
                let _ = inst.set_property(
                    "auth_state",
                    Value::String(SharedString::from("authenticating")),
                );
                let _ = inst.set_property("status_message", Value::String(SharedString::new()));
            }

            let _ = tx.send(UiCommand::SubmitLogin {
                username,
                initial_secret,
                session_index,
            });
            Value::Void
        })?;
    }

    {
        let weak = instance.as_weak();
        let tx = tx.clone();
        let handle = handle.clone();
        set_cb(instance, "submit_auth_response", move |args| {
            let response = Zeroizing::new(extract_string(args.first()));

            handle.mutate_snapshot(|snap| {
                snap.is_error = false;
                snap.is_authenticating = true;
                snap.auth_state = "authenticating".to_string();
                snap.status_message.clear();
            });

            if let Some(inst) = weak.upgrade() {
                let _ = inst.set_property("input_value", Value::String(SharedString::new()));
                let _ = inst.set_property("is_error", Value::Bool(false));
                let _ = inst.set_property("is_authenticating", Value::Bool(true));
                let _ = inst.set_property(
                    "auth_state",
                    Value::String(SharedString::from("authenticating")),
                );
                let _ = inst.set_property("status_message", Value::String(SharedString::new()));
            }

            let _ = tx.send(UiCommand::SubmitAuthResponse { response });
            Value::Void
        })?;
    }

    {
        let weak = instance.as_weak();
        let tx = tx.clone();
        let handle = handle.clone();
        set_cb(instance, "cancel_login", move |_args| {
            handle.mutate_snapshot(|snap| {
                snap.is_authenticating = false;
                snap.is_error = false;
                snap.auth_state = "idle".to_string();
                snap.prompt_mode = "none".to_string();
                snap.prompt_label = "Password".to_string();
                snap.status_message.clear();
            });

            if let Some(inst) = weak.upgrade() {
                let _ = inst.set_property("input_value", Value::String(SharedString::new()));
                let _ = inst.set_property("is_authenticating", Value::Bool(false));
                let _ = inst.set_property("is_error", Value::Bool(false));
                let _ = inst.set_property("auth_state", Value::String(SharedString::from("idle")));
                let _ = inst.set_property("prompt_mode", Value::String(SharedString::from("none")));
                let _ = inst.set_property(
                    "prompt_label",
                    Value::String(SharedString::from("Password")),
                );
                let _ = inst.set_property("status_message", Value::String(SharedString::new()));
            }

            let _ = tx.send(UiCommand::CancelLogin);
            Value::Void
        })?;
    }

    {
        let weak = instance.as_weak();
        let tx = tx.clone();
        let handle = handle.clone();
        set_cb(instance, "select_user", move |args| {
            let index = extract_i32(args.first());
            handle.mutate_snapshot(|snap| {
                snap.selected_user_index = index;
                snap.is_error = false;
                snap.status_message.clear();
            });
            if let Some(inst) = weak.upgrade() {
                let _ = inst.set_property("selected_user_index", Value::Number(f64::from(index)));
                let _ = inst.set_property("is_error", Value::Bool(false));
                let _ = inst.set_property("status_message", Value::String(SharedString::new()));
            }
            let _ = tx.send(UiCommand::SelectUser { index });
            Value::Void
        })?;
    }

    {
        let weak = instance.as_weak();
        let tx = tx.clone();
        set_cb(instance, "select_session", move |args| {
            let index = extract_i32(args.first());
            handle.mutate_snapshot(|snap| {
                snap.selected_session_index = index;
            });
            if let Some(inst) = weak.upgrade() {
                let _ =
                    inst.set_property("selected_session_index", Value::Number(f64::from(index)));
            }
            let _ = tx.send(UiCommand::SelectSession { index });
            Value::Void
        })?;
    }

    {
        let tx = tx;
        set_cb(instance, "power_action", move |args| {
            let action = extract_string(args.first());
            let _ = tx.send(UiCommand::PowerAction { action });
            Value::Void
        })?;
    }

    Ok(())
}

/// Dispatches an [`AuthUpdate`] from the Tokio backend onto the active Slint UI instance.
pub fn push_auth_update(handle: &UiHandle, update: AuthUpdate) {
    handle.mutate_snapshot(|snap| match &update {
        AuthUpdate::Prompt { mode, label } => {
            snap.is_authenticating = false;
            snap.is_error = false;
            snap.auth_state = "prompting".to_string();
            snap.prompt_mode = mode.as_contract_str().to_string();
            snap.prompt_label = label.clone();
        }
        AuthUpdate::Status { message, is_error } => {
            snap.is_error = *is_error;
            snap.prompt_mode = "info".to_string();
            snap.status_message = message.clone();
        }
        AuthUpdate::Failed { message, .. } => {
            snap.is_authenticating = false;
            snap.is_error = true;
            snap.auth_state = "error".to_string();
            snap.prompt_mode = "none".to_string();
            snap.prompt_label = "Password".to_string();
            snap.status_message = message.clone();
        }
        AuthUpdate::Cancelled => {
            snap.is_authenticating = false;
            snap.is_error = false;
            snap.auth_state = "idle".to_string();
            snap.prompt_mode = "none".to_string();
            snap.prompt_label = "Password".to_string();
            snap.status_message.clear();
        }
        AuthUpdate::SessionStarted => {
            snap.is_authenticating = false;
            snap.is_error = false;
            snap.auth_state = "success".to_string();
            snap.status_message.clear();
        }
    });

    let handle = handle.clone();
    let _ = slint::invoke_from_event_loop(move || {
        let weak = handle.current_weak();
        let Some(inst) = weak.upgrade() else {
            return;
        };

        match update {
            AuthUpdate::Prompt { mode, label } => {
                let _ = inst.set_property("is_authenticating", Value::Bool(false));
                let _ = inst.set_property("is_error", Value::Bool(false));
                let _ =
                    inst.set_property("auth_state", Value::String(SharedString::from("prompting")));
                let _ = inst.set_property(
                    "prompt_mode",
                    Value::String(SharedString::from(mode.as_contract_str())),
                );
                let _ = inst.set_property("prompt_label", Value::String(SharedString::from(label)));
                let _ = inst.set_property("input_value", Value::String(SharedString::new()));
            }
            AuthUpdate::Status { message, is_error } => {
                let _ = inst.set_property("is_error", Value::Bool(is_error));
                let _ = inst.set_property("prompt_mode", Value::String(SharedString::from("info")));
                let _ =
                    inst.set_property("status_message", Value::String(SharedString::from(message)));
            }
            AuthUpdate::Failed {
                message,
                clear_input,
            } => {
                if clear_input {
                    let _ = inst.set_property("input_value", Value::String(SharedString::new()));
                }
                let _ = inst.set_property("is_authenticating", Value::Bool(false));
                let _ = inst.set_property("is_error", Value::Bool(true));
                let _ = inst.set_property("auth_state", Value::String(SharedString::from("error")));
                let _ = inst.set_property("prompt_mode", Value::String(SharedString::from("none")));
                let _ = inst.set_property(
                    "prompt_label",
                    Value::String(SharedString::from("Password")),
                );
                let _ =
                    inst.set_property("status_message", Value::String(SharedString::from(message)));
            }
            AuthUpdate::Cancelled => {
                let _ = inst.set_property("input_value", Value::String(SharedString::new()));
                let _ = inst.set_property("is_authenticating", Value::Bool(false));
                let _ = inst.set_property("is_error", Value::Bool(false));
                let _ = inst.set_property("auth_state", Value::String(SharedString::from("idle")));
                let _ = inst.set_property("prompt_mode", Value::String(SharedString::from("none")));
                let _ = inst.set_property(
                    "prompt_label",
                    Value::String(SharedString::from("Password")),
                );
                let _ = inst.set_property("status_message", Value::String(SharedString::new()));
            }
            AuthUpdate::SessionStarted => {
                let _ = inst.set_property("input_value", Value::String(SharedString::new()));
                let _ = inst.set_property("is_authenticating", Value::Bool(false));
                let _ = inst.set_property("is_error", Value::Bool(false));
                let _ =
                    inst.set_property("auth_state", Value::String(SharedString::from("success")));
                let _ = inst.set_property("status_message", Value::String(SharedString::new()));
            }
        }
    });
}

/// Schedules a clock property update on the active Slint UI instance.
pub fn push_clock_texts(handle: &UiHandle, time_text: String, date_text: String) {
    handle.mutate_snapshot(|snap| {
        snap.time_text = time_text.clone();
        snap.date_text = date_text.clone();
    });

    let handle = handle.clone();
    let _ = slint::invoke_from_event_loop(move || {
        let weak = handle.current_weak();
        let Some(inst) = weak.upgrade() else {
            return;
        };
        let _ = inst.set_property("time_text", Value::String(SharedString::from(time_text)));
        let _ = inst.set_property("date_text", Value::String(SharedString::from(date_text)));
    });
}

/// Schedules a Caps Lock LED property update on the active Slint UI instance.
pub fn push_caps_lock(handle: &UiHandle, caps_lock: bool) {
    handle.mutate_snapshot(|snap| {
        snap.caps_lock = caps_lock;
    });

    let handle = handle.clone();
    let _ = slint::invoke_from_event_loop(move || {
        let weak = handle.current_weak();
        let Some(inst) = weak.upgrade() else {
            return;
        };
        let _ = inst.set_property("caps_lock", Value::Bool(caps_lock));
    });
}

/// Schedules a non-fatal power status or error banner update on the active Slint UI instance.
pub fn push_power_status(handle: &UiHandle, message: String, is_error: bool) {
    handle.mutate_snapshot(|snap| {
        snap.status_message = message.clone();
        snap.is_error = is_error;
    });

    let handle = handle.clone();
    let _ = slint::invoke_from_event_loop(move || {
        let weak = handle.current_weak();
        let Some(inst) = weak.upgrade() else {
            return;
        };
        let _ = inst.set_property("is_error", Value::Bool(is_error));
        let _ = inst.set_property("status_message", Value::String(SharedString::from(message)));
    });
}

/// Formats localized `time_text` and `date_text`, falling back cleanly to `POSIX` and safe defaults.
pub fn format_clock_texts(now: DateTime<Local>, behavior: &BehaviorConfig) -> (String, String) {
    let locale = parse_chrono_locale(&behavior.locale);
    let time_text = format_with_fallback(now, &behavior.time_format, locale, "%H:%M");
    let date_text = format_with_fallback(now, &behavior.date_format, locale, "%Y-%m-%d");
    (time_text, date_text)
}

/// Parses a POSIX/glibc locale string (e.g., `"pt_BR.UTF-8"`) into a `chrono::Locale`.
pub fn parse_chrono_locale(raw: &str) -> Locale {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.eq_ignore_ascii_case("C")
        || trimmed.eq_ignore_ascii_case("POSIX")
    {
        return Locale::POSIX;
    }

    // Strip `.UTF-8` / codeset suffix while preserving optional `@modifier` as `_modifier`.
    let (base_part, modifier_part) = match trimmed.split_once('@') {
        Some((before, modifier)) => (before, Some(modifier)),
        None => (trimmed, None),
    };
    let lang_country = base_part.split('.').next().unwrap_or(base_part);
    let normalized = match modifier_part {
        Some(modifier) if !modifier.is_empty() => format!("{lang_country}_{modifier}"),
        _ => lang_country.to_string(),
    };

    normalized.parse::<Locale>().unwrap_or(Locale::POSIX)
}

fn format_with_fallback(
    now: DateTime<Local>,
    format_str: &str,
    locale: Locale,
    safe_default: &str,
) -> String {
    let mut out = String::new();
    if std::fmt::write(
        &mut out,
        format_args!("{}", now.format_localized(format_str, locale)),
    )
    .is_ok()
    {
        return out;
    }

    out.clear();
    let _ = std::fmt::write(
        &mut out,
        format_args!("{}", now.format_localized(safe_default, Locale::POSIX)),
    );
    out
}

fn build_users_model(users: &[SystemUser]) -> ModelRc<Value> {
    let items: Vec<Value> = users
        .iter()
        .map(|user| {
            let (avatar, has_avatar) = match &user.avatar_path {
                Some(path) => match Image::load_from_path(path) {
                    Ok(img) => (img, true),
                    Err(err) => {
                        warn!(
                            username = %user.username,
                            path = %path.display(),
                            error = %err,
                            "failed to decode user avatar image"
                        );
                        (Image::default(), false)
                    }
                },
                None => (Image::default(), false),
            };

            let row = Struct::from_iter([
                (
                    "username".to_string(),
                    Value::String(SharedString::from(user.username.as_str())),
                ),
                (
                    "display_name".to_string(),
                    Value::String(SharedString::from(user.display_name.as_str())),
                ),
                ("avatar".to_string(), Value::Image(avatar)),
                ("has_avatar".to_string(), Value::Bool(has_avatar)),
            ]);
            Value::Struct(row)
        })
        .collect();

    ModelRc::new(VecModel::from(items))
}

fn build_sessions_model(sessions: &[SessionEntry]) -> ModelRc<Value> {
    let items: Vec<Value> = sessions
        .iter()
        .map(|session| {
            let row = Struct::from_iter([
                (
                    "id".to_string(),
                    Value::String(SharedString::from(session.id.as_str())),
                ),
                (
                    "name".to_string(),
                    Value::String(SharedString::from(session.name.as_str())),
                ),
                (
                    "session_type".to_string(),
                    Value::String(SharedString::from(session.session_type.as_xdg_str())),
                ),
            ]);
            Value::Struct(row)
        })
        .collect();

    ModelRc::new(VecModel::from(items))
}

fn set_prop(instance: &ComponentInstance, name: &str, value: Value) -> Result<(), UiError> {
    instance
        .set_property(name, value)
        .map_err(|err| UiError::PropertyAccess {
            property: name.to_string(),
            message: err.to_string(),
        })
}

fn set_cb<F>(instance: &ComponentInstance, name: &str, handler: F) -> Result<(), UiError>
where
    F: Fn(&[Value]) -> Value + 'static,
{
    instance
        .set_callback(name, handler)
        .map_err(|err| UiError::CallbackBind {
            callback: name.to_string(),
            message: err.to_string(),
        })
}

fn extract_string(value: Option<&Value>) -> String {
    match value {
        Some(Value::String(s)) => s.to_string(),
        _ => String::new(),
    }
}

fn extract_i32(value: Option<&Value>) -> i32 {
    match value {
        Some(Value::Number(n)) => *n as i32,
        _ => -1,
    }
}
