//! Integration tests verifying `greetd` IPC state machine flows over a real Unix socket.

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use greetd_ipc::codec::TokioCodec;
use greetd_ipc::{AuthMessageType, ErrorType, Request, Response};
use tokio::net::UnixListener;
use tokio::sync::Mutex;
use zeroize::Zeroizing;

use ariel::greetd::protocol::{MockGreetdTransport, UnixGreetdTransport};
use ariel::greetd::state_machine::{
    AuthSubmission, AuthUpdate, GreetdStateMachine, PamResponseInput, PromptMode,
};
use ariel::system::sessions::LaunchSpec;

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

fn sample_launch_spec() -> LaunchSpec {
    LaunchSpec {
        cmd: vec!["/usr/bin/start-hyprland".to_string()],
        env: vec![
            "XDG_SESSION_TYPE=wayland".to_string(),
            "XDG_CURRENT_DESKTOP=Hyprland".to_string(),
        ],
    }
}

#[tokio::test]
async fn one_step_login_success_sends_start_session_and_completes() {
    let temp = TempDir::new("ariel-greetd-1step");
    let sock_path = temp.path.join("greetd.sock");
    let listener = UnixListener::bind(&sock_path).unwrap();
    let seen_requests = std::sync::Arc::new(Mutex::new(Vec::<String>::new()));
    let seen_clone = seen_requests.clone();

    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();

        let req1 = Request::read_from(&mut stream).await.unwrap();
        seen_clone.lock().await.push(format!("{req1:?}"));
        assert!(matches!(req1, Request::CreateSession { ref username } if username == "alice"));

        Response::AuthMessage {
            auth_message_type: AuthMessageType::Secret,
            auth_message: "Password:".to_string(),
        }
        .write_to(&mut stream)
        .await
        .unwrap();

        let req2 = Request::read_from(&mut stream).await.unwrap();
        match req2 {
            Request::PostAuthMessageResponse { response } => {
                seen_clone
                    .lock()
                    .await
                    .push("PostAuthMessageResponse(Some)".to_string());
                assert_eq!(response.as_deref(), Some("correct-horse-battery"));
            }
            other => panic!("unexpected request: {other:?}"),
        }

        Response::Success.write_to(&mut stream).await.unwrap();

        let req3 = Request::read_from(&mut stream).await.unwrap();
        seen_clone.lock().await.push(format!("{req3:?}"));
        match req3 {
            Request::StartSession { cmd, env } => {
                assert_eq!(cmd, vec!["/usr/bin/start-hyprland"]);
                assert_eq!(
                    env,
                    vec!["XDG_SESSION_TYPE=wayland", "XDG_CURRENT_DESKTOP=Hyprland"]
                );
            }
            other => panic!("expected StartSession, got {other:?}"),
        }

        Response::Success.write_to(&mut stream).await.unwrap();
    });

    let transport = UnixGreetdTransport::from_path(sock_path);
    let mut machine = GreetdStateMachine::new(transport);

    let updates = machine
        .submit_login_collect(AuthSubmission {
            username: "alice".to_string(),
            initial_secret: Zeroizing::new("correct-horse-battery".to_string()),
            launch: sample_launch_spec(),
        })
        .await
        .unwrap();

    server.await.unwrap();
    assert_eq!(updates, vec![AuthUpdate::SessionStarted]);
    assert!(machine.is_completed());
    assert_eq!(seen_requests.lock().await.len(), 3);
}

