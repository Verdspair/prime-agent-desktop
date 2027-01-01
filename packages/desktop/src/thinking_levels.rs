use serde_json::Value;

/// Canonical ordered list of all supported thinking levels across `packages/ai`,
/// `packages/coding-agent`, `packages/gui-host`, and `packages/desktop`.
pub const ALL_THINKING_LEVELS: [&str; 7] = [
    "off",
    "minimal",
    "low",
    "medium",
    "high",
    "xhigh",
    "max",
];

/// Conservative fallback displayed only when zero model capability metadata is
/// available from any source (e.g. pre-connect state or legacy daemon without
/// `availableThinkingLevels` / `reasoning`).
pub const LEGACY_FALLBACK_LEVELS: [&str; 5] = ["low", "medium", "high", "xhigh", "max"];

/// Return the canonical `&'static str` for a valid thinking level (case-insensitive).
pub fn canonical_thinking_level(level: &str) -> Option<&'static str> {
    let trimmed = level.trim();
    ALL_THINKING_LEVELS
        .iter()
        .copied()
        .find(|cand| cand.eq_ignore_ascii_case(trimmed))
}

/// Normalize a raw thinking level string (`"medium"`, etc.), rejecting empty strings and `"--"`.
pub fn normalize_thinking_level_str(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed == "--" {
        return None;
    }
    Some(
        canonical_thinking_level(trimmed)
            .map(str::to_string)
            .unwrap_or_else(|| trimmed.to_ascii_lowercase()),
    )
}

/// Extract a non-empty normalized thinking level from a JSON value (`"medium"`, etc.).
pub fn parse_thinking_level_value(v: Option<&Value>) -> Option<String> {
    normalize_thinking_level_str(v?.as_str()?)
}

/// Validate, deduplicate, and sort a slice of raw level names in canonical order.
pub fn normalize_thinking_levels(raw: &[String]) -> Vec<String> {
    let mut out = Vec::with_capacity(raw.len().min(ALL_THINKING_LEVELS.len()));
    for &canonical in &ALL_THINKING_LEVELS {
        if raw
            .iter()
            .any(|item| item.trim().eq_ignore_ascii_case(canonical))
        {
            out.push(canonical.to_string());
        }
    }
    out
}

/// Parse an `availableThinkingLevels` or `supportedThinkingLevels` JSON array.
pub fn parse_levels_array(v: Option<&Value>) -> Option<Vec<String>> {
    let arr = v?.as_array()?;
    let raw: Vec<String> = arr
        .iter()
        .filter_map(Value::as_str)
        .map(str::to_string)
        .collect();
    let normalized = normalize_thinking_levels(&raw);
    (!normalized.is_empty()).then_some(normalized)
}

/// Extract authoritative supported thinking levels from any daemon/RPC payload
/// (`SessionSummary`, `get_connection_state`, `session.stats`, `model.set`, `thinking.set`, etc.).
/// Prefers explicit `availableThinkingLevels`/`supportedThinkingLevels`, falling back to `model` metadata.
pub fn extract_available_levels_from_payload(payload: &Value) -> Option<Vec<String>> {
    parse_levels_array(
        payload
            .get("availableThinkingLevels")
            .or_else(|| payload.get("supportedThinkingLevels")),
    )
    .or_else(|| payload.get("model").and_then(compute_supported_levels_from_model_json))
}

/// Compute supported thinking levels from a daemon/catalog model JSON object.
///
/// Mirrors `packages/ai/src/models.ts::getSupportedThinkingLevels` 1:1:
/// 1. Explicit `supportedThinkingLevels` / `availableThinkingLevels` array wins.
/// 2. Else boolean `reasoning` (or `supportsReasoning` / `capabilities.reasoning`):
///    - `false` -> `["off"]`
///    - `true` -> filter `ALL_THINKING_LEVELS` with `thinkingLevelMap`
///      (`null` excludes; `"xhigh"` / `"max"` require an explicit non-null entry;
///      all other levels are included by default).
/// 3. Else `None` (unknown model metadata).
pub fn compute_supported_levels_from_model_json(model_obj: &Value) -> Option<Vec<String>> {
    let obj = model_obj.as_object()?;
    if let Some(explicit) = parse_levels_array(
        obj.get("supportedThinkingLevels")
            .or_else(|| obj.get("availableThinkingLevels")),
    ) {
        return Some(explicit);
    }

    let reasoning = obj
        .get("reasoning")
        .and_then(Value::as_bool)
        .or_else(|| obj.get("supportsReasoning").and_then(Value::as_bool))
        .or_else(|| obj.get("thinking").and_then(Value::as_bool))
        .or_else(|| {
            obj.get("capabilities")
                .and_then(|c| c.get("reasoning"))
                .and_then(Value::as_bool)
        })
        .or_else(|| {
            obj.get("capabilities")
                .and_then(|c| c.get("thinking"))
                .and_then(Value::as_bool)
        })?;

    if !reasoning {
        return Some(vec!["off".to_string()]);
    }

    let map = obj.get("thinkingLevelMap").and_then(Value::as_object);
    let levels: Vec<String> = ALL_THINKING_LEVELS
        .iter()
        .copied()
        .filter(|level| {
            let mapped = map.and_then(|m| m.get(*level));
            if matches!(mapped, Some(Value::Null)) {
                return false;
            }
            if *level == "xhigh" || *level == "max" {
                return mapped.is_some();
            }
            true
        })
        .map(str::to_string)
        .collect();

    if levels.is_empty() {
        Some(vec!["off".to_string()])
    } else {
        Some(levels)
    }
}

