use std::path::PathBuf;
use std::time::SystemTime;

/// High-level state of a Claude Code session.
///
/// Authoritatively driven by Claude Code hook events (see [`crate::hooks`]),
/// which fire at the exact moment a session changes state. Transcript
/// inference ([`crate::stats::parse_stats_at`]) is only a fallback for
/// sessions claude-watch hasn't yet received a hook for (e.g. ones already
/// running when it started). The hook-driven status therefore takes
/// precedence whenever it's present.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionStatus {
    /// Claude is actively producing output or running a tool.
    Working,
    /// Claude finished its turn and is waiting for the user to respond —
    /// "your turn". Driven by the `Stop` hook.
    NeedsInput,
    /// An actionable tool-permission decision is pending. Driven by the
    /// blocking `PermissionRequest` hook (Y/N actionable) and by a
    /// `Notification` `permission_prompt` (attention only).
    WaitingApproval,
    /// Context compaction is in progress (`PreCompact`..`PostCompact`).
    Compacting,
    /// Nothing is happening: Claude has been waiting a while (the
    /// `idle_prompt` notification) or we have no signal at all.
    Idle,
}

/// Metrics derived from a session's JSONL transcript file.
#[derive(Debug, Clone)]
pub struct SessionStats {
    /// Input tokens used in the most recent assistant turn — a proxy for
    /// current context-window consumption. We deliberately do not sum
    /// input_tokens across turns because each turn already includes the
    /// full prior context, so summing would wildly over-count.
    pub input_tokens: u64,
    pub context_limit: u64,
    pub cost_usd: f64,
    pub tool_calls: u64,
    pub status: SessionStatus,
    pub model: String,
    pub start_time: Option<SystemTime>,
}

/// A Claude Code session discovered in tmux.
#[derive(Debug, Clone)]
pub struct Session {
    pub pane_id: String,
    pub cwd: PathBuf,
    pub name: String,
    pub status: SessionStatus,
    pub approval: bool,
    pub stats: Option<SessionStats>,
}

/// Facts about a session learned from Claude Code hook events, keyed by the
/// session's working directory in `App`. Hooks carry data the transcript
/// either lacks (a user-set title) or reports less reliably (the exact
/// transcript path, the moment a turn ends), so these facts take precedence
/// over transcript inference when present.
#[derive(Debug, Clone, Default)]
pub struct SessionFacts {
    pub session_id: Option<String>,
    /// Exact transcript path from the hook payload — authoritative, so we
    /// don't have to reconstruct the path and guess the newest `.jsonl`.
    pub transcript_path: Option<PathBuf>,
    /// User-set session title from `SessionStart`; overrides the cwd-derived
    /// display name.
    pub title: Option<String>,
    /// Status asserted by the most recent lifecycle/notification hook.
    /// `None` defers to transcript inference.
    pub status_override: Option<SessionStatus>,
    /// Transcript mtime captured when a *gated* override (e.g. Idle) was set.
    /// If the transcript later advances past this, the override is stale and
    /// dropped. `None` marks a *sticky* override (e.g. Compacting) that only
    /// an explicit event clears.
    pub override_anchor: Option<SystemTime>,
}
