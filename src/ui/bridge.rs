//! Thread-safe bridge between the main-thread Slint `ComponentInstance` and the Tokio backend.

use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard};

use chrono::{DateTime, Local, Locale};
use slint::{ModelRc, VecModel, Weak};
use slint_interpreter::{ComponentHandle, ComponentInstance, Image, SharedString, Struct, Value};
use tokio::sync::mpsc::UnboundedSender;
use tracing::warn;
use zeroize::Zeroizing;

use crate::config::BehaviorConfig;
use crate::greetd::state_machine::AuthUpdate;
use crate::strings;
use crate::system::power::PowerCapabilities;
use crate::system::sessions::SessionEntry;
use crate::system::users::SystemUser;
use crate::ui::UiError;
use crate::ui::contract::{AuthState, UiPromptMode, callback, field, prop};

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
    pub auth_state: AuthState,
    /// Prompt mode (`"none"` | `"visible"` | `"secret"` | `"info"`).
    pub prompt_mode: UiPromptMode,
    /// Active PAM prompt label.
    pub prompt_label: String,
    /// PAM or diagnostic status message.
    pub status_message: String,
    /// Error highlight flag.
    pub is_error: bool,
    /// Authentication spinner flag.
    pub is_authenticating: bool,
    /// Whether `systemd-logind` permits non-interactive system shutdown.
    pub can_shutdown: bool,
    /// Whether `systemd-logind` permits non-interactive system reboot.
    pub can_reboot: bool,
    /// Whether `systemd-logind` permits non-interactive suspend to RAM.
    pub can_suspend: bool,
    /// Whether `systemd-logind` permits non-interactive hibernation to disk.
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
            auth_state: AuthState::Idle,
            prompt_mode: UiPromptMode::None,
            prompt_label: strings::ui::DEFAULT_PROMPT_LABEL.to_string(),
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
        self.lock_slot().snapshot.clone()
    }

    /// Returns the latest `Weak<ComponentInstance>` target.
    pub fn current_weak(&self) -> Weak<ComponentInstance> {
        self.lock_slot().weak.clone()
    }

    /// Swaps the active `Weak<ComponentInstance>` and resets `fallback_notice` after a clean reload.
    pub fn swap_instance(&self, next_weak: Weak<ComponentInstance>, fallback_notice: String) {
        let mut guard = self.lock_slot();
        guard.weak = next_weak;
        guard.snapshot.fallback_notice = fallback_notice;
    }

    /// Updates the cached `fallback_notice` and pushes it to the live UI window.
    pub fn push_fallback_notice(&self, notice: String) {
        let notice_for_ui = notice.clone();
        update_live_ui(
            self,
            move |snap| snap.fallback_notice = notice,
            move |inst| set_prop_str(inst, prop::FALLBACK_NOTICE, &notice_for_ui),
        );
    }

    fn lock_slot(&self) -> MutexGuard<'_, UiSlot> {
        match self.slot.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        }
    }

    fn mutate_snapshot(&self, mutator: impl FnOnce(&mut UiStateSnapshot)) {
        let mut guard = self.lock_slot();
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
        prop::USERS,
        Value::Model(build_users_model(&snapshot.users)),
    )?;
    set_prop(
        instance,
        prop::SESSIONS,
        Value::Model(build_sessions_model(&snapshot.sessions)),
    )?;
    set_prop(
        instance,
        prop::SELECTED_USER_INDEX,
        Value::Number(f64::from(snapshot.selected_user_index)),
    )?;
    set_prop(
        instance,
        prop::SELECTED_SESSION_INDEX,
        Value::Number(f64::from(snapshot.selected_session_index)),
    )?;
    set_prop(
        instance,
        prop::ALLOW_MANUAL_USER,
        Value::Bool(snapshot.allow_manual_user),
    )?;
    set_prop(
        instance,
        prop::TIME_TEXT,
        Value::String(SharedString::from(snapshot.time_text.as_str())),
    )?;
    set_prop(
        instance,
        prop::DATE_TEXT,
        Value::String(SharedString::from(snapshot.date_text.as_str())),
    )?;
    set_prop(
        instance,
        prop::HOSTNAME,
        Value::String(SharedString::from(snapshot.hostname.as_str())),
    )?;
    set_prop(instance, prop::CAPS_LOCK, Value::Bool(snapshot.caps_lock))?;
    set_prop(
        instance,
        prop::AUTH_STATE,
        Value::String(SharedString::from(snapshot.auth_state.as_contract_str())),
    )?;
    set_prop(
        instance,
        prop::PROMPT_MODE,
        Value::String(SharedString::from(snapshot.prompt_mode.as_contract_str())),
    )?;
    set_prop(
        instance,
        prop::PROMPT_LABEL,
        Value::String(SharedString::from(snapshot.prompt_label.as_str())),
    )?;
    set_prop(
        instance,
        prop::STATUS_MESSAGE,
        Value::String(SharedString::from(snapshot.status_message.as_str())),
    )?;
    set_prop(instance, prop::IS_ERROR, Value::Bool(snapshot.is_error))?;
    set_prop(
        instance,
        prop::IS_AUTHENTICATING,
        Value::Bool(snapshot.is_authenticating),
    )?;
    set_prop(
        instance,
        prop::CAN_SHUTDOWN,
        Value::Bool(snapshot.can_shutdown),
    )?;
    set_prop(instance, prop::CAN_REBOOT, Value::Bool(snapshot.can_reboot))?;
    set_prop(
        instance,
        prop::CAN_SUSPEND,
        Value::Bool(snapshot.can_suspend),
    )?;
    set_prop(
        instance,
        prop::CAN_HIBERNATE,
        Value::Bool(snapshot.can_hibernate),
    )?;
    set_prop(
        instance,
        prop::FALLBACK_NOTICE,
        Value::String(SharedString::from(snapshot.fallback_notice.as_str())),
    )?;
    set_prop(
        instance,
        prop::INPUT_VALUE,
        Value::String(SharedString::new()),
    )?;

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
        set_cb(instance, callback::SUBMIT_LOGIN, move |args| {
            let username = extract_string(args.first());
            let initial_secret = Zeroizing::new(extract_string(args.get(1)));
            let session_index = extract_i32(args.get(2));

            handle.mutate_snapshot(|snap| {
                snap.selected_session_index = session_index;
                set_snapshot_authenticating(snap);
            });

            if let Some(inst) = weak.upgrade() {
                // Immediately clear UI input buffer and show authenticating indicator.
                apply_authenticating_props(&inst);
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
        set_cb(instance, callback::SUBMIT_AUTH_RESPONSE, move |args| {
            let response = Zeroizing::new(extract_string(args.first()));

            handle.mutate_snapshot(set_snapshot_authenticating);

            if let Some(inst) = weak.upgrade() {
                apply_authenticating_props(&inst);
            }

            let _ = tx.send(UiCommand::SubmitAuthResponse { response });
            Value::Void
        })?;
    }

    {
        let weak = instance.as_weak();
        let tx = tx.clone();
        let handle = handle.clone();
        set_cb(instance, callback::CANCEL_LOGIN, move |_args| {
            handle.mutate_snapshot(set_snapshot_idle);

            if let Some(inst) = weak.upgrade() {
                apply_idle_props(&inst);
            }

            let _ = tx.send(UiCommand::CancelLogin);
            Value::Void
        })?;
    }

    {
        let weak = instance.as_weak();
        let tx = tx.clone();
        let handle = handle.clone();
        set_cb(instance, callback::SELECT_USER, move |args| {
            let index = extract_i32(args.first());
            handle.mutate_snapshot(|snap| {
                snap.selected_user_index = index;
                snap.is_error = false;
                snap.status_message.clear();
            });
            if let Some(inst) = weak.upgrade() {
                let _ =
                    inst.set_property(prop::SELECTED_USER_INDEX, Value::Number(f64::from(index)));
                set_prop_bool(&inst, prop::IS_ERROR, false);
                set_prop_str(&inst, prop::STATUS_MESSAGE, "");
            }
            let _ = tx.send(UiCommand::SelectUser { index });
            Value::Void
        })?;
    }

    {
        let weak = instance.as_weak();
        let tx = tx.clone();
        set_cb(instance, callback::SELECT_SESSION, move |args| {
            let index = extract_i32(args.first());
            handle.mutate_snapshot(|snap| {
                snap.selected_session_index = index;
            });
            if let Some(inst) = weak.upgrade() {
                let _ = inst.set_property(
                    prop::SELECTED_SESSION_INDEX,
                    Value::Number(f64::from(index)),
                );
            }
            let _ = tx.send(UiCommand::SelectSession { index });
            Value::Void
        })?;
    }

    {
        set_cb(instance, callback::POWER_ACTION, move |args| {
            let action = extract_string(args.first());
            let _ = tx.send(UiCommand::PowerAction { action });
            Value::Void
        })?;
    }

    Ok(())
}

/// Normalizes a raw PAM prompt label for GUI rendering.
///
/// Strips surrounding whitespace and trailing CLI colons (`:`) so PAM prompts
/// match the greeter's label convention, falling back to `DEFAULT_PROMPT_LABEL`
/// if the resulting text is empty.
pub fn normalize_prompt_label(raw: &str) -> String {
    let cleaned = raw.trim().trim_end_matches(':').trim();
    if cleaned.is_empty() {
        strings::ui::DEFAULT_PROMPT_LABEL.to_string()
    } else {
        cleaned.to_string()
    }
}

/// Dispatches an [`AuthUpdate`] from the Tokio backend onto the active Slint UI instance.
pub fn push_auth_update(handle: &UiHandle, update: AuthUpdate) {
    let update = match update {
        AuthUpdate::Prompt { mode, label } => AuthUpdate::Prompt {
            mode,
            label: normalize_prompt_label(&label),
        },
        other => other,
    };
    let snap_update = update.clone();
    update_live_ui(
        handle,
        move |snap| match snap_update {
            AuthUpdate::Prompt { mode, label } => {
                snap.is_authenticating = false;
                snap.is_error = false;
                snap.auth_state = AuthState::Prompting;
                snap.prompt_mode = UiPromptMode::from(mode);
                snap.prompt_label = label;
            }
            AuthUpdate::Status { message, is_error } => {
                snap.is_error = is_error;
                snap.prompt_mode = UiPromptMode::Info;
                snap.status_message = message;
            }
            AuthUpdate::Failed { message, .. } => {
                snap.is_authenticating = false;
                snap.is_error = true;
                snap.auth_state = AuthState::Error;
                snap.prompt_mode = UiPromptMode::None;
                snap.prompt_label = strings::ui::DEFAULT_PROMPT_LABEL.to_string();
                snap.status_message = message;
            }
            AuthUpdate::Cancelled => set_snapshot_idle(snap),
            AuthUpdate::SessionStarted => {
                snap.is_authenticating = false;
                snap.is_error = false;
                snap.auth_state = AuthState::Success;
                snap.status_message.clear();
            }
        },
        move |inst| match update {
            AuthUpdate::Prompt { mode, label } => {
                set_prop_bool(inst, prop::IS_AUTHENTICATING, false);
                set_prop_bool(inst, prop::IS_ERROR, false);
                set_prop_str(
                    inst,
                    prop::AUTH_STATE,
                    AuthState::Prompting.as_contract_str(),
                );
                set_prop_str(
                    inst,
                    prop::PROMPT_MODE,
                    UiPromptMode::from(mode).as_contract_str(),
                );
                set_prop_str(inst, prop::PROMPT_LABEL, &label);
                set_prop_str(inst, prop::INPUT_VALUE, "");
            }
            AuthUpdate::Status { message, is_error } => {
                set_prop_bool(inst, prop::IS_ERROR, is_error);
                set_prop_str(
                    inst,
                    prop::PROMPT_MODE,
                    UiPromptMode::Info.as_contract_str(),
                );
                set_prop_str(inst, prop::STATUS_MESSAGE, &message);
            }
            AuthUpdate::Failed {
                message,
                clear_input,
            } => {
                if clear_input {
                    set_prop_str(inst, prop::INPUT_VALUE, "");
                }
                set_prop_bool(inst, prop::IS_AUTHENTICATING, false);
                set_prop_bool(inst, prop::IS_ERROR, true);
                set_prop_str(inst, prop::AUTH_STATE, AuthState::Error.as_contract_str());
                set_prop_str(
                    inst,
                    prop::PROMPT_MODE,
                    UiPromptMode::None.as_contract_str(),
                );
                set_prop_str(inst, prop::PROMPT_LABEL, strings::ui::DEFAULT_PROMPT_LABEL);
                set_prop_str(inst, prop::STATUS_MESSAGE, &message);
            }
            AuthUpdate::Cancelled => apply_idle_props(inst),
            AuthUpdate::SessionStarted => {
                set_prop_str(inst, prop::INPUT_VALUE, "");
                set_prop_bool(inst, prop::IS_AUTHENTICATING, false);
                set_prop_bool(inst, prop::IS_ERROR, false);
                set_prop_str(inst, prop::AUTH_STATE, AuthState::Success.as_contract_str());
                set_prop_str(inst, prop::STATUS_MESSAGE, "");
            }
        },
    );
}

/// Schedules a clock property update on the active Slint UI instance.
pub fn push_clock_texts(handle: &UiHandle, time_text: String, date_text: String) {
    let time_for_ui = time_text.clone();
    let date_for_ui = date_text.clone();
    update_live_ui(
        handle,
        move |snap| {
            snap.time_text = time_text;
            snap.date_text = date_text;
        },
        move |inst| {
            set_prop_str(inst, prop::TIME_TEXT, &time_for_ui);
            set_prop_str(inst, prop::DATE_TEXT, &date_for_ui);
        },
    );
}

/// Schedules a Caps Lock LED property update on the active Slint UI instance.
pub fn push_caps_lock(handle: &UiHandle, caps_lock: bool) {
    update_live_ui(
        handle,
        move |snap| snap.caps_lock = caps_lock,
        move |inst| set_prop_bool(inst, prop::CAPS_LOCK, caps_lock),
    );
}

/// Schedules a non-fatal power status or error banner update on the active Slint UI instance.
pub fn push_power_status(handle: &UiHandle, message: String, is_error: bool) {
    let message_for_ui = message.clone();
    update_live_ui(
        handle,
        move |snap| {
            snap.status_message = message;
            snap.is_error = is_error;
        },
        move |inst| {
            set_prop_bool(inst, prop::IS_ERROR, is_error);
            set_prop_str(inst, prop::STATUS_MESSAGE, &message_for_ui);
        },
    );
}

fn update_live_ui(
    handle: &UiHandle,
    update_snap: impl FnOnce(&mut UiStateSnapshot),
    update_ui: impl FnOnce(&ComponentInstance) + Send + 'static,
) {
    handle.mutate_snapshot(update_snap);

    let handle = handle.clone();
    let _ = slint::invoke_from_event_loop(move || {
        let weak = handle.current_weak();
        if let Some(inst) = weak.upgrade() {
            update_ui(&inst);
        }
    });
}

fn set_snapshot_authenticating(snap: &mut UiStateSnapshot) {
    snap.is_error = false;
    snap.is_authenticating = true;
    snap.auth_state = AuthState::Authenticating;
    snap.status_message.clear();
}

fn apply_authenticating_props(inst: &ComponentInstance) {
    set_prop_str(inst, prop::INPUT_VALUE, "");
    set_prop_bool(inst, prop::IS_ERROR, false);
    set_prop_bool(inst, prop::IS_AUTHENTICATING, true);
    set_prop_str(
        inst,
        prop::AUTH_STATE,
        AuthState::Authenticating.as_contract_str(),
    );
    set_prop_str(inst, prop::STATUS_MESSAGE, "");
}

fn set_snapshot_idle(snap: &mut UiStateSnapshot) {
    snap.is_authenticating = false;
    snap.is_error = false;
    snap.auth_state = AuthState::Idle;
    snap.prompt_mode = UiPromptMode::None;
    snap.prompt_label = strings::ui::DEFAULT_PROMPT_LABEL.to_string();
    snap.status_message.clear();
}

fn apply_idle_props(inst: &ComponentInstance) {
    set_prop_str(inst, prop::INPUT_VALUE, "");
    set_prop_bool(inst, prop::IS_AUTHENTICATING, false);
    set_prop_bool(inst, prop::IS_ERROR, false);
    set_prop_str(inst, prop::AUTH_STATE, AuthState::Idle.as_contract_str());
    set_prop_str(
        inst,
        prop::PROMPT_MODE,
        UiPromptMode::None.as_contract_str(),
    );
    set_prop_str(inst, prop::PROMPT_LABEL, strings::ui::DEFAULT_PROMPT_LABEL);
    set_prop_str(inst, prop::STATUS_MESSAGE, "");
}

fn set_prop_str(inst: &ComponentInstance, name: &str, value: &str) {
    let _ = inst.set_property(name, Value::String(SharedString::from(value)));
}

fn set_prop_bool(inst: &ComponentInstance, name: &str, value: bool) {
    let _ = inst.set_property(name, Value::Bool(value));
}

/// Formats localized `time_text` and `date_text`, falling back cleanly to `POSIX` and safe defaults.
pub fn format_clock_texts(now: DateTime<Local>, behavior: &BehaviorConfig) -> (String, String) {
    let locale = parse_chrono_locale(&behavior.locale);
    let time_text = format_with_fallback(
        now,
        &behavior.time_format,
        locale,
        strings::ui::DEFAULT_TIME_FORMAT,
    );
    let date_text = format_with_fallback(
        now,
        &behavior.date_format,
        locale,
        strings::ui::DEFAULT_DATE_FORMAT,
    );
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
                    field::USER_USERNAME.to_string(),
                    Value::String(SharedString::from(user.username.as_str())),
                ),
                (
                    field::USER_DISPLAY_NAME.to_string(),
                    Value::String(SharedString::from(user.display_name.as_str())),
                ),
                (field::USER_AVATAR.to_string(), Value::Image(avatar)),
                (field::USER_HAS_AVATAR.to_string(), Value::Bool(has_avatar)),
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
                    field::SESSION_ID.to_string(),
                    Value::String(SharedString::from(session.id.as_str())),
                ),
                (
                    field::SESSION_NAME.to_string(),
                    Value::String(SharedString::from(session.name.as_str())),
                ),
                (
                    field::SESSION_TYPE.to_string(),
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
        Some(Value::Number(n)) if n.is_finite() => *n as i32,
        _ => -1,
    }
}
