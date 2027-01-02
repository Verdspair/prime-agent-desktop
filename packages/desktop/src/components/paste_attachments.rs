//! Clipboard paste, file-drop attachment extraction, and temporary image persistence.
//!
//! Supports:
//! - Clipboard bitmap/image bytes -> decoded (if not already PNG) -> saved under
//!   `std::env::temp_dir()/pa-gui-paste-images/paste-<ts>-<counter>.png`.
//! - Explorer file copies (`ClipboardEntry::ExternalPaths`) and plain-text absolute
//!   file path lists -> per-leaf attachment lists.
//! - OS file drag-and-drop onto a composer card (`gpui_kit::ExternalPaths` drop target).
//!
//! Paste callbacks run inside the input element's `capture_action` on `&mut App`.
//! We defer applying them to `PrimeAgentApp` via `App::defer` so we never double-lease
//! an entity that is currently borrowed by the event dispatch stack.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use gpui_kit::{App, ClipboardEntry, ClipboardItem, ImageFormat};

/// Outcome of classifying a `ClipboardItem` before applying side effects.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PasteClassification {
    /// Clipboard holds nothing relevant (plain text, empty, unsupported binary): let
    /// Textarea's default text paste proceed.
    PassThrough,
    /// Explorer / native file list paths (may contain directories).
    FilePaths(Vec<PathBuf>),
    /// Text consisting exclusively of one or more existing absolute file paths.
    TextFilePaths(Vec<PathBuf>),
    /// Encoded raster/vector image entries from the clipboard.
    Images(Vec<ClipboardImagePayload>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClipboardImagePayload {
    pub format: ImageFormat,
    pub bytes: Vec<u8>,
}

fn unquote_line(line: &str) -> Option<&str> {
    let t = line.trim();
    if t.is_empty() {
        return None;
    }
    if t.len() >= 2 {
        if (t.starts_with('"') && t.ends_with('"')) || (t.starts_with('\'') && t.ends_with('\'')) {
            let inner = t[1..t.len() - 1].trim();
            return if inner.is_empty() { None } else { Some(inner) };
        }
    }
    Some(t)
}

/// Extract file paths from clipboard text only when EVERY non-empty line is an
/// existing absolute local path. This prevents normal prose or code from being
/// swallowed as file attachments.
const MAX_TEXT_PATH_SCAN_BYTES: usize = 64 * 1024;
const MAX_PASTE_IMAGE_BYTES: usize = 32 * 1024 * 1024;
const MAX_PASTE_IMAGE_DIM: u32 = 16_384;
const MAX_PASTE_DECODED_BYTES: u64 = 256 * 1024 * 1024;
const MAX_CACHED_PASTE_FILES: usize = 200;

fn extract_absolute_file_paths_with<F>(text: &str, accept_path: F) -> Option<Vec<PathBuf>>
where
    F: Fn(&Path) -> bool,
{
    if text.len() > MAX_TEXT_PATH_SCAN_BYTES || text.contains('\0') {
        return None;
    }
    let mut out: Vec<PathBuf> = Vec::new();
    let mut saw_uri_meta = false;
    let mut saw_file_uri = false;
    let mut saw_plain_path = false;
    let mut saw_any_entry = false;
    let mut saw_gnome_action = false;

    for raw_line in text.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            continue;
        }
        // RFC 2483 `text/uri-list` comment lines (`#...`). Valid only when paired with `file://` URIs.
        if trimmed.starts_with('#') {
            saw_uri_meta = true;
            continue;
        }
        // Linux `x-special/gnome-copied-files` leading action header (`copy` / `cut`).
        // Valid only once, before any URI entry, and when paired with `file://` URIs.
        if !saw_any_entry && !saw_gnome_action && (trimmed == "copy" || trimmed == "cut") {
            saw_gnome_action = true;
            saw_uri_meta = true;
            continue;
        }
        let candidate = unquote_line(raw_line)?;
        let is_file_uri = candidate
            .get(..7)
            .map(|p| p.eq_ignore_ascii_case("file://"))
            .unwrap_or(false);
        let path_buf = if is_file_uri {
            let decoded = crate::components::markdown::link_pills::file_url_to_local_path(candidate);
            if decoded.is_empty() || decoded.contains('\0') {
                return None;
            }
            saw_file_uri = true;
            PathBuf::from(decoded)
        } else {
            saw_plain_path = true;
            PathBuf::from(candidate)
        };
        saw_any_entry = true;
        if !accept_path(&path_buf) {
            return None;
        }
        if !out.iter().any(|existing| existing == &path_buf) {
            out.push(path_buf);
        }
    }

    // `#` comments and `copy`/`cut` headers are only valid in URI-list / gnome-copied-files payloads.
    if saw_uri_meta && (!saw_file_uri || saw_plain_path) {
        return None;
    }
    if out.is_empty() {
        None
    } else {
        Some(out)
    }
}

