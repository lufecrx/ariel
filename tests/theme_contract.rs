//! Contract v1 validation, fallback theme, bridge redaction, and clock formatting tests.

use std::fs;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};

use chrono::{Locale, TimeZone};
use slint::platform::software_renderer::{MinimalSoftwareWindow, RepaintBufferType};
use slint::platform::{Platform, PlatformError, WindowAdapter};
use slint_interpreter::{SharedString, Value};
use tokio::sync::mpsc;
use zeroize::Zeroizing;

struct HeadlessTestPlatform;

impl Platform for HeadlessTestPlatform {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
        Ok(MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer))
    }
}

fn ensure_headless_slint_platform() {
    // Slint's context is thread-local, so each test thread registers its own headless platform.
    let _ = slint::platform::set_platform(Box::new(HeadlessTestPlatform));
}

use ariel::config::BehaviorConfig;
use ariel::system::sessions::{SessionEntry, SessionType};
use ariel::system::users::SystemUser;
use ariel::ui::UiError;
use ariel::ui::bridge::{
    InitialUiState, UiCommand, apply_initial_state, bind_callbacks, format_clock_texts,
    parse_chrono_locale,
};
use ariel::ui::fallback::{compile_embedded_default, embedded_main_source};
use ariel::ui::loader::load_greeter_ui;
use ariel::ui::validator::{
    validate_component_definition, validate_instance_structs, validate_source,
};

static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(prefix: &str) -> Self {
        let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("{prefix}-{}-{seq}", std::process::id()));
        fs::create_dir_all(&path).unwrap();
        Self { path }
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

#[test]
fn embedded_default_theme_compiles_and_satisfies_contract_v1() {
    ensure_headless_slint_platform();
    let def = compile_embedded_default().unwrap();
    validate_component_definition(&def).unwrap();

    let instance = def.create().unwrap();
    validate_instance_structs(&instance).unwrap();

    let initial = InitialUiState {
        users: vec![SystemUser {
            username: "luiz".to_string(),
            display_name: "Luiz".to_string(),
            avatar_path: None,
        }],
        sessions: vec![SessionEntry {
            id: "hyprland".to_string(),
            name: "Hyprland".to_string(),
            session_type: SessionType::Wayland,
            argv: vec!["/usr/bin/start-hyprland".to_string()],
            desktop_names: vec!["Hyprland".to_string()],
        }],
        selected_user_index: 0,
        selected_session_index: 0,
        allow_manual_user: true,
        time_text: "17:45".to_string(),
        date_text: "Saturday, November 28".to_string(),
        hostname: "cachyos-test".to_string(),
        fallback_notice: None,
    };

    apply_initial_state(&instance, &initial).unwrap();
    let (tx, _rx) = mpsc::unbounded_channel();
    bind_callbacks(&instance, tx).unwrap();

    assert_eq!(
        instance.get_property("auth_state").unwrap(),
        Value::String(SharedString::from("idle"))
    );
    assert_eq!(
        instance.get_property("hostname").unwrap(),
        Value::String(SharedString::from("cachyos-test"))
    );
}

#[test]
fn validator_rejects_syntax_errors_missing_props_wrong_types_and_missing_callbacks() {
    let valid = embedded_main_source().unwrap();

    // 1. Broken syntax
    let err_syntax = validate_source("export component Broken {{{", Path::new("broken.slint"));
    assert!(matches!(err_syntax, Err(UiError::CompileFailed(_))));

    // 2. Missing GreeterWindow root export
    let err_root = validate_source(
        "export component OtherWindow inherits Window {}",
        Path::new("other.slint"),
    );
    assert!(matches!(err_root, Err(UiError::MissingRootComponent(_))));

    // 3. Missing required `input_value`
    let missing_input = valid
        .replace("in-out property <string> input_value: \"\";", "")
        .replace("text <=> root.input_value;", "text: \"\";")
        .replace("root.input_value", "\"\"");
    let err_missing = validate_source(&missing_input, Path::new("missing_input.slint"));
    assert!(matches!(err_missing, Err(UiError::ContractViolation(_))));

    // 4. Wrong property type (`caps_lock: string` instead of `bool`)
    let wrong_type = valid.replace(
        "in property <bool> caps_lock: false;",
        "in property <string> caps_lock: \"false\";",
    );
    let wrong_type = wrong_type.replace("if (root.caps_lock):", "if (root.caps_lock != \"\"):");
    let err_type = validate_source(&wrong_type, Path::new("wrong_type.slint"));
    assert!(matches!(err_type, Err(UiError::ContractViolation(_))));

    // 5. Missing required callback (`submit_auth_response`)
    let missing_cb = valid.replace("callback submit_auth_response(string);", "");
    let missing_cb = missing_cb.replace(
        "root.submit_auth_response(root.input_value);",
        "root.cancel_login();",
    );
    let err_cb = validate_source(&missing_cb, Path::new("missing_cb.slint"));
    assert!(matches!(err_cb, Err(UiError::ContractViolation(_))));
}

