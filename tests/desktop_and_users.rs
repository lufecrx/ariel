//! Unit and integration tests for `.desktop` discovery, `/etc/passwd` + `login.defs` parsing,
//! atomic `state.toml` persistence, and theme path traversal prevention.

use std::fs::{self, Permissions};
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use ariel::config::{
    Config, ConfigError, GreeterState, SessionsConfig, UsersConfig, resolve_theme_dir,
    resolve_theme_entry,
};
use ariel::system::sessions::{
    SessionType, build_launch_command_with_path, discover_sessions_with_path, parse_exec_line,
};
use ariel::system::users::{
    UidBounds, discover_users_from_files, parse_login_defs, parse_passwd, resolve_avatar_path,
};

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

fn create_executable(dir: &std::path::Path, name: &str) -> PathBuf {
    let bin = dir.join(name);
    fs::write(&bin, "#!/bin/sh\nexit 0\n").unwrap();
    fs::set_permissions(&bin, Permissions::from_mode(0o755)).unwrap();
    bin
}

#[test]
fn desktop_discovery_filters_hidden_nodisplay_tryexec_and_preserves_precedence() {
    let temp = TempDir::new("ariel-sessions");
    let bin_dir = temp.path.join("bin");
    let dir_override = temp.path.join("override-sessions");
    let dir_system = temp.path.join("system-sessions");
    let x11_dir = temp.path.join("xsessions");
    fs::create_dir_all(&bin_dir).unwrap();
    fs::create_dir_all(&dir_override).unwrap();
    fs::create_dir_all(&dir_system).unwrap();
    fs::create_dir_all(&x11_dir).unwrap();

    create_executable(&bin_dir, "uwsm");
    create_executable(&bin_dir, "sway");

    // First dir defines hyprland; second dir also defines hyprland (first must win)
    fs::write(
        dir_override.join("hyprland.desktop"),
        "[Desktop Entry]\nName=Hyprland Custom\nExec=/usr/bin/start-hyprland --config \"/etc/my config.conf\"\nType=Application\nDesktopNames=Hyprland;wlroots;\n",
    )
    .unwrap();
    fs::write(
        dir_system.join("hyprland.desktop"),
        "[Desktop Entry]\nName=Hyprland Stock\nExec=/usr/bin/start-hyprland\nType=Application\nDesktopNames=Hyprland\n",
    )
    .unwrap();

    // Hidden and NoDisplay entries must be ignored
    fs::write(
        dir_system.join("hidden.desktop"),
        "[Desktop Entry]\nName=Hidden\nExec=sway\nHidden=true\nType=Application\n",
    )
    .unwrap();
    fs::write(
        dir_system.join("nodisplay.desktop"),
        "[Desktop Entry]\nName=NoDisplay\nExec=sway\nNoDisplay=true\nType=Application\n",
    )
    .unwrap();

    // Missing TryExec must be skipped; valid TryExec must appear
    fs::write(
        dir_system.join("missing-try.desktop"),
        "[Desktop Entry]\nName=MissingTry\nExec=nonexistent\nTryExec=nonexistent-binary-xyz\nType=Application\n",
    )
    .unwrap();
    fs::write(
        dir_system.join("sway.desktop"),
        "[Desktop Entry]\nName=Sway\nExec=sway %U\nTryExec=sway\nDesktopNames=sway\nType=Application\n",
    )
    .unwrap();

    // Already-uwsm desktop file (as seen on Arch/CachyOS)
    fs::write(
        dir_system.join("hyprland-uwsm.desktop"),
        "[Desktop Entry]\nName=Hyprland (uwsm-managed)\nExec=uwsm start -e -D Hyprland hyprland.desktop\nTryExec=uwsm\nDesktopNames=Hyprland\nType=Application\n",
    )
    .unwrap();

    // X11 entry
    fs::write(
        x11_dir.join("i3.desktop"),
        "[Desktop Entry]\nName=i3\nExec=i3\nDesktopNames=i3\nType=Application\n",
    )
    .unwrap();

    let path_str = bin_dir.to_string_lossy().to_string();
    let cfg = SessionsConfig {
        wayland_dirs: vec![dir_override, dir_system],
        x11_dirs: vec![x11_dir],
        enable_x11: false,
        xsession_wrapper: vec!["startx".to_string(), "/usr/bin/env".to_string()],
        use_uwsm: true,
    };

    let sessions = discover_sessions_with_path(&cfg, Some(&path_str));
    let ids: Vec<&str> = sessions.iter().map(|s| s.id.as_str()).collect();
    // Sorted alphabetically by `Name`: "Hyprland (uwsm-managed)" < "Hyprland Custom" < "Sway"
    assert_eq!(ids, vec!["hyprland-uwsm", "hyprland", "sway"]);

    let hypr = sessions.iter().find(|s| s.id == "hyprland").unwrap();
    assert_eq!(hypr.name, "Hyprland Custom");
    assert_eq!(
        hypr.argv,
        vec!["/usr/bin/start-hyprland", "--config", "/etc/my config.conf"]
    );
    assert_eq!(hypr.desktop_names, vec!["Hyprland", "wlroots"]);

    let launch_hypr = build_launch_command_with_path(hypr, &cfg, Some(&path_str)).unwrap();
    assert_eq!(
        launch_hypr.cmd,
        vec![
            "uwsm",
            "start",
            "--",
            "/usr/bin/start-hyprland",
            "--config",
            "/etc/my config.conf"
        ]
    );
    assert_eq!(
        launch_hypr.env,
        vec![
            "XDG_SESSION_TYPE=wayland",
            "XDG_CURRENT_DESKTOP=Hyprland:wlroots"
        ]
    );

    // Must NOT double-wrap `hyprland-uwsm.desktop`
    let hypr_uwsm = sessions.iter().find(|s| s.id == "hyprland-uwsm").unwrap();
    let launch_uwsm = build_launch_command_with_path(hypr_uwsm, &cfg, Some(&path_str)).unwrap();
    assert_eq!(
        launch_uwsm.cmd,
        vec!["uwsm", "start", "-e", "-D", "Hyprland", "hyprland.desktop"]
    );

    // Enable X11 and verify wrapper injection without uwsm
    let x11_cfg = SessionsConfig {
        enable_x11: true,
        ..cfg
    };
    let all_sessions = discover_sessions_with_path(&x11_cfg, Some(&path_str));
    let i3 = all_sessions.iter().find(|s| s.id == "i3").unwrap();
    assert_eq!(i3.session_type, SessionType::X11);
    let launch_i3 = build_launch_command_with_path(i3, &x11_cfg, Some(&path_str)).unwrap();
    assert_eq!(launch_i3.cmd, vec!["startx", "/usr/bin/env", "i3"]);
    assert_eq!(
        launch_i3.env,
        vec!["XDG_SESSION_TYPE=x11", "XDG_CURRENT_DESKTOP=i3"]
    );
}

