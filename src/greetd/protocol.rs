//! IPC transport abstraction for real `$GREETD_SOCK` and interactive `--mock` testing.

use std::collections::VecDeque;
use std::env;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::time::Duration;

use greetd_ipc::codec::TokioCodec;
use greetd_ipc::{AuthMessageType, ErrorType, Request, Response};
use thiserror::Error;
use tokio::net::UnixStream;

use crate::strings;

/// Errors produced by `greetd` IPC transport operations.
#[derive(Debug, Error)]
pub enum TransportError {
    /// `$GREETD_SOCK` environment variable is unset or empty.
    #[error("GREETD_SOCK environment variable is not set")]
    MissingSocketEnv,

    /// Socket I/O or connection failure.
    #[error("greetd IPC I/O error: {0}")]
    Io(#[from] std::io::Error),

    /// Codec serialization or deserialization failure.
    #[error("greetd IPC codec error: {0}")]
    Codec(#[from] greetd_ipc::codec::Error),
}

/// Asynchronous transport abstraction over a `greetd` request/response stream.
pub trait GreetdTransport: Send {
    /// Sends a protocol request to `greetd`.
    fn send<'a>(
        &'a mut self,
        request: &'a Request,
    ) -> Pin<Box<dyn Future<Output = Result<(), TransportError>> + Send + 'a>>;

    /// Reads the next protocol response from `greetd`.
    fn recv<'a>(
        &'a mut self,
    ) -> Pin<Box<dyn Future<Output = Result<Response, TransportError>> + Send + 'a>>;

    /// Drops and resets the active connection so the next `send` reconnects cleanly.
    fn reset<'a>(&'a mut self) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>>;
}

/// Real `greetd` client communicating over `$GREETD_SOCK`.
#[derive(Debug)]
pub struct UnixGreetdTransport {
    socket_path: PathBuf,
    stream: Option<UnixStream>,
}

impl UnixGreetdTransport {
    /// Constructs a transport configured from the `$GREETD_SOCK` environment variable.
    pub fn from_env() -> Result<Self, TransportError> {
        let raw = env::var("GREETD_SOCK").map_err(|_| TransportError::MissingSocketEnv)?;
        if raw.trim().is_empty() {
            return Err(TransportError::MissingSocketEnv);
        }
        Ok(Self::from_path(PathBuf::from(raw)))
    }

    /// Constructs a transport targeting an explicit socket path (useful in tests).
    pub fn from_path(socket_path: PathBuf) -> Self {
        Self {
            socket_path,
            stream: None,
        }
    }

    async fn ensure_connected(&mut self) -> Result<&mut UnixStream, TransportError> {
        if self.stream.is_none() {
            let connected = UnixStream::connect(&self.socket_path).await?;
            self.stream = Some(connected);
        }
        self.stream.as_mut().ok_or_else(|| {
            TransportError::Io(std::io::Error::new(
                std::io::ErrorKind::NotConnected,
                "greetd UnixStream unavailable after connect",
            ))
        })
    }
}

