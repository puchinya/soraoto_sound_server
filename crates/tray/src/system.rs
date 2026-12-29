//! OS utilities for opening paths/URLs, clipboard copy, and login item registration (macOS LaunchAgent / Windows Run registry).

use server::Options;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

pub const LAUNCH_AGENT_LABEL: &str = "io.github.puchinya.soraoto-sound-server";
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub const WINDOWS_RUN_VALUE_NAME: &str = "SoraotoSoundServer";

#[cfg(target_os = "windows")]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

pub fn open_url(url: &str) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        Command::new("open").arg(url).spawn().map_err(|e| e.to_string())?;
        Ok(())
    }
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        Command::new("cmd")
            .args(["/C", "start", "", url])
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .map_err(|e| e.to_string())?;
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
    let mut child = {
        use std::os::windows::process::CommandExt;
        Command::new("clip")
            .stdin(Stdio::piped())
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .map_err(|e| e.to_string())?
    };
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

/// Puts a window in the middle of the main screen, a little above as macOS does. It has its size only after `show`.
/// Otherwise macOS leaves it in the lower left corner. Windows finds a place by itself.
pub fn center(window: &impl elwindui::core::ui::WindowExt) {
    #[cfg(target_os = "macos")]
    {
        #[repr(C)]
        struct Bounds {
            x: f64,
            y: f64,
            width: f64,
            height: f64,
        }
        #[link(name = "CoreGraphics", kind = "framework")]
        unsafe extern "C" {
            fn CGMainDisplayID() -> u32;
            fn CGDisplayBounds(display: u32) -> Bounds;
        }
        let screen = unsafe { CGDisplayBounds(CGMainDisplayID()) };
        window.set_left(((screen.x + (screen.width - window.width() as f64) / 2.0) as f32).max(0.0));
        window.set_top(((screen.height - window.height() as f64) as f32 / 2.5).max(0.0));
    }
    #[cfg(not(target_os = "macos"))]
    let _ = window;
}

#[cfg(target_os = "macos")]
pub fn launch_agent_path() -> Option<PathBuf> {
    Some(std::env::home_dir()?.join("Library/LaunchAgents").join(format!("{LAUNCH_AGENT_LABEL}.plist")))
}

#[cfg(not(target_os = "macos"))]
#[allow(dead_code)]
pub fn launch_agent_path() -> Option<PathBuf> {
    None
}

pub fn is_login_item_enabled() -> bool {
    #[cfg(target_os = "macos")]
    {
        launch_agent_path().is_some_and(|p| p.exists())
    }
    #[cfg(target_os = "windows")]
    {
        windows_run_entry_exists()
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        false
    }
}

pub fn set_login_item_enabled(enabled: bool, options: &Options) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        let path = launch_agent_path().ok_or_else(|| "could not resolve LaunchAgents directory".to_string())?;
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
    #[cfg(target_os = "windows")]
    {
        set_windows_run_entry(enabled, options)
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        let _ = (enabled, options);
        Err("login item is only supported on macOS and Windows".to_string())
    }
}

#[cfg(target_os = "windows")]
const WINDOWS_RUN_SUBKEY: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Run";

