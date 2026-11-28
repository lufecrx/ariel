//! Global configuration, persisted greeter state, and safe theme path resolution.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Default path to the global Ariel configuration file.
pub const DEFAULT_CONFIG_PATH: &str = "/etc/ariel/config.toml";

/// Default path to the persisted greeter state file.
pub const DEFAULT_STATE_PATH: &str = "/var/lib/ariel/state.toml";

/// Default directory containing installed system themes.
pub const DEFAULT_THEMES_DIR: &str = "/usr/share/ariel/themes";

static TEMP_FILE_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Errors returned while loading configuration, persisting state, or resolving theme paths.
#[derive(Debug, Error)]
pub enum ConfigError {
    /// Failed to read or write a configuration/state file.
    #[error("I/O error accessing {path}: {source}")]
    Io {
        /// Filesystem path associated with the failure.
        path: PathBuf,
        /// Underlying OS I/O error.
        #[source]
        source: std::io::Error,
    },

    /// Failed to parse TOML contents.
    #[error("failed to parse TOML from {path}: {source}")]
    TomlParse {
        /// Filesystem path of the invalid TOML file.
        path: PathBuf,
        /// Underlying TOML parser error.
        #[source]
        source: toml::de::Error,
    },

    /// Failed to serialize state to TOML.
    #[error("failed to serialize state to TOML: {0}")]
    TomlSerialize(#[from] toml::ser::Error),

    /// Rejected an unsafe or malformed theme path or entry reference.
    #[error("unsafe or invalid theme path '{input}': {reason}")]
    InvalidThemePath {
        /// Raw user or theme metadata input.
        input: String,
        /// Explanation of why the path was rejected.
        reason: &'static str,
    },

    /// State path does not have a usable parent directory.
    #[error("state path {0} must have a parent directory")]
    MissingParentDir(PathBuf),
}

/// Top-level configuration loaded from `/etc/ariel/config.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    /// Theme selection and fallback preferences.
    pub theme: ThemeConfig,
    /// Login behavior and clock formatting preferences.
    pub behavior: BehaviorConfig,
    /// Session discovery directories and launch wrappers.
    pub sessions: SessionsConfig,
    /// User list and avatar visibility preferences.
    pub users: UsersConfig,
}

/// Theme selection configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ThemeConfig {
    /// Theme folder name under `/usr/share/ariel/themes/` or explicit absolute path.
    pub name: String,
    /// Whether compilation or contract validation failures fall back to the built-in theme.
    pub fallback_on_error: bool,
}

impl Default for ThemeConfig {
    fn default() -> Self {
        Self {
            name: "default".to_string(),
            fallback_on_error: true,
        }
    }
}

/// Greeter behavior and localization settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct BehaviorConfig {
    /// Pre-select the most recently authenticated user.
    pub remember_last_user: bool,
    /// Pre-select the most recently used session.
    pub remember_last_session: bool,
    /// Allow typing a username manually instead of picking only from the user list.
    pub allow_manual_user: bool,
    /// `chrono` strftime format for `time_text`.
    pub time_format: String,
    /// `chrono` strftime format for `date_text`.
    pub date_format: String,
    /// Preferred locale for date formatting (falls back to `C`/`POSIX` if unavailable).
    pub locale: String,
}

impl Default for BehaviorConfig {
    fn default() -> Self {
        Self {
            remember_last_user: true,
            remember_last_session: true,
            allow_manual_user: true,
            time_format: "%H:%M".to_string(),
            date_format: "%A, %B %d".to_string(),
            locale: "en_US.UTF-8".to_string(),
        }
    }
}

/// Session discovery and launch wrapper settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SessionsConfig {
    /// Directories scanned for Wayland `.desktop` sessions.
    pub wayland_dirs: Vec<PathBuf>,
    /// Directories scanned for X11 `.desktop` sessions.
    pub x11_dirs: Vec<PathBuf>,
    /// Enables X11 sessions when `xsession_wrapper` is configured.
    pub enable_x11: bool,
    /// Command prefix used to start X11 sessions (e.g., `["startx", "/usr/bin/env"]`).
    pub xsession_wrapper: Vec<String>,
    /// Prefixes Wayland sessions with `["uwsm", "start", "--"]` when `uwsm` is on `$PATH`.
    pub use_uwsm: bool,
}

impl Default for SessionsConfig {
    fn default() -> Self {
        Self {
            wayland_dirs: vec![PathBuf::from("/usr/share/wayland-sessions")],
            x11_dirs: vec![PathBuf::from("/usr/share/xsessions")],
            enable_x11: false,
            xsession_wrapper: vec!["startx".to_string(), "/usr/bin/env".to_string()],
            use_uwsm: false,
        }
    }
}

