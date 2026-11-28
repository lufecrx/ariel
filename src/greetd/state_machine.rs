//! Stateful PAM conversation machine for the `greetd` IPC protocol.

use std::fmt;

use greetd_ipc::{AuthMessageType, ErrorType, Request, Response};
use thiserror::Error;
use tracing::{debug, warn};
use zeroize::{Zeroize, Zeroizing};

use crate::greetd::protocol::{GreetdTransport, TransportError};
use crate::system::sessions::LaunchSpec;

/// Credentials and session launch payload submitted to initiate authentication.
#[derive(Clone)]
pub struct AuthSubmission {
    /// Target UNIX username.
    pub username: String,
    /// Optional initial secret (e.g., password from a 1-step login screen).
    pub initial_secret: Zeroizing<String>,
    /// Final `cmd` and `env` to execute if authentication succeeds.
    pub launch: LaunchSpec,
}

impl fmt::Debug for AuthSubmission {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AuthSubmission")
            .field("username", &self.username)
            .field("initial_secret", &"[REDACTED]")
            .field("launch", &self.launch)
            .finish()
    }
}

/// Interactive response payload submitted for a subsequent PAM prompt (e.g., 2FA/OTP).
#[derive(Clone)]
pub struct PamResponseInput(pub Zeroizing<String>);

impl fmt::Debug for PamResponseInput {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("PamResponseInput([REDACTED])")
    }
}

/// Prompt input mode exposed to the greeter UI during multi-step PAM flows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PromptMode {
    /// Plain visible prompt (e.g., username or token identifier).
    Visible,
    /// Masked secret prompt (e.g., password or OTP).
    Secret,
}

impl PromptMode {
    /// Returns the Theme Contract v1 string representation for `prompt_mode`.
    pub const fn as_contract_str(self) -> &'static str {
        match self {
            Self::Visible => "visible",
            Self::Secret => "secret",
        }
    }
}

/// High-level updates emitted by [`GreetdStateMachine`] for UI consumption.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthUpdate {
    /// PAM requires interactive input from the user.
    Prompt {
        /// Whether input should be visible or masked.
        mode: PromptMode,
        /// Prompt label provided by PAM.
        label: String,
    },
    /// Informational or warning status from PAM (no user input expected).
    Status {
        /// Status message from PAM.
        message: String,
        /// `true` when emitted from `AuthMessageType::Error`.
        is_error: bool,
    },
    /// Authentication failed; the UI should clear sensitive input and return to idle.
    Failed {
        /// Human-safe error text (never contains credentials).
        message: String,
        /// Instructs the UI to immediately clear `input_value`.
        clear_input: bool,
    },
    /// Ongoing authentication session was explicitly cancelled.
    Cancelled,
    /// `StartSession` succeeded; the greeter must immediately exit with code `0`.
    SessionStarted,
}

/// Errors produced by [`GreetdStateMachine`].
#[derive(Debug, Error)]
pub enum StateMachineError {
    /// IPC communication error with `greetd`.
    #[error("greetd transport failure: {0}")]
    Transport(#[from] TransportError),

    /// `submit_auth_response` was invoked when no PAM prompt was awaiting a reply.
    #[error("received auth response while not awaiting a PAM prompt")]
    NotAwaitingPrompt,

    /// Received an unexpected `AuthMessage` after authentication had already completed.
    #[error("received unexpected PAM auth message after StartSession")]
    UnexpectedAuthMessage,
}

#[derive(Debug)]
enum MachineState {
    Idle,
    AwaitingPrompt { launch: LaunchSpec },
    Completed,
}

/// Drives `greetd` authentication conversations over any [`GreetdTransport`].
#[derive(Debug)]
pub struct GreetdStateMachine<T: GreetdTransport> {
    transport: T,
    state: MachineState,
    session_active: bool,
}

impl<T: GreetdTransport> GreetdStateMachine<T> {
    /// Creates a new state machine wrapped around `transport`.
    pub fn new(transport: T) -> Self {
        Self {
            transport,
            state: MachineState::Idle,
            session_active: false,
        }
    }

    /// Returns `true` if a `greetd` session has completed `StartSession` and is ready to exit.
    pub fn is_completed(&self) -> bool {
        matches!(self.state, MachineState::Completed)
    }

    /// Returns `true` if a PAM prompt is currently awaiting `submit_auth_response`.
    pub fn is_awaiting_prompt(&self) -> bool {
        matches!(self.state, MachineState::AwaitingPrompt { .. })
    }