/// Whether the supported level set allows reasoning (not empty and not solely `["off"]`).
pub fn supports_thinking(levels: &[String]) -> bool {
    !levels.is_empty() && !(levels.len() == 1 && levels[0].eq_ignore_ascii_case("off"))
}

/// Whether a reasoning model supports exactly one fixed non-off level (e.g. `["high"]`).
pub fn is_fixed_single_level(levels: &[String]) -> bool {
    levels.len() == 1 && !levels[0].eq_ignore_ascii_case("off")
}

/// Clamp `requested` to the nearest supported level in `available`.
///
/// Mirrors `packages/ai/src/models.ts::clampThinkingLevel` 1:1:
/// exact match -> search upward in `ALL_THINKING_LEVELS` -> search downward -> first available or `"off"`.
pub fn clamp_thinking_level(requested: &str, available: &[String]) -> String {
    if let Some(exact) = available
        .iter()
        .find(|lvl| lvl.eq_ignore_ascii_case(requested.trim()))
    {
        return exact.clone();
    }
    let Some(req_idx) = ALL_THINKING_LEVELS
        .iter()
        .position(|lvl| lvl.eq_ignore_ascii_case(requested.trim()))
    else {
        return available
            .first()
            .cloned()
            .unwrap_or_else(|| "off".to_string());
    };

    for &candidate in &ALL_THINKING_LEVELS[req_idx..] {
        if let Some(found) = available.iter().find(|l| l.eq_ignore_ascii_case(candidate)) {
            return found.clone();
        }
    }
    for &candidate in ALL_THINKING_LEVELS[..req_idx].iter().rev() {
        if let Some(found) = available.iter().find(|l| l.eq_ignore_ascii_case(candidate)) {
            return found.clone();
        }
    }
    available
        .first()
        .cloned()
        .unwrap_or_else(|| "off".to_string())
}

/// Compute the next thinking level when cycling over `available`.
/// Returns `None` for non-reasoning models (`["off"]`) or single-level fixed models (`["high"]`).
pub fn next_cycled_level(current: &str, available: &[String]) -> Option<String> {
    if !supports_thinking(available) || available.len() <= 1 {
        return None;
    }
    if let Some(idx) = available
        .iter()
        .position(|lvl| lvl.eq_ignore_ascii_case(current.trim()))
    {
        return Some(available[(idx + 1) % available.len()].clone());
    }
    Some(clamp_thinking_level(current, available))
}

/// Legacy/disconnected fallback levels; preserves `current_level` if it is `"off"` or `"minimal"`.
pub fn fallback_levels_for(current_level: &str) -> Vec<String> {
    let mut raw: Vec<String> = LEGACY_FALLBACK_LEVELS
        .iter()
        .map(|s| (*s).to_string())
        .collect();
    if let Some(cur) = canonical_thinking_level(current_level) {
        if !raw.iter().any(|l| l == cur) {
            raw.push(cur.to_string());
        }
    }
    normalize_thinking_levels(&raw)
}

/// Resolve supported thinking levels using the 4-tier priority chain:
/// 1. Explicit session `available_thinking_levels` (from daemon state / summary / RPCs)
/// 2. Catalog capabilities (`models.list` `supportedThinkingLevels` / `reasoning` + `thinkingLevelMap`)
/// 3. Legacy fallback preserving `current_level`
///
/// Returns `(levels, is_authoritative)`.
pub fn resolve_levels(
    session_levels: Option<&[String]>,
    catalog_levels: Option<Vec<String>>,
    current_level: &str,
) -> (Vec<String>, bool) {
    if let Some(levels) = session_levels.filter(|l| !l.is_empty()) {
        return (levels.to_vec(), true);
    }
    if let Some(levels) = catalog_levels.filter(|l| !l.is_empty()) {
        return (levels, true);
    }
    (fallback_levels_for(current_level), false)
}