#[test]
fn exec_parser_strips_xdg_field_codes_and_preserves_escaped_percent() {
    assert_eq!(
        parse_exec_line("sway %F --flag=%u --literal=%%f"),
        Some(vec![
            "sway".to_string(),
            "--flag=".to_string(),
            "--literal=%f".to_string(),
        ])
    );
    assert_eq!(
        parse_exec_line("\"/opt/My Compositor/run\" --arg \"hello world\" %U"),
        Some(vec![
            "/opt/My Compositor/run".to_string(),
            "--arg".to_string(),
            "hello world".to_string(),
        ])
    );
    assert_eq!(parse_exec_line("%F"), None);
    assert_eq!(parse_exec_line("sway \"unterminated"), None);
}

#[test]
fn login_defs_and_passwd_filtering_excludes_system_nobody_nologin_and_hidden() {
    let login_defs = "\
# comment
UID_MIN 1000
UID_MAX 60000
SYS_UID_MAX 999
";
    let bounds = parse_login_defs(login_defs);
    assert_eq!(
        bounds,
        UidBounds {
            min: 1000,
            max: 60000
        }
    );

    let passwd = "\
root:x:0:0:root:/root:/bin/bash
daemon:x:1:1:daemon:/:/usr/sbin/nologin
luiz:x:1000:1000:Luiz Felipe,,,:/home/luiz:/bin/zsh
guest:x:1001:1001::/home/guest:/bin/bash
hiddenuser:x:1002:1002:Hidden:/home/hiddenuser:/bin/bash
svcuser:x:1003:1003:Service:/var/lib/svc:/usr/bin/nologin
falseuser:x:1004:1004:False:/home/false:/bin/false
syncuser:x:1005:1005:Sync:/home/sync:/bin/sync
nobody:x:65534:65534:Nobody:/:/usr/bin/nologin
highuid:x:65533:65533:High:/home/high:/bin/bash
";

    let users = parse_passwd(passwd, bounds, &["hiddenuser".to_string()]);
    assert_eq!(users.len(), 2);
    assert_eq!(users[0].username, "luiz");
    assert_eq!(users[0].display_name, "Luiz Felipe");
    assert_eq!(users[1].username, "guest");
    assert_eq!(users[1].display_name, "guest");
}

