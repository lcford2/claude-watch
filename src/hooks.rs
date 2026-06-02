use std::fs;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, Receiver};
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result};
use serde_json::{json, Value};

/// Substring shared by every URL claude-watch installs (permission +
/// non-blocking events). Used by `is_hook_installed` (to skip prompting on
/// subsequent runs) and by the upgrade path inside `install_hook` (to
/// identify which entries are ours and replace them rather than duplicate).
/// Matching on the common prefix — rather than one specific URL — means a
/// future event-only install variant is still detected as ours.
pub const CLAUDE_WATCH_URL_MARKER: &str = "/hooks/";

/// A blocking permission request received from Claude Code via HTTP hook.
/// Contains the request context plus a one-shot channel for sending the
/// decision back to the HTTP handler that's blocking on the user.
pub struct ApprovalRequest {
    pub session_id: String,
    pub cwd: PathBuf,
    pub transcript_path: Option<PathBuf>,
    pub tool_name: String,
    pub tool_input: Value,
    /// Send the decision through this channel. The HTTP handler thread
    /// blocks on the receiving end. Dropping without sending causes the
    /// handler to respond with Ask (fall through to interactive prompt).
    pub respond: std::sync::mpsc::SyncSender<ApprovalDecision>,
}

#[derive(Debug, Clone)]
pub enum ApprovalDecision {
    Allow,
    Deny {
        reason: Option<String>,
    },
    /// Fall through to Claude Code's normal interactive permission dialog.
    Ask,
}

/// A non-blocking lifecycle / notification event from a Claude Code hook.
/// Unlike `ApprovalRequest`, the HTTP handler responds 200 immediately and
/// the event is fire-and-forget — the app folds it into per-session state
/// but the hook never blocks on the result.
#[derive(Debug, Clone)]
pub struct SessionEvent {
    pub cwd: PathBuf,
    pub session_id: Option<String>,
    pub transcript_path: Option<PathBuf>,
    pub kind: EventKind,
}

#[derive(Debug, Clone)]
pub enum EventKind {
    /// `SessionStart` — title is the user-visible name set in Claude Code,
    /// if any. The accompanying `transcript_path` is the authoritative file
    /// for stats parsing from now on.
    Started { title: Option<String> },
    /// `UserPromptSubmit` or `PreToolUse` — the user just submitted a prompt
    /// or Claude is about to run a tool. Either way Claude is now working;
    /// this is what flips a session out of NeedsInput the instant a turn
    /// begins, rather than waiting for the transcript poll to catch up.
    Active,
    /// `Stop` — Claude finished a turn and is now waiting for the user. This
    /// is the authoritative "needs input / your turn" signal.
    Stopped,
    /// `Notification` with `notification_type:"idle_prompt"` — Claude has
    /// been idle long enough to nudge the user.
    Idle,
    /// `Notification` with `notification_type:"permission_prompt"` — Claude
    /// is awaiting a permission decision. May accompany a blocking
    /// PermissionRequest (then it's actionable here) or stand alone when the
    /// decision was deferred to the interactive prompt (then the user must
    /// act in the session itself). Either way the session is waiting on a
    /// human, so it drives the WaitingApproval status plus an attention bell.
    NeedsAttention,
    /// `PreCompact` — context compaction is starting.
    CompactStart,
    /// `PostCompact` — context compaction finished.
    CompactEnd,
    /// `SessionEnd` — the session terminated; drop any cached facts.
    Ended,
}

/// Multiplexed payload coming off the hook server's single channel.
pub enum HookMessage {
    Approval(ApprovalRequest),
    Event(SessionEvent),
}

pub fn settings_path() -> PathBuf {
    let home = std::env::var("HOME").unwrap_or_default();
    PathBuf::from(home).join(".claude").join("settings.json")
}

pub fn is_hook_installed(path: &Path) -> Result<bool> {
    if !path.exists() {
        return Ok(false);
    }
    let content = fs::read_to_string(path)?;
    Ok(content.contains(CLAUDE_WATCH_URL_MARKER))
}

/// Every hook event claude-watch registers, with the URL path it targets
/// and how long Claude Code should wait before giving up on us. The
/// permission hook blocks on a human, so it gets the long timeout the user
/// already had; lifecycle events are fire-and-forget and only need long
/// enough to cover transient TUI hiccups.
const HOOK_ENTRIES: &[(&str, &str, u32)] = &[
    ("PermissionRequest", "/hooks/permission", 600),
    ("SessionStart", "/hooks/event", 30),
    ("SessionEnd", "/hooks/event", 30),
    ("UserPromptSubmit", "/hooks/event", 30),
    ("PreToolUse", "/hooks/event", 30),
    ("Stop", "/hooks/event", 30),
    ("Notification", "/hooks/event", 30),
    ("PreCompact", "/hooks/event", 30),
    ("PostCompact", "/hooks/event", 30),
];