#[cfg(target_os = "windows")]
fn to_wide_null(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

#[cfg(target_os = "windows")]
fn windows_run_entry_exists() -> bool {
    use windows_sys::Win32::Foundation::ERROR_SUCCESS;
    use windows_sys::Win32::System::Registry::{
        HKEY, HKEY_CURRENT_USER, KEY_QUERY_VALUE, RegCloseKey, RegOpenKeyExW, RegQueryValueExW,
    };

    let subkey = to_wide_null(WINDOWS_RUN_SUBKEY);
    let value_name = to_wide_null(WINDOWS_RUN_VALUE_NAME);
    let mut key: HKEY = 0;
    // SAFETY: All pointers are null-terminated UTF-16 buffers valid for the duration of the calls.
    unsafe {
        if RegOpenKeyExW(HKEY_CURRENT_USER, subkey.as_ptr(), 0, KEY_QUERY_VALUE, &mut key) != ERROR_SUCCESS {
            return false;
        }
        let mut size: u32 = 0;
        let status = RegQueryValueExW(
            key,
            value_name.as_ptr(),
            std::ptr::null(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut size,
        );
        let _ = RegCloseKey(key);
        status == ERROR_SUCCESS
    }
}

#[cfg(target_os = "windows")]
fn set_windows_run_entry(enabled: bool, options: &Options) -> Result<(), String> {
    use windows_sys::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS};
    use windows_sys::Win32::System::Registry::{
        HKEY, HKEY_CURRENT_USER, KEY_SET_VALUE, REG_SZ, RegCloseKey, RegDeleteValueW, RegOpenKeyExW,
        RegSetValueExW,
    };

    let subkey = to_wide_null(WINDOWS_RUN_SUBKEY);
    let value_name = to_wide_null(WINDOWS_RUN_VALUE_NAME);
    let mut key: HKEY = 0;
    // SAFETY: All pointers are null-terminated UTF-16 buffers valid for the duration of the calls.
    unsafe {
        let open_status = RegOpenKeyExW(HKEY_CURRENT_USER, subkey.as_ptr(), 0, KEY_SET_VALUE, &mut key);
        if open_status != ERROR_SUCCESS {
            return Err(format!("RegOpenKeyExW failed with error {open_status}"));
        }
        let result = if enabled {
            let exe = std::env::current_exe().map_err(|e| e.to_string())?;
            let command = build_windows_run_command(&exe, options);
            let wide = to_wide_null(&command);
            let byte_len = u32::try_from(wide.len() * 2).map_err(|_| "command too long".to_string())?;
            let status = RegSetValueExW(
                key,
                value_name.as_ptr(),
                0,
                REG_SZ,
                wide.as_ptr().cast::<u8>(),
                byte_len,
            );
            if status == ERROR_SUCCESS {
                Ok(())
            } else {
                Err(format!("RegSetValueExW failed with error {status}"))
            }
        } else {
            let status = RegDeleteValueW(key, value_name.as_ptr());
            if status == ERROR_SUCCESS || status == ERROR_FILE_NOT_FOUND {
                Ok(())
            } else {
                Err(format!("RegDeleteValueW failed with error {status}"))
            }
        };
        let _ = RegCloseKey(key);
        result
    }
}

#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub fn build_windows_run_command(exe: &Path, options: &Options) -> String {
    let mut parts = vec![quote_windows_arg(&exe.to_string_lossy())];
    if let Some(port) = options.port {
        parts.push("--port".to_string());
        parts.push(port.to_string());
    }
    if let Some(home) = &options.home {
        parts.push("--home".to_string());
        parts.push(quote_windows_arg(&home.to_string_lossy()));
    }
    for plugin in &options.plugins {
        parts.push("--plugin".to_string());
        parts.push(quote_windows_arg(&plugin.to_string_lossy()));
    }
    parts.join(" ")
}

fn quote_windows_arg(arg: &str) -> String {
    let escaped = arg.replace('"', "\\\"");
    format!("\"{escaped}\"")
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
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
            ..Default::default()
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

    #[test]
    fn windows_run_command_quotes_paths_and_cli_options() {
        let options = Options {
            port: Some(47820),
            home: Some(PathBuf::from(r"C:\Users\Test User\.soraoto_sound_server")),
            plugins: vec![PathBuf::from(r"C:\Program Files\Soraoto\soraoto-voicevox.exe")],
            ..Default::default()
        };
        let cmd = build_windows_run_command(
            Path::new(r"C:\Program Files\Soraoto\SoraotoSoundServer.exe"),
            &options,
        );
        assert_eq!(
            cmd,
            r#""C:\Program Files\Soraoto\SoraotoSoundServer.exe" --port 47820 --home "C:\Users\Test User\.soraoto_sound_server" --plugin "C:\Program Files\Soraoto\soraoto-voicevox.exe""#
        );
    }
}