#[test]
fn avatar_lookup_ignores_home_paths_and_resolves_faces_dir() {
    let temp = TempDir::new("ariel-avatars");
    let faces_dir = temp.path.join("faces");
    fs::create_dir_all(&faces_dir).unwrap();
    let alice_face = faces_dir.join("alice.png");
    fs::write(&alice_face, b"pngdata").unwrap();

    // Private /home paths are never probed
    assert_eq!(
        resolve_avatar_path("alice", Some("/home/alice/.face"), false, &faces_dir),
        None
    );
    assert_eq!(
        resolve_avatar_path("alice", Some("/home/alice/.face"), true, &faces_dir),
        Some(alice_face.clone())
    );

    let custom_icon = temp.path.join("accounts-icon.png");
    fs::write(&custom_icon, b"icon").unwrap();
    assert_eq!(
        resolve_avatar_path(
            "bob",
            Some(&custom_icon.to_string_lossy()),
            true,
            &faces_dir
        ),
        Some(custom_icon)
    );

    // Traversal and symlinks targeting `/home` must be rejected without probing `/home`.
    assert_eq!(
        resolve_avatar_path("bob", Some("/tmp/../home/bob/.face"), true, &faces_dir),
        None
    );
    let symlinked_home_icon = temp.path.join("symlinked-face.png");
    symlink("/home/bob/.face", &symlinked_home_icon).unwrap();
    assert_eq!(
        resolve_avatar_path(
            "bob",
            Some(&symlinked_home_icon.to_string_lossy()),
            true,
            &faces_dir
        ),
        None
    );
}

#[test]
fn discover_users_from_files_reads_custom_bounds_and_passwd() {
    let temp = TempDir::new("ariel-users-files");
    let login_defs_path = temp.path.join("login.defs");
    let passwd_path = temp.path.join("passwd");

    fs::write(&login_defs_path, "UID_MIN 2000\nUID_MAX 3000\n").unwrap();
    fs::write(
        &passwd_path,
        "alice:x:1500:1500:Alice:/home/alice:/bin/bash\nbob:x:2000:2000:Bob:/home/bob:/bin/bash\n",
    )
    .unwrap();

    let cfg = UsersConfig {
        show_avatars: false,
        hide_users: Vec::new(),
    };
    let users = discover_users_from_files(&login_defs_path, &passwd_path, &cfg).unwrap();
    assert_eq!(users.len(), 1);
    assert_eq!(users[0].username, "bob");
    assert_eq!(users[0].display_name, "Bob");
    assert_eq!(users[0].avatar_path, None);
}

