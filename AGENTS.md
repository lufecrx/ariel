# AGENTS.md — Ariel AI Governance & Engineering Contract

- **Project:** Ariel (`v0.1.0`) — Wayland login greeter for `greetd` in Rust (`Edition 2024`, `stable` toolchain) + `slint-interpreter`.
- **Canonical Docs:** [README.md](./README.md) · [docs/THEME_AUTHOR_GUIDE.md](./docs/THEME_AUTHOR_GUIDE.md) · [config/config.example.toml](./config/config.example.toml)

---

## Philosophy and Project Proposal

- **Lightweight & Native Early-Boot Greeter:** Deliver a fast, minimal, memory-safe Wayland login greeter for `greetd` in pure Rust + Slint (`slint-interpreter`), without browser runtimes, heavy UI/i18n frameworks, or unnecessary dependencies.
- **Dynamic Theming via Single Execution Path:** Run `themes/default/` and external themes through the exact same runtime `ComponentInstance` pipeline and frozen **Theme Contract v1**, guaranteeing seamless fallback to the embedded default theme on errors.
- **Clear Engine vs. Presentation Separation:** Keep authentication, `greetd` IPC, PAM state, system discovery, and protocol-to-UI normalization in Rust, while leaving visual layout and theme copy inside replaceable `.slint` themes.
- **Full PAM & Keyboard-First Ergonomics:** Handle 1-step passwords, passwordless/biometric (`fprintd`), and multi-step 2FA/OTP conversations uniformly inside a single keyboard-first interface (`forward-focus`, `Enter`, `Esc`, `Tab`).
- **Predictable, Hardened Execution:** Enforce `#![forbid(unsafe_code)]`, zero production panics, secret zeroization, least-privilege system lookups, and graceful degradation (software rendering, `/etc/passwd` fallback, `POSIX` locale fallback).

---

## 1. Architecture and Project Context

| Path | Responsibility |
| :--- | :--- |
| `src/main.rs`, `src/lib.rs` | CLI (`clap`), crate-root safety attributes, UI/Tokio thread orchestration |
| `src/config.rs` | `/etc/ariel/config.toml` loading, atomic `/var/lib/ariel/state.toml` writes, theme path sanitization |
| `src/greetd/` | `UnixGreetdTransport`, `--mock` transport (`protocol.rs`), PAM state machine (`state_machine.rs`) |
| `src/system/` | XDG `.desktop` discovery (`sessions.rs`), user/avatar lookup (`users.rs`), `logind` power (`power.rs`), sysfs LEDs (`leds.rs`) |
| `src/ui/` | Contract v1 validator (`validator.rs`), embedded fallback (`fallback.rs`), loader (`loader.rs`), Slint↔Tokio bridge (`bridge.rs`), `--hot-reload` (`hot_reload.rs`) |
| `themes/default/`, `config/`, `packaging/arch/`, `tests/` | Built-in Slint theme, `labwc`/Polkit/`greetd` templates, Arch PKGBUILD, integration & audit suites |

