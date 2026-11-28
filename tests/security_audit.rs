//! Security and hardening audit tests for Phase 4 (`Zeroizing`, redactions, `input_value`
//! clearing, zero unsafe code, zero production panics, and no secret logging).

use std::fs;
use std::path::{Path, PathBuf};

use slint_interpreter::{SharedString, Value};
use tokio::sync::mpsc;
use zeroize::Zeroizing;

use ariel::greetd::state_machine::{AuthSubmission, PamResponseInput};
use ariel::system::power::PowerCapabilities;
use ariel::system::sessions::LaunchSpec;
use ariel::ui::bridge::{
    InitialUiState, UiCommand, UiHandle, apply_initial_state, apply_snapshot,
    bind_callbacks_with_handle,
};
use ariel::ui::fallback::compile_embedded_default;
use ariel::ui::validator::ensure_headless_platform;

#[test]
fn credential_carrying_types_redact_secrets_in_debug_output() {
    let secret_pw = "s3cr3t-canary-alpha";
    let secret_otp = "s3cr3t-canary-otp";

    let auth_sub = AuthSubmission {
        username: "luiz".to_string(),
        initial_secret: Zeroizing::new(secret_pw.to_string()),
        launch: LaunchSpec {
            cmd: vec!["/usr/bin/start-hyprland".to_string()],
            env: vec!["XDG_SESSION_TYPE=wayland".to_string()],
        },
    };
    let auth_sub_dbg = format!("{auth_sub:?}");
    assert!(!auth_sub_dbg.contains(secret_pw));
    assert!(!auth_sub_dbg.contains("canary"));
    assert!(auth_sub_dbg.contains("[REDACTED]"));

    let pam_resp = PamResponseInput(Zeroizing::new(secret_otp.to_string()));
    let pam_resp_dbg = format!("{pam_resp:?}");
    assert!(!pam_resp_dbg.contains(secret_otp));
    assert!(!pam_resp_dbg.contains("canary"));
    assert!(pam_resp_dbg.contains("[REDACTED]"));

    let cmd_login = UiCommand::SubmitLogin {
        username: "luiz".to_string(),
        initial_secret: Zeroizing::new(secret_pw.to_string()),
        session_index: 0,
    };
    let cmd_login_dbg = format!("{cmd_login:?}");
    assert!(!cmd_login_dbg.contains(secret_pw));
    assert!(cmd_login_dbg.contains("[REDACTED]"));

    let cmd_resp = UiCommand::SubmitAuthResponse {
        response: Zeroizing::new(secret_otp.to_string()),
    };
    let cmd_resp_dbg = format!("{cmd_resp:?}");
    assert!(!cmd_resp_dbg.contains(secret_otp));
    assert!(cmd_resp_dbg.contains("[REDACTED]"));
}

