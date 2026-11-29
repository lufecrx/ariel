# Ariel

> *Named after Ariel, my late dog and faithful companion.*

**Ariel** is a modular, lightweight, and secure Wayland login greeter for [`greetd`](https://git.sr.ht/~kennylevinsen/greetd), written in **Rust** and powered by **Slint (`slint-interpreter`)** for dynamic, runtime-compiled theming without browser runtimes.


---

## Features

* **Dynamic Slint Themes (`slint-interpreter`):** Themes are plain `.slint` files plus a `theme.toml` manifest compiled at runtime from `/usr/share/ariel/themes/<name>` or an explicit directory path.
* **Single Execution Path & Guaranteed Fallback:** The built-in default theme (`themes/default/`) is embedded at compile time via `include_dir!` and runs through the exact same `ComponentInstance` bridge as external themes. If an external theme has syntax errors, missing files, path-traversal attempts, or fails **Theme Contract v1** validation, Ariel automatically falls back to the built-in default theme with a non-intrusive notice banner (`fallback_on_error = true`).
* **Full `greetd` PAM Conversation Support:** Handles single-step password login, passwordless flows, multi-step 2FA/OTP prompts, informational biometric prompts (`fprintd` via `AuthMessageType::Info` / `Error`), cancellation (`Esc`), and clean handoff (`StartSession` -> `exit(0)`).
* **Hardened Early-Boot Execution:**
  * `#![forbid(unsafe_code)]` and Clippy panic denials across production modules (`unwrap`, `expect`, `panic`, `todo`, `unimplemented`).
  * `Zeroizing<String>` for secrets, redacted `Debug` implementations (`[REDACTED]`), and immediate clearing of Slint's `input_value` buffer on submission or failure.
  * Unprivileged avatar discovery via `AccountsService` or `/usr/share/pixmaps/faces/` without reading private `$HOME/.face` files.
  * Multi-keyboard sysfs Caps Lock indicator (`/sys/class/leds/*::capslock/brightness`) and non-interactive `systemd-logind` power actions over the D-Bus System Bus.
* **Theme Author Tooling:** Headless CI validation (`--validate-theme`) and debounced live reload preview (`--hot-reload --theme <path> --mock`).

---

## Dependencies

### Runtime Requirements (Arch Linux / CachyOS)
* `labwc` — hardened Wayland compositor session with `libinput` touchpad tap-to-click support via `/etc/ariel/labwc/rc.xml`
* `greetd` — login daemon managing PAM and VT allocation
* `fontconfig`, `freetype2`, `gcc-libs`, `glibc`, `libglvnd`, `libxkbcommon`, `wayland`

### Optional Runtime Integrations
* `accountsservice` — cached user list and avatar `IconFile` discovery (falls back cleanly to `/etc/passwd` + `/etc/login.defs`)
* `cage` — optional minimal single-window kiosk alternative (`cage -d -s -m last`; lacks `libinput` tap-to-click configuration)
* `uwsm` — Universal Wayland Session Manager (`use_uwsm = true`)
* `polkit` — allows optional `50-ariel-greeter.rules` authorization for `systemd-logind` power buttons
* `xorg-xinit` — wrapper execution if enabling legacy X11 sessions (`enable_x11 = true`)

### Build Requirements
* Rust `stable` toolchain (Edition 2024) + `cargo`

---

## Installation & `greetd` Setup

### Option A: Arch Linux / CachyOS Package (`makepkg`)

Packaging manifests live under [`packaging/arch/`](./packaging/arch/):
* [`packaging/arch/PKGBUILD`](./packaging/arch/PKGBUILD)
* [`packaging/arch/ariel.sysusers`](./packaging/arch/ariel.sysusers)
* [`packaging/arch/ariel.tmpfiles`](./packaging/arch/ariel.tmpfiles)
* [`packaging/arch/ariel.install`](./packaging/arch/ariel.install)

After building and installing the package (`makepkg -si`), configure `/etc/greetd/config.toml` and enable `greetd.service` (see below).

### Option B: Manual Build from Source

```bash
cargo build --release --locked

# Install binary, global config, hardened labwc config, default theme, and runtime state directory
sudo install -Dm755 target/release/ariel /usr/bin/ariel
sudo install -Dm644 config/config.example.toml /etc/ariel/config.toml
sudo install -Dm644 config/labwc/rc.xml /etc/ariel/labwc/rc.xml
sudo install -d -m755 /usr/share/ariel/themes/default
sudo install -Dm644 themes/default/theme.toml themes/default/main.slint -t /usr/share/ariel/themes/default/
sudo install -d -m750 -o greeter -g greeter /var/lib/ariel
```

### Configuring `greetd`

Copy [`config/greetd-config.example.toml`](./config/greetd-config.example.toml) to `/etc/greetd/config.toml`:

```toml
[terminal]
vt = 1

[default_session]
command = "labwc -C /etc/ariel/labwc -S /usr/bin/ariel"
user = "greeter"
```

Enable `greetd` for graphical boot (disable any previous display manager such as `sddm` or `gdm` first):

```bash
sudo systemctl enable greetd.service
```

> **Compositor & Multi-Monitor Note:** By default, Ariel uses `labwc -C /etc/ariel/labwc -S /usr/bin/ariel` with `/etc/ariel/labwc/rc.xml` so touchpad tap-to-click works out of the box with desktop shortcuts disabled and fullscreen sizing enforced. If you prefer `cage` as a minimal single-window alternative (noting `cage` does not configure `libinput` tap-to-click), launch `cage -d -s -m last -- /usr/bin/ariel` (`-d` disables client-side decorations). Independent per-monitor `zwlr_layer_shell_v1` windows are post-v1 scope.

---

## CLI Usage & Preview Modes

```text
Usage: ariel [OPTIONS]

Options:
      --config <PATH>          Override the global configuration file path (`/etc/ariel/config.toml`)
      --mock                   Run with an interactive local mock backend instead of connecting to `$GREETD_SOCK`
      --theme <THEME>          Override the configured theme name or directory path
      --validate-theme <PATH>  Validate a theme directory against Contract v1 without opening a window
      --hot-reload             Watch theme files and reload the UI live during development
  -h, --help                   Print help
  -V, --version                Print version
```

### Interactive Mock Login (`--mock`)
Preview Ariel safely inside your existing Wayland session or an isolated nested `cage`:

```bash
cargo run -- --mock
# Or inside a nested kiosk compositor:
cage -d -- cargo run -- --mock
```

In `--mock` mode:
* `"ok"` succeeds (simulated 500ms delay) without persisting `/var/lib/ariel/state.toml` or triggering real system power actions.
* `"2fa"` triggers a secondary masked PAM prompt (`"Verification code:"`, accepting any non-empty code).
* `"finger"` emits an informational PAM prompt (`"Place your finger on the sensor..."`) exercising automatic `PostAuthMessageResponse { response: None }`.
* Any other secret simulates an `AuthError` recovery.

### Authoring Custom Themes
See [docs/THEME_AUTHOR_GUIDE.md](./docs/THEME_AUTHOR_GUIDE.md) for the complete **Theme Contract v1** reference, ergonomic guidelines, `--validate-theme`, and `--hot-reload` instructions.

---

## Configuration (`/etc/ariel/config.toml`)

See [`config/config.example.toml`](./config/config.example.toml) for a commented template:

* `[theme]`: `name` (folder under `/usr/share/ariel/themes/` or explicit absolute path) and `fallback_on_error` (`true` by default).
* `[behavior]`: `remember_last_user`, `remember_last_session`, `allow_manual_user`, `time_format`, `date_format`, `locale` (gracefully falls back to `POSIX`/`C` if unavailable).
* `[sessions]`: `wayland_dirs`, `x11_dirs`, `enable_x11` (requires non-empty `xsession_wrapper`), `xsession_wrapper`, `use_uwsm`.
* `[users]`: `show_avatars`, `hide_users`.

Ariel persists last selected user/session atomically (same-directory temporary file + `rename`) at `/var/lib/ariel/state.toml`.

---

## Troubleshooting

### 1. Blank Screen or GPU Driver Issues (`SLINT_BACKEND=winit-software`)
On VMs (QEMU/VirtIO without 3D, VirtualBox) or early-boot hardware with unavailable/broken OpenGL/EGL drivers, Slint includes a built-in CPU software renderer. Force software rendering explicitly in `/etc/greetd/config.toml`:

```toml
[default_session]
command = "env SLINT_BACKEND=winit-software labwc -C /etc/ariel/labwc -S /usr/bin/ariel"
user = "greeter"
```

### 2. Missing Users or Avatars (`accounts-daemon`)
* If `accountsservice` (`accounts-daemon.service`) is stopped or not installed, Ariel automatically falls back to parsing `/etc/passwd` bounded by `UID_MIN` (`1000`) and `UID_MAX` (`60000`) from `/etc/login.defs` (always excluding `nobody` and login-disabled shells like `/sbin/nologin`, `/usr/bin/nologin`, `/bin/false`, `/bin/sync`).
* Because the unprivileged `greeter` user cannot read `chmod 700` home directories (`/home/<user>/.face`), avatars load only from `AccountsService`'s `IconFile` (`/var/lib/AccountsService/icons/<user>`) or `/usr/share/pixmaps/faces/<user>` when `show_avatars = true`.
* If you want `AccountsService` metadata, enable it with `sudo systemctl enable --now accounts-daemon.service`.

### 3. `uwsm` and X11 Session Launches
* Setting `use_uwsm = true` in `/etc/ariel/config.toml` automatically prefixes Wayland sessions with `uwsm start --` whenever `uwsm` is executable on `$PATH` (and avoids double-wrapping `.desktop` entries that already invoke `uwsm`, such as `hyprland-uwsm.desktop`).
* `uwsm` is never applied to X11 sessions. To show `/usr/share/xsessions` entries, set `enable_x11 = true` and verify `xsession_wrapper` (e.g. `["startx", "/usr/bin/env"]` with `xorg-xinit` installed).

### 4. Power Buttons Disabled (`systemd-logind` / Optional Polkit)
Ariel queries `CanPowerOff`, `CanReboot`, `CanSuspend`, and `CanHibernate` from `systemd-logind` over the System Bus and enables buttons strictly when the host answers `"yes"` (no interactive Polkit prompt needed).

If your system returns `"challenge"` or `"no"` (for example, strict desktop policies or background multi-session locks), copy the optional rule from `/usr/share/doc/ariel/50-ariel-greeter.rules` (or [`config/50-ariel-greeter.rules`](./config/50-ariel-greeter.rules)):

```bash
sudo install -Dm644 /usr/share/doc/ariel/50-ariel-greeter.rules /etc/polkit-1/rules.d/50-ariel-greeter.rules
```

Inspect comments inside `50-ariel-greeter.rules` if you also want to permit `*-multiple-sessions` power actions when another local session is active.

---

## License

Licensed under the [MIT License](./LICENSE).