/// Install (or upgrade) claude-watch's hook entries in `~/.claude/settings.json`.
///
/// Idempotent and additive: any pre-existing entry whose URL points at one of
/// our paths (`/hooks/...`) is wiped first, then the full current set is
/// inserted. This lets an older install (permission-only) be upgraded to the
/// current event-driven set just by re-running `--install-hook`. Unrelated
/// keys and other hook entries are left untouched.
pub fn install_hook(port: u16) -> Result<()> {
    let path = settings_path();

    let mut settings: Value = if path.exists() {
        let content = fs::read_to_string(&path)
            .with_context(|| format!("failed to read {}", path.display()))?;
        if content.trim().is_empty() {
            json!({})
        } else {
            serde_json::from_str(&content)
                .with_context(|| format!("failed to parse {}", path.display()))?
        }
    } else {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        json!({})
    };

    if !settings.is_object() {
        anyhow::bail!("{} is not a JSON object", path.display());
    }

    let hooks_root = settings
        .as_object_mut()
        .unwrap()
        .entry("hooks".to_string())
        .or_insert_with(|| json!({}));
    if !hooks_root.is_object() {
        anyhow::bail!("settings.hooks is not a JSON object");
    }
    let hooks_obj = hooks_root.as_object_mut().unwrap();

    // Wipe any pre-existing claude-watch entries from every event array. We
    // identify ours by the URL marker rather than the port so a re-install
    // with a different `--port` still cleans up the old entries.
    for (_event, entries) in hooks_obj.iter_mut() {
        let Some(arr) = entries.as_array_mut() else {
            continue;
        };
        arr.retain(|entry| !is_claude_watch_entry(entry));
    }

    // Insert a fresh entry for each event we care about.
    for (event_name, url_path, timeout) in HOOK_ENTRIES {
        let entry = json!({
            "matcher": "*",
            "hooks": [{
                "type": "http",
                "url": format!("http://localhost:{}{}", port, url_path),
                "timeout": timeout,
            }]
        });
        let arr = hooks_obj
            .entry((*event_name).to_string())
            .or_insert_with(|| json!([]));
        if !arr.is_array() {
            anyhow::bail!("settings.hooks.{event_name} is not an array");
        }
        arr.as_array_mut().unwrap().push(entry);
    }

    let serialized = serde_json::to_string_pretty(&settings)?;
    let tmp_path = path.with_extension("json.claude-watch.tmp");
    fs::write(&tmp_path, serialized)
        .with_context(|| format!("failed to write {}", tmp_path.display()))?;
    fs::rename(&tmp_path, &path)
        .with_context(|| format!("failed to replace {}", path.display()))?;

    Ok(())
}

/// True if a hooks-array entry was written by claude-watch (its inner
/// `hooks[].url` contains our path marker).
fn is_claude_watch_entry(entry: &Value) -> bool {
    let Some(inner) = entry.get("hooks").and_then(Value::as_array) else {
        return false;
    };
    inner.iter().any(|h| {
        h.get("url")
            .and_then(Value::as_str)
            .map(|u| u.contains(CLAUDE_WATCH_URL_MARKER))
            .unwrap_or(false)
    })
}

/// Default timeout for waiting on a user decision before falling through to
/// Claude Code's interactive permission prompt.
const DECISION_TIMEOUT: Duration = Duration::from_secs(300);

/// Start the HTTP server that receives Claude Code hooks. Returns a single
/// channel multiplexing blocking permission requests and fire-and-forget
/// lifecycle events.
pub fn start_hook_server(port: u16) -> Result<Receiver<HookMessage>> {
    let addr = format!("127.0.0.1:{port}");
    let server = tiny_http::Server::http(&addr)
        .map_err(|e| anyhow::anyhow!("failed to bind HTTP server on {addr}: {e}"))?;

    let (tx, rx) = channel::<HookMessage>();

    thread::spawn(move || {
        for mut request in server.incoming_requests() {
            if request.method() != &tiny_http::Method::Post {
                let _ = request
                    .respond(tiny_http::Response::from_string("not found").with_status_code(404));
                continue;
            }

            let path = request.url().to_string();

            let body = {
                let mut buf = String::new();
                if request.as_reader().read_to_string(&mut buf).is_err() {
                    let _ = request.respond(
                        tiny_http::Response::from_string("bad request").with_status_code(400),
                    );
                    continue;
                }
                buf
            };

            let Ok(val) = serde_json::from_str::<Value>(&body) else {
                let _ = request.respond(
                    tiny_http::Response::from_string("invalid json").with_status_code(400),
                );
                continue;
            };

            match path.as_str() {
                "/hooks/permission" => handle_permission(request, &val, &tx),
                "/hooks/event" => handle_event(request, &val, &tx),
                _ => {
                    let _ = request.respond(
                        tiny_http::Response::from_string("not found").with_status_code(404),
                    );
                }
            }
        }
    });

    Ok(rx)
}