#[test]
fn ui_callbacks_and_snapshot_clear_input_value_immediately() {
    ensure_headless_platform();
    let def = compile_embedded_default().unwrap();
    let instance = def.create().unwrap();

    let initial = InitialUiState {
        users: Vec::new(),
        sessions: Vec::new(),
        selected_user_index: -1,
        selected_session_index: -1,
        allow_manual_user: true,
        time_text: "18:45".to_string(),
        date_text: "Saturday, November 28".to_string(),
        hostname: "cachy".to_string(),
        caps_lock: false,
        power: PowerCapabilities::default(),
        fallback_notice: None,
    };

    apply_initial_state(&instance, &initial).unwrap();
    let handle = UiHandle::new(&instance, &initial);
    let (tx, mut rx) = mpsc::unbounded_channel();
    bind_callbacks_with_handle(&instance, tx, handle.clone()).unwrap();

    // 1. Submitting login immediately clears `input_value`.
    instance
        .set_property(
            "input_value",
            Value::String(SharedString::from("sensitive-password")),
        )
        .unwrap();
    instance
        .invoke(
            "submit_login",
            &[
                Value::String(SharedString::from("luiz")),
                Value::String(SharedString::from("sensitive-password")),
                Value::Number(0.0),
            ],
        )
        .unwrap();
    assert_eq!(
        instance.get_property("input_value").unwrap(),
        Value::String(SharedString::new())
    );
    assert!(matches!(rx.try_recv(), Ok(UiCommand::SubmitLogin { .. })));

    // 2. Submitting secondary PAM response immediately clears `input_value`.
    instance
        .set_property(
            "input_value",
            Value::String(SharedString::from("sensitive-otp")),
        )
        .unwrap();
    instance
        .invoke(
            "submit_auth_response",
            &[Value::String(SharedString::from("sensitive-otp"))],
        )
        .unwrap();
    assert_eq!(
        instance.get_property("input_value").unwrap(),
        Value::String(SharedString::new())
    );
    assert!(matches!(
        rx.try_recv(),
        Ok(UiCommand::SubmitAuthResponse { .. })
    ));

    // 3. Cancelling login clears `input_value`.
    instance
        .set_property(
            "input_value",
            Value::String(SharedString::from("partial-entry")),
        )
        .unwrap();
    instance.invoke("cancel_login", &[]).unwrap();
    assert_eq!(
        instance.get_property("input_value").unwrap(),
        Value::String(SharedString::new())
    );
    assert!(matches!(rx.try_recv(), Ok(UiCommand::CancelLogin)));

    // 4. Snapshot application never carries over secrets and resets `input_value`.
    instance
        .set_property(
            "input_value",
            Value::String(SharedString::from("still-dirty")),
        )
        .unwrap();
    let snap = handle.snapshot();
    apply_snapshot(&instance, &snap).unwrap();
    assert_eq!(
        instance.get_property("input_value").unwrap(),
        Value::String(SharedString::new())
    );

    // Ensure snapshot / handle Debug never exposes any previously typed input.
    let handle_dbg = format!("{handle:?}");
    assert!(!handle_dbg.contains("sensitive-password"));
    assert!(!handle_dbg.contains("sensitive-otp"));
    assert!(!handle_dbg.contains("partial-entry"));
    assert!(!handle_dbg.contains("still-dirty"));
}

#[test]
fn crate_source_audit_enforces_hardening_invariants() {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let src_dir = manifest_dir.join("src");

    for root in [src_dir.join("lib.rs"), src_dir.join("main.rs")] {
        let content = fs::read_to_string(&root).unwrap();
        assert!(
            content.contains("#![forbid(unsafe_code)]"),
            "{} must forbid unsafe_code",
            root.display()
        );
        assert!(
            content.contains("clippy::unwrap_used"),
            "{} must deny clippy::unwrap_used",
            root.display()
        );
        assert!(
            content.contains("clippy::expect_used"),
            "{} must deny clippy::expect_used",
            root.display()
        );
    }

    let mut rust_files = Vec::new();
    collect_rs_files(&src_dir, &mut rust_files);
    assert!(!rust_files.is_empty());

    for file in rust_files {
        let raw = fs::read_to_string(&file).unwrap();
        let non_comment: String = raw
            .lines()
            .filter(|line| {
                let trimmed = line.trim_start();
                !trimmed.starts_with("//")
            })
            .collect::<Vec<_>>()
            .join("\n");

        assert!(
            !non_comment.contains("unsafe {"),
            "unsafe block found in {}",
            file.display()
        );
        assert!(
            !non_comment.contains("sh -c") && !non_comment.contains("\"-c\""),
            "shell execution pattern found in {}",
            file.display()
        );
        assert!(
            !non_comment.contains("/.face"),
            "forbidden home .face read pattern found in {}",
            file.display()
        );
        assert!(
            !non_comment.contains("Connection::session"),
            "forbidden D-Bus session bus connection found in {}",
            file.display()
        );
        assert!(
            !non_comment.contains("dbg!("),
            "debug macro found in {}",
            file.display()
        );
        if file != src_dir.join("main.rs") {
            assert!(
                !non_comment.contains("println!(") && !non_comment.contains("eprintln!("),
                "unexpected stdout/stderr macro in {}",
                file.display()
            );
        }
    }
}

fn collect_rs_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let entries = fs::read_dir(dir).unwrap();
    for entry in entries {
        let path = entry.unwrap().path();
        if path.is_dir() {
            collect_rs_files(&path, out);
        } else if path.extension().and_then(|ext| ext.to_str()) == Some("rs") {
            out.push(path);
        }
    }
}
