#![windows_subsystem = "windows"]

use std::io::Write;
use std::panic::{self, PanicHookInfo};

/// Extract the real panic payload message (avoiding Debug wrappers around Location/formatting internals).
fn panic_message(info: &PanicHookInfo<'_>) -> String {
    let payload = info.payload();
    if let Some(s) = payload.downcast_ref::<&str>() {
        (*s).to_string()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        format!("non-string panic payload (type_id={:?})", payload.type_id())
    }
}

fn build_crash_report(info: &PanicHookInfo<'_>) -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| format!("{}.{:03}s", d.as_secs(), d.subsec_millis()))
        .unwrap_or_else(|_| "unknown-time".to_string());
    let thread = std::thread::current();
    let tname = thread.name().unwrap_or("<unnamed>").to_string();
    let t_id = format!("{:?}", thread.id());
    let loc = info
        .location()
        .map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column()))
        .unwrap_or_else(|| "<unknown location>".to_string());
    let msg = panic_message(info);
    let bt = std::backtrace::Backtrace::force_capture().to_string();
    format!(
        "=== PANIC unix={} thread={} ({}) location={} ===\nmessage: {}\nbacktrace:\n{}\n\n",
        now, tname, t_id, loc, msg, bt
    )
}

fn append_only_sync(path: &std::path::Path, text: &[u8]) {
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
        let _ = f.write_all(text);
        let _ = f.flush();
    }
}

fn main() {
    panic::set_hook(Box::new(|info| {
        // Never panic inside the panic hook: catch everything and use only best-effort sync append writes.
        let _ = panic::catch_unwind(panic::AssertUnwindSafe(|| {
            let report = build_crash_report(info);
            let bytes = report.as_bytes();
            let tmp_log = std::env::temp_dir().join("prime-agent-desktop-panic.log");
            append_only_sync(&tmp_log, bytes);
            // Fallback next to the executable (may be read-only under Program Files; best effort).
            if let Ok(exe) = std::env::current_exe() {
                if let Some(dir) = exe.parent() {
                    append_only_sync(&dir.join("panic-crash.log"), bytes);
                }
            }
            eprintln!("{}", report);
        }));
    }));
    pa_desktop::install_crash_panic_hook();
    pa_desktop::run_native();
}

#[cfg(test)]
mod panic_hook_tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    #[test]
    fn panic_report_contains_real_message_location_and_backtrace() {
        let sink: Arc<Mutex<String>> = Arc::new(Mutex::new(String::new()));
        let sink2 = sink.clone();
        let hook = panic::take_hook();
        panic::set_hook(Box::new(move |info| {
            let report = build_crash_report(info);
            if let Ok(mut s) = sink2.lock() {
                s.push_str(&report);
            }
        }));
        let res = panic::catch_unwind(|| {
            panic!("{}", String::from("real panic 消息 payload"));
        });
        panic::set_hook(hook);
        assert!(res.is_err());
        let text = sink.lock().unwrap().clone();
        assert!(text.contains("message: real panic 消息 payload"), "report was: {}", text);
        assert!(text.contains("src\\main.rs:"), "location file:line must be present: {}", text);
        assert!(text.contains("backtrace:"), "backtrace section must be present");
    }
}
