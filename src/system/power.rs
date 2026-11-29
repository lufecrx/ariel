//! Power management capabilities and actions via `systemd-logind` on the D-Bus System Bus.

use std::fmt;

use thiserror::Error;
use tracing::debug;
use zbus::Connection;

/// Supported system power operations exposed by Theme Contract v1.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PowerActionKind {
    /// Power off the machine (`PowerOff`).
    Shutdown,
    /// Reboot the machine (`Reboot`).
    Reboot,
    /// Suspend to RAM (`Suspend`).
    Suspend,
    /// Hibernate to disk (`Hibernate`).
    Hibernate,
}

impl PowerActionKind {
    /// Parses a Contract v1 `power_action(string)` identifier.
    pub fn parse(raw: &str) -> Result<Self, PowerError> {
        match raw {
            "shutdown" => Ok(Self::Shutdown),
            "reboot" => Ok(Self::Reboot),
            "suspend" => Ok(Self::Suspend),
            "hibernate" => Ok(Self::Hibernate),
            other => Err(PowerError::UnsupportedAction(other.to_string())),
        }
    }

    /// Returns the canonical Contract v1 string identifier for this action.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Shutdown => "shutdown",
            Self::Reboot => "reboot",
            Self::Suspend => "suspend",
            Self::Hibernate => "hibernate",
        }
    }
}

impl fmt::Display for PowerActionKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Power action availability flags exposed to the greeter UI.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PowerCapabilities {
    /// Whether `PowerOff` is supported and permitted cleanly without Polkit challenge.
    pub can_shutdown: bool,
    /// Whether `Reboot` is supported and permitted cleanly without Polkit challenge.
    pub can_reboot: bool,
    /// Whether `Suspend` is supported and permitted cleanly without Polkit challenge.
    pub can_suspend: bool,
    /// Whether `Hibernate` is supported and permitted cleanly without Polkit challenge.
    pub can_hibernate: bool,
}

/// Errors returned while querying or invoking `org.freedesktop.login1`.
#[derive(Debug, Error)]
pub enum PowerError {
    /// Underlying D-Bus System Bus or `systemd-logind` failure.
    #[error("systemd-logind D-Bus request failed: {0}")]
    Dbus(#[from] zbus::Error),

    /// Caller requested an unrecognized `power_action` identifier.
    #[error("unsupported power action '{0}'")]
    UnsupportedAction(String),

    /// `systemd-logind` reported the action cannot run cleanly non-interactively.
    #[error("power action '{action}' is not permitted by systemd-logind (state: {state})")]
    ActionNotAllowed {
        /// Canonical power action identifier.
        action: String,
        /// Raw `Can*` state returned by `systemd-logind` (e.g., `"challenge"`, `"no"`, `"inhibited"`).
        state: String,
    },
}

#[zbus::proxy(
    interface = "org.freedesktop.login1.Manager",
    default_service = "org.freedesktop.login1",
    default_path = "/org/freedesktop/login1"
)]
trait Login1Manager {
    fn can_power_off(&self) -> zbus::Result<String>;
    fn can_reboot(&self) -> zbus::Result<String>;
    fn can_suspend(&self) -> zbus::Result<String>;
    fn can_hibernate(&self) -> zbus::Result<String>;

    fn power_off(&self, interactive: bool) -> zbus::Result<()>;
    fn reboot(&self, interactive: bool) -> zbus::Result<()>;
    fn suspend(&self, interactive: bool) -> zbus::Result<()>;
    fn hibernate(&self, interactive: bool) -> zbus::Result<()>;
}

/// Interprets a `systemd-logind` `CanPowerOff`/`CanReboot`/`CanSuspend`/`CanHibernate` reply.
///
/// Only `"yes"` guarantees the action can execute without interactive Polkit authentication
/// (`interactive = false` inside an early-boot greeter session).
pub fn parse_capability_reply(reply: &str) -> bool {
    reply.trim() == "yes"
}

/// Queries all Contract v1 power capabilities over the D-Bus System Bus,
/// degrading cleanly to `false` if System D-Bus or `systemd-logind` is unavailable.
pub async fn detect_system_power_capabilities() -> PowerCapabilities {
    let conn = match Connection::system().await {
        Ok(conn) => conn,
        Err(err) => {
            debug!(error = %err, "system D-Bus connection unavailable; disabling power actions");
            return PowerCapabilities::default();
        }
    };

    query_power_capabilities(&conn).await
}

/// Queries `CanPowerOff`, `CanReboot`, `CanSuspend`, and `CanHibernate` on `conn`.
pub async fn query_power_capabilities(conn: &Connection) -> PowerCapabilities {
    let proxy = match Login1ManagerProxy::new(conn).await {
        Ok(proxy) => proxy,
        Err(err) => {
            debug!(error = %err, "failed to construct org.freedesktop.login1.Manager proxy");
            return PowerCapabilities::default();
        }
    };

    let (shutdown_res, reboot_res, suspend_res, hibernate_res) = tokio::join!(
        proxy.can_power_off(),
        proxy.can_reboot(),
        proxy.can_suspend(),
        proxy.can_hibernate(),
    );

    PowerCapabilities {
        can_shutdown: capability_allowed("CanPowerOff", shutdown_res),
        can_reboot: capability_allowed("CanReboot", reboot_res),
        can_suspend: capability_allowed("CanSuspend", suspend_res),
        can_hibernate: capability_allowed("CanHibernate", hibernate_res),
    }
}

/// Validates and executes a power action string over `zbus::Connection::system()`.
pub async fn perform_system_power_action(raw_action: &str) -> Result<PowerActionKind, PowerError> {
    let action = PowerActionKind::parse(raw_action)?;
    let conn = Connection::system().await?;
    execute_power_action(&conn, action).await?;
    Ok(action)
}

/// Verifies `systemd-logind` non-interactive permission and invokes `action` on `conn`.
pub async fn execute_power_action(
    conn: &Connection,
    action: PowerActionKind,
) -> Result<(), PowerError> {
    let proxy = Login1ManagerProxy::new(conn).await?;
    let state = query_action_state(&proxy, action).await?;
    if !parse_capability_reply(&state) {
        return Err(PowerError::ActionNotAllowed {
            action: action.as_str().to_string(),
            state,
        });
    }

    match action {
        PowerActionKind::Shutdown => proxy.power_off(false).await?,
        PowerActionKind::Reboot => proxy.reboot(false).await?,
        PowerActionKind::Suspend => proxy.suspend(false).await?,
        PowerActionKind::Hibernate => proxy.hibernate(false).await?,
    }

    Ok(())
}

async fn query_action_state(
    proxy: &Login1ManagerProxy<'_>,
    action: PowerActionKind,
) -> Result<String, zbus::Error> {
    match action {
        PowerActionKind::Shutdown => proxy.can_power_off().await,
        PowerActionKind::Reboot => proxy.can_reboot().await,
        PowerActionKind::Suspend => proxy.can_suspend().await,
        PowerActionKind::Hibernate => proxy.can_hibernate().await,
    }
}

fn capability_allowed(method: &str, result: zbus::Result<String>) -> bool {
    match result {
        Ok(reply) => parse_capability_reply(&reply),
        Err(err) => {
            debug!(method, error = %err, "logind power capability query failed");
            false
        }
    }
}
