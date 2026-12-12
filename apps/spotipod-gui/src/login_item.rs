//! Launch at Login: a per-user LaunchAgent in `~/Library/LaunchAgents` that starts the
//! running executable with `LAUNCHED_AT_LOGIN_ARG`, so SpotiPod starts in the menu bar
//! without its window. Works for unsigned builds (no ServiceManagement registration).

use std::{fs, io, path::PathBuf};

/// Argument the LaunchAgent passes; main.rs then starts hidden.
pub const LAUNCHED_AT_LOGIN_ARG: &str = "--launched-at-login";
const LABEL: &str = "org.spotipod.SpotiPod";
/// Bundle id from Info.plist: System Settings > Login Items shows SpotiPod's name and icon.
const BUNDLE_ID: &str = "org.spotipod.Spotipod";

fn plist_path() -> Option<PathBuf> {
    let home = std::env::var_os("HOME")?;
    Some(PathBuf::from(home).join("Library/LaunchAgents").join(format!("{LABEL}.plist")))
}

pub fn launched_at_login() -> bool {
    std::env::args().any(|arg| arg == LAUNCHED_AT_LOGIN_ARG)
}

pub fn is_enabled() -> bool {
    plist_path().is_some_and(|path| path.exists())
}

pub fn set_enabled(enabled: bool) -> io::Result<()> {
    let path = plist_path().ok_or_else(|| io::Error::other("HOME is not set"))?;
    if !enabled {
        return match fs::remove_file(&path) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        };
    }
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    fs::write(&path, plist(&std::env::current_exe()?.to_string_lossy()))
}

/// Points an existing LaunchAgent at this executable again (the app was moved).
pub fn refresh() {
    let (Some(path), Ok(exe)) = (plist_path(), std::env::current_exe()) else {
        return;
    };
    let Ok(current) = fs::read_to_string(&path) else {
        return;
    };
    let wanted = plist(&exe.to_string_lossy());
    if current != wanted {
        if let Err(e) = fs::write(&path, wanted) {
            log::warn!("could not update the login item: {e}");
        }
    }
}

fn plist(executable: &str) -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>{LABEL}</string>
    <key>ProgramArguments</key>
    <array>
        <string>{}</string>
        <string>{LAUNCHED_AT_LOGIN_ARG}</string>
    </array>
    <key>RunAtLoad</key>
    <true/>
    <key>ProcessType</key>
    <string>Interactive</string>
    <key>LimitLoadToSessionType</key>
    <string>Aqua</string>
    <key>AssociatedBundleIdentifiers</key>
    <array>
        <string>{BUNDLE_ID}</string>
    </array>
</dict>
</plist>
"#,
        xml_escape(executable)
    )
}

fn xml_escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}
