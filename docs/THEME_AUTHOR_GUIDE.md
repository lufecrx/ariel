# Ariel Theme Author Guide (Contract v1)

Ariel compiles and runs external themes dynamically via **`slint-interpreter`** using the exact same runtime interface (`GreeterWindow`) as the built-in default theme ([`themes/default/`](../themes/default/)).

---

## 1. Directory Layout & `theme.toml`

Every Ariel theme lives inside its own directory (installed under `/usr/share/ariel/themes/<name>/` or tested locally via `--theme <path>`):

```text
my-theme/
├── theme.toml          # Required metadata & Contract v1 declaration
├── main.slint          # Entrypoint exporting `GreeterWindow` (customizable via `entry`)
├── components/         # Optional Slint subcomponents
│   └── badge.slint
└── assets/             # Optional images, SVGs, or fonts
```

### `theme.toml` Schema

```toml
contract_version = 1
name = "My Custom Theme"
version = "0.1.0"
author = "Your Name"
description = "Clean Wayland greeter theme"
entry = "main.slint"
```

* **`contract_version`** *(required integer)*: Must equal `1`.
* **`name`** *(required non-empty string)*: Human-readable display name.
* **`entry`** *(optional string, defaults to `"main.slint"`)*: Relative path inside the theme directory (subdirectories such as `"ui/greeter.slint"` are supported).

### Path Safety & Multi-File Imports
* `entry` **must** remain strictly inside the theme root directory — `..` segments, absolute paths, and symlinks resolving outside the theme directory are rejected.
* Ariel sets `Compiler::set_include_paths` to the resolved theme root directory, so files anywhere inside your theme (even nested `ui/greeter.slint`) can import components cleanly relative to the theme root:
  ```slint
  import { HeaderBadge } from "components/badge.slint";
  ```

---

## 2. Theme Contract v1 (`GreeterWindow`)

Your `.slint` entrypoint must export a root component named **`GreeterWindow inherits Window`** along with the two exported structs and every required property and callback below.

### Required Exported Structs

```slint
export struct UserInfo {
    username: string,
    display_name: string,
    avatar: image,        // Always check `has_avatar` before rendering
    has_avatar: bool,
}

export struct SessionInfo {
    id: string,           // `.desktop` stem (e.g., "hyprland")
    name: string,         // Human-readable name (e.g., "Hyprland")
    session_type: string, // "wayland" | "x11"
}
```

### Required `in` Properties

| Property | Slint Type | Description |
| :--- | :--- | :--- |
| `users` | `[UserInfo]` | Discovered UNIX login accounts (sorted alphabetically). |
| `sessions` | `[SessionInfo]` | Discovered Wayland/X11 desktop sessions. |
| `selected_user_index` | `int` | Active index in `users` (`-1` when list is empty). |
| `selected_session_index` | `int` | Active index in `sessions` (`-1` when list is empty). |
| `allow_manual_user` | `bool` | Whether manual username input is enabled. |
| `time_text` | `string` | Formatted local clock text (updated every second when changed). |
| `date_text` | `string` | Formatted localized date text. |
| `hostname` | `string` | Machine hostname from `/etc/hostname`. |
| `caps_lock` | `bool` | Best-effort Caps Lock LED state from Linux sysfs (`/sys/class/leds`). |
| `auth_state` | `string` | Current PAM stage: `"idle"`, `"prompting"`, `"authenticating"`, `"error"`, or `"success"`. |
| `prompt_mode` | `string` | Active input mode: `"none"`, `"visible"`, `"secret"`, or `"info"`. |
| `prompt_label` | `string` | Normalized PAM prompt label without trailing CLI colon (e.g., `"Password"`, `"Verification code"`). |
| `status_message` | `string` | Informational, biometric, or authentication error message. |
| `is_error` | `bool` | `true` when displaying an authentication or power error. |
| `is_authenticating` | `bool` | `true` while awaiting a response from `greetd`. |
| `can_shutdown` | `bool` | Whether `systemd-logind` allows non-interactive `PowerOff`. |
| `can_reboot` | `bool` | Whether `systemd-logind` allows non-interactive `Reboot`. |
| `can_suspend` | `bool` | Whether `systemd-logind` allows non-interactive `Suspend`. |
| `can_hibernate` | `bool` | Whether `systemd-logind` allows non-interactive `Hibernate`. |
| `fallback_notice` | `string` | Non-empty diagnostic banner during fallback or `--hot-reload` errors. |

### Required `in-out` Property

```slint
in-out property <string> input_value: "";
```

* **`input_value` is mandatory in Contract v1.** Your primary `TextInput` should bind `text <=> root.input_value;`. The backend clears `input_value` immediately upon submission, cancellation, PAM prompt transitions, and authentication failure so passwords do not linger inside UI memory.

### Required `callback`s

