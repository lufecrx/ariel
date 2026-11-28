//! Integration and unit tests for `systemd-logind` power helpers, sysfs Caps Lock LEDs,
//! and state preservation across UI reloads.

use std::fs;
use std::os::unix::fs::symlink;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use slint_interpreter::Value;
use tokio::sync::mpsc;

use ariel::system::leds::read_caps_lock_from_dir;
use ariel::system::power::{
    PowerActionKind, PowerCapabilities, PowerError, parse_capability_reply,
};
use ariel::system::sessions::{SessionEntry, SessionType};
use ariel::system::users::SystemUser;
use ariel::ui::bridge::{
    InitialUiState, UiHandle, apply_initial_state, apply_snapshot, bind_callbacks_with_handle,
};
use ariel::ui::fallback::compile_embedded_default;
use ariel::ui::validator::ensure_headless_platform;

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(prefix: &str) -> Self {
        let id = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("{prefix}-{}-{id}", std::process::id()));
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
fn logind_capability_reply_only_allows_unconditional_yes() {
    assert!(parse_capability_reply("yes"));
    assert!(parse_capability_reply("yes\n"));

    for denied in [
        "no",
        "challenge",
        "na",
        "inhibited",
        "inhibitor-blocked",
        "challenge-inhibitor-blocked",
        "",
        "YES",
    ] {
        assert!(
            !parse_capability_reply(denied),
            "expected '{denied}' not to be treated as unconditionally allowed"
        );
    }
}

#[test]
fn power_action_kind_parses_contract_v1_strings_and_rejects_unknown() {
    assert_eq!(
        PowerActionKind::parse("shutdown").unwrap(),
        PowerActionKind::Shutdown
    );
    assert_eq!(
        PowerActionKind::parse("reboot").unwrap(),
        PowerActionKind::Reboot
    );
    assert_eq!(
        PowerActionKind::parse("suspend").unwrap(),
        PowerActionKind::Suspend
    );
    assert_eq!(
        PowerActionKind::parse("hibernate").unwrap(),
        PowerActionKind::Hibernate
    );

    assert!(matches!(
        PowerActionKind::parse("halt"),
        Err(PowerError::UnsupportedAction(ref action)) if action == "halt"
    ));
    assert!(matches!(
        PowerActionKind::parse("SHUTDOWN"),
        Err(PowerError::UnsupportedAction(_))
    ));
    assert!(matches!(
        PowerActionKind::parse(""),
        Err(PowerError::UnsupportedAction(_))
    ));
}

#[test]
fn sysfs_caps_lock_handles_absent_zero_multi_keyboard_symlinks_and_non_capslock_leds() {
    let temp = TempDir::new("ariel-leds");
    let absent = temp.path.join("does-not-exist");
    assert!(!read_caps_lock_from_dir(&absent));

    let leds_dir = temp.path.join("leds");
    fs::create_dir_all(&leds_dir).unwrap();
    assert!(!read_caps_lock_from_dir(&leds_dir));

    // Non-Caps Lock LEDs with brightness = 1 must be ignored
    let numlock = leds_dir.join("input3::numlock");
    let micmute = leds_dir.join("hda::micmute");
    fs::create_dir_all(&numlock).unwrap();
    fs::create_dir_all(&micmute).unwrap();
    fs::write(numlock.join("brightness"), "1\n").unwrap();
    fs::write(micmute.join("brightness"), "1\n").unwrap();
    assert!(!read_caps_lock_from_dir(&leds_dir));

    // Primary keyboard Caps Lock LED is off and second has malformed brightness
    let kbd1 = leds_dir.join("input3::capslock");
    let kbd2_malformed = leds_dir.join("input2::capslock");
    fs::create_dir_all(&kbd1).unwrap();
    fs::create_dir_all(&kbd2_malformed).unwrap();
    fs::write(kbd1.join("brightness"), "0\n").unwrap();
    fs::write(kbd2_malformed.join("brightness"), "not-a-number\n").unwrap();
    assert!(!read_caps_lock_from_dir(&leds_dir));

    // External USB keyboard Caps Lock LED via symlink (as kernel `/sys/class/leds/` exposes) is on
    let usb_device_led = temp.path.join("devices/usb/input4::capslock");
    fs::create_dir_all(&usb_device_led).unwrap();
    fs::write(usb_device_led.join("brightness"), "1\n").unwrap();
    symlink(&usb_device_led, leds_dir.join("input4::capslock")).unwrap();
    assert!(read_caps_lock_from_dir(&leds_dir));
}

#[test]
fn ui_handle_preserves_power_capabilities_and_caps_lock_across_swaps() {
    ensure_headless_platform();
    let def1 = compile_embedded_default().unwrap();
    let inst1 = def1.create().unwrap();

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
        time_text: "18:45".to_string(),
        date_text: "Saturday, November 28".to_string(),
        hostname: "cachy".to_string(),
        caps_lock: true,
        power: PowerCapabilities {
            can_shutdown: true,
            can_reboot: true,
            can_suspend: true,
            can_hibernate: false,
        },
        fallback_notice: None,
    };

    apply_initial_state(&inst1, &initial).unwrap();
    let handle = UiHandle::new(&inst1, &initial);
    let snap = handle.snapshot();

    let def2 = compile_embedded_default().unwrap();
    let inst2 = def2.create().unwrap();
    apply_snapshot(&inst2, &snap).unwrap();
    let (tx, _rx) = mpsc::unbounded_channel();
    bind_callbacks_with_handle(&inst2, tx, handle).unwrap();

    assert_eq!(inst2.get_property("caps_lock").unwrap(), Value::Bool(true));
    assert_eq!(
        inst2.get_property("can_shutdown").unwrap(),
        Value::Bool(true)
    );
    assert_eq!(inst2.get_property("can_reboot").unwrap(), Value::Bool(true));
    assert_eq!(
        inst2.get_property("can_suspend").unwrap(),
        Value::Bool(true)
    );
    assert_eq!(
        inst2.get_property("can_hibernate").unwrap(),
        Value::Bool(false)
    );
}
