//! XDG desktop session discovery and safe launch command construction.

use std::collections::HashSet;
use std::env;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use freedesktop_entry_parser::{AttrSelector, Entry};
use thiserror::Error;
use tracing::warn;

use crate::config::SessionsConfig;

/// Display server protocol targeted by a desktop session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SessionType {
    /// Native Wayland compositor session.
    Wayland,
    /// Legacy X11 session requiring an X server wrapper.
    X11,
}

impl SessionType {
    /// Returns the canonical `XDG_SESSION_TYPE` string value.
    pub const fn as_xdg_str(self) -> &'static str {
        match self {
            Self::Wayland => "wayland",
            Self::X11 => "x11",
        }
    }
}

/// Discovered desktop session entry ready for UI presentation and launch preparation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionEntry {
    /// `.desktop` filename stem (e.g., `"hyprland"`).
    pub id: String,
    /// Human-readable session name (e.g., `"Hyprland"`).
    pub name: String,
    /// Wayland or X11 session category.
    pub session_type: SessionType,
    /// Parsed `Exec=` argument vector with XDG field codes stripped.
    pub argv: Vec<String>,
    /// Values from `DesktopNames=` used to populate `XDG_CURRENT_DESKTOP`.
    pub desktop_names: Vec<String>,
}

/// Final command vector and environment variables passed to `greetd` `StartSession`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchSpec {
    /// Executable and arguments passed to `Request::StartSession`.
    pub cmd: Vec<String>,
    /// Environment assignments (`KEY=VALUE`) passed to `Request::StartSession`.
    pub env: Vec<String>,
}

/// Errors produced while scanning `.desktop` sessions or constructing a launch spec.
#[derive(Debug, Error)]
pub enum SessionError {
    /// Failed to parse a `.desktop` entry file.
    #[error("failed to parse desktop entry {path}: {message}")]
    DesktopParse {
        /// Path to the malformed `.desktop` file.
        path: PathBuf,
        /// Underlying parser message.
        message: String,
    },

    /// `Exec=` line is missing, invalid, or yields an empty command vector.
    #[error("invalid Exec key in desktop entry {0}")]
    InvalidExec(PathBuf),

    /// Attempted to launch an X11 session when X11 support or wrapper is disabled.
    #[error(
        "X11 session '{0}' cannot be launched because enable_x11 or xsession_wrapper is unconfigured"
    )]
    X11Disabled(String),

    /// Selected session command is unexpectedly empty.
    #[error("session '{0}' has an empty command vector")]
    EmptyCommand(String),
}

/// Discovers valid Wayland and (if enabled) X11 sessions from configured directories.
///
/// Follows XDG directory precedence: when duplicate `(session_type, id)` entries
/// exist across multiple directories, the first valid entry wins.
pub fn discover_sessions(config: &SessionsConfig) -> Vec<SessionEntry> {
    let path_env = env::var("PATH").ok();
    discover_sessions_with_path(config, path_env.as_deref())
}

/// Same as [`discover_sessions`], accepting an explicit `PATH` string for deterministic testing.
pub fn discover_sessions_with_path(
    config: &SessionsConfig,
    path_env: Option<&str>,
) -> Vec<SessionEntry> {
    let mut sessions = Vec::new();
    let mut seen: HashSet<(SessionType, String)> = HashSet::new();

    for dir in &config.wayland_dirs {
        scan_session_dir(
            dir,
            SessionType::Wayland,
            path_env,
            &mut seen,
            &mut sessions,
        );
    }

    if config.enable_x11 && !config.xsession_wrapper.is_empty() {
        for dir in &config.x11_dirs {
            scan_session_dir(dir, SessionType::X11, path_env, &mut seen, &mut sessions);
        }
    }

    sessions.sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.id.cmp(&b.id)));
    sessions
}

/// Builds the final `cmd` and `env` payloads for `greetd`'s `Request::StartSession`.
pub fn build_launch_command(
    session: &SessionEntry,
    config: &SessionsConfig,
) -> Result<LaunchSpec, SessionError> {
    let path_env = env::var("PATH").ok();
    build_launch_command_with_path(session, config, path_env.as_deref())
}