/// User discovery and filtering settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct UsersConfig {
    /// Enables loading user avatars from AccountsService or `/usr/share/pixmaps/faces/`.
    pub show_avatars: bool,
    /// Usernames excluded from the displayed user list.
    pub hide_users: Vec<String>,
}

impl Default for UsersConfig {
    fn default() -> Self {
        Self {
            show_avatars: true,
            hide_users: Vec::new(),
        }
    }
}

/// Persisted selection state stored in `/var/lib/ariel/state.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct GreeterState {
    /// Last successfully authenticated username.
    pub last_user: Option<String>,
    /// Last selected session `.desktop` stem identifier.
    pub last_session_id: Option<String>,
}

impl Config {
    /// Loads configuration from `override_path` or falls back to [`DEFAULT_CONFIG_PATH`].
    ///
    /// When `override_path` is `None` and [`DEFAULT_CONFIG_PATH`] does not exist,
    /// returns [`Config::default()`]. An explicit `override_path` that fails to open
    /// or parse returns an error.
    pub fn load(override_path: Option<&Path>) -> Result<Self, ConfigError> {
        match override_path {
            Some(path) => Self::load_from_file(path),
            None => {
                let default_path = Path::new(DEFAULT_CONFIG_PATH);
                match fs::read_to_string(default_path) {
                    Ok(content) => {
                        toml::from_str(&content).map_err(|source| ConfigError::TomlParse {
                            path: default_path.to_path_buf(),
                            source,
                        })
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
                    Err(source) => Err(ConfigError::Io {
                        path: default_path.to_path_buf(),
                        source,
                    }),
                }
            }
        }
    }

    /// Loads configuration unconditionally from a specific file path.
    pub fn load_from_file(path: &Path) -> Result<Self, ConfigError> {
        let content = fs::read_to_string(path).map_err(|source| ConfigError::Io {
            path: path.to_path_buf(),
            source,
        })?;
        toml::from_str(&content).map_err(|source| ConfigError::TomlParse {
            path: path.to_path_buf(),
            source,
        })
    }
}

impl GreeterState {
    /// Loads persisted greeter state from `path`, returning `Default` if the file is absent.
    pub fn load(path: &Path) -> Result<Self, ConfigError> {
        match fs::read_to_string(path) {
            Ok(content) => toml::from_str(&content).map_err(|source| ConfigError::TomlParse {
                path: path.to_path_buf(),
                source,
            }),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(source) => Err(ConfigError::Io {
                path: path.to_path_buf(),
                source,
            }),
        }
    }

    /// Atomically writes state to `path` via a same-directory temporary file and `rename`.
    ///
    /// Writing inside the same directory guarantees atomic POSIX rename semantics
    /// without altering the parent directory's ownership (`greeter:greeter`, `0750`).
    pub fn save_atomic(&self, path: &Path) -> Result<(), ConfigError> {
        let parent = path
            .parent()
            .filter(|dir| !dir.as_os_str().is_empty())
            .ok_or_else(|| ConfigError::MissingParentDir(path.to_path_buf()))?;

        let serialized = toml::to_string_pretty(self)?;
        let seq = TEMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed);
        let file_name = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("state.toml");
        let tmp_path = parent.join(format!(".{file_name}.tmp.{}.{seq}", std::process::id()));

        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o640)
            .open(&tmp_path)
            .map_err(|source| ConfigError::Io {
                path: tmp_path.clone(),
                source,
            })?;

        let write_result = (|| -> Result<(), ConfigError> {
            file.write_all(serialized.as_bytes())
                .map_err(|source| ConfigError::Io {
                    path: tmp_path.clone(),
                    source,
                })?;
            file.sync_all().map_err(|source| ConfigError::Io {
                path: tmp_path.clone(),
                source,
            })?;
            drop(file);
            fs::rename(&tmp_path, path).map_err(|source| ConfigError::Io {
                path: path.to_path_buf(),
                source,
            })
        })();

        if write_result.is_err() {
            let _ = fs::remove_file(&tmp_path);
        }

        write_result
    }
}

