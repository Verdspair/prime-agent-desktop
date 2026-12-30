use std::{fs, path::Path};

#[cfg(target_os = "windows")]
fn embed_windows_resources() {
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    // Ensure rc.exe is discoverable even when building outside Developer Prompt
    if std::env::var_os("RC").is_none() {
        let sdk_bin = Path::new(r"C:\Program Files (x86)\Windows Kits\10\bin");
        if let Ok(rd) = fs::read_dir(sdk_bin) {
            let mut dirs: Vec<_> = rd.filter_map(|e| e.ok()).map(|e| e.path()).collect();
            dirs.sort();
            for d in dirs.into_iter().rev() {
                let rc = d.join("x64").join("rc.exe");
                if rc.exists() {
                    #[allow(unused_unsafe)]
                    unsafe {
                        std::env::set_var("RC", &rc);
                    }
                    break;
                }
            }
        }
    }
    let mut res = winresource::WindowsResource::new();
    res.set_icon("assets/icon.ico");
    res.set("ProductName", "Prime Agent Desktop");
    res.set("FileDescription", "Prime Agent Desktop");
    res.set("OriginalFilename", "prime-agent-desktop.exe");
    res.set("LegalCopyright", "Copyright (c) Prime Agent contributors");
    if let Err(e) = res.compile() {
        panic!("winresource failed to embed icon and version info: {}", e);
    }
}

fn main() {
    #[cfg(target_os = "windows")]
    embed_windows_resources();

    println!("cargo:rerun-if-changed=assets/icons");
    println!("cargo:rerun-if-changed=assets/themes");
    let mut entries: Vec<(String, String)> = Vec::new();
    for sub in ["assets/icons", "assets/themes", "assets/layouts", "assets"] {
        let dir = Path::new(sub);
        if let Ok(rd) = fs::read_dir(dir) {
            for entry in rd.flatten() {
                let p = entry.path();
                if p.is_file() && (sub != "assets" || p.extension().map(|e| e == "json").unwrap_or(false)) {
                    let key = p.strip_prefix("assets").unwrap().to_string_lossy().replace('\\', "/");
                    let abs = fs::canonicalize(&p).unwrap();
                    println!("cargo:rerun-if-changed={}", p.display());
                    entries.push((key, abs.to_string_lossy().replace('\\', "/")));
                }
            }
        }
    }
    entries.sort();
    let mut out = String::from("pub static BUNDLED_ASSETS: &[(&str, &str)] = &[\n");
    for (k, p) in &entries {
        out.push_str(&format!("    ({:?}, include_str!({:?})),\n", k, p));
    }
    out.push_str("];\n");
    let dest = Path::new(&std::env::var("OUT_DIR").unwrap()).join("bundled_assets.rs");
    fs::write(dest, out).unwrap();
}
