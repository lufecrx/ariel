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

//! Binary entrypoint and thread orchestration (`Slint` main thread + dedicated `Tokio` runtime).

use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

use chrono::Local;
use clap::Parser;
use slint::Weak;
use slint_interpreter::{ComponentHandle, ComponentInstance};
use tokio::sync::mpsc::{self, UnboundedReceiver};
use tracing::{debug, error, info, warn};
use tracing_subscriber::EnvFilter;

use ariel::config::{Config, DEFAULT_STATE_PATH, DEFAULT_THEMES_DIR, GreeterState};
use ariel::greetd::protocol::{GreetdTransport, MockGreetdTransport, UnixGreetdTransport};
use ariel::greetd::state_machine::{
    AuthSubmission, AuthUpdate, GreetdStateMachine, PamResponseInput,
};
use ariel::system::sessions::{SessionEntry, build_launch_command, discover_sessions};
use ariel::system::users::{SystemUser, discover_users};
use ariel::ui::bridge::{
    InitialUiState, UiCommand, apply_initial_state, bind_callbacks, format_clock_texts,
    push_auth_update, push_clock_texts,
};
use ariel::ui::loader::load_greeter_ui;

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

fn main() -> ExitCode {
    init_tracing();
    let cli = Cli::parse();

    if cli.validate_theme.is_some() || cli.hot_reload {
        warn!(
            validate_theme = ?cli.validate_theme,
            hot_reload = cli.hot_reload,
            "Phase 3 author tooling flags (--validate-theme / --hot-reload) are scheduled for Phase 3"
        );
    }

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

    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_name("ariel-backend")
        .build()
    {
        Ok(rt) => rt,
        Err(err) => {
            error!(error = %err, "failed to initialize Tokio backend runtime");
            return ExitCode::FAILURE;
        }
    };

    let sessions = discover_sessions(&config.sessions);
    let users = runtime.block_on(discover_users(&config.users));

    let selected_user_index = resolve_initial_user_index(&users, &state, &config);
    let selected_session_index = resolve_initial_session_index(&sessions, &state, &config);

    let (theme_spec, allow_explicit_rel) = match cli.theme.as_deref() {
        Some(spec) => (spec, true),
        None => (config.theme.name.as_str(), false),
    };

    let loaded_ui = match load_greeter_ui(
        theme_spec,
        Path::new(DEFAULT_THEMES_DIR),
        true,
        allow_explicit_rel,
        config.theme.fallback_on_error,
    ) {
        Ok(ui) => ui,
        Err(err) => {
            error!(error = %err, "failed to load any valid Slint UI");
            return ExitCode::FAILURE;
        }
    };

    let (time_text, date_text) = format_clock_texts(Local::now(), &config.behavior);
    let hostname = read_hostname();

    let initial_state = InitialUiState {
        users,
        sessions: sessions.clone(),
        selected_user_index,
        selected_session_index,
        allow_manual_user: config.behavior.allow_manual_user,
        time_text: time_text.clone(),
        date_text: date_text.clone(),
        hostname,
        fallback_notice: loaded_ui.fallback_notice,
    };

    if let Err(err) = apply_initial_state(&loaded_ui.instance, &initial_state) {
        error!(error = %err, "failed to apply initial UI properties");
        return ExitCode::FAILURE;
    }

    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel::<UiCommand>();
    if let Err(err) = bind_callbacks(&loaded_ui.instance, cmd_tx) {
        error!(error = %err, "failed to bind UI callbacks");
        return ExitCode::FAILURE;
    }

    let ui_weak = loaded_ui.instance.as_weak();

    // Dedicated clock ticker running off the main UI thread.
    let clock_weak = ui_weak.clone();
    let behavior_cfg = config.behavior.clone();
    runtime.spawn(async move {
        run_clock_loop(clock_weak, behavior_cfg, time_text, date_text).await;
    });

    // Dedicated authentication and session orchestration task.
    let auth_weak = ui_weak;
    let mock_mode = cli.mock;
    let backend_config = config.clone();
    runtime.spawn(async move {
        if mock_mode {
            let transport = MockGreetdTransport::default();
            run_backend_loop(
                auth_weak,
                cmd_rx,
                transport,
                sessions,
                backend_config,
                state,
                true,
            )
            .await;
        } else {
            match UnixGreetdTransport::from_env() {
                Ok(transport) => {
                    run_backend_loop(
                        auth_weak,
                        cmd_rx,
                        transport,
                        sessions,
                        backend_config,
                        state,
                        false,
                    )
                    .await;
                }
                Err(err) => {
                    error!(error = %err, "GREETD_SOCK unavailable");
                    push_auth_update(
                        &auth_weak,
                        AuthUpdate::Failed {
                            message: "GREETD_SOCK is not set (use --mock for local preview)"
                                .to_string(),
                            clear_input: true,
                        },
                    );
                }
            }
        }
    });

    info!(
        mock = cli.mock,
        using_fallback = loaded_ui.using_fallback,
        "starting Ariel Slint event loop on main thread"
    );

    if let Err(err) = loaded_ui.instance.show() {
        error!(error = %err, "failed to display GreeterWindow");
        runtime.shutdown_timeout(Duration::from_millis(250));
        return ExitCode::FAILURE;
    }

    if let Err(err) = slint::run_event_loop() {
        error!(error = %err, "Slint event loop exited with error");
        runtime.shutdown_timeout(Duration::from_millis(250));
        return ExitCode::FAILURE;
    }

    runtime.shutdown_timeout(Duration::from_millis(250));
    ExitCode::SUCCESS
}

