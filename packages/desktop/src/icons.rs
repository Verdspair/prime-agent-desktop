use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use gpui_kit::{prelude::*, svg, Hsla, px};

// Registry holds SVG bytes loaded from external files in assets/icons/.
// Populated once at startup by load_assets (via HTTP fetch on Web, fs read on Native).
static ASSET_STORE: OnceLock<Mutex<HashMap<String, Vec<u8>>>> = OnceLock::new();

fn store() -> &'static Mutex<HashMap<String, Vec<u8>>> {
    ASSET_STORE.get_or_init(|| Mutex::new(HashMap::new()))
}

pub fn register_svg(name: &str, bytes: Vec<u8>) {
    store().lock().unwrap().insert(name.to_string(), bytes);
}

pub fn icon(name: &str, size_px: f32, color: Hsla) -> gpui_kit::Svg {
    let data = {
        let m = store().lock().unwrap();
        m.get(name).cloned()
    };
    let mut s = svg().w(px(size_px)).h(px(size_px)).flex_shrink_0().text_color(color);
    if let Some(bytes) = data {
        s = s.data(bytes.as_slice());
    }
    s
}

// Theme preset loader: parses external JSON files from assets/themes/
pub fn load_theme_json(json_str: &str) -> Option<crate::theme::ThemePalette> {
    serde_json::from_str(json_str).ok()
}

#[allow(dead_code)]
pub fn brand_icon(name: &str, size_px: f32) -> gpui_kit::Svg {
    let data = {
        let m = store().lock().unwrap();
        m.get(name).cloned()
    };
    let mut s = svg().w(gpui_kit::px(size_px)).h(gpui_kit::px(size_px)).flex_shrink_0().text_color(gpui_kit::rgb(0xffffff));
    if let Some(bytes) = data {
        s = s.data(bytes.as_slice());
    }
    s
}
