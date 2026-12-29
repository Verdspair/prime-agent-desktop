use serde::{Deserialize, Serialize};
use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// Metric shown on the right side of each sidebar session row.
///
/// Named `ModelShort` (not `Model`) so it never collides with model data types.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum SidebarMetric {
    #[serde(rename = "context")]
    Context,
    #[serde(rename = "cost")]
    Cost,
    #[serde(rename = "age")]
    Age,
    #[serde(rename = "model")]
    ModelShort,
}

impl SidebarMetric {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Context => "Context %",
            Self::Cost => "Cost",
            Self::Age => "Age",
            Self::ModelShort => "Model",
        }
    }

    pub fn short_label(&self) -> &'static str {
        match self {
            Self::Context => "Ctx %",
            Self::Cost => "Cost",
            Self::Age => "Age",
            Self::ModelShort => "Model",
        }
    }

    pub fn icon(&self) -> &'static str {
        match self {
            Self::Context => "cpu",
            Self::Cost => "dollar",
            Self::Age => "clock",
            Self::ModelShort => "code",
        }
    }

    pub fn all() -> [SidebarMetric; 4] {
        [Self::Context, Self::Cost, Self::Age, Self::ModelShort]
    }

    pub fn next(self) -> Self {
        match self {
            Self::Context => Self::Cost,
            Self::Cost => Self::Age,
            Self::Age => Self::ModelShort,
            Self::ModelShort => Self::Context,
        }
    }

    pub fn description(&self) -> &'static str {
        match self {
            Self::Context => "Show context usage percentage (34% or --%)",
            Self::Cost => "Show session cost in USD (for example $0.12)",
            Self::Age => "Show session age or last activity (for example 2h or 3d)",
            Self::ModelShort => "Show shortened model name",
        }
    }
}

/// Format a cost value as `$0.12` (no trailing unit noise).
pub fn format_cost_label(cost: Option<f64>) -> String {
    match cost.filter(|v| v.is_finite() && *v >= 0.0) {
        Some(c) if c > 0.0 && c < 0.01 => format!("${:.3}", c),
        Some(c) => format!("${:.2}", c),
        None => "--".to_string(),
    }
}

/// Format an age in seconds like TUI `/agents`: `45s`, `12m`, `2h`, `3d`.
pub fn format_age_secs(secs: u64) -> String {
    if secs < 60 {
        format!("{}s", secs)
    } else if secs < 3600 {
        format!("{}m", secs / 60)
    } else if secs < 86_400 {
        format!("{}h", secs / 3600)
    } else {
        format!("{}d", secs / 86_400)
    }
}

/// Compact model name for narrow sidebars: strip `provider/` prefix and trailing date noise if long.
pub fn model_short_label(model: &str) -> String {
    let trimmed = model.trim();
    if trimmed.is_empty() || trimmed == "..." {
        return "--".to_string();
    }
    let bare = trimmed.rsplit('/').next().unwrap_or(trimmed).trim();
    if bare.is_empty() {
        return "--".to_string();
    }
    if bare.chars().count() <= 16 {
        bare.to_string()
    } else {
        bare.chars().take(15).collect::<String>() + "..."
    }
}

pub fn now_epoch_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis().min(i64::MAX as u128) as i64)
        .unwrap_or(0)
}