pub fn extract_absolute_file_paths(text: &str) -> Option<Vec<PathBuf>> {
    extract_absolute_file_paths_with(text, |p| p.is_absolute() && p.exists())
}

/// Classify clipboard entries.
///
/// Priority order:
/// 1. Native `ClipboardEntry::ExternalPaths` (Explorer/Finder file copies — even when the
///    clipboard also includes a rendered thumbnail `Image` or filename `String`).
/// 2. Plain-text lists where every non-empty line is an existing absolute path or `file://` URI.
/// 3. Pure clipboard `Image` entries (screenshots / Snipping Tool / image-only copies).
///    When BOTH non-empty plain text AND a rendered `Image` are present (e.g. Excel/Word/WPS
///    or browser rich copy on Windows, which puts both `CF_UNICODETEXT` and `CF_DIB` on the
///    clipboard), return `PassThrough` so the textarea pastes text instead of hijacking it as PNG.
/// 4. Everything else -> `PassThrough`.
pub fn classify_clipboard_entries(entries: &[ClipboardEntry]) -> PasteClassification {
    let mut ext_paths = Vec::new();
    for entry in entries {
        if let ClipboardEntry::ExternalPaths(ep) = entry {
            for p in ep.paths() {
                if p.exists() && !ext_paths.iter().any(|existing| existing == p) {
                    ext_paths.push(p.clone());
                }
            }
        }
    }
    if !ext_paths.is_empty() {
        return PasteClassification::FilePaths(ext_paths);
    }

    let text: String = entries
        .iter()
        .filter_map(|e| match e {
            ClipboardEntry::String(s) => Some(s.text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    if let Some(paths) = extract_absolute_file_paths(&text) {
        return PasteClassification::TextFilePaths(paths);
    }

    let mut images = Vec::new();
    for entry in entries {
        if let ClipboardEntry::Image(img) = entry {
            if !img.bytes.is_empty() {
                images.push(ClipboardImagePayload {
                    format: img.format,
                    bytes: img.bytes.clone(),
                });
            }
        }
    }
    if !images.is_empty() && text.trim().is_empty() {
        return PasteClassification::Images(images);
    }

    PasteClassification::PassThrough
}

/// Directory where clipboard images are persisted as `.png` files.
pub fn paste_images_dir() -> PathBuf {
    std::env::temp_dir().join("pa-gui-paste-images")
}

fn next_paste_filename() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    format!("paste-{}-{:012x}-{:06x}.png", std::process::id(), millis, seq)
}

fn validate_image_dimensions(bytes: &[u8]) -> std::io::Result<(u32, u32)> {
    let reader = image::ImageReader::new(std::io::Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e.to_string()))?;
    let (w, h) = reader
        .into_dimensions()
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e.to_string()))?;
    if w == 0 || h == 0 || w > MAX_PASTE_IMAGE_DIM || h > MAX_PASTE_IMAGE_DIM {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("Image dimensions {w}x{h} exceed allowed bounds"),
        ));
    }
    let decoded_bytes = (w as u64).saturating_mul(h as u64).saturating_mul(4);
    if decoded_bytes > MAX_PASTE_DECODED_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "Decoded image size exceeds memory safety limit",
        ));
    }
    Ok((w, h))
}

