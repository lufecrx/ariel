//! Best-effort Caps Lock LED monitoring via Linux sysfs (`/sys/class/leds`).

use std::fs;
use std::path::Path;

const SYS_LEDS_DIR: &str = "/sys/class/leds";
const CAPSLOCK_SUFFIX: &str = "::capslock";

/// Reads the current system Caps Lock state from `/sys/class/leds/*::capslock/brightness`.
///
/// Degrades silently to `false` on VMs, containers, or hardware without sysfs keyboard LEDs.
pub fn read_system_caps_lock() -> bool {
    read_caps_lock_from_dir(Path::new(SYS_LEDS_DIR))
}

/// Reads Caps Lock state from a specified sysfs LED directory (supports multi-keyboard setups).
pub fn read_caps_lock_from_dir(leds_dir: &Path) -> bool {
    let Ok(entries) = fs::read_dir(leds_dir) else {
        return false;
    };

    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if !name_str.ends_with(CAPSLOCK_SUFFIX) {
            continue;
        }

        let brightness_path = entry.path().join("brightness");
        let Ok(raw) = fs::read_to_string(&brightness_path) else {
            continue;
        };
        if let Ok(value) = raw.trim().parse::<u32>()
            && value > 0
        {
            return true;
        }
    }

    false
}
