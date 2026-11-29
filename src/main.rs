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
use slint_interpreter::ComponentHandle;
use tokio::sync::mpsc::{self, UnboundedReceiver};
use tracing::{debug, error, info, warn};
use tracing_subscriber::EnvFilter;

use ariel::config::{
    Config, DEFAULT_STATE_PATH, DEFAULT_THEMES_DIR, GreeterState, resolve_theme_dir,
};
use ariel::greetd::protocol::{GreetdTransport, MockGreetdTransport, UnixGreetdTransport};
use ariel::greetd::state_machine::{
    AuthSubmission, AuthUpdate, GreetdStateMachine, PamResponseInput, StateMachineError,
};
use ariel::system::leds::read_system_caps_lock;
use ariel::system::power::{
    PowerActionKind, detect_system_power_capabilities, perform_system_power_action,
};
use ariel::system::sessions::{SessionEntry, build_launch_command, discover_sessions};
use ariel::system::users::{SystemUser, discover_users};
use ariel::ui::bridge::{
    InitialUiState, UiCommand, UiHandle, apply_initial_state, bind_callbacks_with_handle,
    format_clock_texts, push_auth_update, push_caps_lock, push_clock_texts, push_power_status,
};
use ariel::ui::hot_reload::{run_hot_reload_loop, set_active_ui_instance, start_theme_watcher};
use ariel::ui::loader::{load_greeter_ui, resolve_watch_dir};
use ariel::ui::validator::validate_theme_dir;
use notify::RecommendedWatcher;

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

    if let Some(theme_path) = cli.validate_theme.as_deref() {
        return run_validate_theme(theme_path);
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

    let (theme_spec, allow_explicit_rel) = match cli.theme.as_deref() {
        Some(spec) => (spec, true),
        None => (config.theme.name.as_str(), false),
    };

    let watch_dir = if cli.hot_reload {
        match resolve_watch_dir(
            theme_spec,
            Path::new(DEFAULT_THEMES_DIR),
            true,
            allow_explicit_rel,
        ) {
            Ok(dir) => Some(dir),
            Err(err) => {
                error!(error = %err, "cannot start --hot-reload");
                return ExitCode::FAILURE;
            }
        }
    } else {
        None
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
    let (users, power) = runtime.block_on(async {
        tokio::join!(
            discover_users(&config.users),
            detect_system_power_capabilities()
        )
    });

    let selected_user_index = resolve_initial_user_index(&users, &state, &config);
    let selected_session_index = resolve_initial_session_index(&sessions, &state, &config);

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
    let caps_lock = read_system_caps_lock();

    let initial_state = InitialUiState {
        users,
        sessions: sessions.clone(),
        selected_user_index,
        selected_session_index,
        allow_manual_user: config.behavior.allow_manual_user,
        time_text: time_text.clone(),
        date_text: date_text.clone(),
        hostname,
        caps_lock,
        power,
        fallback_notice: loaded_ui.fallback_notice,
    };

    if let Err(err) = apply_initial_state(&loaded_ui.instance, &initial_state) {
        error!(error = %err, "failed to apply initial UI properties");
        return ExitCode::FAILURE;
    }

    let ui_handle = UiHandle::new(&loaded_ui.instance, &initial_state);
    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel::<UiCommand>();
    if let Err(err) =
        bind_callbacks_with_handle(&loaded_ui.instance, cmd_tx.clone(), ui_handle.clone())
    {
        error!(error = %err, "failed to bind UI callbacks");
        return ExitCode::FAILURE;
    }

    // Dedicated clock, Caps Lock LED, and greetd backend tasks off the main UI thread.
    spawn_clock_and_led_tasks(
        &runtime,
        &ui_handle,
        &config.behavior,
        time_text,
        date_text,
        caps_lock,
    );
    spawn_backend_task(
        &runtime, &ui_handle, cmd_rx, sessions, &config, state, cli.mock,
    );

    // Keep watcher alive for the duration of the event loop when `--hot-reload` is enabled.
    let _watcher = match setup_hot_reload(&runtime, watch_dir, cmd_tx, ui_handle) {
        Ok(watcher) => watcher,
        Err(()) => {
            runtime.shutdown_timeout(Duration::from_millis(250));
            return ExitCode::FAILURE;
        }
    };

    if let Err(err) = slint::set_xdg_app_id("ariel") {
        warn!(error = %err, "failed to set Wayland xdg_app_id");
    }
    if !cli.mock {
        // Ensure production greeter windows fill the entire output regardless of theme defaults.
        loaded_ui.instance.window().set_fullscreen(true);
    }

    info!(
        mock = cli.mock,
        hot_reload = cli.hot_reload,
        using_fallback = loaded_ui.using_fallback,
        "starting Ariel Slint event loop on main thread"
    );

    if let Err(err) = loaded_ui.instance.show() {
        error!(error = %err, "failed to display GreeterWindow");
        runtime.shutdown_timeout(Duration::from_millis(250));
        return ExitCode::FAILURE;
    }

    set_active_ui_instance(Some(loaded_ui.instance));

    let event_loop_result = slint::run_event_loop();
    set_active_ui_instance(None);

    if let Err(err) = event_loop_result {
        error!(error = %err, "Slint event loop exited with error");
        runtime.shutdown_timeout(Duration::from_millis(250));
        return ExitCode::FAILURE;
    }

    runtime.shutdown_timeout(Duration::from_millis(250));
    ExitCode::SUCCESS
}

fn spawn_clock_and_led_tasks(
    runtime: &tokio::runtime::Runtime,
    ui_handle: &UiHandle,
    behavior: &ariel::config::BehaviorConfig,
    time_text: String,
    date_text: String,
    caps_lock: bool,
) {
    let clock_handle = ui_handle.clone();
    let behavior_cfg = behavior.clone();
    runtime.spawn(async move {
        run_clock_loop(clock_handle, behavior_cfg, time_text, date_text).await;
    });

    let leds_handle = ui_handle.clone();
    runtime.spawn(async move {
        run_caps_lock_loop(leds_handle, caps_lock).await;
    });
}

fn spawn_backend_task(
    runtime: &tokio::runtime::Runtime,
    ui_handle: &UiHandle,
    cmd_rx: UnboundedReceiver<UiCommand>,
    sessions: Vec<SessionEntry>,
    config: &Config,
    state: GreeterState,
    mock_mode: bool,
) {
    let auth_handle = ui_handle.clone();
    let backend_config = config.clone();
    runtime.spawn(async move {
        if mock_mode {
            let transport = MockGreetdTransport::default();
            run_backend_loop(
                auth_handle,
                cmd_rx,
                transport,
                sessions,
                backend_config,
                state,
                true,
            )
            .await;
            return;
        }

        match UnixGreetdTransport::from_env() {
            Ok(transport) => {
                run_backend_loop(
                    auth_handle,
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
                    &auth_handle,
                    AuthUpdate::Failed {
                        message: "GREETD_SOCK is not set (use --mock for local preview)"
                            .to_string(),
                        clear_input: true,
                    },
                );
            }
        }
    });
}

fn setup_hot_reload(
    runtime: &tokio::runtime::Runtime,
    watch_dir: Option<PathBuf>,
    cmd_tx: mpsc::UnboundedSender<UiCommand>,
    ui_handle: UiHandle,
) -> Result<Option<RecommendedWatcher>, ()> {
    let Some(dir) = watch_dir else {
        return Ok(None);
    };

    let (reload_tx, reload_rx) = mpsc::unbounded_channel();
    match start_theme_watcher(dir.clone(), reload_tx) {
        Ok(watcher) => {
            runtime.spawn(async move {
                run_hot_reload_loop(reload_rx, dir, cmd_tx, ui_handle).await;
            });
            Ok(Some(watcher))
        }
        Err(err) => {
            error!(error = %err, "failed to start theme hot-reload watcher");
            Err(())
        }
    }
}

fn run_validate_theme(path: &Path) -> ExitCode {
    let spec = path.to_string_lossy();
    let theme_dir = match resolve_theme_dir(&spec, Path::new(DEFAULT_THEMES_DIR), true, true) {
        Ok(dir) => dir,
        Err(err) => {
            eprintln!("Theme validation failed for '{}': {err}", path.display());
            return ExitCode::FAILURE;
        }
    };

    match validate_theme_dir(&theme_dir) {
        Ok(manifest) => {
            let version = if manifest.version.is_empty() {
                "unversioned".to_string()
            } else {
                format!("v{}", manifest.version)
            };
            println!(
                "Theme '{}' ({version}, Contract v{}) at '{}' is valid.",
                manifest.name,
                manifest.contract_version,
                theme_dir.display()
            );
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("Theme validation failed for '{}': {err}", path.display());
            ExitCode::FAILURE
        }
    }
}

async fn run_clock_loop(
    handle: UiHandle,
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
            push_clock_texts(&handle, next_time, next_date);
        }
    }
}