fn prune_stale_paste_images(dir: &Path) {
    let Ok(rd) = std::fs::read_dir(dir) else { return; };
    let mut files: Vec<(std::time::SystemTime, PathBuf)> = rd
        .flatten()
        .filter_map(|e| {
            let path = e.path();
            let name = path.file_name()?.to_str()?;
            if !name.starts_with("paste-") || !name.ends_with(".png") {
                return None;
            }
            let mtime = e.metadata().ok()?.modified().unwrap_or(UNIX_EPOCH);
            Some((mtime, path))
        })
        .collect();
    if files.len() <= MAX_CACHED_PASTE_FILES {
        return;
    }
    files.sort_by_key(|(t, _)| *t);
    let to_remove = files.len() - MAX_CACHED_PASTE_FILES;
    for (_, old_path) in files.into_iter().take(to_remove) {
        let _ = std::fs::remove_file(old_path);
    }
}

/// Persist one clipboard image payload to a `.png` file and return its path.
///
/// PNG bytes that already decode as PNG are written straight to disk (no re-encode).
/// Any other supported format is decoded with the `image` crate and encoded as PNG,
/// so the `.png` extension always matches the real file format.
pub fn save_image_payload_as_png(payload: &ClipboardImagePayload) -> std::io::Result<PathBuf> {
    let dir = paste_images_dir();
    let res = save_image_payload_to_dir(payload, &dir);
    if res.is_ok() {
        prune_stale_paste_images(&dir);
    }
    res
}

pub fn save_image_payload_to_dir(payload: &ClipboardImagePayload, dir: &Path) -> std::io::Result<PathBuf> {
    if payload.bytes.is_empty() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "Clipboard image payload is empty",
        ));
    }
    if payload.bytes.len() > MAX_PASTE_IMAGE_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("Clipboard image exceeds {} MiB limit", MAX_PASTE_IMAGE_BYTES / (1024 * 1024)),
        ));
    }
    validate_image_dimensions(&payload.bytes)?;

    std::fs::create_dir_all(dir)?;
    let target = dir.join(next_paste_filename());

    // `validate_image_dimensions` already verified the PNG header/dimensions without decoding
    // every pixel; write valid PNG bytes directly without burning UI/CPU time on full decode.
    if payload.format == ImageFormat::Png
        && payload.bytes.len() > 8
        && payload.bytes.starts_with(b"\x89PNG\r\n\x1a\n")
    {
        std::fs::write(&target, &payload.bytes)?;
        return Ok(target);
    }

    let reader = image::ImageReader::new(std::io::Cursor::new(&payload.bytes))
        .with_guessed_format()
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e.to_string()))?;
    let decoded = reader
        .decode()
        .or_else(|_| image::load_from_memory(&payload.bytes))
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e.to_string()))?;

    if let Err(e) = decoded.save_with_format(&target, image::ImageFormat::Png) {
        let _ = std::fs::remove_file(&target);
        return Err(std::io::Error::new(std::io::ErrorKind::Other, e.to_string()));
    }
    Ok(target)
}

/// Apply a paste or file drop directly to `app` for `leaf_id`.
/// Returns `true` if the input should consume the event rather than insert text.
#[allow(dead_code)]
pub fn apply_paste_to_app(
    app: &mut crate::state::PrimeAgentApp,
    leaf_id: &str,
    entries: &[ClipboardEntry],
    cx: &mut gpui_kit::Context<crate::state::PrimeAgentApp>,
) -> bool {
    match classify_clipboard_entries(entries) {
        PasteClassification::PassThrough => false,
        PasteClassification::FilePaths(paths) | PasteClassification::TextFilePaths(paths) => {
            for p in paths {
                app.add_attachment_for_leaf(leaf_id, p, cx);
            }
            cx.notify();
            true
        }
        PasteClassification::Images(payloads) => {
            let mut any_saved = false;
            for payload in payloads {
                if let Ok(path) = save_image_payload_as_png(&payload) {
                    app.add_attachment_for_leaf(leaf_id, path, cx);
                    any_saved = true;
                }
            }
            if any_saved {
                cx.notify();
            }
            any_saved
        }
    }
}