#[tokio::test]
async fn wrong_password_cancels_session_and_allows_retry_on_same_socket() {
    let temp = TempDir::new("ariel-greetd-retry");
    let sock_path = temp.path.join("greetd.sock");
    let listener = UnixListener::bind(&sock_path).unwrap();

    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();

        // Attempt 1: wrong password -> AuthError -> CancelSession
        assert!(matches!(
            Request::read_from(&mut stream).await.unwrap(),
            Request::CreateSession { .. }
        ));
        Response::AuthMessage {
            auth_message_type: AuthMessageType::Secret,
            auth_message: "Password:".to_string(),
        }
        .write_to(&mut stream)
        .await
        .unwrap();

        let req_bad = Request::read_from(&mut stream).await.unwrap();
        assert!(matches!(
            req_bad,
            Request::PostAuthMessageResponse {
                response: Some(ref pw)
            } if pw == "wrong"
        ));
        Response::Error {
            error_type: ErrorType::AuthError,
            description: "Incorrect password".to_string(),
        }
        .write_to(&mut stream)
        .await
        .unwrap();

        let cancel_req = Request::read_from(&mut stream).await.unwrap();
        assert!(matches!(cancel_req, Request::CancelSession));
        Response::Success.write_to(&mut stream).await.unwrap();

        // Attempt 2 on the same socket -> succeeds
        assert!(matches!(
            Request::read_from(&mut stream).await.unwrap(),
            Request::CreateSession { ref username } if username == "alice"
        ));
        Response::AuthMessage {
            auth_message_type: AuthMessageType::Secret,
            auth_message: "Password:".to_string(),
        }
        .write_to(&mut stream)
        .await
        .unwrap();

        let req_good = Request::read_from(&mut stream).await.unwrap();
        assert!(matches!(
            req_good,
            Request::PostAuthMessageResponse {
                response: Some(ref pw)
            } if pw == "right"
        ));
        Response::Success.write_to(&mut stream).await.unwrap();

        assert!(matches!(
            Request::read_from(&mut stream).await.unwrap(),
            Request::StartSession { .. }
        ));
        Response::Success.write_to(&mut stream).await.unwrap();
    });

    let transport = UnixGreetdTransport::from_path(sock_path);
    let mut machine = GreetdStateMachine::new(transport);

    let first_updates = machine
        .submit_login_collect(AuthSubmission {
            username: "alice".to_string(),
            initial_secret: Zeroizing::new("wrong".to_string()),
            launch: sample_launch_spec(),
        })
        .await
        .unwrap();

    assert_eq!(
        first_updates,
        vec![AuthUpdate::Failed {
            message: "Incorrect password".to_string(),
            clear_input: true,
        }]
    );
    assert!(!machine.is_completed());

    let retry_updates = machine
        .submit_login_collect(AuthSubmission {
            username: "alice".to_string(),
            initial_secret: Zeroizing::new("right".to_string()),
            launch: sample_launch_spec(),
        })
        .await
        .unwrap();

    server.await.unwrap();
    assert_eq!(retry_updates, vec![AuthUpdate::SessionStarted]);
    assert!(machine.is_completed());
}

#[tokio::test]
async fn multi_step_2fa_prompts_for_second_secret_and_succeeds() {
    let temp = TempDir::new("ariel-greetd-2fa");
    let sock_path = temp.path.join("greetd.sock");
    let listener = UnixListener::bind(&sock_path).unwrap();

    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();

        assert!(matches!(
            Request::read_from(&mut stream).await.unwrap(),
            Request::CreateSession { .. }
        ));
        Response::AuthMessage {
            auth_message_type: AuthMessageType::Secret,
            auth_message: "Password:".to_string(),
        }
        .write_to(&mut stream)
        .await
        .unwrap();

        let pw_req = Request::read_from(&mut stream).await.unwrap();
        assert!(matches!(
            pw_req,
            Request::PostAuthMessageResponse {
                response: Some(ref pw)
            } if pw == "step1-secret"
        ));

        // Second PAM factor
        Response::AuthMessage {
            auth_message_type: AuthMessageType::Secret,
            auth_message: "Verification code:".to_string(),
        }
        .write_to(&mut stream)
        .await
        .unwrap();

        let otp_req = Request::read_from(&mut stream).await.unwrap();
        assert!(matches!(
            otp_req,
            Request::PostAuthMessageResponse {
                response: Some(ref otp)
            } if otp == "654321"
        ));

        Response::Success.write_to(&mut stream).await.unwrap();
        assert!(matches!(
            Request::read_from(&mut stream).await.unwrap(),
            Request::StartSession { .. }
        ));
        Response::Success.write_to(&mut stream).await.unwrap();
    });

    let transport = UnixGreetdTransport::from_path(sock_path);
    let mut machine = GreetdStateMachine::new(transport);

    let step1_updates = machine
        .submit_login_collect(AuthSubmission {
            username: "alice".to_string(),
            initial_secret: Zeroizing::new("step1-secret".to_string()),
            launch: sample_launch_spec(),
        })
        .await
        .unwrap();

    assert_eq!(
        step1_updates,
        vec![AuthUpdate::Prompt {
            mode: PromptMode::Secret,
            label: "Verification code:".to_string(),
        }]
    );
    assert!(machine.is_awaiting_prompt());

    let step2_updates = machine
        .submit_auth_response_collect(PamResponseInput(Zeroizing::new("654321".to_string())))
        .await
        .unwrap();

    server.await.unwrap();
    assert_eq!(step2_updates, vec![AuthUpdate::SessionStarted]);
    assert!(machine.is_completed());
}

