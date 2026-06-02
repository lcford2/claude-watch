use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use serde_json::Value;

use crate::session::{SessionStats, SessionStatus};

/// Return the context-window limit (in tokens) for a given model string.
///
/// Spec section 7.4 hardcodes 200k for every Claude 4 model. We extend the
/// table with one rule: any model tagged `[1m]` (e.g. `claude-opus-4-6[1m]`)
/// is the 1M-context variant and gets 1_000_000 instead.
///
/// Note: the `[1m]` suffix does NOT appear in JSONL transcript model
/// fields — Claude Code records just `claude-opus-4-6` regardless of
/// variant. The suffix only appears in `~/.claude.json` lastModelUsage
/// keys, so `parse_stats` combines both sources to arrive at the effective
/// model name before calling this function.
pub fn context_limit_for_model(model: &str) -> u64 {
    if model.contains("[1m]") {
        return 1_000_000;
    }
    if model.starts_with("claude-opus-4")
        || model.starts_with("claude-sonnet-4")
        || model.starts_with("claude-haiku-4")
    {
        return 200_000;
    }
    200_000
}

/// Scan `~/.claude.json` to decide whether the current session is running
/// the 1M-context variant of `transcript_model`. Returns `Some(<full model
/// name with [1m] suffix>)` if so, `None` otherwise.
///
/// Detection is layered because the transcript's own `model` field never
/// records the `[1m]` suffix, and a brand-new project's `lastModelUsage`
/// is often `null`. We try, in order of confidence:
///
/// 1. **This project's own `lastModelUsage`** — authoritative when present.
/// 2. **Global usage pattern across all projects** — if the user has ever
///    used `{model}[1m]` in any project AND has never used the plain
///    `{model}` variant anywhere, it's overwhelmingly likely this session
///    is also `[1m]`. This handles the common case where a user is
///    consistently on the 1M variant.
pub fn detect_1m_variant(cwd: &Path, transcript_model: &str) -> Option<String> {
    if transcript_model.is_empty() {
        return None;
    }
    let home = std::env::var("HOME").ok()?;
    let config_path = PathBuf::from(home).join(".claude.json");
    let content = fs::read_to_string(&config_path).ok()?;
    let value: Value = serde_json::from_str(&content).ok()?;

    let projects = value.pointer("/projects").and_then(Value::as_object)?;

    // Layer 1: this project's own lastModelUsage.
    let cwd_str = cwd.to_string_lossy();
    if let Some(usage) = projects
        .get(cwd_str.as_ref())
        .and_then(|p| p.get("lastModelUsage"))
        .and_then(Value::as_object)
    {
        if let Some(hit) = match_1m_in_usage(usage, transcript_model) {
            return Some(hit);
        }
    }

    // Layer 2: global pattern — if *every* project that has touched this
    // model has touched only the `[1m]` variant, treat it as the default.
    let mut seen_1m = false;
    let mut seen_plain = false;
    let plain = transcript_model;
    let one_m = format!("{transcript_model}[1m]");
    for (_path, pdata) in projects {
        let Some(usage) = pdata.get("lastModelUsage").and_then(Value::as_object) else {
            continue;
        };
        for key in usage.keys() {
            if key == &one_m {
                seen_1m = true;
            } else if key == plain {
                seen_plain = true;
            }
        }
    }
    if seen_1m && !seen_plain {
        return Some(one_m);
    }
    None
}

/// Look inside one project's `lastModelUsage` object for a `[1m]` variant
/// of `transcript_model`.
fn match_1m_in_usage(
    usage: &serde_json::Map<String, Value>,
    transcript_model: &str,
) -> Option<String> {
    let exact = format!("{transcript_model}[1m]");
    if usage.contains_key(&exact) {
        return Some(exact);
    }
    // Fuzzy: same base name with [1m] suffix (handles minor version drift).
    let base_prefix = transcript_model
        .split('-')
        .take(3)
        .collect::<Vec<_>>()
        .join("-");
    for key in usage.keys() {
        if key.starts_with(&base_prefix) && key.contains("[1m]") {
            return Some(key.clone());
        }
    }
    None
}

/// Claude Code stores per-project transcripts at
/// `~/.claude/projects/<slug>/*.jsonl`, where the slug is the absolute
/// working directory with every `/`, `_`, and `.` replaced by `-`.
///
/// Examples:
/// - `/home/lucas/projects/claude-watch` → `-home-lucas-projects-claude-watch`
/// - `/home/lucas/bmct/fastapi_labelme` → `-home-lucas-bmct-fastapi-labelme`
/// - `/home/lucas/.claude` → `-home-lucas--claude`
pub fn project_dir_for_cwd(cwd: &Path) -> Option<PathBuf> {
    let home = std::env::var("HOME").ok()?;
    let cwd_str: String = cwd
        .to_string_lossy()
        .chars()
        .map(|c| if matches!(c, '/' | '_' | '.') { '-' } else { c })
        .collect();
    Some(
        PathBuf::from(home)
            .join(".claude")
            .join("projects")
            .join(cwd_str),
    )
}