    /// Initiates a login attempt, cancelling any pending PAM session first if necessary.
    pub async fn submit_login<F>(
        &mut self,
        submission: AuthSubmission,
        mut emit: F,
    ) -> Result<(), StateMachineError>
    where
        F: FnMut(AuthUpdate),
    {
        if self.session_active {
            debug!("cancelling active greetd session before starting new CreateSession");
            self.cancel_pending_session().await;
        }

        let AuthSubmission {
            username,
            initial_secret,
            launch,
        } = submission;

        let create_req = Request::CreateSession { username };
        if let Err(err) = self.transport.send(&create_req).await {
            self.reset_on_transport_error(&err, &mut emit).await;
            return Err(StateMachineError::Transport(err));
        }

        self.session_active = true;
        let initial_opt = if initial_secret.is_empty() {
            None
        } else {
            Some(initial_secret)
        };

        self.drive_pam_loop(initial_opt, launch, &mut emit).await
    }

    /// Submits an interactive response to an active `Prompt` and continues the PAM loop.
    pub async fn submit_auth_response<F>(
        &mut self,
        response: PamResponseInput,
        mut emit: F,
    ) -> Result<(), StateMachineError>
    where
        F: FnMut(AuthUpdate),
    {
        let current = std::mem::replace(&mut self.state, MachineState::Idle);
        let launch = match current {
            MachineState::AwaitingPrompt { launch } => launch,
            other => {
                self.state = other;
                return Err(StateMachineError::NotAwaitingPrompt);
            }
        };

        if let Err(err) = self.send_post_auth_secret(Some(response.0)).await {
            self.reset_on_transport_error(&err, &mut emit).await;
            return Err(StateMachineError::Transport(err));
        }

        self.drive_pam_loop(None, launch, &mut emit).await
    }

    /// Cancels any active PAM session and returns the state machine to `Idle`.
    pub async fn cancel_login<F>(&mut self, mut emit: F)
    where
        F: FnMut(AuthUpdate),
    {
        if self.session_active {
            self.cancel_pending_session().await;
        }
        self.state = MachineState::Idle;
        emit(AuthUpdate::Cancelled);
    }

    /// Convenience helper for tests/callers collecting all updates from `submit_login`.
    pub async fn submit_login_collect(
        &mut self,
        submission: AuthSubmission,
    ) -> Result<Vec<AuthUpdate>, StateMachineError> {
        let mut updates = Vec::new();
        self.submit_login(submission, |update| updates.push(update))
            .await?;
        Ok(updates)
    }

    /// Convenience helper for tests/callers collecting all updates from `submit_auth_response`.
    pub async fn submit_auth_response_collect(
        &mut self,
        response: PamResponseInput,
    ) -> Result<Vec<AuthUpdate>, StateMachineError> {
        let mut updates = Vec::new();
        self.submit_auth_response(response, |update| updates.push(update))
            .await?;
        Ok(updates)
    }

    async fn drive_pam_loop<F>(
        &mut self,
        mut pending_initial_secret: Option<Zeroizing<String>>,
        launch: LaunchSpec,
        emit: &mut F,
    ) -> Result<(), StateMachineError>
    where
        F: FnMut(AuthUpdate),
    {
        loop {
            let response = match self.transport.recv().await {
                Ok(resp) => resp,
                Err(err) => {
                    self.reset_on_transport_error(&err, emit).await;
                    return Err(StateMachineError::Transport(err));
                }
            };

            match response {
                Response::Success => {
                    return self.start_session(launch, emit).await;
                }
                Response::AuthMessage {
                    auth_message_type,
                    auth_message,
                } => match auth_message_type {
                    AuthMessageType::Secret | AuthMessageType::Visible => {
                        if let Some(secret) = pending_initial_secret.take() {
                            if let Err(err) = self.send_post_auth_secret(Some(secret)).await {
                                self.reset_on_transport_error(&err, emit).await;
                                return Err(StateMachineError::Transport(err));
                            }
                            continue;
                        }

                        let mode = match auth_message_type {
                            AuthMessageType::Visible => PromptMode::Visible,
                            AuthMessageType::Secret => PromptMode::Secret,
                            AuthMessageType::Info | AuthMessageType::Error => PromptMode::Secret,
                        };
                        self.state = MachineState::AwaitingPrompt { launch };
                        emit(AuthUpdate::Prompt {
                            mode,
                            label: auth_message,
                        });
                        return Ok(());
                    }
                    AuthMessageType::Info | AuthMessageType::Error => {
                        let is_error = matches!(auth_message_type, AuthMessageType::Error);
                        emit(AuthUpdate::Status {
                            message: auth_message,
                            is_error,
                        });
                        // PAM blocks until `PostAuthMessageResponse { response: None }` acknowledges Info/Error.
                        if let Err(err) = self.send_post_auth_secret(None).await {
                            self.reset_on_transport_error(&err, emit).await;
                            return Err(StateMachineError::Transport(err));
                        }
                    }
                },
                Response::Error {
                    error_type,
                    description,
                } => {
                    self.handle_greetd_error(error_type, description, emit)
                        .await;
                    return Ok(());
                }
            }
        }
    }