/// Compact pill label: abbreviate `"minimal"` -> `"min"` and `"medium"` -> `"med"`
/// when `compact` is true (`levels.len() >= 5`) to prevent toolbar overflow.
pub fn compact_label(level: &str, compact: bool) -> String {
    if compact {
        match level.to_ascii_lowercase().as_str() {
            "minimal" => return "min".to_string(),
            "medium" => return "med".to_string(),
            _ => {}
        }
    }
    level.to_string()
}

pub fn composer_tooltip(level: &str, fixed: bool) -> String {
    if fixed {
        format!(
            "Fixed thinking level: {} (only level supported by this model)",
            level
        )
    } else {
        format!("Thinking: {} (Shift+Tab to cycle)", level)
    }
}

pub fn unsupported_notice() -> &'static str {
    "Current model does not support thinking"
}

pub fn fixed_level_notice(level: &str) -> String {
    format!("Thinking level is fixed at {} for this model", level)
}

pub fn clamped_notice(effective: &str, requested: &str) -> String {
    format!(
        "Thinking level clamped to {} (model does not support {})",
        effective, requested
    )
}

pub fn model_switch_clamped_notice(effective: &str, model: &str) -> String {
    let compact_model = model
        .rsplit('/')
        .next()
        .filter(|s| !s.is_empty())
        .unwrap_or(model);
    if compact_model.is_empty() || compact_model == "..." {
        format!("Thinking level adjusted to {}", effective)
    } else {
        format!("Thinking level adjusted to {} for {}", effective, compact_model)
    }
}

/// Display mode shared by Composer thinking pill and Settings Session thinking controls.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ThinkingPillMode<'a> {
    /// Non-reasoning model (`["off"]`) or empty list: omit interactive selector.
    Hidden,
    /// Single fixed reasoning level (e.g. `["high"]`): show read-only badge.
    Fixed(&'a str),
    /// Two or more selectable levels (`compact` is true when `levels.len() >= 5`).
    Selectable {
        levels: &'a [String],
        compact: bool,
    },
}

pub fn pill_display_mode(levels: &[String]) -> ThinkingPillMode<'_> {
    if !supports_thinking(levels) {
        ThinkingPillMode::Hidden
    } else if is_fixed_single_level(levels) {
        ThinkingPillMode::Fixed(&levels[0])
    } else {
        ThinkingPillMode::Selectable {
            levels,
            compact: levels.len() >= 5,
        }
    }
}

/// Pure evaluation outcome for `/effort` and `/thinking` slash commands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EffortSlashOutcome {
    Set(String),
    Notice(String),
}

pub fn evaluate_effort_slash(
    raw_arg: &str,
    invalid_syntax: bool,
    current: &str,
    available: &[String],
    authoritative: bool,
) -> EffortSlashOutcome {
    if authoritative && !supports_thinking(available) {
        return EffortSlashOutcome::Notice(unsupported_notice().to_string());
    }
    let trimmed = raw_arg.trim();
    if trimmed.is_empty() {
        return EffortSlashOutcome::Notice(format!(
            "Current thinking level: {} (available: {})",
            current,
            available.join(", ")
        ));
    }
    if invalid_syntax {
        return EffortSlashOutcome::Notice(format!(
            "Invalid thinking level: {}. Available: {}",
            trimmed,
            available.join(", ")
        ));
    }
    let requested = trimmed.to_ascii_lowercase();
    if authoritative && !available.iter().any(|l| l.eq_ignore_ascii_case(&requested)) {
        return EffortSlashOutcome::Notice(format!(
            "Thinking level '{}' is not supported by this model. Available: {}",
            requested,
            available.join(", ")
        ));
    }
    EffortSlashOutcome::Set(requested)
}

/// Encode a session-scoped RPC tag (`"<prefix><sid>|<value>"`) so responses route to the exact
/// mutated session even if focus changed while the RPC was in flight.
pub fn format_scoped_rpc_tag(prefix: &str, sid: Option<&str>, value: &str) -> String {
    format!("{}{}|{}", prefix, sid.unwrap_or(""), value)
}

