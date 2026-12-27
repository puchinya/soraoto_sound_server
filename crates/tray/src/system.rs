//! OS utilities for opening paths/URLs, clipboard copy, and macOS LaunchAgent login items.

use server::Options;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

pub const LAUNCH_AGENT_LABEL: &str = "io.github.puchinya.soraoto-sound-server";

pub fn open_url(url: &str) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        Command::new("open").arg(url).spawn().map_err(|e| e.to_string())?;
        Ok(())
    }
    #[cfg(target_os = "windows")]
    {
        Command::new("cmd").args(["/C", "start", "", url]).spawn().map_err(|e| e.to_string())?;
        Ok(())
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        let _ = url;
        Err("unsupported platform".to_string())
    }
}

pub fn open_path(path: &Path) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        Command::new("open").arg(path).spawn().map_err(|e| e.to_string())?;
        Ok(())
    }
    #[cfg(target_os = "windows")]
    {
        Command::new("explorer").arg(path).spawn().map_err(|e| e.to_string())?;
        Ok(())
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        let _ = path;
        Err("unsupported platform".to_string())
    }
}

pub fn copy_to_clipboard(text: &str) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    let mut child = Command::new("pbcopy").stdin(Stdio::piped()).spawn().map_err(|e| e.to_string())?;
    #[cfg(target_os = "windows")]
    let mut child = Command::new("clip").stdin(Stdio::piped()).spawn().map_err(|e| e.to_string())?;
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        let _ = text;
        return Err("unsupported platform".to_string());
    }

    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(text.as_bytes()).map_err(|e| e.to_string())?;
    }
    let status = child.wait().map_err(|e| e.to_string())?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("clipboard command failed: {status}"))
    }
}

/// Brings this application to the foreground even when another app (e.g. a browser) is active.
pub fn activate_app() {
    #[cfg(target_os = "macos")]
    {
        use std::ffi::c_void;

        unsafe extern "C" {
            fn objc_getClass(name: *const std::ffi::c_char) -> *mut c_void;
            fn sel_registerName(name: *const std::ffi::c_char) -> *mut c_void;
            fn objc_msgSend();
        }

        unsafe {
            let cls = objc_getClass(c"NSApplication".as_ptr());
            if cls.is_null() {
                return;
            }
            let sel_shared = sel_registerName(c"sharedApplication".as_ptr());
            let get_app: extern "C" fn(*mut c_void, *mut c_void) -> *mut c_void =
                std::mem::transmute(objc_msgSend as *const ());
            let app = get_app(cls, sel_shared);
            if app.is_null() {
                return;
            }
            let sel_activate = sel_registerName(c"activateIgnoringOtherApps:".as_ptr());
            let activate_fn: extern "C" fn(*mut c_void, *mut c_void, i8) =
                std::mem::transmute(objc_msgSend as *const ());
            activate_fn(app, sel_activate, 1);
        }
    }
}

pub fn launch_agent_path() -> Option<PathBuf> {
    #[cfg(target_os = "macos")]
    {
        Some(std::env::home_dir()?.join("Library/LaunchAgents").join(format!("{LAUNCH_AGENT_LABEL}.plist")))
    }
    #[cfg(not(target_os = "macos"))]
    {
        None
    }
}

pub fn is_login_item_enabled() -> bool {
    launch_agent_path().is_some_and(|p| p.exists())
}

pub fn set_login_item_enabled(enabled: bool, options: &Options) -> Result<(), String> {
    let path = launch_agent_path().ok_or_else(|| "login item is only supported on macOS".to_string())?;
    if !enabled {
        if path.exists() {
            std::fs::remove_file(&path).map_err(|e| e.to_string())?;
        }
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let plist = build_launch_agent_plist(&exe, options);
    std::fs::write(&path, plist).map_err(|e| e.to_string())
}

pub fn build_launch_agent_plist(exe: &Path, options: &Options) -> String {
    let mut args = vec![exe.to_string_lossy().into_owned()];
    if let Some(port) = options.port {
        args.push("--port".to_string());
        args.push(port.to_string());
    }
    if let Some(home) = &options.home {
        args.push("--home".to_string());
        args.push(home.to_string_lossy().into_owned());
    }
    for plugin in &options.plugins {
        args.push("--plugin".to_string());
        args.push(plugin.to_string_lossy().into_owned());
    }
    let program_args: String = args
        .iter()
        .map(|arg| format!("        <string>{}</string>\n", escape_xml(arg)))
        .collect();
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>{LAUNCH_AGENT_LABEL}</string>
    <key>ProgramArguments</key>
    <array>
{program_args}    </array>
    <key>RunAtLoad</key>
    <true/>
    <key>ProcessType</key>
    <string>Interactive</string>
</dict>
</plist>
"#
    )
}

fn escape_xml(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plist_includes_executable_and_cli_options() {
        let options = Options {
            port: Some(47820),
            home: Some(PathBuf::from("/Users/test/a&b")),
            plugins: vec![PathBuf::from("/opt/soraoto-voicevox")],
        };
        let plist = build_launch_agent_plist(
            Path::new("/Applications/SoraotoSoundServer.app/Contents/MacOS/soraoto-sound-server-tray"),
            &options,
        );
        assert!(plist.contains(LAUNCH_AGENT_LABEL));
        assert!(plist.contains("<string>/Applications/SoraotoSoundServer.app/Contents/MacOS/soraoto-sound-server-tray</string>"));
        assert!(plist.contains("<string>--port</string>\n        <string>47820</string>"));
        assert!(plist.contains("<string>/Users/test/a&amp;b</string>"));
        assert!(plist.contains("<string>--plugin</string>\n        <string>/opt/soraoto-voicevox</string>"));
        assert!(plist.contains("<key>RunAtLoad</key>\n    <true/>"));
    }
}
