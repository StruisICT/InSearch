//! Open a file with the OS default application, or reveal it in the file
//! manager. Platform-specific, best-effort (errors are ignored — these are
//! convenience actions).

use std::path::Path;
use std::process::Command;

/// Hand `target` to the Windows shell as one string. Never go through
/// `cmd /C start`: cmd treats `&`, `|` and `%` in it as commands, and a file name
/// may contain those, so opening a search result could run code from its name.
#[cfg(windows)]
fn shell_open(target: &std::ffi::OsStr) {
    use std::os::windows::ffi::OsStrExt as _;
    use windows::core::{w, PCWSTR};
    use windows::Win32::UI::{Shell::ShellExecuteW, WindowsAndMessaging::SW_SHOWNORMAL};
    let wide: Vec<u16> = target.encode_wide().chain(std::iter::once(0)).collect();
    // SAFETY: `wide` is null-terminated and outlives the call.
    unsafe {
        ShellExecuteW(
            None,
            w!("open"),
            PCWSTR(wide.as_ptr()),
            PCWSTR::null(),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        );
    }
}

/// Open a URL in the default browser. Used instead of egui's built-in link
/// handling, which is inert here (eframe is built with `default-features =
/// false`, so egui-winit's URL-opening `links` feature is off).
pub fn open_url(url: &str) {
    #[cfg(windows)]
    {
        shell_open(url.as_ref());
    }
    #[cfg(target_os = "macos")]
    {
        let _ = Command::new("open").arg(url).spawn();
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let _ = Command::new("xdg-open").arg(url).spawn();
    }
}

/// Open `path` with the default application.
pub fn open_path(path: &Path) {
    #[cfg(windows)]
    {
        // Absolute, so a bare name can't be looked up on PATH.
        if let Ok(path) = std::path::absolute(path) {
            shell_open(path.as_os_str());
        }
    }
    #[cfg(target_os = "macos")]
    {
        let _ = Command::new("open").arg(path).spawn();
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let _ = Command::new("xdg-open").arg(path).spawn();
    }
}

/// Reveal `path` in the OS file manager (selecting it where supported).
pub fn reveal(path: &Path) {
    #[cfg(windows)]
    {
        let _ = Command::new("explorer")
            .arg(format!("/select,{}", path.display()))
            .spawn();
    }
    #[cfg(not(windows))]
    {
        // No portable "select" on Linux/macOS; open the containing folder.
        let dir = path.parent().unwrap_or(path);
        #[cfg(target_os = "macos")]
        let _ = Command::new("open").arg(dir).spawn();
        #[cfg(all(unix, not(target_os = "macos")))]
        let _ = Command::new("xdg-open").arg(dir).spawn();
    }
}

#[cfg(all(test, windows))]
mod tests {
    /// Opens a file whose name carries a command and checks the command never runs.
    /// `.zzq` has no default app, but the old `cmd` route ran the command regardless.
    #[test]
    #[ignore = "opens a window; run by hand"]
    fn file_name_is_not_run_as_a_command() {
        let dir = std::env::temp_dir().join(format!("insearch-open-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let marker = dir.join("INJECTED");
        let name = "rundll32&mkdir,INJECTED&.zzq";
        std::fs::write(dir.join(name), b"x").unwrap();
        std::env::set_current_dir(&dir).unwrap();
        super::open_path(std::path::Path::new(name));
        std::thread::sleep(std::time::Duration::from_secs(3));
        assert!(!marker.exists());
    }
}