/// Return the most recently modified `.jsonl` transcript for the given cwd,
/// or None if no project directory / transcript exists.
pub fn latest_transcript(cwd: &Path) -> Option<PathBuf> {
    let dir = project_dir_for_cwd(cwd)?;
    let entries = fs::read_dir(&dir).ok()?;
    let mut newest: Option<(PathBuf, SystemTime)> = None;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
            continue;
        }
        let Ok(meta) = entry.metadata() else { continue };
        let Ok(mtime) = meta.modified() else { continue };
        match &newest {
            None => newest = Some((path, mtime)),
            Some((_, m)) if mtime > *m => newest = Some((path, mtime)),
            _ => {}
        }
    }
    newest.map(|(p, _)| p)
}

/// Parse the most recent transcript for `cwd` and derive per-session stats.
///
/// Convenience wrapper for the discovery path (no hook has told us where the
/// transcript lives yet). Once a hook arrives with the exact `transcript_path`,
/// callers should prefer [`parse_stats_at`] directly.
pub fn parse_stats(cwd: &Path) -> Option<SessionStats> {
    parse_stats_at(&latest_transcript(cwd)?, cwd)
}

/// Parse a specific transcript file and derive per-session stats. `cwd` is
/// only used to resolve the model's `[1m]` context-window variant via
/// `~/.claude.json`; the transcript itself is the source of everything else.
pub fn parse_stats_at(path: &Path, cwd: &Path) -> Option<SessionStats> {
    let start_time = fs::metadata(path).ok().and_then(|m| m.created().ok());
    let content = fs::read_to_string(path).ok()?;
    // "Latest" here means the most recent assistant message's usage dict —
    // each turn's usage reflects the full context window at that point, so
    // the newest one is the best proxy for "context currently consumed".
    let mut latest_total_input: u64 = 0;
    let mut latest_observed_max: u64 = 0;
    let mut cost_usd: f64 = 0.0;
    let mut tool_calls: u64 = 0;
    let mut model = String::new();
    // Fallback status-inference state: the fundamental question is "is Claude
    // expected to produce output right now?". Answer = YES when the last
    // assistant message didn't end cleanly (tool_use / still-streaming), or
    // when a user message appeared after the last assistant (new turn). This
    // only distinguishes Working from Idle; the richer states (NeedsInput,
    // WaitingApproval, Compacting) come from hook events, which know them
    // precisely. This path is the fallback for sessions we have no hook for.
    let mut last_assistant_stop: Option<String> = None;
    let mut last_assistant_had_tool_use = false;
    let mut user_after_last_assistant = false;

    for line in content.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            continue;
        };

        let entry_type = v.get("type").and_then(Value::as_str).map(str::to_string);

        // Assistant messages carry the model name and usage stats.
        if entry_type.as_deref() == Some("assistant") {
            if let Some(msg) = v.get("message") {
                if let Some(m) = msg.get("model").and_then(Value::as_str) {
                    model = m.to_string();
                }
                if let Some(usage) = msg.get("usage") {
                    // Real context usage = plain input + cache-creation +
                    // cache-read. Missing any of these under-counts.
                    let input = usage
                        .get("input_tokens")
                        .and_then(Value::as_u64)
                        .unwrap_or(0);
                    let cache_creation = usage
                        .get("cache_creation_input_tokens")
                        .and_then(Value::as_u64)
                        .unwrap_or(0);
                    let cache_read = usage
                        .get("cache_read_input_tokens")
                        .and_then(Value::as_u64)
                        .unwrap_or(0);
                    let total = input + cache_creation + cache_read;
                    latest_total_input = total;
                    if total > latest_observed_max {
                        latest_observed_max = total;
                    }
                }

                // Detect tool_use blocks inside assistant content.
                last_assistant_had_tool_use = false;
                if let Some(content_blocks) = msg.get("content").and_then(Value::as_array) {
                    for block in content_blocks {
                        if block.get("type").and_then(Value::as_str) == Some("tool_use") {
                            tool_calls += 1;
                            last_assistant_had_tool_use = true;
                        }
                    }
                }
                last_assistant_stop = msg
                    .get("stop_reason")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                // A new assistant message means Claude is responding, so
                // reset the "user spoke after Claude" flag.
                user_after_last_assistant = false;
            }
        }

        // User message (either real user input or a tool_result) appearing
        // after the last assistant message → Claude is working on it.
        if entry_type.as_deref() == Some("user") {
            user_after_last_assistant = true;
        }

        // Cost — some versions of Claude Code record it top-level.
        if let Some(c) = v.get("costUSD").and_then(Value::as_f64) {
            cost_usd += c;
        }

        // Legacy / top-level tool_use shape.
        if entry_type.as_deref() == Some("tool_use") {
            tool_calls += 1;
            last_assistant_had_tool_use = true;
        }
    }

    // Fallback status inference (Working vs Idle only). The core question:
    // "Is Claude expected to produce output right now?" Hook events supply
    // the precise state when present and take precedence over this.
    let status = if user_after_last_assistant {
        // A user entry after the last assistant → Claude is processing.
        SessionStatus::Working
    } else if last_assistant_had_tool_use {
        // Last assistant issued a tool call → tool executing.
        SessionStatus::Working
    } else if last_assistant_stop.as_deref() != Some("end_turn") && last_assistant_stop.is_some() {
        // stop_reason is something other than end_turn (e.g. tool_use,
        // max_tokens) → still going.
        SessionStatus::Working
    } else if last_assistant_stop.is_none() && latest_total_input > 0 {
        // stop_reason is null → streaming or thinking.
        SessionStatus::Working
    } else {
        SessionStatus::Idle
    };

    // Resolve the effective model, checking ~/.claude.json for a [1m]
    // variant that the transcript's model field doesn't distinguish.
    let effective_model = detect_1m_variant(cwd, &model).unwrap_or_else(|| model.clone());
    // Also: any session that actually exceeded 200k tokens must be a 1M
    // variant, even if we couldn't find it in lastModelUsage yet.
    let mut context_limit = context_limit_for_model(&effective_model);
    if latest_observed_max > 200_000 && context_limit <= 200_000 {
        context_limit = 1_000_000;
    }

    Some(SessionStats {
        input_tokens: latest_total_input,
        context_limit,
        cost_usd,
        tool_calls,
        status,
        model: effective_model,
        start_time,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn context_limit_detects_1m_suffix() {
        assert_eq!(context_limit_for_model("claude-opus-4-6[1m]"), 1_000_000);
        assert_eq!(context_limit_for_model("claude-sonnet-4-5[1m]"), 1_000_000);
    }

    #[test]
    fn context_limit_default_for_claude_4() {
        assert_eq!(context_limit_for_model("claude-opus-4-6"), 200_000);
        assert_eq!(context_limit_for_model("claude-sonnet-4-5"), 200_000);
        assert_eq!(context_limit_for_model("claude-haiku-4-5"), 200_000);
    }

    #[test]
    fn context_limit_fallback() {
        assert_eq!(context_limit_for_model("unknown-model"), 200_000);
        assert_eq!(context_limit_for_model(""), 200_000);
    }

    #[test]
    fn project_dir_encodes_cwd_as_dashes() {
        std::env::set_var("HOME", "/home/test");
        let p = project_dir_for_cwd(Path::new("/home/test/projects/foo")).unwrap();
        assert_eq!(
            p,
            PathBuf::from("/home/test/.claude/projects/-home-test-projects-foo")
        );
    }

    #[test]
    fn parse_stats_at_extracts_usage_and_status() {
        use std::fs;
        // Unique-enough tempfile to keep the test parallel-safe.
        let path = std::env::temp_dir().join(format!(
            "claude-watch-stats-test-{}-{}.jsonl",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        // A single end_turn assistant message → Idle. Token count =
        // input + cache_creation + cache_read = 100 + 50 + 200 = 350.
        // `test-model-stub` is deliberately not a real model so the
        // `[1m]` detector across `~/.claude.json` can't match anything.
        let body = "{\"type\":\"assistant\",\"sessionId\":\"abc-123\",\"message\":{\"model\":\"test-model-stub\",\"stop_reason\":\"end_turn\",\"usage\":{\"input_tokens\":100,\"cache_creation_input_tokens\":50,\"cache_read_input_tokens\":200},\"content\":[]}}\n";
        fs::write(&path, body).unwrap();

        let stats = parse_stats_at(&path, Path::new("/nonexistent-test-cwd"))
            .expect("parse_stats_at returned None");

        assert_eq!(stats.input_tokens, 350);
        assert_eq!(stats.model, "test-model-stub");
        assert_eq!(stats.context_limit, 200_000);
        assert_eq!(stats.status, SessionStatus::Idle);

        let _ = fs::remove_file(&path);
    }

    #[test]
    fn project_dir_replaces_underscores_and_dots() {
        std::env::set_var("HOME", "/home/test");
        // Underscore in the path component.
        let p = project_dir_for_cwd(Path::new("/home/test/bmct/fastapi_labelme")).unwrap();
        assert_eq!(
            p,
            PathBuf::from("/home/test/.claude/projects/-home-test-bmct-fastapi-labelme")
        );
        // Leading dot on a path component (hidden dir) becomes double dash.
        let p = project_dir_for_cwd(Path::new("/home/test/.claude")).unwrap();
        assert_eq!(
            p,
            PathBuf::from("/home/test/.claude/projects/-home-test--claude")
        );
    }
}
