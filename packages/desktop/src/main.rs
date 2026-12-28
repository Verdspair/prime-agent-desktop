#![windows_subsystem = "windows"]

fn main() {
    // Shared, non-clobbering crash panic hook (with self-healing isolation, backtrace, append-only logs).
    pa_desktop::install_crash_panic_hook();
    pa_desktop::run_native();
}