#[test]
fn validator_catches_incompatible_userinfo_struct_schema() {
    ensure_headless_slint_platform();
    let valid = embedded_main_source().unwrap();
    // Corrupt UserInfo by dropping `has_avatar` and changing `avatar` usage
    let bad_struct = valid
        .replace("has_avatar: bool,", "")
        .replace("root.users[root.selected_user_index].has_avatar", "false");
    let def = validate_source(&bad_struct, Path::new("bad_struct.slint")).unwrap();
    let instance = def.create().unwrap();
    let res = validate_instance_structs(&instance);
    assert!(matches!(res, Err(UiError::ContractViolation(_))));
}

#[test]
fn loader_falls_back_cleanly_on_broken_external_themes_and_respects_fallback_flag() {
    ensure_headless_slint_platform();
    let temp = TempDir::new("ariel-loader");
    let themes_root = temp.path.join("themes");
    let broken_theme = themes_root.join("broken");
    let bad_version_theme = themes_root.join("badver");
    let traversal_theme = themes_root.join("traversal");
    fs::create_dir_all(&broken_theme).unwrap();
    fs::create_dir_all(&bad_version_theme).unwrap();
    fs::create_dir_all(&traversal_theme).unwrap();

    fs::write(
        broken_theme.join("theme.toml"),
        "contract_version = 1\nname = \"Broken\"\nentry = \"main.slint\"\n",
    )
    .unwrap();
    fs::write(broken_theme.join("main.slint"), "not valid slint {{{").unwrap();

    fs::write(
        bad_version_theme.join("theme.toml"),
        "contract_version = 99\nname = \"Future\"\nentry = \"main.slint\"\n",
    )
    .unwrap();
    fs::write(
        bad_version_theme.join("main.slint"),
        embedded_main_source().unwrap(),
    )
    .unwrap();

    fs::write(
        traversal_theme.join("theme.toml"),
        "contract_version = 1\nname = \"Traversal\"\nentry = \"../outside.slint\"\n",
    )
    .unwrap();

    // Fallback enabled -> returns embedded default with non-empty fallback_notice
    let loaded_broken = load_greeter_ui("broken", &themes_root, false, false, true).unwrap();
    assert!(loaded_broken.using_fallback);
    assert!(
        loaded_broken
            .fallback_notice
            .as_deref()
            .is_some_and(|s| s.contains("broken"))
    );

    let loaded_bad_ver = load_greeter_ui("badver", &themes_root, false, false, true).unwrap();
    assert!(loaded_bad_ver.using_fallback);

    let loaded_traversal = load_greeter_ui("traversal", &themes_root, false, false, true).unwrap();
    assert!(loaded_traversal.using_fallback);

    // Fallback disabled -> surfaces the underlying error
    let hard_err = load_greeter_ui("broken", &themes_root, false, false, false);
    assert!(matches!(hard_err, Err(UiError::CompileFailed(_))));

    // Default theme without `/usr/share/ariel/themes/default` loads embedded cleanly without banner
    let default_loaded = load_greeter_ui("default", &themes_root, false, false, true).unwrap();
    assert!(!default_loaded.using_fallback);
    assert_eq!(default_loaded.fallback_notice, None);
}

#[test]
fn ui_command_debug_redacts_secrets() {
    let login_cmd = UiCommand::SubmitLogin {
        username: "luiz".to_string(),
        initial_secret: Zeroizing::new("very-secret-pw-123".to_string()),
        session_index: 0,
    };
    let login_dbg = format!("{login_cmd:?}");
    assert!(!login_dbg.contains("very-secret-pw-123"));
    assert!(login_dbg.contains("[REDACTED]"));
    assert!(login_dbg.contains("luiz"));

    let auth_cmd = UiCommand::SubmitAuthResponse {
        response: Zeroizing::new("totp-code-999".to_string()),
    };
    let auth_dbg = format!("{auth_cmd:?}");
    assert!(!auth_dbg.contains("totp-code-999"));
    assert!(auth_dbg.contains("[REDACTED]"));
}

#[test]
fn clock_formatter_supports_locales_and_falls_back_gracefully() {
    assert_eq!(parse_chrono_locale("en_US.UTF-8"), Locale::en_US);
    assert_eq!(parse_chrono_locale("pt_BR.UTF-8"), Locale::pt_BR);
    assert_eq!(parse_chrono_locale("C"), Locale::POSIX);
    assert_eq!(parse_chrono_locale("xx_INVALID.UTF-8"), Locale::POSIX);

    let dt = chrono::Local
        .with_ymd_and_hms(2026, 11, 28, 17, 45, 0)
        .unwrap();

    let cfg = BehaviorConfig {
        time_format: "%H:%M".to_string(),
        date_format: "%A, %B %d".to_string(),
        locale: "en_US.UTF-8".to_string(),
        ..BehaviorConfig::default()
    };
    let (time_txt, date_txt) = format_clock_texts(dt, &cfg);
    assert_eq!(time_txt, "17:45");
    assert_eq!(date_txt, "Saturday, November 28");

    // Malformed format string must never panic
    let bad_cfg = BehaviorConfig {
        time_format: "%".to_string(),
        date_format: "%Q".to_string(),
        locale: "nonexistent".to_string(),
        ..BehaviorConfig::default()
    };
    let (fallback_time, fallback_date) = format_clock_texts(dt, &bad_cfg);
    assert_eq!(fallback_time, "17:45");
    assert_eq!(fallback_date, "2026-11-28");
}