/// Handle a blocking PermissionRequest hook: parse, hand to the app, then
/// block this HTTP handler until the user decides or we time out.
fn handle_permission(
    request: tiny_http::Request,
    val: &Value,
    tx: &std::sync::mpsc::Sender<HookMessage>,
) {
    let session_id = val
        .get("session_id")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let cwd_str = val
        .get("cwd")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    if session_id.is_empty() || cwd_str.is_empty() {
        let _ = request.respond(
            tiny_http::Response::from_string("missing session_id or cwd").with_status_code(400),
        );
        return;
    }
    let cwd = PathBuf::from(cwd_str);
    let transcript_path = val
        .get("transcript_path")
        .and_then(Value::as_str)
        .map(PathBuf::from);
    let tool_name = val
        .get("tool_name")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let tool_input = val.get("tool_input").cloned().unwrap_or(json!({}));

    let (decision_tx, decision_rx) = std::sync::mpsc::sync_channel::<ApprovalDecision>(1);

    let approval = ApprovalRequest {
        session_id,
        cwd,
        transcript_path,
        tool_name,
        tool_input,
        respond: decision_tx,
    };

    if tx.send(HookMessage::Approval(approval)).is_err() {
        // The main thread is gone — fall through to interactive.
        let _ = request.respond(
            tiny_http::Response::from_string(decision_to_response(&ApprovalDecision::Ask))
                .with_status_code(200),
        );
        return;
    }

    let decision = decision_rx
        .recv_timeout(DECISION_TIMEOUT)
        .unwrap_or(ApprovalDecision::Ask);

    let response_body = decision_to_response(&decision);
    let _ = request.respond(
        tiny_http::Response::from_string(&response_body).with_header(
            "Content-Type: application/json"
                .parse::<tiny_http::Header>()
                .unwrap(),
        ),
    );
}

/// Handle a non-blocking lifecycle / notification hook: parse, dispatch on
/// the channel, respond 200 immediately. Unknown / uninteresting events are
/// silently ignored (still 200) so changes in Claude Code's hook surface
/// don't break sessions.
fn handle_event(
    request: tiny_http::Request,
    val: &Value,
    tx: &std::sync::mpsc::Sender<HookMessage>,
) {
    if let Some(event) = parse_session_event(val) {
        let _ = tx.send(HookMessage::Event(event));
    }
    let _ = request.respond(tiny_http::Response::from_string("").with_status_code(200));
}

/// Pure parse: JSON payload → `SessionEvent`. Returns `None` when the
/// payload is missing required fields or describes an event claude-watch
/// doesn't act on (e.g. a `Notification` subtype we don't care about).
fn parse_session_event(val: &Value) -> Option<SessionEvent> {
    let cwd_str = val.get("cwd").and_then(Value::as_str)?;
    if cwd_str.is_empty() {
        return None;
    }
    let cwd = PathBuf::from(cwd_str);
    let session_id = val
        .get("session_id")
        .and_then(Value::as_str)
        .map(str::to_string);
    let transcript_path = val
        .get("transcript_path")
        .and_then(Value::as_str)
        .map(PathBuf::from);
    let event_name = val.get("hook_event_name").and_then(Value::as_str)?;

    let kind = match event_name {
        "SessionStart" => EventKind::Started {
            title: val
                .get("session_title")
                .and_then(Value::as_str)
                .map(str::to_string),
        },
        "SessionEnd" => EventKind::Ended,
        "UserPromptSubmit" | "PreToolUse" => EventKind::Active,
        "Stop" => EventKind::Stopped,
        "PreCompact" => EventKind::CompactStart,
        "PostCompact" => EventKind::CompactEnd,
        "Notification" => match val.get("notification_type").and_then(Value::as_str) {
            Some("idle_prompt") => EventKind::Idle,
            Some("permission_prompt") => EventKind::NeedsAttention,
            _ => return None,
        },
        _ => return None,
    };

    Some(SessionEvent {
        cwd,
        session_id,
        transcript_path,
        kind,
    })
}