/// Parse ISO-8601 timestamps (`2026-12-27T14:30:13.124Z` or with `+00:00` offset) into epoch ms.
/// Pure civil-calendar conversion (Howard Hinnant algorithm), no chrono dependency required.
pub fn parse_iso_timestamp_ms(value: &str) -> Option<i64> {
    let s = value.trim();
    if s.len() < 19 {
        return None;
    }
    let year: i64 = s.get(0..4)?.parse().ok()?;
    let month: i64 = s.get(5..7)?.parse().ok()?;
    let day: i64 = s.get(8..10)?.parse().ok()?;
    let hour: i64 = s.get(11..13)?.parse().ok()?;
    let minute: i64 = s.get(14..16)?.parse().ok()?;
    let second: i64 = s.get(17..19)?.parse().ok()?;
    if !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || !(0..=23).contains(&hour)
        || !(0..=59).contains(&minute)
        || !(0..=60).contains(&second)
    {
        return None;
    }
    let y_adj = if month <= 2 { year - 1 } else { year };
    let era = if y_adj >= 0 { y_adj } else { y_adj - 399 } / 400;
    let yoe = y_adj - era * 400;
    let mp = month + if month > 2 { -3 } else { 9 };
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days_since_epoch = era.checked_mul(146_097)?.checked_add(doe)?.checked_sub(719_468)?;
    let total_secs = days_since_epoch
        .checked_mul(86_400)?
        .checked_add(hour * 3600 + minute * 60 + second)?;
    let mut epoch_ms = total_secs.checked_mul(1000)?;

    let rest = s.get(19..)?;
    if let Some(frac) = rest.strip_prefix('.') {
        let digits: String = frac.chars().take_while(|c| c.is_ascii_digit()).take(3).collect();
        if !digits.is_empty() {
            let mut ms: i64 = digits.parse().ok()?;
            for _ in digits.len()..3 {
                ms *= 10;
            }
            epoch_ms = epoch_ms.checked_add(ms)?;
        }
    }
    // Apply timezone offset if present (+HH:MM or -HH:MM); `Z` is already UTC.
    let tz_idx = rest.find(['+', '-']);
    if let Some(idx) = tz_idx {
        let sign = if rest.get(idx..idx + 1) == Some("+") { 1 } else { -1 };
        let tz = rest.get(idx + 1..).unwrap_or("");
        let tz_digits: String = tz.chars().filter(|c| c.is_ascii_digit()).take(4).collect();
        if tz_digits.len() == 4 {
            if let (Some(h_str), Some(m_str)) = (tz_digits.get(0..2), tz_digits.get(2..4)) {
                if let (Ok(th), Ok(tm)) = (h_str.parse::<i64>(), m_str.parse::<i64>()) {
                    if th <= 23 && tm <= 59 {
                        epoch_ms = epoch_ms.checked_sub(sign * (th * 60 + tm) * 60_000)?;
                    }
                }
            }
        }
    }
    Some(epoch_ms)
}

pub fn age_label_from_timestamps(created_ms: Option<i64>, modified_ms: Option<i64>, active: bool, now_ms: i64) -> String {
    // Mirror TUI formatSessionDuration: active sessions prefer created, inactive prefer modified.
    let chosen = if active {
        created_ms.or(modified_ms)
    } else {
        modified_ms.or(created_ms)
    };
    match chosen {
        Some(ts) => {
            let diff_ms = now_ms.saturating_sub(ts).max(0);
            format_age_secs((diff_ms / 1000) as u64)
        }
        None => "--".to_string(),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct PrefsFile {
    metric: SidebarMetric,
}

fn prefs_path() -> PathBuf {
    let rel = PathBuf::from("assets/sidebar_prefs.json");
    if rel.exists() || PathBuf::from("assets").is_dir() {
        return rel;
    }
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("assets/sidebar_prefs.json")
}

fn load_metric() -> SidebarMetric {
    load_metric_from_path(&prefs_path()).unwrap_or(SidebarMetric::Context)
}

thread_local! {
    static METRIC: RefCell<SidebarMetric> = RefCell::new(load_metric());
}

pub fn metric() -> SidebarMetric {
    METRIC.with(|m| *m.borrow())
}

pub fn set_metric(m: SidebarMetric) {
    METRIC.with(|cur| {
        *cur.borrow_mut() = m;
    });
    let _ = save_metric_to_path(m, &prefs_path());
}

pub(crate) fn save_metric_to_path(m: SidebarMetric, path: &Path) -> std::io::Result<()> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)?;
    }
    let body = serde_json::to_string(&PrefsFile { metric: m })
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let fname = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("sidebar_prefs.json");
    let tmp = path.with_file_name(format!(".{}.{}.{}.tmp", fname, std::process::id(), seq));
    if std::fs::write(&tmp, &body).is_ok() && std::fs::rename(&tmp, path).is_ok() {
        return Ok(());
    }
    let _ = std::fs::remove_file(&tmp);
    std::fs::write(path, body)
}