/// Same as [`build_launch_command`], accepting an explicit `PATH` string for deterministic testing.
pub fn build_launch_command_with_path(
    session: &SessionEntry,
    config: &SessionsConfig,
    path_env: Option<&str>,
) -> Result<LaunchSpec, SessionError> {
    if session.argv.is_empty() {
        return Err(SessionError::EmptyCommand(session.id.clone()));
    }

    let mut cmd = Vec::new();

    match session.session_type {
        SessionType::Wayland => {
            if config.use_uwsm
                && is_executable_in_path("uwsm", path_env)
                && !is_uwsm_command(&session.argv)
            {
                // Prefix only when the desktop entry does not already invoke `uwsm` (e.g., hyprland-uwsm.desktop).
                cmd.push("uwsm".to_string());
                cmd.push("start".to_string());
                cmd.push("--".to_string());
            }
            cmd.extend(session.argv.iter().cloned());
        }
        SessionType::X11 => {
            if !config.enable_x11 || config.xsession_wrapper.is_empty() {
                return Err(SessionError::X11Disabled(session.id.clone()));
            }
            cmd.extend(config.xsession_wrapper.iter().cloned());
            cmd.extend(session.argv.iter().cloned());
        }
    }

    let mut env_vars = vec![format!(
        "XDG_SESSION_TYPE={}",
        session.session_type.as_xdg_str()
    )];
    if !session.desktop_names.is_empty() {
        env_vars.push(format!(
            "XDG_CURRENT_DESKTOP={}",
            session.desktop_names.join(":")
        ));
    }

    Ok(LaunchSpec { cmd, env: env_vars })
}

fn scan_session_dir(
    dir: &Path,
    session_type: SessionType,
    path_env: Option<&str>,
    seen: &mut HashSet<(SessionType, String)>,
    out: &mut Vec<SessionEntry>,
) {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return,
        Err(err) => {
            warn!(dir = %dir.display(), error = %err, "failed to read session directory");
            return;
        }
    };

    let mut paths: Vec<PathBuf> = entries
        .filter_map(|entry| entry.ok().map(|e| e.path()))
        .filter(|path| path.extension().and_then(|ext| ext.to_str()) == Some("desktop"))
        .collect();
    paths.sort();

    for path in paths {
        match parse_desktop_session(&path, session_type, path_env) {
            Ok(Some(session)) => {
                if seen.insert((session.session_type, session.id.clone())) {
                    out.push(session);
                }
            }
            Ok(None) => {}
            Err(err) => {
                warn!(path = %path.display(), error = %err, "skipping invalid desktop session file");
            }
        }
    }
}

/// Parses a single `.desktop` file into a [`SessionEntry`], returning `Ok(None)` if hidden or unavailable.
pub fn parse_desktop_session(
    path: &Path,
    session_type: SessionType,
    path_env: Option<&str>,
) -> Result<Option<SessionEntry>, SessionError> {
    let id = path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .filter(|stem| !stem.is_empty())
        .ok_or_else(|| SessionError::DesktopParse {
            path: path.to_path_buf(),
            message: "missing valid UTF-8 filename stem".to_string(),
        })?
        .to_string();

    let raw_bytes = fs::read(path).map_err(|err| SessionError::DesktopParse {
        path: path.to_path_buf(),
        message: err.to_string(),
    })?;
    let entry = Entry::parse(raw_bytes).map_err(|err| SessionError::DesktopParse {
        path: path.to_path_buf(),
        message: err.to_string(),
    })?;

    if !entry.has_section("Desktop Entry") {
        return Ok(None);
    }
    let section = entry.section("Desktop Entry");

    if attr_is_true(&section, "Hidden") || attr_is_true(&section, "NoDisplay") {
        return Ok(None);
    }

    if let Some(entry_type) = section.attr("Type")
        && entry_type != "Application"
    {
        return Ok(None);
    }

    if let Some(try_exec) = section.attr("TryExec")
        && !is_executable_in_path(try_exec, path_env)
    {
        return Ok(None);
    }

    let exec_raw = section
        .attr("Exec")
        .ok_or_else(|| SessionError::InvalidExec(path.to_path_buf()))?;
    let argv =
        parse_exec_line(exec_raw).ok_or_else(|| SessionError::InvalidExec(path.to_path_buf()))?;
    if argv.is_empty() {
        return Err(SessionError::InvalidExec(path.to_path_buf()));
    }

    let name = section
        .attr("Name")
        .filter(|val| !val.trim().is_empty())
        .unwrap_or(&id)
        .to_string();

    let desktop_names = section
        .attr("DesktopNames")
        .map(|raw| {
            raw.split(';')
                .map(str::trim)
                .filter(|item| !item.is_empty())
                .map(ToString::to_string)
                .collect()
        })
        .unwrap_or_default();

    Ok(Some(SessionEntry {
        id,
        name,
        session_type,
        argv,
        desktop_names,
    }))
}

