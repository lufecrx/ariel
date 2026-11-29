//! Centralized backend string catalog for UI defaults, status messages, and mock protocol text.

use std::fmt::Display;

/// User-facing UI defaults and diagnostic notice formatting.
pub mod ui {
    use super::Display;

    /// Default label displayed before PAM issues an explicit prompt.
    pub const DEFAULT_PROMPT_LABEL: &str = "Password";

    /// Fallback `strftime` pattern for `time_text` when configured formatting fails.
    pub const DEFAULT_TIME_FORMAT: &str = "%H:%M";

    /// Fallback `strftime` pattern for `date_text` when configured formatting fails.
    pub const DEFAULT_DATE_FORMAT: &str = "%Y-%m-%d";

    /// Fallback summary used when hot-reload error output contains no detail line.
    pub const DEFAULT_RELOAD_ERROR_DETAIL: &str = "Theme reload error";

    /// Formats the non-intrusive notice shown when an external theme triggers fallback.
    pub fn format_fallback_notice(theme_spec: &str, err: &dyn Display) -> String {
        format!("Theme '{theme_spec}' failed to load ({err}); using built-in default theme.")
    }

    /// Formats the single-line notice shown during a `--hot-reload` theme error.
    pub fn format_reload_error_notice(detail: &str) -> String {
        format!("Hot-reload error: {detail}")
    }
}

/// User-facing authentication and session error messages surfaced by the backend.
pub mod auth {
    /// Shown when `$GREETD_SOCK` is missing outside `--mock` mode.
    pub const MISSING_GREETD_SOCK: &str = "GREETD_SOCK is not set (use --mock for local preview)";

    /// Shown when login is submitted without a valid desktop session selection.
    pub const NO_SESSION_SELECTED: &str = "No desktop session selected";

    /// Shown when the `greetd` IPC socket drops or fails during authentication.
    pub const DAEMON_CONNECTION_ERROR: &str = "Authentication daemon connection error";
}

/// Deterministic PAM prompts and status strings used by `--mock` mode.
pub mod mock {
    use super::Display;

    /// Error returned when `CreateSession` receives a blank username in `--mock` mode.
    pub const EMPTY_USERNAME_ERROR: &str = "Username must not be empty";

    /// Simulated raw PAM password prompt (retains trailing `:` to exercise bridge normalization).
    pub const PASSWORD_PROMPT: &str = "Password:";

    /// Simulated raw PAM second-factor prompt (retains trailing `:` to exercise bridge normalization).
    pub const SECOND_FACTOR_PROMPT: &str = "Verification code:";

    /// Simulated informational PAM message requiring `PostAuthMessageResponse { response: None }`.
    pub const FINGERPRINT_INFO_MESSAGE: &str = "Place your finger on the sensor...";

    /// Error returned when first-factor mock credentials do not match `"ok"`, `"2fa"`, or `"finger"`.
    pub const AUTH_FAILED_ERROR: &str = "Authentication failed (mock)";

    /// Error returned when an empty second-factor code is submitted in `--mock` mode.
    pub const INVALID_CODE_ERROR: &str = "Invalid verification code (mock)";

    /// Protocol error returned when `PostAuthMessageResponse` arrives in an invalid mock stage.
    pub const UNEXPECTED_POST_AUTH_ERROR: &str = "Unexpected PostAuthMessageResponse in mock state";

    /// Protocol error returned when `StartSession` arrives before authentication completes.
    pub const START_BEFORE_AUTH_ERROR: &str = "StartSession called before authentication";

    /// Formats the status message shown when triggering a power button in `--mock` mode.
    pub fn format_power_status(kind: &dyn Display) -> String {
        format!("Mock power action simulated: {kind}")
    }
}