pub(crate) fn load_metric_from_path(path: &Path) -> Option<SidebarMetric> {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str::<PrefsFile>(s.trim_start_matches('\u{feff}')).ok())
        .map(|p| p.metric)
}

pub fn cycle_metric() -> SidebarMetric {
    let next = metric().next();
    set_metric(next);
    next
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn metric_roundtrip_persists_exact_json_keys() {
        let dir = std::env::temp_dir().join(format!("pa-sb-prefs-{}", std::process::id()));
        let path = dir.join("sidebar_prefs.json");
        assert_eq!(load_metric_from_path(&path), None);
        let expected = [
            (SidebarMetric::Context, "{\"metric\":\"context\"}"),
            (SidebarMetric::Cost, "{\"metric\":\"cost\"}"),
            (SidebarMetric::Age, "{\"metric\":\"age\"}"),
            (SidebarMetric::ModelShort, "{\"metric\":\"model\"}"),
        ];
        for (m, raw_expected) in expected {
            save_metric_to_path(m, &path).unwrap();
            let raw = std::fs::read_to_string(&path).unwrap();
            assert_eq!(raw, raw_expected);
            assert_eq!(load_metric_from_path(&path), Some(m));
            assert_eq!(m.next().next().next().next(), m);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn metric_labels_and_icons_use_existing_assets() {
        assert_eq!(SidebarMetric::Context.short_label(), "Ctx %");
        assert_eq!(SidebarMetric::ModelShort.label(), "Model");
        for m in SidebarMetric::all() {
            assert!(!m.icon().is_empty());
        }
    }

    #[test]
    fn cost_age_and_model_formatters_match_tui_style() {
        assert_eq!(format_cost_label(Some(0.1234)), "$0.12");
        assert_eq!(format_cost_label(Some(0.0)), "$0.00");
        assert_eq!(format_cost_label(None), "--");
        assert_eq!(format_age_secs(42), "42s");
        assert_eq!(format_age_secs(120), "2m");
        assert_eq!(format_age_secs(7200), "2h");
        assert_eq!(format_age_secs(3 * 86_400), "3d");
        assert_eq!(model_short_label("anthropic/claude-sonnet-4"), "claude-sonnet-4");
        assert_eq!(model_short_label("openai/gpt-4.1"), "gpt-4.1");
        assert_eq!(model_short_label(""), "--");
    }

    #[test]
    fn iso_timestamp_and_age_labels_parse_correctly() {
        let t0 = parse_iso_timestamp_ms("2026-01-01T00:00:00Z").unwrap();
        let t1 = parse_iso_timestamp_ms("2026-01-01T02:00:00+00:00").unwrap();
        assert_eq!(t1 - t0, 7_200_000);
        assert_eq!(age_label_from_timestamps(Some(t0), None, true, t0 + 7_200_000), "2h");
        assert_eq!(age_label_from_timestamps(Some(t0), Some(t0 + 86_400_000), false, t0 + 4 * 86_400_000), "3d");
        assert_eq!(age_label_from_timestamps(None, None, false, t0), "--");
    }

    #[test]
    fn utf8_and_corrupt_prefs_edge_cases_never_panic() {
        assert_eq!(model_short_label("provider/中文模型名称"), "中文模型名称");
        assert_eq!(model_short_label("provider/"), "--");
        assert!(parse_iso_timestamp_ms("2026-12-27T14:30:13+中文").is_some());
        assert_eq!(parse_iso_timestamp_ms("2026-12-27T-1:30:13Z"), None);
        assert_eq!(age_label_from_timestamps(Some(i64::MIN), None, true, i64::MAX), "106751991167d");

        let dir = std::env::temp_dir().join(format!("pa-sb-corrupt-{}", std::process::id()));
        let path = dir.join("sidebar_prefs.json");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(&path, "{corrupt json").unwrap();
        assert_eq!(load_metric_from_path(&path), None);
        std::fs::write(&path, "\u{feff}{\"metric\":\"cost\"}").unwrap();
        assert_eq!(load_metric_from_path(&path), Some(SidebarMetric::Cost));
        save_metric_to_path(SidebarMetric::Age, &path).unwrap();
        assert_eq!(load_metric_from_path(&path), Some(SidebarMetric::Age));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