fn attr_is_true<T: AsRef<str>>(section: &AttrSelector<'_, T>, key: &str) -> bool {
    section
        .attr(key)
        .is_some_and(|value| value.trim().eq_ignore_ascii_case("true"))
}

/// Parses an XDG `Exec=` string without shell execution, stripping field codes via `shlex`.
pub fn parse_exec_line(exec_raw: &str) -> Option<Vec<String>> {
    let tokens = shlex::split(exec_raw)?;
    let mut cleaned = Vec::with_capacity(tokens.len());

    for token in tokens {
        if is_standalone_field_code(&token) {
            continue;
        }
        let expanded = expand_field_codes(&token);
        if !expanded.is_empty() || token.is_empty() {
            cleaned.push(expanded);
        }
    }

    if cleaned.is_empty() || cleaned[0].is_empty() {
        return None;
    }

    Some(cleaned)
}

const fn is_xdg_field_code(ch: char) -> bool {
    matches!(
        ch,
        'f' | 'F' | 'u' | 'U' | 'i' | 'c' | 'k' | 'd' | 'D' | 'n' | 'N' | 'v' | 'm'
    )
}

fn is_standalone_field_code(token: &str) -> bool {
    let mut chars = token.chars();
    matches!((chars.next(), chars.next(), chars.next()), (Some('%'), Some(code), None) if is_xdg_field_code(code))
}

fn expand_field_codes(token: &str) -> String {
    let mut out = String::with_capacity(token.len());
    let mut chars = token.chars().peekable();

    while let Some(ch) = chars.next() {
        if ch != '%' {
            out.push(ch);
            continue;
        }
        match chars.peek().copied() {
            Some('%') => {
                // Consume escaped `%%` into a single literal `%` before checking field codes.
                chars.next();
                out.push('%');
            }
            Some(code) if is_xdg_field_code(code) => {
                chars.next();
            }
            _ => out.push('%'),
        }
    }

    out
}

fn is_uwsm_command(argv: &[String]) -> bool {
    argv.first()
        .and_then(|bin| Path::new(bin).file_name())
        .and_then(|name| name.to_str())
        == Some("uwsm")
}

/// Returns `true` if `program` resolves to a regular file with any execute bit set.
pub fn is_executable_in_path(program: &str, path_env: Option<&str>) -> bool {
    let trimmed = program.trim();
    if trimmed.is_empty() {
        return false;
    }

    let candidate = Path::new(trimmed);
    if candidate.components().count() > 1 || candidate.is_absolute() {
        return is_executable_file(candidate);
    }

    let Some(paths) = path_env else {
        return false;
    };

    env::split_paths(paths).any(|dir| is_executable_file(&dir.join(trimmed)))
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(metadata) = fs::metadata(path) else {
        return false;
    };
    metadata.is_file() && (metadata.permissions().mode() & 0o111 != 0)
}