/// Parse a session-scoped RPC tag back into `(Option<sid>, value)`.
/// Also supports legacy `"<prefix><value>"` tags without a `|` separator.
pub fn parse_scoped_rpc_tag<'a>(tag: &'a str, prefix: &str) -> (Option<&'a str>, &'a str) {
    let rest = tag.strip_prefix(prefix).unwrap_or(tag);
    match rest.split_once('|') {
        Some((sid, val)) => ((!sid.is_empty()).then_some(sid), val),
        None => (None, rest),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn compute_supported_levels_matches_packages_ai_models() {
        // Non-reasoning model -> ["off"]
        assert_eq!(
            compute_supported_levels_from_model_json(&json!({
                "provider": "google-vertex",
                "id": "gemini-1.5-flash",
                "reasoning": false
            })),
            Some(vec!["off".into()])
        );

        // Default reasoning model without thinkingLevelMap -> off..=high (no xhigh/max)
        assert_eq!(
            compute_supported_levels_from_model_json(&json!({
                "provider": "anthropic",
                "id": "claude-sonnet-4-5",
                "reasoning": true
            })),
            Some(vec!["off".into(), "minimal".into(), "low".into(), "medium".into(), "high".into()])
        );

        // openai/gpt-5.2: minimal=null, max=null, xhigh="xhigh"
        assert_eq!(
            compute_supported_levels_from_model_json(&json!({
                "provider": "prime-inference",
                "id": "openai/gpt-5.2",
                "reasoning": true,
                "thinkingLevelMap": {
                    "minimal": null,
                    "low": "low",
                    "medium": "medium",
                    "high": "high",
                    "xhigh": "xhigh",
                    "max": null
                }
            })),
            Some(vec!["off".into(), "low".into(), "medium".into(), "high".into(), "xhigh".into()])
        );

        // x-ai/grok-4.20-multi-agent: ["low", "medium", "high", "xhigh"]
        assert_eq!(
            compute_supported_levels_from_model_json(&json!({
                "provider": "prime-inference",
                "id": "x-ai/grok-4.20-multi-agent",
                "reasoning": true,
                "thinkingLevelMap": {
                    "off": null,
                    "minimal": null,
                    "low": "low",
                    "medium": "medium",
                    "high": "high",
                    "xhigh": "xhigh",
                    "max": null
                }
            })),
            Some(vec!["low".into(), "medium".into(), "high".into(), "xhigh".into()])
        );

        // google/gemini-3.1-pro-preview: ["low", "medium", "high"]
        assert_eq!(
            compute_supported_levels_from_model_json(&json!({
                "provider": "prime-inference",
                "id": "google/gemini-3.1-pro-preview",
                "reasoning": true,
                "thinkingLevelMap": {
                    "off": null,
                    "minimal": null,
                    "low": "low",
                    "medium": "medium",
                    "high": "high",
                    "xhigh": null,
                    "max": null
                }
            })),
            Some(vec!["low".into(), "medium".into(), "high".into()])
        );

        // google/gemini-2.5-pro: single fixed level ["high"]
        assert_eq!(
            compute_supported_levels_from_model_json(&json!({
                "provider": "prime-inference",
                "id": "google/gemini-2.5-pro",
                "reasoning": true,
                "thinkingLevelMap": {
                    "off": null,
                    "minimal": null,
                    "low": null,
                    "medium": null,
                    "high": "high",
                    "xhigh": null,
                    "max": null
                }
            })),
            Some(vec!["high".into()])
        );

        // anthropic/claude-opus-4.7: off, low, medium, high, xhigh, max
        assert_eq!(
            compute_supported_levels_from_model_json(&json!({
                "provider": "prime-inference",
                "id": "anthropic/claude-opus-4.7",
                "reasoning": true,
                "thinkingLevelMap": {
                    "minimal": null,
                    "low": "low",
                    "medium": "medium",
                    "high": "high",
                    "xhigh": "xhigh",
                    "max": "max"
                }
            })),
            Some(vec!["off".into(), "low".into(), "medium".into(), "high".into(), "xhigh".into(), "max".into()])
        );

        // Explicit supportedThinkingLevels overrides and normalizes order/dups
        assert_eq!(
            compute_supported_levels_from_model_json(&json!({
                "id": "custom",
                "reasoning": false,
                "supportedThinkingLevels": ["xhigh", "low", "medium", "low", "invalid"]
            })),
            Some(vec!["low".into(), "medium".into(), "xhigh".into()])
        );

        // Unknown / bare model JSON without reasoning metadata -> None
        assert_eq!(
            compute_supported_levels_from_model_json(&json!({"id": "unknown"})),
            None
        );
        assert_eq!(
            compute_supported_levels_from_model_json(&json!("custom/unknown")),
            None
        );
    }

    #[test]
    fn clamp_thinking_level_searches_up_then_down() {
        let grok = vec!["low".into(), "medium".into(), "high".into(), "xhigh".into()];
        // Exact match
        assert_eq!(clamp_thinking_level("medium", &grok), "medium");
        // Below minimum -> upward search finds "low"
        assert_eq!(clamp_thinking_level("off", &grok), "low");
        assert_eq!(clamp_thinking_level("minimal", &grok), "low");
        // Above maximum -> upward finds nothing, downward finds "xhigh"
        assert_eq!(clamp_thinking_level("max", &grok), "xhigh");

        // Gap in middle: upward finds "high" before downward "low"
        let gapped = vec!["low".into(), "high".into()];
        assert_eq!(clamp_thinking_level("medium", &gapped), "high");

        // Non-reasoning model always clamps to "off"
        let off_only = vec!["off".into()];
        assert_eq!(clamp_thinking_level("max", &off_only), "off");
        assert_eq!(clamp_thinking_level("high", &off_only), "off");
    }

    #[test]
    fn cycling_and_predicates_handle_all_shapes() {
        let off_only = vec!["off".into()];
        assert!(!supports_thinking(&off_only));
        assert!(!is_fixed_single_level(&off_only));
        assert_eq!(next_cycled_level("off", &off_only), None);

        let fixed = vec!["high".into()];
        assert!(supports_thinking(&fixed));
        assert!(is_fixed_single_level(&fixed));
        assert_eq!(next_cycled_level("high", &fixed), None);

        let gpt52 = vec!["off".into(), "low".into(), "medium".into(), "high".into(), "xhigh".into()];
        assert!(supports_thinking(&gpt52));
        assert!(!is_fixed_single_level(&gpt52));
        assert_eq!(next_cycled_level("xhigh", &gpt52), Some("off".into()));
        assert_eq!(next_cycled_level("off", &gpt52), Some("low".into()));
        // Unknown/clamped current value cycles cleanly to clamped value
        assert_eq!(next_cycled_level("max", &gpt52), Some("xhigh".into()));
    }

    #[test]
    fn fallback_and_compact_labels_behave_cleanly() {
        assert_eq!(
            fallback_levels_for("high"),
            vec!["low", "medium", "high", "xhigh", "max"]
        );
        assert_eq!(
            fallback_levels_for("off"),
            vec!["off", "low", "medium", "high", "xhigh", "max"]
        );
        assert_eq!(
            fallback_levels_for("minimal"),
            vec!["minimal", "low", "medium", "high", "xhigh", "max"]
        );

        assert_eq!(compact_label("minimal", true), "min");
        assert_eq!(compact_label("medium", true), "med");
        assert_eq!(compact_label("xhigh", true), "xhigh");
        assert_eq!(compact_label("minimal", false), "minimal");
        assert_eq!(compact_label("medium", false), "medium");
    }

    #[test]
    fn pill_mode_slash_eval_and_scoped_tags_cover_all_cases() {
        let off = vec!["off".into()];
        let fixed = vec!["high".into()];
        let gpt52 = vec!["off".into(), "low".into(), "medium".into(), "high".into(), "xhigh".into()];

        assert_eq!(pill_display_mode(&off), ThinkingPillMode::Hidden);
        assert_eq!(pill_display_mode(&fixed), ThinkingPillMode::Fixed("high"));
        assert_eq!(
            pill_display_mode(&gpt52),
            ThinkingPillMode::Selectable { levels: &gpt52, compact: true }
        );

        assert_eq!(
            evaluate_effort_slash("high", false, "off", &off, true),
            EffortSlashOutcome::Notice(unsupported_notice().to_string())
        );
        assert_eq!(
            evaluate_effort_slash("", false, "medium", &gpt52, true),
            EffortSlashOutcome::Notice("Current thinking level: medium (available: off, low, medium, high, xhigh)".into())
        );
        assert_eq!(
            evaluate_effort_slash("max", false, "medium", &gpt52, true),
            EffortSlashOutcome::Notice("Thinking level 'max' is not supported by this model. Available: off, low, medium, high, xhigh".into())
        );
        assert_eq!(
            evaluate_effort_slash("medium", false, "high", &gpt52, true),
            EffortSlashOutcome::Set("medium".into())
        );

        let tag = format_scoped_rpc_tag("thinking.set:", Some("act-1"), "medium");
        assert_eq!(tag, "thinking.set:act-1|medium");
        assert_eq!(parse_scoped_rpc_tag(&tag, "thinking.set:"), (Some("act-1"), "medium"));
        assert_eq!(parse_scoped_rpc_tag("thinking.set:|low", "thinking.set:"), (None, "low"));
        assert_eq!(parse_scoped_rpc_tag("thinking.set:high", "thinking.set:"), (None, "high"));
    }
}