- **Single UI Path:** Compile and run both external themes and the `include_dir!`-embedded default theme (`src/ui/fallback.rs`) exclusively through `slint_interpreter::ComponentInstance` and `src/ui/bridge.rs` (omit `slint::include_modules!`).
- **Thread Isolation:** Instantiate, mutate, and run `ComponentInstance` (`!Send`/`!Sync`) solely on the main thread running `slint::run_event_loop()`; execute all async/blocking I/O (`greetd_ipc`, `zbus`, timers, `notify`) on the multi-thread Tokio runtime (`ariel-backend`).
- **Thread-Safe Bridge:** Send UI callbacks to the backend as `UiCommand` via `tokio::sync::mpsc::UnboundedSender`; push backend updates to the UI via `slint::invoke_from_event_loop` capturing `Weak<ComponentInstance>` (`as_weak()`).
- **Renderer Resilience:** Keep `slint` and `slint-interpreter` in `Cargo.toml` configured with `default-features = false` and `backend-winit`, `renderer-femtovg`, `renderer-software`, `accessibility` enabled so `SLINT_BACKEND=winit-software` works on VMs and unaccelerated GPUs.
- **Compositor Scope:** Target `labwc` (`labwc -C /etc/ariel/labwc -S /usr/bin/ariel` with `/etc/ariel/labwc/rc.xml`) as default kiosk compositor and `cage -d -s -m last` as minimal alternative; treat independent per-monitor `zwlr_layer_shell_v1` windows as post-v1 scope.
- **Theme Contract v1:** Validate `theme.toml` (`contract_version = 1`), exported `GreeterWindow inherits Window`, struct schemas (`UserInfo`, `SessionInfo`), required properties/callbacks, and writable `in-out` `input_value` in `src/ui/validator.rs` prior to instantiation; fall back to the embedded default theme with a non-empty `fallback_notice` when `fallback_on_error = true`. Consult [docs/THEME_AUTHOR_GUIDE.md](./docs/THEME_AUTHOR_GUIDE.md) for the full schema.
- **UI Ergonomics:** Configure `forward-focus` and full keyboard navigation (`Enter`, `Esc`, `Tab`) in `themes/default/main.slint`; read `caps_lock` best-effort from `/sys/class/leds/*::capslock/brightness` (`src/system/leds.rs`).
- **PAM & `greetd` Lifecycle (`src/greetd/state_machine.rs`):**
  1. Consume `initial_secret` once on the first matching `Secret`/`Visible` `AuthMessage`; switch to `"prompting"` for empty or subsequent prompts.
  2. Reply immediately with `Request::PostAuthMessageResponse { response: None }` on `AuthMessageType::Info` or `Error` so PAM (e.g., `fprintd`) proceeds without deadlock.
  3. Send `Request::CancelSession` on `ErrorType::AuthError`, explicit cancellation, or user switch prior to starting a new `CreateSession`; reset IPC transport on `ErrorType::Error`.
  4. Populate `StartSession` with `XDG_SESSION_TYPE` and colon-joined `XDG_CURRENT_DESKTOP`; prepend `["uwsm", "start", "--"]` to Wayland sessions only when `use_uwsm = true`, `uwsm` is executable on `$PATH`, and the command is not already `uwsm`-wrapped; keep X11 sessions disabled unless `enable_x11 = true` and `xsession_wrapper` is non-empty.
  5. Invoke `slint::quit_event_loop()` and exit with code `0` immediately upon `StartSession` `Response::Success`.

---

## 2. Coding Standards and Writing Rules

- **English Only:** Write all code, identifiers, `///` docstrings, inline comments, documentation, commit messages, and `AGENTS.md` in English.
- **Zero Unsafe & Zero Production Panics:** Enforce `#![forbid(unsafe_code)]` and `#[cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::todo, clippy::unimplemented))]` in `src/lib.rs` and `src/main.rs`.
- **Typed Error Propagation:** Propagate domain errors via `thiserror` enums (`ConfigError`, `TransportError`, `StateMachineError`, `SessionError`, `UserError`, `PowerError`, `UiError`) and handle failures cleanly at CLI and UI boundaries.
- **Modular Design:** Keep functions small, single-purpose, and shallowly nested using early returns; extract shared helpers and parameterize variants instead of duplicating logic.
- **Concise Documentation:** Add a concise `///` docstring to every public module, struct, enum, trait, and function; comment non-obvious *why* invariants inline while preserving unrelated existing comments.
- **Canonical System Paths:** Default runtime lookups to `/etc/ariel/config.toml`, `/usr/share/ariel/themes/`, and `/var/lib/ariel/state.toml`, preserving `--config` and `--theme` CLI overrides.

---

## 3. Security and Privacy

- **Secret Zeroization & UI Clearing:** Wrap passwords and PAM responses in `zeroize::Zeroizing<String>`, drop immediately after `greetd_ipc` serialization, and clear Slint `input_value` immediately on submission, cancellation, auth failure, and `--hot-reload` snapshots (`src/ui/bridge.rs`).
- **Zero Credential Leakage:** Implement `std::fmt::Debug` manually on every credential-carrying type (`UiCommand`, `AuthSubmission`, `PamResponseInput`) printing `"[REDACTED]"` for secrets; keep `tracing`, `dbg!`, and non-CLI `println!`/`eprintln!` free of credentials (`tests/security_audit.rs` audits `src/`).
- **Least-Privilege Filesystem:** Resolve avatars strictly via `AccountsService` (`IconFile`) or `/usr/share/pixmaps/faces/` (omit `/home/<user>/.face`); sanitize theme names, paths, and `theme.toml`'s `entry` (`src/config.rs::resolve_theme_dir`, `resolve_theme_entry`) to reject `..`, NUL bytes, absolute `entry` paths, and symlink escapes; persist `/var/lib/ariel/state.toml` atomically via same-directory temp file + `rename` preserving `0750` `greeter:greeter` expectations.
- **System D-Bus & Power Checks:** Connect exclusively via `zbus::Connection::system()` (omit `Connection::session()`) for `org.freedesktop.login1` and `org.freedesktop.Accounts`; enable power actions strictly when `systemd-logind` returns `"yes"`.
- **Safe Session & User Parsing:** Strip XDG field codes from `.desktop` `Exec=` and tokenize via `shlex` with direct `exec` (omit shell wrappers such as `sh -c`); honor `Hidden=true`, `NoDisplay=true`, and executable `TryExec=`; bound `/etc/passwd` fallback by `/etc/login.defs` `UID_MIN`/`UID_MAX` (`1000`..`60000`), exclude `nobody` and nologin shells, apply `hide_users`, and fall back to `C`/`POSIX` clock formatting when `locale` is unavailable.