async fn run_caps_lock_loop(handle: UiHandle, mut last_caps: bool) {
    let mut ticker = tokio::time::interval(Duration::from_millis(200));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        ticker.tick().await;
        let next_caps = read_system_caps_lock();
        if next_caps != last_caps {
            last_caps = next_caps;
            push_caps_lock(&handle, next_caps);
        }
    }
}

async fn run_backend_loop<T: GreetdTransport>(
    handle: UiHandle,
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
                    drop(initial_secret);
                    push_auth_update(
                        &handle,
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
                        drop(initial_secret);
                        push_auth_update(
                            &handle,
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
                        push_auth_update(&handle, update);
                    })
                    .await;

                log_and_recover_auth_error(&handle, res, "submit_login");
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
                        push_auth_update(&handle, update);
                    })
                    .await;

                log_and_recover_auth_error(&handle, res, "submit_auth_response");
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
                active_username = None;
                active_session_id = None;
                machine
                    .cancel_login(|update| {
                        push_auth_update(&handle, update);
                    })
                    .await;
            }
            UiCommand::SelectUser { .. } => {
                if machine.is_awaiting_prompt() {
                    active_username = None;
                    active_session_id = None;
                    machine
                        .cancel_login(|update| {
                            push_auth_update(&handle, update);
                        })
                        .await;
                }
            }
            UiCommand::SelectSession { index } => {
                debug!(session_index = index, "updated active session index");
            }
            UiCommand::PowerAction { action } => {
                handle_power_action(&handle, &action, mock_mode).await;
            }
        }
    }
}

