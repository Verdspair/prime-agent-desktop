//! Windows OS actions and UI helpers (`#[cfg(target_os = "windows")]`).

use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;

fn to_wide_z(s: &str) -> Vec<u16> {
    OsStr::new(s).encode_wide().chain(std::iter::once(0)).collect()
}

pub fn apply_no_window(cmd: &mut Command) {
    cmd.creation_flags(CREATE_NO_WINDOW);
}

fn shell_execute_open(target: &str) -> Result<(), String> {
    #[link(name = "shell32")]
    extern "system" {
        fn ShellExecuteW(
            hwnd: *mut core::ffi::c_void,
            lp_operation: *const u16,
            lp_file: *const u16,
            lp_parameters: *const u16,
            lp_directory: *const u16,
            n_show_cmd: i32,
        ) -> *mut core::ffi::c_void;
    }

    let verb = to_wide_z("open");
    let file_w = to_wide_z(target);
    let rc = unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            verb.as_ptr(),
            file_w.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            1, // SW_SHOWNORMAL
        ) as usize
    };
    if rc > 32 {
        Ok(())
    } else {
        Err(format!("ShellExecuteW failed for '{}' (code {})", target, rc))
    }
}

pub fn open_url(url: &str) -> Result<(), String> {
    shell_execute_open(url)
}

pub fn open_file(path: &Path) -> Result<(), String> {
    let s = path.to_string_lossy();
    if s.trim().is_empty() {
        return Err("empty file path".to_string());
    }
    shell_execute_open(&s)
}

fn sh_open_folder_and_select(trimmed_path: &str) -> bool {
    #[link(name = "shell32")]
    extern "system" {
        fn ILCreateFromPathW(path: *const u16) -> *mut core::ffi::c_void;
        fn ILFree(pidl: *mut core::ffi::c_void);
        fn SHOpenFolderAndSelectItems(
            pidl_folder: *mut core::ffi::c_void,
            cidl: u32,
            apidl: *const *mut core::ffi::c_void,
            dw_flags: u32,
        ) -> i32;
    }

    let p = Path::new(trimmed_path);
    let parent = p
        .parent()
        .map(|d| d.to_string_lossy().into_owned())
        .unwrap_or_else(|| trimmed_path.to_string());
    let parent_w = to_wide_z(&parent);
    let item_w = to_wide_z(trimmed_path);
    unsafe {
        let pidl_parent = ILCreateFromPathW(parent_w.as_ptr());
        let pidl_item = ILCreateFromPathW(item_w.as_ptr());
        let ok = if !pidl_parent.is_null() && !pidl_item.is_null() {
            let arr = [pidl_item];
            SHOpenFolderAndSelectItems(pidl_parent, 1, arr.as_ptr(), 0) == 0
        } else {
            false
        };
        if !pidl_item.is_null() {
            ILFree(pidl_item);
        }
        if !pidl_parent.is_null() {
            ILFree(pidl_parent);
        }
        ok
    }
}

/// Reveal a file or directory in Windows File Explorer.
///
/// Note: Call from a background thread when invoked from a GPUI click handler so
/// `SHOpenFolderAndSelectItems` cannot re-enter GPUI's modal message loop.
pub fn reveal_in_file_manager(path: &Path, is_dir: bool) -> Result<(), String> {
    let raw = path.to_string_lossy();
    let trimmed = if raw.len() > 3 {
        raw.trim_end_matches(['\\', '/'])
    } else {
        raw.as_ref()
    };
    if trimmed.is_empty() {
        return Err("empty path".to_string());
    }
    if is_dir {
        let mut cmd = Command::new("explorer.exe");
        cmd.arg(trimmed);
        apply_no_window(&mut cmd);
        cmd.spawn()
            .map(|_| ())
            .map_err(|e| format!("failed to launch explorer.exe: {}", e))
    } else {
        if sh_open_folder_and_select(trimmed) {
            return Ok(());
        }
        let mut cmd = Command::new("explorer.exe");
        cmd.arg(format!("/select,{}", trimmed));
        apply_no_window(&mut cmd);
        cmd.spawn()
            .map(|_| ())
            .map_err(|e| format!("failed to reveal path in explorer.exe: {}", e))
    }
}

pub fn system_locale() -> Option<String> {
    extern "system" {
        fn GetUserDefaultLocaleName(locale_name: *mut u16, cch_locale_name: i32) -> i32;
    }
    const LOCALE_NAME_MAX_LENGTH: usize = 85;
    let mut buf = [0u16; LOCALE_NAME_MAX_LENGTH];
    let len = unsafe { GetUserDefaultLocaleName(buf.as_mut_ptr(), buf.len() as i32) };
    if len > 0 {
        let slice = &buf[..(len as usize).saturating_sub(1).min(buf.len())];
        let s = String::from_utf16_lossy(slice);
        let trimmed = s.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_string());
        }
    }
    None
}

pub fn terminate_child_gracefully(child: &mut Child) {
    let _ = child.kill();
    let _ = child.wait();
}

pub fn pick_folder_fallback() -> Option<PathBuf> {
    None
}

pub fn show_fatal_error_recovery(title: &str, detail: &str, _log_dir: &Path) {
    #[link(name = "user32")]
    extern "system" {
        fn MessageBoxW(
            hwnd: *mut core::ffi::c_void,
            text: *const u16,
            caption: *const u16,
            utype: u32,
        ) -> i32;
    }
    let summary: String = detail.lines().take(8).collect::<Vec<_>>().join("\n");
    let full = format!(
        "Prime Agent Desktop hit an error:\n\n{}\n\nClick OK to attempt automatic recovery (restart), or Cancel to close.",
        summary
    );
    let text_w = to_wide_z(&full);
    let title_w = to_wide_z(title);
    // MB_OKCANCEL | MB_ICONERROR = 0x1 | 0x10 = 0x11; IDOK = 1
    let clicked = unsafe { MessageBoxW(std::ptr::null_mut(), text_w.as_ptr(), title_w.as_ptr(), 0x11) };
    if clicked == 1 {
        if let Ok(exe) = std::env::current_exe() {
            let dir = exe.parent().map(|p| p.to_path_buf()).unwrap_or_default();
            let vbs = dir.join("Prime Agent Desktop.vbs");
            if vbs.exists() {
                let mut cmd = Command::new("wscript.exe");
                cmd.arg(&vbs);
                apply_no_window(&mut cmd);
                let _ = cmd.spawn();
            } else {
                let mut cmd = Command::new(&exe);
                apply_no_window(&mut cmd);
                let _ = cmd.spawn();
            }
        }
    }
}