    async fn start_session<F>(
        &mut self,
        launch: LaunchSpec,
        emit: &mut F,
    ) -> Result<(), StateMachineError>
    where
        F: FnMut(AuthUpdate),
    {
        let start_req = Request::StartSession {
            cmd: launch.cmd,
            env: launch.env,
        };
        if let Err(err) = self.transport.send(&start_req).await {
            self.reset_on_transport_error(&err, emit).await;
            return Err(StateMachineError::Transport(err));
        }

        let response = match self.transport.recv().await {
            Ok(resp) => resp,
            Err(err) => {
                self.reset_on_transport_error(&err, emit).await;
                return Err(StateMachineError::Transport(err));
            }
        };

        match response {
            Response::Success => {
                self.session_active = false;
                self.state = MachineState::Completed;
                emit(AuthUpdate::SessionStarted);
                Ok(())
            }
            Response::Error {
                error_type,
                description,
            } => {
                self.handle_greetd_error(error_type, description, emit)
                    .await;
                Ok(())
            }
            Response::AuthMessage { .. } => {
                self.cancel_pending_session().await;
                self.state = MachineState::Idle;
                Err(StateMachineError::UnexpectedAuthMessage)
            }
        }
    }

    async fn send_post_auth_secret(
        &mut self,
        secret: Option<Zeroizing<String>>,
    ) -> Result<(), TransportError> {
        let mut request = Request::PostAuthMessageResponse {
            response: secret.as_ref().map(|buf| (**buf).clone()),
        };
        let send_result = self.transport.send(&request).await;

        // Zeroize temporary serialized payload buffer in addition to `Zeroizing<String>` drop.
        if let Request::PostAuthMessageResponse {
            response: Some(payload),
        } = &mut request
        {
            payload.zeroize();
        }
        drop(secret);

        send_result
    }

    async fn handle_greetd_error<F>(
        &mut self,
        error_type: ErrorType,
        description: String,
        emit: &mut F,
    ) where
        F: FnMut(AuthUpdate),
    {
        match error_type {
            ErrorType::AuthError => {
                self.cancel_pending_session().await;
            }
            ErrorType::Error => {
                // Reset transport on protocol-level errors so future login attempts reconnect cleanly.
                self.transport.reset().await;
                self.session_active = false;
            }
        }

        self.state = MachineState::Idle;
        emit(AuthUpdate::Failed {
            message: description,
            clear_input: true,
        });
    }

    async fn cancel_pending_session(&mut self) {
        if !self.session_active {
            return;
        }

        let cancel_req = Request::CancelSession;
        if let Err(err) = self.transport.send(&cancel_req).await {
            warn!(error = %err, "failed to send CancelSession; resetting greetd transport");
            self.transport.reset().await;
            self.session_active = false;
            return;
        }

        // Consume `CancelSession` reply so persistent UnixStream framing stays aligned.
        if let Err(err) = self.transport.recv().await {
            warn!(error = %err, "failed to read CancelSession response; resetting transport");
            self.transport.reset().await;
        }
        self.session_active = false;
    }

    async fn reset_on_transport_error<F>(&mut self, err: &TransportError, emit: &mut F)
    where
        F: FnMut(AuthUpdate),
    {
        warn!(error = %err, "greetd IPC transport error; resetting session state");
        self.transport.reset().await;
        self.session_active = false;
        self.state = MachineState::Idle;
        emit(AuthUpdate::Failed {
            message: "Authentication daemon connection error".to_string(),
            clear_input: true,
        });
    }
}