/// Resolves and validates a configured or CLI-supplied theme directory.
///
/// Bare theme names (without path separators) always resolve strictly inside
/// `themes_root` and reject symlinks or traversal components that escape it.
/// Absolute paths are allowed only when `allow_explicit_absolute` is `true`, and
/// relative multi-segment paths are allowed only when `allow_explicit_relative`
/// is `true` (e.g., CLI `--theme ./my-theme`), never containing `..`.
pub fn resolve_theme_dir(
    name_or_path: &str,
    themes_root: &Path,
    allow_explicit_absolute: bool,
    allow_explicit_relative: bool,
) -> Result<PathBuf, ConfigError> {
    if name_or_path.is_empty() || name_or_path.contains('\0') {
        return Err(ConfigError::InvalidThemePath {
            input: name_or_path.to_string(),
            reason: "theme identifier cannot be empty or contain NUL bytes",
        });
    }

    let raw_path = Path::new(name_or_path);
    if has_parent_dir_component(raw_path) {
        return Err(ConfigError::InvalidThemePath {
            input: name_or_path.to_string(),
            reason: "parent directory traversal ('..') is forbidden",
        });
    }

    if raw_path.is_absolute() {
        if !allow_explicit_absolute {
            return Err(ConfigError::InvalidThemePath {
                input: name_or_path.to_string(),
                reason: "absolute theme paths are disabled in this context",
            });
        }
        return canonicalize_existing_dir(raw_path, name_or_path);
    }

    let has_separator = name_or_path.contains('/') || name_or_path.contains('\\');
    if has_separator {
        if !allow_explicit_relative {
            return Err(ConfigError::InvalidThemePath {
                input: name_or_path.to_string(),
                reason: "relative paths are only allowed via explicit CLI override",
            });
        }
        return canonicalize_existing_dir(raw_path, name_or_path);
    }

    let canonical_root =
        fs::canonicalize(themes_root).map_err(|_| ConfigError::InvalidThemePath {
            input: name_or_path.to_string(),
            reason: "themes root directory does not exist or is unreadable",
        })?;
    let candidate = canonical_root.join(name_or_path);
    let canonical_target = canonicalize_existing_dir(&candidate, name_or_path)?;

    if !canonical_target.starts_with(&canonical_root) {
        return Err(ConfigError::InvalidThemePath {
            input: name_or_path.to_string(),
            reason: "resolved theme directory escapes themes root",
        });
    }

    Ok(canonical_target)
}

/// Validates and resolves `entry` from `theme.toml` strictly inside `theme_dir`.
pub fn resolve_theme_entry(theme_dir: &Path, entry: &str) -> Result<PathBuf, ConfigError> {
    if entry.is_empty() || entry.contains('\0') {
        return Err(ConfigError::InvalidThemePath {
            input: entry.to_string(),
            reason: "theme entry cannot be empty or contain NUL bytes",
        });
    }

    let entry_path = Path::new(entry);
    if entry_path.is_absolute()
        || has_parent_dir_component(entry_path)
        || entry_path
            .components()
            .any(|component| matches!(component, Component::RootDir | Component::Prefix(_)))
    {
        return Err(ConfigError::InvalidThemePath {
            input: entry.to_string(),
            reason: "theme entry must be a relative path inside the theme directory",
        });
    }

    let canonical_theme_dir =
        fs::canonicalize(theme_dir).map_err(|_| ConfigError::InvalidThemePath {
            input: entry.to_string(),
            reason: "theme directory cannot be canonicalized",
        })?;
    let candidate = canonical_theme_dir.join(entry_path);
    let canonical_entry =
        fs::canonicalize(&candidate).map_err(|_| ConfigError::InvalidThemePath {
            input: entry.to_string(),
            reason: "theme entry file does not exist or is unreadable",
        })?;

    if !canonical_entry.starts_with(&canonical_theme_dir) {
        return Err(ConfigError::InvalidThemePath {
            input: entry.to_string(),
            reason: "theme entry escapes theme directory via symlink",
        });
    }

    if !canonical_entry.is_file() {
        return Err(ConfigError::InvalidThemePath {
            input: entry.to_string(),
            reason: "theme entry must point to a regular file",
        });
    }

    Ok(canonical_entry)
}

fn has_parent_dir_component(path: &Path) -> bool {
    path.components()
        .any(|component| matches!(component, Component::ParentDir))
}

fn canonicalize_existing_dir(path: &Path, raw_input: &str) -> Result<PathBuf, ConfigError> {
    let canonical = fs::canonicalize(path).map_err(|_| ConfigError::InvalidThemePath {
        input: raw_input.to_string(),
        reason: "theme directory does not exist or is unreadable",
    })?;
    if !canonical.is_dir() {
        return Err(ConfigError::InvalidThemePath {
            input: raw_input.to_string(),
            reason: "resolved theme path is not a directory",
        });
    }
    Ok(canonical)
}