impl GreetdTransport for UnixGreetdTransport {
    fn send<'a>(
        &'a mut self,
        request: &'a Request,
    ) -> Pin<Box<dyn Future<Output = Result<(), TransportError>> + Send + 'a>> {
        Box::pin(async move {
            let stream = self.ensure_connected().await?;
            request.write_to(stream).await?;
            Ok(())
        })
    }

    fn recv<'a>(
        &'a mut self,
    ) -> Pin<Box<dyn Future<Output = Result<Response, TransportError>> + Send + 'a>> {
        Box::pin(async move {
            let stream = self.ensure_connected().await?;
            let response = Response::read_from(stream).await?;
            Ok(response)
        })
    }

    fn reset<'a>(&'a mut self) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>> {
        Box::pin(async move {
            self.stream = None;
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MockStage {
    Idle,
    AwaitingFirstSecret,
    AwaitingSecondFactor,
    AwaitingInfoAck,
    Authenticated,
}

/// Deterministic in-process mock transport supporting `--mock` development flows.
///
/// Recognized first-step secrets:
/// * `"ok"` — succeeds immediately.
/// * `"2fa"` — requests a second `Secret` prompt (accepts `"123456"` or any non-empty code).
/// * `"finger"` — emits an `Info` message requiring `response: None`, then succeeds.
/// * anything else — fails with `ErrorType::AuthError`.
#[derive(Debug)]
pub struct MockGreetdTransport {
    stage: MockStage,
    pending: VecDeque<Response>,
    simulated_delay: Duration,
}

impl Default for MockGreetdTransport {
    fn default() -> Self {
        Self::new(Duration::from_millis(500))
    }
}

impl MockGreetdTransport {
    /// Creates a mock transport with a configurable simulated auth delay.
    pub fn new(simulated_delay: Duration) -> Self {
        Self {
            stage: MockStage::Idle,
            pending: VecDeque::new(),
            simulated_delay,
        }
    }
}

impl GreetdTransport for MockGreetdTransport {
    fn send<'a>(
        &'a mut self,
        request: &'a Request,
    ) -> Pin<Box<dyn Future<Output = Result<(), TransportError>> + Send + 'a>> {
        Box::pin(async move {
            match request {
                Request::CreateSession { username } => {
                    if username.trim().is_empty() {
                        self.stage = MockStage::Idle;
                        self.pending.push_back(Response::Error {
                            error_type: ErrorType::AuthError,
                            description: strings::mock::EMPTY_USERNAME_ERROR.to_string(),
                        });
                    } else {
                        self.stage = MockStage::AwaitingFirstSecret;
                        self.pending.push_back(Response::AuthMessage {
                            auth_message_type: AuthMessageType::Secret,
                            auth_message: strings::mock::PASSWORD_PROMPT.to_string(),
                        });
                    }
                }
                Request::PostAuthMessageResponse { response } => {
                    if !self.simulated_delay.is_zero() {
                        tokio::time::sleep(self.simulated_delay).await;
                    }
                    match self.stage {
                        MockStage::AwaitingFirstSecret => match response.as_deref() {
                            Some("ok") => {
                                self.stage = MockStage::Authenticated;
                                self.pending.push_back(Response::Success);
                            }
                            Some("2fa") => {
                                self.stage = MockStage::AwaitingSecondFactor;
                                self.pending.push_back(Response::AuthMessage {
                                    auth_message_type: AuthMessageType::Secret,
                                    auth_message: strings::mock::SECOND_FACTOR_PROMPT.to_string(),
                                });
                            }
                            Some("finger") => {
                                self.stage = MockStage::AwaitingInfoAck;
                                self.pending.push_back(Response::AuthMessage {
                                    auth_message_type: AuthMessageType::Info,
                                    auth_message: strings::mock::FINGERPRINT_INFO_MESSAGE
                                        .to_string(),
                                });
                            }
                            _ => {
                                self.stage = MockStage::Idle;
                                self.pending.push_back(Response::Error {
                                    error_type: ErrorType::AuthError,
                                    description: strings::mock::AUTH_FAILED_ERROR.to_string(),
                                });
                            }
                        },
                        MockStage::AwaitingSecondFactor => {
                            if response.as_deref().is_some_and(|code| !code.is_empty()) {
                                self.stage = MockStage::Authenticated;
                                self.pending.push_back(Response::Success);
                            } else {
                                self.stage = MockStage::Idle;
                                self.pending.push_back(Response::Error {
                                    error_type: ErrorType::AuthError,
                                    description: strings::mock::INVALID_CODE_ERROR.to_string(),
                                });
                            }
                        }
                        MockStage::AwaitingInfoAck => {
                            self.stage = MockStage::Authenticated;
                            self.pending.push_back(Response::Success);
                        }
                        MockStage::Idle | MockStage::Authenticated => {
                            self.pending.push_back(Response::Error {
                                error_type: ErrorType::Error,
                                description: strings::mock::UNEXPECTED_POST_AUTH_ERROR.to_string(),
                            });
                        }
                    }
                }
                Request::StartSession { .. } => {
                    if self.stage == MockStage::Authenticated {
                        self.stage = MockStage::Idle;
                        self.pending.push_back(Response::Success);
                    } else {
                        self.pending.push_back(Response::Error {
                            error_type: ErrorType::Error,
                            description: strings::mock::START_BEFORE_AUTH_ERROR.to_string(),
                        });
                    }
                }
                Request::CancelSession => {
                    self.stage = MockStage::Idle;
                    self.pending.push_back(Response::Success);
                }
            }
            Ok(())
        })
    }

    fn recv<'a>(
        &'a mut self,
    ) -> Pin<Box<dyn Future<Output = Result<Response, TransportError>> + Send + 'a>> {
        Box::pin(async move {
            self.pending.pop_front().ok_or_else(|| {
                TransportError::Io(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "no queued mock greetd response",
                ))
            })
        })
    }

    fn reset<'a>(&'a mut self) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>> {
        Box::pin(async move {
            self.stage = MockStage::Idle;
            self.pending.clear();
        })
    }
}
