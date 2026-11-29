//! Single-source-of-truth identifiers and typed state enums for Theme Contract v1.

use std::fmt;

use crate::greetd::state_machine::PromptMode;

/// Frozen Theme Contract version enforced by Ariel v1.
pub const CONTRACT_VERSION: u32 = 1;

/// Required exported root component name in all Ariel themes.
pub const ROOT_COMPONENT_NAME: &str = "GreeterWindow";

/// Contract v1 `auth_state` values pushed to `GreeterWindow`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AuthState {
    /// Waiting for the user to start authentication.
    #[default]
    Idle,
    /// Waiting for an interactive response to an active PAM prompt.
    Prompting,
    /// Request in flight to `greetd`.
    Authenticating,
    /// Authentication failed; displaying an error status.
    Error,
    /// Session started and greeter is exiting.
    Success,
}

impl AuthState {
    /// Returns the canonical Contract v1 string representation for `auth_state`.
    pub const fn as_contract_str(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Prompting => "prompting",
            Self::Authenticating => "authenticating",
            Self::Error => "error",
            Self::Success => "success",
        }
    }
}

impl fmt::Display for AuthState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_contract_str())
    }
}

/// Contract v1 `prompt_mode` values exposed to `GreeterWindow`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum UiPromptMode {
    /// No active PAM prompt.
    #[default]
    None,
    /// Plain visible prompt (e.g., username or token identifier).
    Visible,
    /// Masked secret prompt (e.g., password or OTP).
    Secret,
    /// Non-interactive informational/status prompt (e.g., fingerprint sensor).
    Info,
}

impl UiPromptMode {
    /// Returns the canonical Contract v1 string representation for `prompt_mode`.
    pub const fn as_contract_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Visible => "visible",
            Self::Secret => "secret",
            Self::Info => "info",
        }
    }
}

impl From<PromptMode> for UiPromptMode {
    fn from(mode: PromptMode) -> Self {
        match mode {
            PromptMode::Visible => Self::Visible,
            PromptMode::Secret => Self::Secret,
        }
    }
}

impl fmt::Display for UiPromptMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_contract_str())
    }
}

/// Contract v1 property names on `GreeterWindow`.
pub mod prop {
    /// Discovered UNIX users (`[UserInfo]`).
    pub const USERS: &str = "users";
    /// Discovered desktop sessions (`[SessionInfo]`).
    pub const SESSIONS: &str = "sessions";
    /// Active user index (`int`).
    pub const SELECTED_USER_INDEX: &str = "selected_user_index";
    /// Active session index (`int`).
    pub const SELECTED_SESSION_INDEX: &str = "selected_session_index";
    /// Whether manual username input is enabled (`bool`).
    pub const ALLOW_MANUAL_USER: &str = "allow_manual_user";
    /// Formatted local time (`string`).
    pub const TIME_TEXT: &str = "time_text";
    /// Formatted local date (`string`).
    pub const DATE_TEXT: &str = "date_text";
    /// System hostname (`string`).
    pub const HOSTNAME: &str = "hostname";
    /// Caps Lock LED indicator (`bool`).
    pub const CAPS_LOCK: &str = "caps_lock";
    /// Authentication stage (`string`).
    pub const AUTH_STATE: &str = "auth_state";
    /// Active prompt input mode (`string`).
    pub const PROMPT_MODE: &str = "prompt_mode";
    /// Active prompt label (`string`).
    pub const PROMPT_LABEL: &str = "prompt_label";
    /// PAM or diagnostic status banner (`string`).
    pub const STATUS_MESSAGE: &str = "status_message";
    /// Error highlight flag (`bool`).
    pub const IS_ERROR: &str = "is_error";
    /// Authentication spinner flag (`bool`).
    pub const IS_AUTHENTICATING: &str = "is_authenticating";
    /// Non-interactive shutdown permission (`bool`).
    pub const CAN_SHUTDOWN: &str = "can_shutdown";
    /// Non-interactive reboot permission (`bool`).
    pub const CAN_REBOOT: &str = "can_reboot";
    /// Non-interactive suspend permission (`bool`).
    pub const CAN_SUSPEND: &str = "can_suspend";
    /// Non-interactive hibernate permission (`bool`).
    pub const CAN_HIBERNATE: &str = "can_hibernate";
    /// Fallback or hot-reload error notice banner (`string`).
    pub const FALLBACK_NOTICE: &str = "fallback_notice";
    /// Writable input buffer (`in-out string`).
    pub const INPUT_VALUE: &str = "input_value";
}

/// Contract v1 callback names on `GreeterWindow`.
pub mod callback {
    /// Initiate login (`submit_login(username, initial_secret, session_index)`).
    pub const SUBMIT_LOGIN: &str = "submit_login";
    /// Submit interactive PAM response (`submit_auth_response(response)`).
    pub const SUBMIT_AUTH_RESPONSE: &str = "submit_auth_response";
    /// Cancel active authentication (`cancel_login()`).
    pub const CANCEL_LOGIN: &str = "cancel_login";
    /// Select a discovered user (`select_user(index)`).
    pub const SELECT_USER: &str = "select_user";
    /// Select a desktop session (`select_session(index)`).
    pub const SELECT_SESSION: &str = "select_session";
    /// Trigger a system power action (`power_action(action)`).
    pub const POWER_ACTION: &str = "power_action";
}

/// Contract v1 struct field names for `UserInfo` and `SessionInfo`.
pub mod field {
    /// `UserInfo.username` (`string`).
    pub const USER_USERNAME: &str = "username";
    /// `UserInfo.display_name` (`string`).
    pub const USER_DISPLAY_NAME: &str = "display_name";
    /// `UserInfo.avatar` (`image`).
    pub const USER_AVATAR: &str = "avatar";
    /// `UserInfo.has_avatar` (`bool`).
    pub const USER_HAS_AVATAR: &str = "has_avatar";

    /// `SessionInfo.id` (`string`).
    pub const SESSION_ID: &str = "id";
    /// `SessionInfo.name` (`string`).
    pub const SESSION_NAME: &str = "name";
    /// `SessionInfo.session_type` (`string`).
    pub const SESSION_TYPE: &str = "session_type";
}