#[tokio::test]
async fn biometric_info_prompt_automatically_replies_none_and_completes() {
    let temp = TempDir::new("ariel-greetd-info");
    let sock_path = temp.path.join("greetd.sock");
    let listener = UnixListener::bind(&sock_path).unwrap();

    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();

        assert!(matches!(
            Request::read_from(&mut stream).await.unwrap(),
            Request::CreateSession { .. }
        ));
        Response::AuthMessage {
            auth_message_type: AuthMessageType::Info,
            auth_message: "Place your finger on the sensor".to_string(),
        }
        .write_to(&mut stream)
        .await
        .unwrap();

        let ack_req = Request::read_from(&mut stream).await.unwrap();
        assert!(matches!(
            ack_req,
            Request::PostAuthMessageResponse { response: None }
        ));

        Response::Success.write_to(&mut stream).await.unwrap();
        assert!(matches!(
            Request::read_from(&mut stream).await.unwrap(),
            Request::StartSession { .. }
        ));
        Response::Success.write_to(&mut stream).await.unwrap();
    });

    let transport = UnixGreetdTransport::from_path(sock_path);
    let mut machine = GreetdStateMachine::new(transport);

    let updates = machine
        .submit_login_collect(AuthSubmission {
            username: "alice".to_string(),
            initial_secret: Zeroizing::new(String::new()),
            launch: sample_launch_spec(),
        })
        .await
        .unwrap();

    server.await.unwrap();
    assert_eq!(
        updates,
        vec![
            AuthUpdate::Status {
                message: "Place your finger on the sensor".to_string(),
                is_error: false,
            },
            AuthUpdate::SessionStarted,
        ]
    );
    assert!(machine.is_completed());
}

#[tokio::test]
async fn switching_user_or_cancelling_sends_cancel_session_before_new_create_session() {
    let temp = TempDir::new("ariel-greetd-cancel");
    let sock_path = temp.path.join("greetd.sock");
    let listener = UnixListener::bind(&sock_path).unwrap();

    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();

        // User alice gets a Visible prompt and then switches to bob without answering
        assert!(matches!(
            Request::read_from(&mut stream).await.unwrap(),
            Request::CreateSession { ref username } if username == "alice"
        ));
        Response::AuthMessage {
            auth_message_type: AuthMessageType::Visible,
            auth_message: "Token serial:".to_string(),
        }
        .write_to(&mut stream)
        .await
        .unwrap();

        // Must cancel alice's session before creating bob's session
        assert!(matches!(
            Request::read_from(&mut stream).await.unwrap(),
            Request::CancelSession
        ));
        Response::Success.write_to(&mut stream).await.unwrap();

        assert!(matches!(
            Request::read_from(&mut stream).await.unwrap(),
            Request::CreateSession { ref username } if username == "bob"
        ));
        Response::AuthMessage {
            auth_message_type: AuthMessageType::Secret,
            auth_message: "Password:".to_string(),
        }
        .write_to(&mut stream)
        .await
        .unwrap();

        assert!(matches!(
            Request::read_from(&mut stream).await.unwrap(),
            Request::PostAuthMessageResponse {
                response: Some(ref pw)
            } if pw == "bob-pass"
        ));
        Response::Success.write_to(&mut stream).await.unwrap();

        assert!(matches!(
            Request::read_from(&mut stream).await.unwrap(),
            Request::StartSession { .. }
        ));
        Response::Success.write_to(&mut stream).await.unwrap();
    });

    let transport = UnixGreetdTransport::from_path(sock_path);
    let mut machine = GreetdStateMachine::new(transport);

    let alice_updates = machine
        .submit_login_collect(AuthSubmission {
            username: "alice".to_string(),
            initial_secret: Zeroizing::new(String::new()),
            launch: sample_launch_spec(),
        })
        .await
        .unwrap();
    assert_eq!(
        alice_updates,
        vec![AuthUpdate::Prompt {
            mode: PromptMode::Visible,
            label: "Token serial:".to_string(),
        }]
    );

    let bob_updates = machine
        .submit_login_collect(AuthSubmission {
            username: "bob".to_string(),
            initial_secret: Zeroizing::new("bob-pass".to_string()),
            launch: sample_launch_spec(),
        })
        .await
        .unwrap();

    server.await.unwrap();
    assert_eq!(bob_updates, vec![AuthUpdate::SessionStarted]);
    assert!(machine.is_completed());
}