/// Handle `Textarea::on_paste` from a composer belonging to `leaf_id`.
///
/// This runs in `capture_action` with `&mut App` while `TextareaState` is borrowed
/// by GPUI. Deferring via `cx.defer` runs once the input's borrow has been released,
/// and updates the root entity from `App` safely without double-leasing.
pub fn handle_textarea_paste(leaf_id: &str, item: &ClipboardItem, cx: &mut App) -> bool {
    match classify_clipboard_entries(&item.entries) {
        PasteClassification::PassThrough => false,
        PasteClassification::FilePaths(paths) | PasteClassification::TextFilePaths(paths) => {
            if paths.is_empty() {
                return false;
            }
            let leaf = leaf_id.to_string();
            cx.defer(move |app_cx: &mut App| {
                apply_paths_to_main_app(&leaf, paths, app_cx);
            });
            true
        }
        PasteClassification::Images(payloads) => {
            // Fast header-only validation on the UI thread (~microseconds); offload heavy
            // PNG/JPEG decode + transcode + disk write onto GPUI's background executor so
            // pasting 4K/5K Retina screenshots never freezes the UI thread.
            let valid_payloads: Vec<ClipboardImagePayload> = payloads
                .into_iter()
                .filter(|p| {
                    !p.bytes.is_empty()
                        && p.bytes.len() <= MAX_PASTE_IMAGE_BYTES
                        && validate_image_dimensions(&p.bytes).is_ok()
                })
                .collect();
            if valid_payloads.is_empty() {
                return false;
            }
            let leaf = leaf_id.to_string();
            cx.spawn(async move |async_cx: &mut gpui_kit::AsyncApp| {
                let saved: Vec<PathBuf> = async_cx
                    .background_executor()
                    .spawn(async move {
                        let mut out = Vec::with_capacity(valid_payloads.len());
                        for p in valid_payloads {
                            if let Ok(path) = save_image_payload_as_png(&p) {
                                out.push(path);
                            }
                        }
                        out
                    })
                    .await;
                if saved.is_empty() {
                    return;
                }
                let _ = async_cx.update(|app_cx: &mut App| {
                    apply_paths_to_main_app(&leaf, saved, app_cx);
                });
            })
            .detach();
            true
        }
    }
}

/// Handle an OS file drop (`gpui_kit::ExternalPaths`) onto the composer card.
pub fn handle_external_drop(leaf_id: &str, paths: &gpui_kit::ExternalPaths, cx: &mut App) {
    let mut filtered: Vec<PathBuf> = Vec::new();
    for p in paths.paths() {
        if p.exists() && !filtered.iter().any(|existing| existing == p) {
            filtered.push(p.clone());
        }
    }
    if filtered.is_empty() {
        return;
    }
    let leaf = leaf_id.to_string();
    cx.defer(move |app_cx: &mut App| {
        apply_paths_to_main_app(&leaf, filtered, app_cx);
    });
}

