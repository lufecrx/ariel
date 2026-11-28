#![forbid(unsafe_code)]
#![cfg_attr(
    not(test),
    deny(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        clippy::todo,
        clippy::unimplemented
    )
)]

//! Binary entrypoint and CLI orchestration for Ariel.

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::Parser;
use tracing::{error, info, warn};
use tracing_subscriber::EnvFilter;

use ariel::config::{Config, DEFAULT_STATE_PATH, GreeterState};
use ariel::system::sessions::discover_sessions;
use ariel::system::users::discover_users;

/// Ariel — Modular, secure, and lightweight Wayland login greeter for `greetd`.
#[derive(Debug, Parser)]
#[command(name = "ariel", version, about)]
struct Cli {
    /// Override the global configuration file path (`/etc/ariel/config.toml`).
    #[arg(long, value_name = "PATH")]
    config: Option<PathBuf>,

    /// Run with an interactive local mock backend instead of connecting to `$GREETD_SOCK`.
    #[arg(long)]
    mock: bool,

    /// Override the configured theme name or directory path.
    #[arg(long, value_name = "THEME")]
    theme: Option<String>,

    /// Validate a theme directory against Contract v1 without opening a window.
    #[arg(long, value_name = "PATH")]
    validate_theme: Option<PathBuf>,

    /// Watch theme files and reload the UI live during development.
    #[arg(long)]
    hot_reload: bool,
}

#[tokio::main(flavor = "multi_thread")]
async fn main() -> ExitCode {
    init_tracing();
    let cli = Cli::parse();

    let config = match Config::load(cli.config.as_deref()) {
        Ok(cfg) => cfg,
        Err(err) => {
            error!(error = %err, "failed to load Ariel configuration");
            return ExitCode::FAILURE;
        }
    };

    let state = match GreeterState::load(Path::new(DEFAULT_STATE_PATH)) {
        Ok(state) => state,
        Err(err) => {
            warn!(error = %err, "failed to load persisted greeter state; using defaults");
            GreeterState::default()
        }
    };

    let sessions = discover_sessions(&config.sessions);
    let users = discover_users(&config.users).await;

    let active_theme = cli.theme.as_deref().unwrap_or(&config.theme.name);

    info!(
        mock = cli.mock,
        hot_reload = cli.hot_reload,
        theme = active_theme,
        validate_theme = ?cli.validate_theme,
        session_count = sessions.len(),
        user_count = users.len(),
        last_user = ?state.last_user,
        last_session_id = ?state.last_session_id,
        "Phase 1 core backend initialized (graphical Slint frontend scheduled for Phase 2)"
    );

    ExitCode::SUCCESS
}

fn init_tracing() {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .try_init();
}