#[test]
fn config_loading_atomic_state_and_theme_path_traversal_protection() {
    let temp = TempDir::new("ariel-config");

    // Atomic state persistence round-trip
    let state_path = temp.path.join("state.toml");
    assert_eq!(
        GreeterState::load(&state_path).unwrap(),
        GreeterState::default()
    );

    let state = GreeterState {
        last_user: Some("luiz".to_string()),
        last_session_id: Some("hyprland".to_string()),
    };
    state.save_atomic(&state_path).unwrap();
    assert_eq!(GreeterState::load(&state_path).unwrap(), state);

    // Explicit missing config fails loudly
    let missing_cfg = temp.path.join("missing.toml");
    assert!(matches!(
        Config::load(Some(&missing_cfg)),
        Err(ConfigError::Io { .. })
    ));

    // Theme path sanitization
    let themes_root = temp.path.join("themes");
    let default_theme = themes_root.join("default");
    let outside_dir = temp.path.join("outside");
    fs::create_dir_all(&default_theme).unwrap();
    fs::create_dir_all(&outside_dir).unwrap();
    fs::write(
        default_theme.join("main.slint"),
        "export component GreeterWindow inherits Window {}",
    )
    .unwrap();
    fs::write(outside_dir.join("secret.slint"), "// outside").unwrap();
    symlink(&outside_dir, themes_root.join("escaped-theme")).unwrap();
    symlink(
        outside_dir.join("secret.slint"),
        default_theme.join("escaped-entry.slint"),
    )
    .unwrap();

    assert_eq!(
        resolve_theme_dir("default", &themes_root, false, false).unwrap(),
        fs::canonicalize(&default_theme).unwrap()
    );
    assert!(matches!(
        resolve_theme_dir(".", &themes_root, true, false),
        Err(ConfigError::InvalidThemePath { .. })
    ));
    assert!(matches!(
        resolve_theme_dir("../outside", &themes_root, true, true),
        Err(ConfigError::InvalidThemePath { .. })
    ));
    assert!(matches!(
        resolve_theme_dir("escaped-theme", &themes_root, false, false),
        Err(ConfigError::InvalidThemePath { .. })
    ));
    assert!(matches!(
        resolve_theme_dir(outside_dir.to_str().unwrap(), &themes_root, false, false),
        Err(ConfigError::InvalidThemePath { .. })
    ));
    assert_eq!(
        resolve_theme_dir(outside_dir.to_str().unwrap(), &themes_root, true, false).unwrap(),
        fs::canonicalize(&outside_dir).unwrap()
    );

    // theme.toml `entry` sanitization
    assert_eq!(
        resolve_theme_entry(&default_theme, "main.slint").unwrap(),
        fs::canonicalize(default_theme.join("main.slint")).unwrap()
    );
    assert!(matches!(
        resolve_theme_entry(&default_theme, "../outside/secret.slint"),
        Err(ConfigError::InvalidThemePath { .. })
    ));
    assert!(matches!(
        resolve_theme_entry(&default_theme, "/etc/passwd"),
        Err(ConfigError::InvalidThemePath { .. })
    ));
    assert!(matches!(
        resolve_theme_entry(&default_theme, "escaped-entry.slint"),
        Err(ConfigError::InvalidThemePath { .. })
    ));
}

#[test]
fn example_configs_parse_cleanly_and_match_defaults() {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));

    let config_example = manifest_dir.join("config/config.example.toml");
    let parsed_cfg = Config::load(Some(&config_example)).unwrap();
    assert_eq!(parsed_cfg, Config::default());

    let greetd_example = manifest_dir.join("config/greetd-config.example.toml");
    let greetd_raw = fs::read_to_string(&greetd_example).unwrap();
    let greetd_toml: toml::Value = toml::from_str(&greetd_raw).unwrap();
    assert_eq!(
        greetd_toml
            .get("terminal")
            .and_then(|t| t.get("vt"))
            .and_then(toml::Value::as_integer),
        Some(1)
    );
    assert_eq!(
        greetd_toml
            .get("default_session")
            .and_then(|d| d.get("user"))
            .and_then(toml::Value::as_str),
        Some("greeter")
    );
    assert_eq!(
        greetd_toml
            .get("default_session")
            .and_then(|d| d.get("command"))
            .and_then(toml::Value::as_str),
        Some("labwc -C /etc/ariel/labwc -S /usr/bin/ariel")
    );

    let labwc_rc = manifest_dir.join("config/labwc/rc.xml");
    let labwc_raw = fs::read_to_string(&labwc_rc).unwrap();
    let labwc_no_comments = strip_xml_comments(&labwc_raw);
    assert!(labwc_no_comments.contains("<tap>yes</tap>"));
    assert!(labwc_no_comments.contains("<keepBorder>no</keepBorder>"));
    assert!(labwc_no_comments.contains("<maximizedDecoration>none</maximizedDecoration>"));
    assert!(labwc_no_comments.contains("<keybind "));
    assert!(labwc_no_comments.contains("<mousebind "));
    assert!(labwc_no_comments.contains("<action name=\"Maximize\" direction=\"both\" />"));
    assert!(!labwc_no_comments.contains("<default"));
}

fn strip_xml_comments(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(start) = rest.find("<!--") {
        out.push_str(&rest[..start]);
        let after_start = &rest[start + 4..];
        let end = after_start
            .find("-->")
            .expect("unclosed XML comment in config/labwc/rc.xml");
        rest = &after_start[end + 3..];
    }
    out.push_str(rest);
    out
}