async fn handle_power_action(handle: &UiHandle, raw_action: &str, mock_mode: bool) {
    if mock_mode {
        match PowerActionKind::parse(raw_action) {
            Ok(kind) => {
                info!(action = %kind, "simulated power action in --mock mode");
                push_power_status(
                    handle,
                    format!("Mock power action simulated: {kind}"),
                    false,
                );
            }
            Err(err) => {
                warn!(error = %err, "ignored invalid power action in --mock mode");
                push_power_status(handle, err.to_string(), true);
            }
        }
        return;
    }

    match perform_system_power_action(raw_action).await {
        Ok(kind) => {
            info!(action = %kind, "executed systemd-logind power action");
            if matches!(kind, PowerActionKind::Suspend | PowerActionKind::Hibernate) {
                push_power_status(handle, String::new(), false);
            }
        }
        Err(err) => {
            warn!(action = raw_action, error = %err, "systemd-logind power action failed");
            push_power_status(handle, err.to_string(), true);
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

    // `greetd` cannot launch the user session until the greeter and Wayland compositor exit.
    let _ = slint::invoke_from_event_loop(|| {
        let _ = slint::quit_event_loop();
    });
}

fn log_and_recover_auth_error(
    handle: &UiHandle,
    res: Result<(), StateMachineError>,
    step_name: &str,
) {
    if let Err(err) = res {
        warn!(error = %err, step = step_name, "greetd auth step failed");
        // Ensure non-transport state errors also clear `is_authenticating` on the UI thread.
        match err {
            StateMachineError::NotAwaitingPrompt => {
                push_auth_update(handle, AuthUpdate::Cancelled);
            }
            StateMachineError::UnexpectedAuthMessage => {
                push_auth_update(
                    handle,
                    AuthUpdate::Failed {
                        message: err.to_string(),
                        clear_input: true,
                    },
                );
            }
            StateMachineError::Transport(_) => {}
        }
    }
}

fn resolve_initial_user_index(users: &[SystemUser], state: &GreeterState, config: &Config) -> i32 {
    resolve_initial_index(
        users,
        config.behavior.remember_last_user,
        state.last_user.as_deref(),
        |user| user.username.as_str(),
    )
}

fn resolve_initial_session_index(
    sessions: &[SessionEntry],
    state: &GreeterState,
    config: &Config,
) -> i32 {
    resolve_initial_index(
        sessions,
        config.behavior.remember_last_session,
        state.last_session_id.as_deref(),
        |session| session.id.as_str(),
    )
}

fn resolve_initial_index<T>(
    items: &[T],
    remember: bool,
    saved_key: Option<&str>,
    key_fn: impl Fn(&T) -> &str,
) -> i32 {
    if items.is_empty() {
        return -1;
    }

    if remember
        && let Some(target) = saved_key
        && let Some(pos) = items.iter().position(|item| key_fn(item) == target)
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