/// Serialize an `ApprovalDecision` into the JSON response format Claude Code's
/// PermissionRequest hook expects.
fn decision_to_response(decision: &ApprovalDecision) -> String {
    let (behavior, reason) = match decision {
        ApprovalDecision::Allow => ("allow", None),
        ApprovalDecision::Deny { reason } => ("deny", reason.as_deref()),
        ApprovalDecision::Ask => ("ask", None),
    };

    let mut decision_obj = json!({ "behavior": behavior });
    if let Some(r) = reason {
        decision_obj
            .as_object_mut()
            .unwrap()
            .insert("reason".to_string(), Value::String(r.to_string()));
    }

    json!({
        "hookSpecificOutput": {
            "hookEventName": "PermissionRequest",
            "decision": decision_obj
        }
    })
    .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(raw: &str) -> Option<SessionEvent> {
        let v: Value = serde_json::from_str(raw).unwrap();
        parse_session_event(&v)
    }

    #[test]
    fn parses_session_start_with_title() {
        let evt = parse(
            r#"{"hook_event_name":"SessionStart","session_id":"abc","cwd":"/tmp/p","transcript_path":"/tmp/p.jsonl","session_title":"My Title","source":"startup"}"#,
        )
        .expect("SessionStart should parse");
        assert_eq!(evt.cwd, PathBuf::from("/tmp/p"));
        assert_eq!(evt.session_id.as_deref(), Some("abc"));
        assert_eq!(evt.transcript_path, Some(PathBuf::from("/tmp/p.jsonl")));
        match evt.kind {
            EventKind::Started { title } => assert_eq!(title.as_deref(), Some("My Title")),
            _ => panic!("expected Started"),
        }
    }

    #[test]
    fn parses_stop_and_session_end() {
        let stop = parse(
            r#"{"hook_event_name":"Stop","session_id":"abc","cwd":"/tmp/p","transcript_path":"/tmp/p.jsonl"}"#,
        )
        .unwrap();
        assert!(matches!(stop.kind, EventKind::Stopped));

        let end = parse(
            r#"{"hook_event_name":"SessionEnd","session_id":"abc","cwd":"/tmp/p","end_reason":"clear"}"#,
        )
        .unwrap();
        assert!(matches!(end.kind, EventKind::Ended));
    }

    #[test]
    fn notification_routes_by_subtype() {
        let idle = parse(
            r#"{"hook_event_name":"Notification","session_id":"abc","cwd":"/tmp/p","notification_type":"idle_prompt"}"#,
        )
        .unwrap();
        assert!(matches!(idle.kind, EventKind::Idle));

        let perm = parse(
            r#"{"hook_event_name":"Notification","session_id":"abc","cwd":"/tmp/p","notification_type":"permission_prompt"}"#,
        )
        .unwrap();
        assert!(matches!(perm.kind, EventKind::NeedsAttention));

        // Uninteresting subtype → not surfaced.
        assert!(parse(
            r#"{"hook_event_name":"Notification","session_id":"abc","cwd":"/tmp/p","notification_type":"auth_success"}"#,
        )
        .is_none());
    }

    #[test]
    fn parses_compaction_boundaries() {
        let pre = parse(
            r#"{"hook_event_name":"PreCompact","session_id":"abc","cwd":"/tmp/p","trigger":"manual"}"#,
        )
        .unwrap();
        assert!(matches!(pre.kind, EventKind::CompactStart));
        let post = parse(
            r#"{"hook_event_name":"PostCompact","session_id":"abc","cwd":"/tmp/p","trigger":"auto"}"#,
        )
        .unwrap();
        assert!(matches!(post.kind, EventKind::CompactEnd));
    }

    #[test]
    fn missing_cwd_is_rejected() {
        // No cwd → can't be joined to a tmux session, so drop the event.
        assert!(parse(r#"{"hook_event_name":"Stop","session_id":"abc"}"#).is_none());
    }

    #[test]
    fn unknown_event_name_is_ignored() {
        assert!(
            parse(r#"{"hook_event_name":"PostToolUse","session_id":"abc","cwd":"/tmp/p"}"#)
                .is_none()
        );
    }

    #[test]
    fn claude_watch_entry_detected_by_url_marker() {
        let ours = json!({
            "matcher": "*",
            "hooks": [{"type":"http","url":"http://localhost:19836/hooks/permission","timeout":600}]
        });
        let theirs = json!({
            "matcher": "Bash",
            "hooks": [{"type":"command","command":"echo hi"}]
        });
        assert!(is_claude_watch_entry(&ours));
        assert!(!is_claude_watch_entry(&theirs));
    }
}