fn apply_paths_to_main_app(leaf_id: &str, paths: Vec<PathBuf>, cx: &mut App) {
    // Prefer the entity currently rendering the composer for this window when
    // present; fall back to the global MAIN_APP handle.
    let target = crate::MAIN_APP.with(|m| m.borrow().as_ref().and_then(|w| w.upgrade()));
    if let Some(ent) = target {
        let _ = ent.update(cx, |app, cx| {
            for p in &paths {
                app.add_attachment_for_leaf(leaf_id, p.clone(), cx);
            }
            cx.notify();
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui_kit::{ClipboardString, ExternalPaths, Image};

    #[test]
    fn plain_text_passes_through() {
        let item = ClipboardItem::new_string("hello world\nlet x = 1;".to_string());
        assert_eq!(classify_clipboard_entries(&item.entries), PasteClassification::PassThrough);
        let item2 = ClipboardItem {
            entries: vec![ClipboardEntry::String(ClipboardString::new("C:\\not_existing_98765\\foo.txt".into()))],
        };
        assert_eq!(classify_clipboard_entries(&item2.entries), PasteClassification::PassThrough);
    }

    #[test]
    fn existing_path_lines_and_quoted_paths_become_file_attachments() {
        let dir = std::env::temp_dir().join(format!("pa-paste-test-paths-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f1 = dir.join("one.txt");
        let f2 = dir.join("two file.rs");
        std::fs::write(&f1, b"1").unwrap();
        std::fs::write(&f2, b"2").unwrap();

        let text = format!("\"{}\"\n{}", f1.display(), f2.display());
        let item = ClipboardItem::new_string(text);
        match classify_clipboard_entries(&item.entries) {
            PasteClassification::TextFilePaths(paths) => {
                assert_eq!(paths, vec![f1.clone(), f2.clone()]);
            }
            other => panic!("expected TextFilePaths, got {:?}", other),
        }

        // Mixed text + path must NOT be swallowed as an attachment.
        let mixed = format!("check this file:\n{}", f1.display());
        let item_mixed = ClipboardItem::new_string(mixed);
        assert_eq!(classify_clipboard_entries(&item_mixed.entries), PasteClassification::PassThrough);

        // Relative paths must not count.
        let item_rel = ClipboardItem::new_string("src/main.rs".to_string());
        assert_eq!(classify_clipboard_entries(&item_rel.entries), PasteClassification::PassThrough);
    }

    #[test]
    fn external_paths_entry_extracts_existing_paths() {
        let dir = std::env::temp_dir().join(format!("pa-paste-test-ext-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("doc.md");
        std::fs::write(&f, b"# hi").unwrap();

        let ep = ExternalPaths(vec![f.clone(), dir.join("missing.txt")].into());
        let item = ClipboardItem { entries: vec![ClipboardEntry::ExternalPaths(ep)] };
        match classify_clipboard_entries(&item.entries) {
            PasteClassification::FilePaths(paths) => assert_eq!(paths, vec![f]),
            other => panic!("expected FilePaths, got {:?}", other),
        }
    }

    #[test]
    fn png_image_bytes_saved_and_decodable_as_png() {
        // Build a tiny 2x2 RGBA PNG in memory.
        let mut raw_png = std::io::Cursor::new(Vec::new());
        let img = image::RgbaImage::from_fn(2, 2, |x, y| {
            if (x + y) % 2 == 0 { image::Rgba([255, 0, 0, 255]) } else { image::Rgba([0, 255, 0, 255]) }
        });
        image::DynamicImage::ImageRgba8(img).write_to(&mut raw_png, image::ImageFormat::Png).unwrap();
        let png_bytes = raw_png.into_inner();

        let item = ClipboardItem::new_image(&Image {
            format: ImageFormat::Png,
            bytes: png_bytes,
            id: 42,
        });
        let payloads = match classify_clipboard_entries(&item.entries) {
            PasteClassification::Images(ps) => ps,
            other => panic!("expected Images, got {:?}", other),
        };
        assert_eq!(payloads.len(), 1);
        let path = save_image_payload_as_png(&payloads[0]).expect("save png");
        assert_eq!(path.extension().and_then(|s| s.to_str()), Some("png"));
        let reloaded = image::open(&path).expect("reload png").to_rgba8();
        assert_eq!(reloaded.dimensions(), (2, 2));
        assert_eq!(reloaded.get_pixel(0, 0).0, [255, 0, 0, 255]);
        let _ = std::fs::remove_file(&path);

        // JPEG bytes (non-PNG format) must also transcode to valid PNG.
        let jpeg_bytes = {
            let mut buf = std::io::Cursor::new(Vec::new());
            image::DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(4, 3, image::Rgba([10, 20, 30, 255])))
                .write_to(&mut buf, image::ImageFormat::Jpeg)
                .unwrap();
            buf.into_inner()
        };
        let jpayload = ClipboardImagePayload { format: ImageFormat::Jpeg, bytes: jpeg_bytes };
        let jpath = save_image_payload_as_png(&jpayload).expect("save jpeg as png");
        let jreloaded = image::open(&jpath).expect("reload jpeg->png");
        assert_eq!((jreloaded.width(), jreloaded.height()), (4, 3));
        assert_eq!(image::guess_format(&std::fs::read(&jpath).unwrap()).unwrap(), image::ImageFormat::Png);
        let _ = std::fs::remove_file(&jpath);
    }

    #[test]
    fn rejects_empty_oversized_and_nul_paste_inputs() {
        let dir = std::env::temp_dir().join(format!("pa-paste-test-val-{}", std::process::id()));
        let empty = ClipboardImagePayload { format: ImageFormat::Png, bytes: Vec::new() };
        assert!(save_image_payload_to_dir(&empty, &dir).is_err());

        let huge = ClipboardImagePayload {
            format: ImageFormat::Png,
            bytes: vec![0u8; MAX_PASTE_IMAGE_BYTES + 1],
        };
        assert!(save_image_payload_to_dir(&huge, &dir).is_err());
        assert!(extract_absolute_file_paths("C:\\foo\0bar").is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn is_cross_platform_abs_path(p: &Path) -> bool {
        let s = p.to_string_lossy();
        let b = s.as_bytes();
        s.starts_with('/')
            || s.starts_with(r"\\")
            || (b.len() >= 3
                && b[0].is_ascii_alphabetic()
                && b[1] == b':'
                && (b[2] == b'\\' || b[2] == b'/'))
    }

    #[test]
    fn file_uri_and_linux_clipboard_formats_decode_cross_platform() {
        // POSIX `file:///` and `file://localhost/` URI decoding.
        assert_eq!(
            extract_absolute_file_paths_with(
                "file:///tmp/hello%20world.png",
                is_cross_platform_abs_path,
            ),
            Some(vec![PathBuf::from("/tmp/hello world.png")])
        );
        assert_eq!(
            extract_absolute_file_paths_with(
                "file://localhost/tmp/hello%20world.png",
                is_cross_platform_abs_path,
            ),
            Some(vec![PathBuf::from("/tmp/hello world.png")])
        );

        // `x-special/gnome-copied-files` (`copy` and `cut` headers).
        assert_eq!(
            extract_absolute_file_paths_with(
                "copy\nfile:///home/user/a%20b.txt",
                is_cross_platform_abs_path,
            ),
            Some(vec![PathBuf::from("/home/user/a b.txt")])
        );
        assert_eq!(
            extract_absolute_file_paths_with(
                "cut\nfile:///home/user/a%20b.txt\nfile://localhost/home/user/c.png",
                is_cross_platform_abs_path,
            ),
            Some(vec![
                PathBuf::from("/home/user/a b.txt"),
                PathBuf::from("/home/user/c.png"),
            ])
        );

        // RFC 2483 `text/uri-list` with `#` comment lines and CRLF endings.
        assert_eq!(
            extract_absolute_file_paths_with(
                "# Copied from file manager\r\nfile:///tmp/hello%20world.png\r\n\r\n# Second item\r\nfile://localhost/home/user/a%20b.txt\r\n",
                is_cross_platform_abs_path,
            ),
            Some(vec![
                PathBuf::from("/tmp/hello world.png"),
                PathBuf::from("/home/user/a b.txt"),
            ])
        );

        // Windows plain paths and `file:///C:/...` URIs remain 100% supported.
        assert_eq!(
            extract_absolute_file_paths_with(
                "file:///C:/Users/a%20b.txt\nC:\\Users\\c.txt",
                is_cross_platform_abs_path,
            ),
            Some(vec![
                PathBuf::from(r"C:\Users\a b.txt"),
                PathBuf::from(r"C:\Users\c.txt"),
            ])
        );

        // Safety: reject headers/comments when NOT paired with `file://` URIs, or NUL escapes.
        assert_eq!(
            extract_absolute_file_paths_with("copy\n/tmp/a.txt", is_cross_platform_abs_path),
            None
        );
        assert_eq!(
            extract_absolute_file_paths_with("# comment\n/tmp/a.txt", is_cross_platform_abs_path),
            None
        );
        assert_eq!(
            extract_absolute_file_paths_with("copy\n", is_cross_platform_abs_path),
            None
        );
        assert_eq!(
            extract_absolute_file_paths_with("# only a comment\n", is_cross_platform_abs_path),
            None
        );
        assert_eq!(
            extract_absolute_file_paths_with(
                "file:///tmp/a.png\ncopy",
                is_cross_platform_abs_path,
            ),
            None
        );
        assert_eq!(
            extract_absolute_file_paths_with(
                "file:///tmp/hello%00world.png",
                is_cross_platform_abs_path,
            ),
            None
        );
    }

    #[test]
    fn file_uri_clipboard_lines_resolve_existing_temp_files() {
        let dir = std::env::temp_dir().join(format!("pa-paste-test-uri-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f1 = dir.join("hello world.png");
        let f2 = dir.join("a b.txt");
        std::fs::write(&f1, b"png").unwrap();
        std::fs::write(&f2, b"txt").unwrap();

        let to_uri = |p: &Path, localhost: bool| -> String {
            let norm = p.to_string_lossy().replace('\\', "/").replace(' ', "%20");
            let slash_prefixed = if norm.starts_with('/') {
                norm
            } else {
                format!("/{}", norm)
            };
            if localhost {
                format!("file://localhost{}", slash_prefixed)
            } else {
                format!("file://{}", slash_prefixed)
            }
        };

        let uri1 = to_uri(&f1, false);
        let uri2 = to_uri(&f2, true);

        // Bare `file:///` and `file://localhost/` URI list with `#` comment.
        let uri_list = format!("# uri-list header\r\n{}\r\n{}\r\n", uri1, uri2);
        let item = ClipboardItem::new_string(uri_list);
        assert_eq!(
            classify_clipboard_entries(&item.entries),
            PasteClassification::TextFilePaths(vec![f1.clone(), f2.clone()])
        );

        // `x-special/gnome-copied-files` format (`copy\nfile://...`).
        let gnome_copied = format!("copy\n{}\n{}", uri1, uri2);
        assert_eq!(
            extract_absolute_file_paths(&gnome_copied),
            Some(vec![f1.clone(), f2.clone()])
        );

        // Plain OS path still works alongside `file://` URIs.
        let plain = format!("{}\n{}", f1.display(), f2.display());
        assert_eq!(
            extract_absolute_file_paths(&plain),
            Some(vec![f1.clone(), f2.clone()])
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn clipboard_priority_prefers_files_and_rich_text_over_rendered_bitmap() {
        let dir = std::env::temp_dir().join(format!("pa-paste-test-prio-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("sheet.xlsx");
        std::fs::write(&f, b"data").unwrap();

        let make_fake_img = || Image {
            format: ImageFormat::Png,
            bytes: vec![0x89, b'P', b'N', b'G', 1, 2, 3, 4],
            id: 7,
        };

        // 1. ExternalPaths + Image thumbnail + String -> FilePaths (never hijacked by thumbnail).
        let file_with_thumb = vec![
            ClipboardEntry::Image(make_fake_img()),
            ClipboardEntry::ExternalPaths(ExternalPaths(vec![f.clone()].into())),
            ClipboardEntry::String(ClipboardString::new("sheet.xlsx".into())),
        ];
        assert_eq!(
            classify_clipboard_entries(&file_with_thumb),
            PasteClassification::FilePaths(vec![f.clone()])
        );

        // 2. Existing text file path + Image -> TextFilePaths.
        let text_path_with_img = vec![
            ClipboardEntry::Image(make_fake_img()),
            ClipboardEntry::String(ClipboardString::new(f.display().to_string())),
        ];
        assert_eq!(
            classify_clipboard_entries(&text_path_with_img),
            PasteClassification::TextFilePaths(vec![f.clone()])
        );

        // 3. Excel/Word rich copy (non-empty plain text + rendered bitmap) -> PassThrough (paste text).
        let excel_copy = vec![
            ClipboardEntry::String(ClipboardString::new("A1\tB1\n10\t20".into())),
            ClipboardEntry::Image(make_fake_img()),
        ];
        assert_eq!(
            classify_clipboard_entries(&excel_copy),
            PasteClassification::PassThrough
        );

        // 4. Pure screenshot (Image only, or Image + whitespace-only String) -> Images.
        let pure_screenshot = vec![
            ClipboardEntry::String(ClipboardString::new("   \n".into())),
            ClipboardEntry::Image(make_fake_img()),
        ];
        match classify_clipboard_entries(&pure_screenshot) {
            PasteClassification::Images(imgs) => assert_eq!(imgs.len(), 1),
            other => panic!("expected Images for pure screenshot, got {:?}", other),
        }

        let _ = std::fs::remove_dir_all(&dir);
    }
}