| Callback | Parameters | Triggered When |
| :--- | :--- | :--- |
| `submit_login(string, string, int)` | `(username, initial_secret, session_index)` | Submitting primary login from `"idle"` or `"error"`. |
| `submit_auth_response(string)` | `(response)` | Submitting a secondary PAM prompt when `auth_state == "prompting"`. |
| `cancel_login()` | *(none)* | Cancelling active authentication (e.g., `Esc` key or Cancel button). |
| `select_user(int)` | `(index)` | Picking a user from `users` (`-1` if custom/none). |
| `select_session(int)` | `(index)` | Picking a session index inside `sessions`. |
| `power_action(string)` | `(action)` | Invoking `"shutdown"`, `"reboot"`, `"suspend"`, or `"hibernate"`. |

---

## 3. PAM Conversation Flow in Themes

Handle both 1-step logins and multi-step PAM challenges seamlessly:

1. **Initial Login (`auth_state == "idle"` or `"error"`):**
   * Call `root.submit_login(active_username, root.input_value, root.selected_session_index)`.
2. **Multi-Step Prompt (`auth_state == "prompting"`):**
   * Inspect `root.prompt_mode`:
     * `"secret"` -> render password field masked (`InputType.password`, unless toggled via reveal button).
     * `"visible"` -> render plain text (`InputType.text`).
     * `"info"` -> disable input submission cleanly while displaying `root.status_message` (for example, `"Place your finger on the sensor..."`). Ariel automatically acknowledges `Info`/`Error` messages to PAM so authentication never deadlocks.
   * `root.prompt_label` is normalized by the backend (stripping trailing `:` and whitespace, defaulting to `"Password"`). Themes that prefer a trailing colon can append `":"` in Slint (`root.prompt_label + ":"`), or localize known labels (e.g., checking `root.auth_state != "prompting" || root.prompt_label == "Password"`).
   * Submit responses using `root.submit_auth_response(root.input_value)` rather than `submit_login`.
3. **Reload & Startup Notices (`fallback_notice`):**
   * Render `root.fallback_notice` visibly whenever non-empty so authors notice hot-reload syntax/contract diagnostics immediately.

---

## 4. Ergonomics & Layout Best Practices

* **Immediate Keyboard Entry (`forward-focus`):** Set `forward-focus: primary-input;` on `GreeterWindow` so users can type their password and press `Enter` right after boot without touching a mouse.
* **Keyboard Shortcuts:**
  * Bind `Return`/`Enter` (`accepted =>` on `TextInput` and `FocusScope` buttons) to submit.
  * Bind `Key.Escape` on root `FocusScope` to `root.cancel_login()`.
  * Keep focusable elements reachable via `Tab` (input, session selector, power chips).
* **Safe Avatar Rendering:** Always guard `Image` behind `user.has_avatar` and provide a vector/initials placeholder when `false` (`accounts-daemon` off or `/usr/share/pixmaps/faces/` absent).
* **Responsive Centering (Multi-Monitor & Ultrawide):** Avoid hardcoding elements off screen edges; center your login card inside flexible layouts so it adapts cleanly across single displays and extended multi-display bounding boxes (such as `cage -m extend`).
* **Conditional Power Buttons:** Gate power controls with `if (root.can_shutdown)`, `if (root.can_reboot)`, `if (root.can_suspend)`, and `if (root.can_hibernate)`.

---

## 5. Developer & CI Tooling

### Headless Contract Validation (No Display Server Required)
Validate `theme.toml`, `.slint` compilation, Contract v1 properties/callbacks, writable `in-out` `input_value`, and `UserInfo`/`SessionInfo` struct compatibility cleanly in terminal or CI pipelines:

```bash
ariel --validate-theme ./my-theme
```

Exits `0` on valid themes and non-zero with exact diagnostics on failure.

### Live Hot Reload (`--hot-reload --mock`)
Develop interactively against the mock backend:

```bash
ariel --hot-reload --theme ./my-theme --mock
```

* Watches `.slint`, `.toml`, and asset extensions (`.png`, `.jpg`, `.jpeg`, `.svg`, `.webp`, `.ttf`, `.otf`, `.woff`, `.woff2`) with a `150ms` debounce and ignores editor swap files (`.swp`, `~`, `.#`, `.git`).
* Preserves non-secret UI state (selected user/session, auth prompt stage, clock, power capabilities, Caps Lock) across reloads while leaving `input_value` cleared.
* If you save a syntax or contract violation, the preview window stays alive showing `Hot-reload error: ...` in `fallback_notice` and full diagnostics on `stderr`, recovering automatically when fixed.

### Testing in `cage` & Software Rendering
Test fullscreen kiosk ergonomics or VM software fallback inside your current session:

```bash
cage -d -- ariel --theme ./my-theme --mock
SLINT_BACKEND=winit-software ariel --theme ./my-theme --mock
```