async fn run_clock_loop(
    weak: Weak<ComponentInstance>,
    behavior: ariel::config::BehaviorConfig,
    mut last_time: String,
    mut last_date: String,
) {
    let mut ticker = tokio::time::interval(Duration::from_secs(1));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        ticker.tick().await;
        let (next_time, next_date) = format_clock_texts(Local::now(), &behavior);
        if next_time != last_time || next_date != last_date {
            last_time = next_time.clone();
            last_date = next_date.clone();
            push_clock_texts(&weak, next_time, next_date);
        }
    }
}

async fn run_backend_loop<T: GreetdTransport>(
    weak: Weak<ComponentInstance>,
    mut cmd_rx: UnboundedReceiver<UiCommand>,
    transport: T,
    sessions: Vec<SessionEntry>,
    config: Config,
    mut state: GreeterState,
    mock_mode: bool,
) {
    let mut machine = GreetdStateMachine::new(transport);
    let mut active_session_id: Option<String> = None;
    let mut active_username: Option<String> = None;

    while let Some(command) = cmd_rx.recv().await {
        match command {
            UiCommand::SubmitLogin {
                username,
                initial_secret,
                session_index,
            } => {
                let Some(session) = usize::try_from(session_index)
                    .ok()
                    .and_then(|idx| sessions.get(idx))
                else {
                    push_auth_update(
                        &weak,
                        AuthUpdate::Failed {
                            message: "No desktop session selected".to_string(),
                            clear_input: true,
                        },
                    );
                    continue;
                };

                let launch = match build_launch_command(session, &config.sessions) {
                    Ok(spec) => spec,
                    Err(err) => {
                        push_auth_update(
                            &weak,
                            AuthUpdate::Failed {
                                message: err.to_string(),
                                clear_input: true,
                            },
                        );
                        continue;
                    }
                };

                active_username = Some(username.clone());
                active_session_id = Some(session.id.clone());

                let submission = AuthSubmission {
                    username,
                    initial_secret,
                    launch,
                };

                let mut started = false;
                let res = machine
                    .submit_login(submission, |update| {
                        if matches!(update, AuthUpdate::SessionStarted) {
                            started = true;
                        }
                        push_auth_update(&weak, update);
                    })
                    .await;

                if let Err(err) = res {
                    warn!(error = %err, "greetd submit_login failed");
                }

                if started {
                    finish_authenticated_session(
                        &config,
                        &mut state,
                        active_username.as_deref(),
                        active_session_id.as_deref(),
                        mock_mode,
                    );
                    break;
                }
            }
            UiCommand::SubmitAuthResponse { response } => {
                let mut started = false;
                let res = machine
                    .submit_auth_response(PamResponseInput(response), |update| {
                        if matches!(update, AuthUpdate::SessionStarted) {
                            started = true;
                        }
                        push_auth_update(&weak, update);
                    })
                    .await;

                if let Err(err) = res {
                    warn!(error = %err, "greetd submit_auth_response failed");
                }

                if started {
                    finish_authenticated_session(
                        &config,
                        &mut state,
                        active_username.as_deref(),
                        active_session_id.as_deref(),
                        mock_mode,
                    );
                    break;
                }
            }
            UiCommand::CancelLogin => {
                machine
                    .cancel_login(|update| {
                        push_auth_update(&weak, update);
                    })
                    .await;
            }
            UiCommand::SelectUser { .. } => {
                if machine.is_awaiting_prompt() {
                    machine
                        .cancel_login(|update| {
                            push_auth_update(&weak, update);
                        })
                        .await;
                }
            }
            UiCommand::SelectSession { index } => {
                debug!(session_index = index, "updated active session index");
            }
            UiCommand::PowerAction { action } => {
                info!(
                    action = %action,
                    "power action requested (systemd-logind integration scheduled for Phase 4)"
                );
            }
        }
    }
}

fn finish_authenticated_session(
    config: &Config,
    state: &mut GreeterState,
    username: Option<&str>,
    session_id: Option<&str>,
    mock_mode: bool,
) {
    if mock_mode {
        debug!("skipping state.toml persistence in --mock mode");
    } else {
        if config.behavior.remember_last_user
            && let Some(user) = username
        {
            state.last_user = Some(user.to_string());
        }
        if config.behavior.remember_last_session
            && let Some(id) = session_id
        {
            state.last_session_id = Some(id.to_string());
        }
        if let Err(err) = state.save_atomic(Path::new(DEFAULT_STATE_PATH)) {
            warn!(error = %err, "failed to persist /var/lib/ariel/state.toml");
        }
    }

    // `greetd` cannot launch the user session until the greeter and `cage` exit.
    let _ = slint::invoke_from_event_loop(|| {
        let _ = slint::quit_event_loop();
    });
}

fn resolve_initial_user_index(users: &[SystemUser], state: &GreeterState, config: &Config) -> i32 {
    if users.is_empty() {
        return -1;
    }

    if config.behavior.remember_last_user
        && let Some(last) = state.last_user.as_deref()
        && let Some(pos) = users.iter().position(|user| user.username == last)
    {
        return i32::try_from(pos).unwrap_or(0);
    }

    0
}

fn resolve_initial_session_index(
    sessions: &[SessionEntry],
    state: &GreeterState,
    config: &Config,
) -> i32 {
    if sessions.is_empty() {
        return -1;
    }

    if config.behavior.remember_last_session
        && let Some(last_id) = state.last_session_id.as_deref()
        && let Some(pos) = sessions.iter().position(|session| session.id == last_id)
    {
        return i32::try_from(pos).unwrap_or(0);
    }

    0
}

fn read_hostname() -> String {
    match fs::read_to_string("/etc/hostname") {
        Ok(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                "localhost".to_string()
            } else {
                trimmed.to_string()
            }
        }
        Err(_) => "localhost".to_string(),
    }
}

fn init_tracing() {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .try_init();
}
