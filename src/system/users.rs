//! System user and unprivileged avatar discovery (`AccountsService` + `/etc/passwd` fallback).

use std::fs;
use std::path::{Component, Path, PathBuf};

use thiserror::Error;
use tracing::{debug, warn};
use zbus::Connection;
use zbus::zvariant::OwnedObjectPath;

use crate::config::UsersConfig;

const LOGIN_DEFS_PATH: &str = "/etc/login.defs";
const PASSWD_PATH: &str = "/etc/passwd";
const SYSTEM_FACES_DIR: &str = "/usr/share/pixmaps/faces";

const DEFAULT_UID_MIN: u32 = 1000;
const DEFAULT_UID_MAX: u32 = 60000;

const NOLOGIN_SHELLS: &[&str] = &[
    "/sbin/nologin",
    "/usr/bin/nologin",
    "/usr/sbin/nologin",
    "/bin/false",
    "/usr/bin/false",
    "/bin/sync",
];

/// Login user representation exposed to the greeter UI and authentication backend.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SystemUser {
    /// UNIX account login name.
    pub username: String,
    /// Human-readable display name (AccountsService `RealName` or GECOS fallback).
    pub display_name: String,
    /// Optional readable avatar path outside private home directories.
    pub avatar_path: Option<PathBuf>,
}

/// Inclusive UID bounds parsed from `/etc/login.defs`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UidBounds {
    /// Minimum regular user UID (`UID_MIN`, default `1000`).
    pub min: u32,
    /// Maximum regular user UID (`UID_MAX`, default `60000`).
    pub max: u32,
}

impl Default for UidBounds {
    fn default() -> Self {
        Self {
            min: DEFAULT_UID_MIN,
            max: DEFAULT_UID_MAX,
        }
    }
}

/// Raw user record extracted from `/etc/passwd`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PasswdUser {
    /// UNIX login name.
    pub username: String,
    /// Numeric UNIX user ID.
    pub uid: u32,
    /// Display name extracted from the GECOS field (or `username` if empty).
    pub display_name: String,
}

/// Errors returned by D-Bus AccountsService or local user database discovery.
#[derive(Debug, Error)]
pub enum UserError {
    /// System D-Bus / AccountsService communication failed.
    #[error("AccountsService D-Bus query failed: {0}")]
    Dbus(#[from] zbus::Error),

    /// Failed to read a local system file such as `/etc/passwd`.
    #[error("failed to read {path}: {source}")]
    Io {
        /// Path that failed to open or read.
        path: PathBuf,
        /// Underlying OS I/O error.
        #[source]
        source: std::io::Error,
    },
}

#[zbus::proxy(
    interface = "org.freedesktop.Accounts",
    default_service = "org.freedesktop.Accounts",
    default_path = "/org/freedesktop/Accounts"
)]
trait AccountsManager {
    fn list_cached_users(&self) -> zbus::Result<Vec<OwnedObjectPath>>;
}

#[zbus::proxy(
    interface = "org.freedesktop.Accounts.User",
    default_service = "org.freedesktop.Accounts"
)]
trait AccountsUser {
    #[zbus(property)]
    fn user_name(&self) -> zbus::Result<String>;

    #[zbus(property)]
    fn real_name(&self) -> zbus::Result<String>;

    #[zbus(property)]
    fn icon_file(&self) -> zbus::Result<String>;

    #[zbus(property)]
    fn system_account(&self) -> zbus::Result<bool>;

    #[zbus(property)]
    fn locked(&self) -> zbus::Result<bool>;
}

/// Discovers login-capable users via `AccountsService` on the D-Bus System Bus,
/// falling back cleanly to `/etc/passwd` + `/etc/login.defs` if unavailable.
pub async fn discover_users(config: &UsersConfig) -> Vec<SystemUser> {
    match Connection::system().await {
        Ok(conn) => match discover_users_accounts_service(&conn, config).await {
            Ok(users) => return users,
            Err(err) => {
                debug!(error = %err, "AccountsService unavailable; falling back to /etc/passwd");
            }
        },
        Err(err) => {
            debug!(error = %err, "system D-Bus connection unavailable; falling back to /etc/passwd");
        }
    }

    match discover_users_from_files(Path::new(LOGIN_DEFS_PATH), Path::new(PASSWD_PATH), config) {
        Ok(users) => users,
        Err(err) => {
            warn!(error = %err, "failed to read local passwd fallback; returning empty user list");
            Vec::new()
        }
    }
}

/// Queries `org.freedesktop.Accounts` over an existing D-Bus System Bus connection.
pub async fn discover_users_accounts_service(
    conn: &Connection,
    config: &UsersConfig,
) -> Result<Vec<SystemUser>, UserError> {
    let manager = AccountsManagerProxy::new(conn).await?;
    let user_paths = manager.list_cached_users().await?;
    let mut users = Vec::new();

    for path in user_paths {
        let user_proxy = AccountsUserProxy::builder(conn).path(path)?.build().await?;

        let system_account = user_proxy.system_account().await.unwrap_or(false);
        let locked = user_proxy.locked().await.unwrap_or(false);
        if system_account || locked {
            continue;
        }

        let username = user_proxy.user_name().await?;
        if !is_eligible_username(&username, &config.hide_users) {
            continue;
        }

        let real_name = user_proxy.real_name().await.unwrap_or_default();
        let display_name = if real_name.trim().is_empty() {
            username.clone()
        } else {
            real_name
        };

        let icon_file = user_proxy.icon_file().await.ok();
        let avatar_path = resolve_avatar_path(
            &username,
            icon_file.as_deref(),
            config.show_avatars,
            Path::new(SYSTEM_FACES_DIR),
        );

        users.push(SystemUser {
            username,
            display_name,
            avatar_path,
        });
    }

    users.sort_by(|a, b| a.username.cmp(&b.username));
    Ok(users)
}