#[tokio::test]
async fn explicit_cancel_login_resets_awaiting_prompt_state() {
    let mut machine = GreetdStateMachine::new(MockGreetdTransport::new(Duration::ZERO));

    let updates = machine
        .submit_login_collect(AuthSubmission {
            username: "alice".to_string(),
            initial_secret: Zeroizing::new("2fa".to_string()),
            launch: sample_launch_spec(),
        })
        .await
        .unwrap();
    assert!(matches!(
        updates.as_slice(),
        [AuthUpdate::Prompt {
            mode: PromptMode::Secret,
            ..
        }]
    ));
    assert!(machine.is_awaiting_prompt());

    let mut cancel_events = Vec::new();
    machine.cancel_login(|ev| cancel_events.push(ev)).await;
    assert_eq!(cancel_events, vec![AuthUpdate::Cancelled]);
    assert!(!machine.is_awaiting_prompt());
}

#[tokio::test]
async fn mock_transport_exercises_ok_2fa_finger_and_failure() {
    // 1. "ok" succeeds
    let mut ok_machine = GreetdStateMachine::new(MockGreetdTransport::new(Duration::ZERO));
    let ok_updates = ok_machine
        .submit_login_collect(AuthSubmission {
            username: "luiz".to_string(),
            initial_secret: Zeroizing::new("ok".to_string()),
            launch: sample_launch_spec(),
        })
        .await
        .unwrap();
    assert_eq!(ok_updates, vec![AuthUpdate::SessionStarted]);

    // 2. "2fa" prompts second factor
    let mut tfa_machine = GreetdStateMachine::new(MockGreetdTransport::new(Duration::ZERO));
    let step1 = tfa_machine
        .submit_login_collect(AuthSubmission {
            username: "luiz".to_string(),
            initial_secret: Zeroizing::new("2fa".to_string()),
            launch: sample_launch_spec(),
        })
        .await
        .unwrap();
    assert_eq!(
        step1,
        vec![AuthUpdate::Prompt {
            mode: PromptMode::Secret,
            label: "Verification code:".to_string(),
        }]
    );
    let step2 = tfa_machine
        .submit_auth_response_collect(PamResponseInput(Zeroizing::new("123456".to_string())))
        .await
        .unwrap();
    assert_eq!(step2, vec![AuthUpdate::SessionStarted]);

    // 3. "finger" exercises Info -> None -> Success
    let mut finger_machine = GreetdStateMachine::new(MockGreetdTransport::new(Duration::ZERO));
    let finger_updates = finger_machine
        .submit_login_collect(AuthSubmission {
            username: "luiz".to_string(),
            initial_secret: Zeroizing::new("finger".to_string()),
            launch: sample_launch_spec(),
        })
        .await
        .unwrap();
    assert_eq!(
        finger_updates,
        vec![
            AuthUpdate::Status {
                message: "Place your finger on the sensor...".to_string(),
                is_error: false,
            },
            AuthUpdate::SessionStarted,
        ]
    );

    // 4. Wrong secret fails cleanly
    let mut bad_machine = GreetdStateMachine::new(MockGreetdTransport::new(Duration::ZERO));
    let bad_updates = bad_machine
        .submit_login_collect(AuthSubmission {
            username: "luiz".to_string(),
            initial_secret: Zeroizing::new("bad".to_string()),
            launch: sample_launch_spec(),
        })
        .await
        .unwrap();
    assert_eq!(
        bad_updates,
        vec![AuthUpdate::Failed {
            message: "Authentication failed (mock)".to_string(),
            clear_input: true,
        }]
    );
}

#[test]
fn debug_formatting_redacts_secrets() {
    let submission = AuthSubmission {
        username: "alice".to_string(),
        initial_secret: Zeroizing::new("top-secret-password-999".to_string()),
        launch: sample_launch_spec(),
    };
    let submission_dbg = format!("{submission:?}");
    assert!(!submission_dbg.contains("top-secret-password-999"));
    assert!(submission_dbg.contains("[REDACTED]"));
    assert!(submission_dbg.contains("alice"));

    let pam_reply = PamResponseInput(Zeroizing::new("otp-secret-888".to_string()));
    let reply_dbg = format!("{pam_reply:?}");
    assert!(!reply_dbg.contains("otp-secret-888"));
    assert!(reply_dbg.contains("[REDACTED]"));
}