---

## 4. Operational Boundaries and Action Scope

- **Workspace-Scoped Edits:** Confine all reads and edits to the Ariel repository workspace; leave host system directories (`/etc/ariel/`, `/etc/greetd/`, `/var/lib/ariel/`, `/usr/share/ariel/`, `/etc/polkit-1/`) and existing build artifacts untouched unless explicitly instructed.
- **Immutable Hardening Gates:** Keep `#![forbid(unsafe_code)]`, Clippy panic denials, `tests/security_audit.rs` assertions, and sandbox boundaries intact; fix root causes rather than suppressing lints or weakening tests.
- **Core Stack Discipline:** Restrict `Cargo.toml` to the approved crates (`chrono`, `clap`, `freedesktop_entry_parser`, `greetd_ipc`, `include_dir`, `notify`, `serde`, `shlex`, `slint`, `slint-interpreter`, `spin_on`, `thiserror`, `tokio`, `toml`, `tracing`, `tracing-subscriber`, `zbus`, `zeroize`).
- **Task-Scoped Execution:** Implement strictly what the user requested within the active task scope; preserve Theme Contract v1 compatibility and unrelated documentation.

---

## 5. Git Workflow, Testing, and Validation

- **Conventional Commits:** Format commits in English as `<type>(<scope>): <short imperative summary>` with `type` in `{feat, fix, refactor, docs, test, chore, build, ci, security}` and `scope` in `{greetd, ui, theme, sessions, users, power, config, cli, packaging}`.
- **Mandatory Quality Gate:** Run and observe passing output after the final edit before handoff:
  ```bash
  cargo fmt --check
  cargo clippy --all-targets --all-features -- -D warnings
  cargo test
  ```
- **Targeted Suites (`tests/`):** Maintain coverage across `greetd_flow.rs` (Unix socket PAM lifecycle), `theme_contract.rs` (Contract v1 & fallback), `desktop_and_users.rs` (`.desktop`, `passwd`, atomic state, path safety), `power_and_leds.rs` (`logind`, sysfs LEDs, handle swaps), and `security_audit.rs` (redaction, `input_value` clearing, source audit).
- **CLI Verification Modes:** Run the applicable mode check when modifying UI, themes, config, or CLI behavior:
  - `cargo run -- --validate-theme themes/default` — headless Contract v1 validation (`0` on pass).
  - `cargo run -- --mock` (or `cage -d -- cargo run -- --mock`) — interactive PAM preview (`"ok"`, `"2fa"`, `"finger"`).
  - `cargo run -- --hot-reload --theme themes/default --mock` — live debounced reload preserving UI state and diagnostics.
- **Verification Reporting:** Report exact changed files, executed commands, and directly observed pass/fail outputs in handoff responses.

---

## 6. Escalation Triggers

Stop execution and request explicit user approval before proceeding whenever any trigger occurs:

- **Dependency Change:** Any addition, feature expansion, or major version bump in `Cargo.toml` (attach written justification covering `std`/existing-crate alternatives, transitive crates, binary size, and security surface).
- **Contract or Schema Break:** Any change altering Theme Contract v1 (`GreeterWindow`, structs, properties, callbacks), `/etc/ariel/config.toml` keys, or `/var/lib/ariel/state.toml` schema.
- **Security or Privilege Boundary:** Any modification touching PAM transitions, `uwsm`/X11 session wrapping, D-Bus system interfaces, Polkit rules (`config/50-ariel-greeter.rules`), `labwc` kiosk locks (`config/labwc/rc.xml`), or `packaging/arch/` permission files (`ariel.sysusers`, `ariel.tmpfiles`).
- **Host or Destructive Action:** Any need to modify files outside the repository, rewrite or force-push Git history, or discard uncommitted local work.
- **Ambiguity or Blocked Gate:** Conflicting requirements, failing tests or Clippy lints requiring architectural trade-offs, or missing runtime environment services (`greetd`, Wayland compositor) blocking required verification.