/// Discovers users from explicit `login.defs` and `passwd` file paths.
pub fn discover_users_from_files(
    login_defs_path: &Path,
    passwd_path: &Path,
    config: &UsersConfig,
) -> Result<Vec<SystemUser>, UserError> {
    let bounds = match fs::read_to_string(login_defs_path) {
        Ok(content) => parse_login_defs(&content),
        Err(_) => UidBounds::default(),
    };

    let passwd_content = fs::read_to_string(passwd_path).map_err(|source| UserError::Io {
        path: passwd_path.to_path_buf(),
        source,
    })?;

    let parsed = parse_passwd(&passwd_content, bounds, &config.hide_users);
    let mut users: Vec<SystemUser> = parsed
        .into_iter()
        .map(|entry| {
            let avatar_path = resolve_avatar_path(
                &entry.username,
                None,
                config.show_avatars,
                Path::new(SYSTEM_FACES_DIR),
            );
            SystemUser {
                username: entry.username,
                display_name: entry.display_name,
                avatar_path,
            }
        })
        .collect();

    users.sort_by(|a, b| a.username.cmp(&b.username));
    Ok(users)
}

/// Parses `UID_MIN` and `UID_MAX` from `/etc/login.defs` contents.
pub fn parse_login_defs(content: &str) -> UidBounds {
    let mut min = DEFAULT_UID_MIN;
    let mut max = DEFAULT_UID_MAX;

    for raw_line in content.lines() {
        let line = raw_line.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        let mut parts = line.split_whitespace();
        let Some(key) = parts.next() else {
            continue;
        };
        let Some(value) = parts.next() else {
            continue;
        };

        if key == "UID_MIN"
            && let Ok(parsed) = value.parse::<u32>()
        {
            min = parsed;
        } else if key == "UID_MAX"
            && let Ok(parsed) = value.parse::<u32>()
        {
            max = parsed;
        }
    }

    if min > max {
        return UidBounds::default();
    }

    UidBounds { min, max }
}

/// Parses `/etc/passwd` lines into human login users obeying `bounds`, `hide_users`, and shell filters.
pub fn parse_passwd(content: &str, bounds: UidBounds, hide_users: &[String]) -> Vec<PasswdUser> {
    let mut users = Vec::new();

    for raw_line in content.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }

        let fields: Vec<&str> = line.split(':').collect();
        if fields.len() < 7 {
            continue;
        }

        let username = fields[0].trim();
        if !is_eligible_username(username, hide_users) {
            continue;
        }

        let Ok(uid) = fields[2].trim().parse::<u32>() else {
            continue;
        };
        if uid < bounds.min || uid > bounds.max {
            continue;
        }

        let shell = fields[6].trim();
        if shell.is_empty() || NOLOGIN_SHELLS.contains(&shell) {
            continue;
        }

        let gecos_name = fields[4].split(',').next().unwrap_or("").trim();
        let display_name = if gecos_name.is_empty() {
            username.to_string()
        } else {
            gecos_name.to_string()
        };

        users.push(PasswdUser {
            username: username.to_string(),
            uid,
            display_name,
        });
    }

    users
}

/// Resolves a readable avatar file from AccountsService (`IconFile`) or `faces_dir`.
///
/// Explicitly avoids touching `/home/<user>` paths because the unprivileged `greeter`
/// user typically lacks execute/read permissions on private user home directories.
pub fn resolve_avatar_path(
    username: &str,
    icon_file: Option<&str>,
    show_avatars: bool,
    faces_dir: &Path,
) -> Option<PathBuf> {
    if !show_avatars
        || username.is_empty()
        || username.contains('\0')
        || username.contains('/')
        || username.contains("..")
    {
        return None;
    }

    if let Some(icon) = icon_file.map(str::trim).filter(|s| !s.is_empty()) {
        let candidate = Path::new(icon);
        if is_safe_icon_file(candidate) {
            return Some(candidate.to_path_buf());
        }
    }

    for suffix in ["", ".png", ".jpg", ".jpeg"] {
        let candidate = faces_dir.join(format!("{username}{suffix}"));
        if is_safe_icon_file(&candidate) {
            return Some(candidate);
        }
    }

    None
}

fn is_eligible_username(username: &str, hide_users: &[String]) -> bool {
    !username.is_empty() && username != "nobody" && !is_hidden_user(username, hide_users)
}

fn is_hidden_user(username: &str, hide_users: &[String]) -> bool {
    hide_users.iter().any(|hidden| hidden == username)
}

fn is_safe_icon_file(path: &Path) -> bool {
    if path.as_os_str().to_string_lossy().contains('\0')
        || path
            .components()
            .any(|component| matches!(component, Component::ParentDir))
        || path.starts_with("/home")
    {
        return false;
    }

    // Reject symlinks targeting `/home` before opening to avoid probing private home paths.
    if let Ok(target) = fs::read_link(path) {
        let resolved = if target.is_absolute() {
            target
        } else {
            path.parent()
                .map_or_else(|| target.clone(), |dir| dir.join(&target))
        };
        if resolved.starts_with("/home")
            || resolved
                .components()
                .any(|component| matches!(component, Component::ParentDir))
        {
            return false;
        }
    }

    is_readable_file(path)
}

fn is_readable_file(path: &Path) -> bool {
    let Ok(metadata) = fs::metadata(path) else {
        return false;
    };
    if !metadata.is_file() {
        return false;
    }
    fs::File::open(path).is_ok()
}
