#![windows_subsystem = "windows"]
fn main() {
    std::panic::set_hook(Box::new(|info| {
        let _ = std::fs::write(std::env::temp_dir().join("prime-agent-desktop-panic.log"), format!("{:?}\n{}", info.location(), info));
    }));
    pa_desktop::run_native();
}
