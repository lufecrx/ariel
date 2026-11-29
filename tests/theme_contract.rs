//! Contract v1 validation, fallback theme, bridge redaction, and clock formatting tests.

use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use chrono::{Locale, TimeZone};
use slint_interpreter::{ComponentHandle, SharedString, Value};
use tokio::sync::mpsc;
use zeroize::Zeroizing;

use ariel::config::BehaviorConfig;
use ariel::greetd::state_machine::{AuthUpdate, PromptMode};
use ariel::system::power::PowerCapabilities;
use ariel::system::sessions::{SessionEntry, SessionType};
use ariel::system::users::SystemUser;
use ariel::ui::UiError;
use ariel::ui::bridge::{
    InitialUiState, UiCommand, UiHandle, apply_initial_state, apply_snapshot, bind_callbacks,
    bind_callbacks_with_handle, format_clock_texts, normalize_prompt_label, parse_chrono_locale,
    push_auth_update,
};
use ariel::ui::contract::{AuthState, UiPromptMode};
use ariel::ui::fallback::{compile_embedded_default, embedded_main_source};
use ariel::ui::hot_reload::{format_reload_error_notice, is_relevant_theme_path};
use ariel::ui::loader::load_greeter_ui;
use ariel::ui::validator::{
    ensure_headless_platform, validate_component_definition, validate_instance_structs,
    validate_source, validate_theme_dir,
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
    ensure_headless_platform();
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
        caps_lock: false,
        power: PowerCapabilities::default(),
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
    ensure_headless_platform();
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
fn validator_rejects_output_only_input_value_property() {
    ensure_headless_platform();
    let valid = embedded_main_source().unwrap();
    let output_only_input = valid
        .replace(
            "in-out property <string> input_value: \"\";",
            "out property <string> input_value: \"\";",
        )
        .replace("text <=> root.input_value;", "text: \"\";");
    let def = validate_source(&output_only_input, Path::new("readonly_input.slint")).unwrap();
    let instance = def.create().unwrap();
    let res = validate_instance_structs(&instance);
    assert!(matches!(res, Err(UiError::ContractViolation(_))));
}

#[test]
fn loader_falls_back_cleanly_on_broken_external_themes_and_respects_fallback_flag() {
    ensure_headless_platform();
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

#[test]
fn external_theme_supports_subcomponent_imports_and_nested_entry() {
    ensure_headless_platform();
    let temp = TempDir::new("ariel-ext-imports");
    let themes_root = temp.path.join("themes");
    let custom_dir = themes_root.join("custom");
    let components_dir = custom_dir.join("components");
    let ui_dir = custom_dir.join("ui");
    fs::create_dir_all(&components_dir).unwrap();
    fs::create_dir_all(&ui_dir).unwrap();

    fs::write(
        custom_dir.join("theme.toml"),
        "contract_version = 1\nname = \"Custom MultiFile\"\nversion = \"0.2.0\"\nentry = \"ui/greeter.slint\"\n",
    )
    .unwrap();
    fs::write(
        components_dir.join("badge.slint"),
        "export component HeaderBadge inherits Rectangle {\n    in property <string> label;\n    Text { text: root.label; }\n}\n",
    )
    .unwrap();

    // Import using root include path (`components/badge.slint`) inside nested `ui/greeter.slint`.
    let custom_main = format!(
        "import {{ HeaderBadge }} from \"components/badge.slint\";\n{}",
        embedded_main_source().unwrap()
    );
    fs::write(ui_dir.join("greeter.slint"), custom_main).unwrap();

    let loaded = load_greeter_ui("custom", &themes_root, false, false, false).unwrap();
    assert!(!loaded.using_fallback);
    assert_eq!(loaded.fallback_notice, None);

    let manifest = validate_theme_dir(&custom_dir).unwrap();
    assert_eq!(manifest.name, "Custom MultiFile");
    assert_eq!(manifest.contract_version, 1);
}

#[test]
fn fallback_handles_missing_manifest_missing_entry_symlink_escape_broken_import_and_bad_session_struct()
 {
    ensure_headless_platform();
    let temp = TempDir::new("ariel-fallback-matrix");
    let themes_root = temp.path.join("themes");
    let outside_dir = temp.path.join("outside");
    fs::create_dir_all(&themes_root).unwrap();
    fs::create_dir_all(&outside_dir).unwrap();

    // 1. Missing theme.toml
    let no_manifest = themes_root.join("no-manifest");
    fs::create_dir_all(&no_manifest).unwrap();
    let res = load_greeter_ui("no-manifest", &themes_root, false, false, true).unwrap();
    assert!(res.using_fallback);
    assert!(res.fallback_notice.is_some());

    // 2. Missing entry file
    let no_entry = themes_root.join("no-entry");
    fs::create_dir_all(&no_entry).unwrap();
    fs::write(
        no_entry.join("theme.toml"),
        "contract_version = 1\nname = \"NoEntry\"\nentry = \"missing.slint\"\n",
    )
    .unwrap();
    let res = load_greeter_ui("no-entry", &themes_root, false, false, true).unwrap();
    assert!(res.using_fallback);

    // 3. Symlink entry escaping theme root
    let escaped = themes_root.join("escaped");
    fs::create_dir_all(&escaped).unwrap();
    fs::write(
        outside_dir.join("evil.slint"),
        embedded_main_source().unwrap(),
    )
    .unwrap();
    symlink(outside_dir.join("evil.slint"), escaped.join("main.slint")).unwrap();
    fs::write(
        escaped.join("theme.toml"),
        "contract_version = 1\nname = \"Escaped\"\nentry = \"main.slint\"\n",
    )
    .unwrap();
    let res = load_greeter_ui("escaped", &themes_root, false, false, true).unwrap();
    assert!(res.using_fallback);

    // 4. Broken syntax in imported subcomponent
    let broken_import = themes_root.join("broken-import");
    fs::create_dir_all(broken_import.join("components")).unwrap();
    fs::write(
        broken_import.join("theme.toml"),
        "contract_version = 1\nname = \"BrokenImport\"\nentry = \"main.slint\"\n",
    )
    .unwrap();
    fs::write(
        broken_import.join("components/bad.slint"),
        "export component Bad {{{{",
    )
    .unwrap();
    fs::write(
        broken_import.join("main.slint"),
        format!(
            "import {{ Bad }} from \"components/bad.slint\";\n{}",
            embedded_main_source().unwrap()
        ),
    )
    .unwrap();
    let res = load_greeter_ui("broken-import", &themes_root, false, false, true).unwrap();
    assert!(res.using_fallback);

    // 5. Broken SessionInfo struct
    let bad_session = themes_root.join("bad-session");
    fs::create_dir_all(&bad_session).unwrap();
    fs::write(
        bad_session.join("theme.toml"),
        "contract_version = 1\nname = \"BadSession\"\nentry = \"main.slint\"\n",
    )
    .unwrap();
    let bad_session_src = embedded_main_source()
        .unwrap()
        .replace("session_type: string,", "")
        .replace(
            "root.sessions[root.selected_session_index].session_type",
            "\"wayland\"",
        );
    fs::write(bad_session.join("main.slint"), bad_session_src).unwrap();
    let res = load_greeter_ui("bad-session", &themes_root, false, false, true).unwrap();
    assert!(res.using_fallback);
    assert!(validate_theme_dir(&bad_session).is_err());

    // 6. Non-existent theme name
    let res = load_greeter_ui("does-not-exist", &themes_root, false, false, true).unwrap();
    assert!(res.using_fallback);
}

#[test]
fn validate_theme_dir_accepts_repo_default_theme() {
    let default_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("themes/default");
    let manifest = validate_theme_dir(&default_dir).unwrap();
    assert_eq!(manifest.name, "Ariel Default");
    assert_eq!(manifest.contract_version, 1);
    assert!(
        embedded_main_source().unwrap().contains("no-frame: true;"),
        "default theme must disable client-side decorations via `no-frame: true;`"
    );
}

#[test]
fn ui_handle_preserves_non_secret_state_across_instance_swaps() {
    ensure_headless_platform();
    let def1 = compile_embedded_default().unwrap();
    let inst1 = def1.create().unwrap();

    let initial = InitialUiState {
        users: vec![
            SystemUser {
                username: "alice".to_string(),
                display_name: "Alice".to_string(),
                avatar_path: None,
            },
            SystemUser {
                username: "bob".to_string(),
                display_name: "Bob".to_string(),
                avatar_path: None,
            },
        ],
        sessions: vec![SessionEntry {
            id: "hyprland".to_string(),
            name: "Hyprland".to_string(),
            session_type: SessionType::Wayland,
            argv: vec!["/usr/bin/start-hyprland".to_string()],
            desktop_names: vec!["Hyprland".to_string()],
        }],
        selected_user_index: 1,
        selected_session_index: 0,
        allow_manual_user: true,
        time_text: "18:20".to_string(),
        date_text: "Saturday, November 28".to_string(),
        hostname: "cachy".to_string(),
        caps_lock: false,
        power: PowerCapabilities::default(),
        fallback_notice: Some("Temporary warning".to_string()),
    };

    apply_initial_state(&inst1, &initial).unwrap();
    let handle = UiHandle::new(&inst1, &initial);
    let (tx, _rx) = mpsc::unbounded_channel();
    bind_callbacks_with_handle(&inst1, tx.clone(), handle.clone()).unwrap();

    // Simulate user entering password and switching to 2FA prompt
    inst1
        .set_property(
            "input_value",
            Value::String(SharedString::from("secret-not-copied")),
        )
        .unwrap();
    let update = AuthUpdate::Prompt {
        mode: PromptMode::Secret,
        label: "Verification code:".to_string(),
    };
    let mut snap = handle.snapshot();
    snap.auth_state = AuthState::Prompting;
    snap.prompt_mode = update.clone_mode();
    snap.prompt_label = normalize_prompt_label("Verification code:");
    snap.fallback_notice.clear();

    let def2 = compile_embedded_default().unwrap();
    let inst2 = def2.create().unwrap();
    apply_snapshot(&inst2, &snap).unwrap();
    bind_callbacks_with_handle(&inst2, tx, handle.clone()).unwrap();
    handle.swap_instance(inst2.as_weak(), String::new());

    assert_eq!(
        inst2.get_property("selected_user_index").unwrap(),
        Value::Number(1.0)
    );
    assert_eq!(
        inst2.get_property("auth_state").unwrap(),
        Value::String(SharedString::from("prompting"))
    );
    assert_eq!(
        inst2.get_property("prompt_label").unwrap(),
        Value::String(SharedString::from("Verification code"))
    );
    assert_eq!(
        inst2.get_property("input_value").unwrap(),
        Value::String(SharedString::new())
    );
    assert_eq!(
        inst2.get_property("fallback_notice").unwrap(),
        Value::String(SharedString::new())
    );
}

trait AuthUpdateExt {
    fn clone_mode(&self) -> UiPromptMode;
}

impl AuthUpdateExt for AuthUpdate {
    fn clone_mode(&self) -> UiPromptMode {
        match self {
            Self::Prompt { mode, .. } => UiPromptMode::from(*mode),
            _ => UiPromptMode::None,
        }
    }
}

#[test]
fn normalize_prompt_label_strips_cli_colons_and_falls_back_on_blank() {
    assert_eq!(normalize_prompt_label("Password:"), "Password");
    assert_eq!(normalize_prompt_label("  Password:  "), "Password");
    assert_eq!(
        normalize_prompt_label("Verification code:"),
        "Verification code"
    );
    assert_eq!(normalize_prompt_label(""), "Password");
    assert_eq!(normalize_prompt_label("   :   "), "Password");
}

#[test]
fn contract_state_enums_match_contract_v1_strings() {
    assert_eq!(AuthState::Idle.as_contract_str(), "idle");
    assert_eq!(AuthState::Prompting.as_contract_str(), "prompting");
    assert_eq!(
        AuthState::Authenticating.as_contract_str(),
        "authenticating"
    );
    assert_eq!(AuthState::Error.as_contract_str(), "error");
    assert_eq!(AuthState::Success.as_contract_str(), "success");

    assert_eq!(UiPromptMode::None.as_contract_str(), "none");
    assert_eq!(UiPromptMode::Visible.as_contract_str(), "visible");
    assert_eq!(UiPromptMode::Secret.as_contract_str(), "secret");
    assert_eq!(UiPromptMode::Info.as_contract_str(), "info");
    assert_eq!(
        UiPromptMode::from(PromptMode::Visible),
        UiPromptMode::Visible
    );
    assert_eq!(UiPromptMode::from(PromptMode::Secret), UiPromptMode::Secret);
}

#[test]
fn push_auth_update_normalizes_pam_prompt_label_in_snapshot() {
    ensure_headless_platform();
    let def = compile_embedded_default().unwrap();
    let inst = def.create().unwrap();
    let initial = InitialUiState {
        users: Vec::new(),
        sessions: Vec::new(),
        selected_user_index: -1,
        selected_session_index: -1,
        allow_manual_user: true,
        time_text: "19:40".to_string(),
        date_text: "Sunday, November 29".to_string(),
        hostname: "ariel-test".to_string(),
        caps_lock: false,
        power: PowerCapabilities::default(),
        fallback_notice: None,
    };
    apply_initial_state(&inst, &initial).unwrap();
    let handle = UiHandle::new(&inst, &initial);

    push_auth_update(
        &handle,
        AuthUpdate::Prompt {
            mode: PromptMode::Secret,
            label: "Password:".to_string(),
        },
    );

    let snap = handle.snapshot();
    assert_eq!(snap.auth_state, AuthState::Prompting);
    assert_eq!(snap.prompt_mode, UiPromptMode::Secret);
    assert_eq!(snap.prompt_label, "Password");

    apply_snapshot(&inst, &snap).unwrap();
    assert_eq!(
        inst.get_property("prompt_label").unwrap(),
        Value::String(SharedString::from("Password"))
    );
}

#[test]
fn hot_reload_path_filter_ignores_editor_swap_files_and_accepts_theme_assets() {
    assert!(is_relevant_theme_path(Path::new("/tmp/theme/main.slint")));
    assert!(is_relevant_theme_path(Path::new(
        "/tmp/theme/components/Card.SLINT"
    )));
    assert!(is_relevant_theme_path(Path::new("/tmp/theme/theme.toml")));
    assert!(is_relevant_theme_path(Path::new(
        "/tmp/theme/assets/bg.png"
    )));
    assert!(is_relevant_theme_path(Path::new("/tmp/theme/fonts/ui.ttf")));

    assert!(!is_relevant_theme_path(Path::new(
        "/tmp/theme/.main.slint.swp"
    )));
    assert!(!is_relevant_theme_path(Path::new("/tmp/theme/main.slint~")));
    assert!(!is_relevant_theme_path(Path::new(
        "/tmp/theme/.#main.slint"
    )));
    assert!(!is_relevant_theme_path(Path::new("/tmp/theme/.git/index")));
    assert!(!is_relevant_theme_path(Path::new("/tmp/theme/README.md")));
}

#[test]
fn hot_reload_error_notice_skips_generic_multiline_header() {
    let compile_err = UiError::CompileFailed("main.slint:12:5: Syntax error".to_string());
    assert_eq!(
        format_reload_error_notice(&compile_err.to_string()),
        "Hot-reload error: main.slint:12:5: Syntax error"
    );

    let contract_err =
        UiError::ContractViolation(vec!["missing required property 'caps_lock'".to_string()]);
    assert_eq!(
        format_reload_error_notice(&contract_err.to_string()),
        "Hot-reload error: missing required property 'caps_lock'"
    );
}
