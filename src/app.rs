use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use tui_textarea::TextArea;

use crate::hooks::{ApprovalDecision, ApprovalRequest, EventKind, SessionEvent};
use crate::session::{Session, SessionFacts, SessionStatus};
use crate::stats::{parse_stats, parse_stats_at};
use crate::tmux;

const STATUS_MESSAGE_TTL: Duration = Duration::from_secs(2);

/// Upper bound on the preview refresh interval while in interact mode. Fast
/// enough that Claude's streamed output feels live without waiting on the
/// configured monitoring-rate tick; a faster `--preview-refresh` wins.
const INTERACT_PREVIEW_RATE: Duration = Duration::from_millis(100);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputMode {
    Normal,
    Compose,
    Filter,
    /// Keystrokes are forwarded live to the selected pane (Tab to enter,
    /// Ctrl-o to leave). The preview mirrors the pane at a faster rate.
    Interact,
    /// A modal help overlay is shown over the normal view. `?`/`Esc`/`q`
    /// dismiss it; the underlying view keeps ticking.
    Help,
}

/// All in-memory state for the TUI. Single-threaded; mutated by the main
/// event loop in response to key events, tick expirations, and hook events.
pub struct App {
    pub sessions: Vec<Session>,
    pub selected: usize,
    /// Lines scrolled up from the bottom of the pane capture. Zero means
    /// "show the most recent output"; positive values step back into history.
    pub preview_scroll: u16,
    pub preview_bytes: Vec<u8>,
    pub last_session_refresh: Instant,
    pub last_preview_refresh: Instant,
    pub session_refresh_rate: Duration,
    pub preview_refresh_rate: Duration,
    pub running: bool,
    pub mode: InputMode,
    /// The textarea widget for compose mode. `Some` while composing.
    pub textarea: Option<TextArea<'static>>,
    /// Name of the session the compose bar is targeting (for the header).
    pub compose_target: String,
    /// Transient status message shown in the footer (e.g. "approved repo-alpha").
    /// Auto-expires after STATUS_MESSAGE_TTL.
    pub status_message: Option<(String, Instant)>,
    /// Pending permission requests keyed by the session's working
    /// directory — the same key tmux and every hook payload agree on, so
    /// approvals route to their row even if `parse_stats` failed to
    /// produce a `session_id`. Each entry holds the HTTP response channel;
    /// on a decision we send through it and remove the entry.
    pending_requests: HashMap<PathBuf, ApprovalRequest>,
    /// When set, the compose bar is writing a deny reason for the
    /// session at this cwd. On submit, sends Deny instead of tmux send-keys.
    compose_deny_session: Option<PathBuf>,
    /// The pane being driven in interact mode, pinned by `pane_id` at the
    /// moment interact mode is entered. Forwarding to a pinned id (rather
    /// than whatever is currently selected) guarantees keystrokes can't
    /// route to a different session if the list reshuffles. `None` outside
    /// interact mode.
    interact_pane: Option<String>,
    /// Last-seen pane-content hash per session cwd, used to detect when
    /// the user has acted on an approval prompt.
    last_preview_hash: HashMap<PathBuf, u64>,
    /// Active filter string for the session list. Empty = show all.
    pub filter: String,
    /// Indices into `self.sessions` for sessions matching the current filter.
    /// When `filter` is empty, contains `0..sessions.len()`.
    visible_indices: Vec<usize>,
    /// Facts learned from Claude Code lifecycle/notification hooks, keyed
    /// by the session's working directory. Source of authoritative status,
    /// titles, and exact transcript paths — taking precedence over
    /// transcript inference when present.
    session_facts: HashMap<PathBuf, SessionFacts>,
}

impl App {
    pub fn new(session_refresh_rate: Duration, preview_refresh_rate: Duration) -> Self {
        Self {
            sessions: Vec::new(),
            selected: 0,
            preview_scroll: 0,
            preview_bytes: Vec::new(),
            // Subtract the interval so the first tick fires immediately.
            last_session_refresh: Instant::now()
                .checked_sub(session_refresh_rate)
                .unwrap_or_else(Instant::now),
            last_preview_refresh: Instant::now()
                .checked_sub(preview_refresh_rate)
                .unwrap_or_else(Instant::now),
            session_refresh_rate,
            preview_refresh_rate,
            running: true,
            mode: InputMode::Normal,
            textarea: None,
            compose_target: String::new(),
            status_message: None,
            pending_requests: HashMap::new(),
            compose_deny_session: None,
            interact_pane: None,
            last_preview_hash: HashMap::new(),
            filter: String::new(),
            visible_indices: Vec::new(),
            session_facts: HashMap::new(),
        }
    }

    pub fn next(&mut self) {
        if self.visible_indices.is_empty() {
            return;
        }
        self.selected = (self.selected + 1) % self.visible_indices.len();
        self.preview_scroll = 0;
        self.refresh_preview();
    }

    pub fn prev(&mut self) {
        if self.visible_indices.is_empty() {
            return;
        }
        self.selected = if self.selected == 0 {
            self.visible_indices.len() - 1
        } else {
            self.selected - 1
        };
        self.preview_scroll = 0;
        self.refresh_preview();
    }

    pub fn first(&mut self) {
        self.selected = 0;
        self.preview_scroll = 0;
        self.refresh_preview();
    }

    pub fn last(&mut self) {
        if self.visible_indices.is_empty() {
            return;
        }
        self.selected = self.visible_indices.len() - 1;
        self.preview_scroll = 0;
        self.refresh_preview();
    }

    pub fn scroll_preview_up(&mut self) {
        self.preview_scroll = self.preview_scroll.saturating_add(5);
    }

    pub fn scroll_preview_down(&mut self) {
        self.preview_scroll = self.preview_scroll.saturating_sub(5);
    }

    /// Map the visible selection index to the real index in `self.sessions`.
    fn real_index(&self) -> Option<usize> {
        self.visible_indices.get(self.selected).copied()
    }

    /// Sessions matching the current filter, in display order.
    pub fn visible_sessions(&self) -> Vec<&Session> {
        self.visible_indices
            .iter()
            .filter_map(|&i| self.sessions.get(i))
            .collect()
    }

    pub fn selected_session(&self) -> Option<&Session> {
        self.sessions.get(self.real_index()?)
    }

    /// Return the pending approval request for the selected session,
    /// if one exists. Used by the UI to show what tool is requesting
    /// permission.
    pub fn selected_pending_request(&self) -> Option<&ApprovalRequest> {
        let session = self.selected_session()?;
        self.pending_requests.get(&session.cwd)
    }

    pub fn attach(&self) {
        if let Some(s) = self.selected_session() {
            tmux::attach_pane(&s.pane_id);
        }
    }

    /// Enter compose mode: open the text-input bar, targeting the
    /// currently selected session. No-op if no session is selected.
    pub fn enter_compose(&mut self) {
        let Some(session) = self.selected_session() else {
            return;
        };
        self.compose_target = session.name.clone();
        let mut ta = TextArea::default();
        ta.set_cursor_line_style(ratatui::style::Style::default());
        self.textarea = Some(ta);
        self.mode = InputMode::Compose;
    }

    /// Discard the compose bar and return to normal mode.
    pub fn cancel_compose(&mut self) {
        self.textarea = None;
        self.compose_target.clear();
        self.compose_deny_session = None;
        self.mode = InputMode::Normal;
    }

    /// Insert a literal newline into the compose textarea (Alt+Enter).
    pub fn insert_newline(&mut self) {
        if let Some(ta) = &mut self.textarea {
            ta.input(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        }
    }

    /// Forward a raw key event to the compose textarea for normal editing.
    pub fn forward_key(&mut self, key: KeyEvent) {
        if let Some(ta) = &mut self.textarea {
            ta.input(key);
        }
    }

    /// Send the composed text. If we're in deny-with-reason mode, sends
    /// a Deny decision through the HTTP response channel. Otherwise falls
    /// back to `tmux send-keys` for general-purpose text input.
    pub fn submit_compose(&mut self) {
        let text = self
            .textarea
            .take()
            .map(|ta| ta.into_lines().join(" "))
            .unwrap_or_default();
        let text = text.trim().to_string();

        if let Some(cwd) = self.compose_deny_session.take() {
            // Deny-with-reason flow: respond through the HTTP channel.
            let reason = if text.is_empty() { None } else { Some(text) };
            if let Some(req) = self.pending_requests.remove(&cwd) {
                let _ = req.respond.send(ApprovalDecision::Deny { reason });
            }
            // Clear the approval indicator on the session.
            for s in &mut self.sessions {
                if s.cwd == cwd {
                    s.approval = false;
                    s.status = SessionStatus::Working;
                }
            }
        } else if !text.is_empty() {
            // Normal compose: send text via tmux send-keys.
            if let Some(session) = self.selected_session() {
                tmux::send_keys(&session.pane_id, &text);
            }
        }

        self.compose_target.clear();
        self.mode = InputMode::Normal;
    }

    /// Enter interact mode: pin the selected pane as the forwarding target
    /// and show the live mirror at the bottom. No-op if no session is
    /// selected.
    pub fn enter_interact(&mut self) {
        let Some(session) = self.selected_session() else {
            return;
        };
        self.interact_pane = Some(session.pane_id.clone());
        self.preview_scroll = 0;
        self.mode = InputMode::Interact;
    }

    /// Leave interact mode and return to normal monitoring.
    pub fn exit_interact(&mut self) {
        self.interact_pane = None;
        self.mode = InputMode::Normal;
    }

    /// Forward a single key press to the pinned interact pane, then capture
    /// immediately so the keystroke (and any echo) shows up without waiting
    /// for the next tick.
    ///
    /// Note: the eager capture runs through [`Self::capture_and_detect_change`],
    /// so if the target had a pending approval, typing into it counts as
    /// acting on the prompt and clears that approval — by design, since the
    /// user has taken manual control of the session.
    pub fn forward_interact_key(&mut self, key: KeyEvent) {
        let Some(pane_id) = self.interact_pane.clone() else {
            return;
        };
        tmux::send_key(&pane_id, &key);
        self.capture_and_detect_change();
    }

    /// Preview refresh interval for the current mode — faster while
    /// interacting so streamed output feels live. Honors a user-configured
    /// `--preview-refresh` that is already faster than the interact rate.
    pub fn effective_preview_rate(&self) -> Duration {
        match self.mode {
            InputMode::Interact => self.preview_refresh_rate.min(INTERACT_PREVIEW_RATE),
            _ => self.preview_refresh_rate,
        }
    }

    /// Show the modal help overlay.
    pub fn enter_help(&mut self) {
        self.mode = InputMode::Help;
    }

    /// Dismiss the help overlay and return to normal monitoring.
    pub fn exit_help(&mut self) {
        self.mode = InputMode::Normal;
    }

    /// Number of sessions awaiting a permission decision — surfaced with a ⚡
    /// badge in the session-list title so a prompt isn't missed in a long
    /// list. Keyed on the `WaitingApproval` status, not the `approval` flag,
    /// so a `permission_prompt` notification with no blocking request (the
    /// `approval` flag stays false, since there's no Y/N to action here) is
    /// still counted — it's a decision waiting on a human either way.
    pub fn attention_count(&self) -> usize {
        self.sessions
            .iter()
            .filter(|s| s.status == SessionStatus::WaitingApproval)
            .count()
    }

    /// Number of sessions waiting on the user to type a reply (`NeedsInput`).
    /// Disjoint from [`Self::attention_count`] (a session holds one status),
    /// so the two badges never double-count.
    pub fn needs_input_count(&self) -> usize {
        self.sessions
            .iter()
            .filter(|s| s.status == SessionStatus::NeedsInput)
            .count()
    }

    /// Whether a session needs the user's attention: a pending permission
    /// decision or a finished turn awaiting a reply. Keyed on status (not the
    /// `approval` flag) so it covers both actionable approvals and standalone
    /// `permission_prompt` notifications. The `a` key jumps between these and
    /// they float to the top of the list.
    fn needs_user(s: &Session) -> bool {
        matches!(
            s.status,
            SessionStatus::WaitingApproval | SessionStatus::NeedsInput
        )
    }

    /// Move the selection to the next visible session needing the user —
    /// an approval or a reply — wrapping around from the current position.
    /// No-op when none need attention.
    pub fn jump_to_next_attention(&mut self) {
        let n = self.visible_indices.len();
        if n == 0 {
            return;
        }
        for offset in 1..=n {
            let cand = (self.selected + offset) % n;
            let needs = self
                .visible_indices
                .get(cand)
                .and_then(|&real| self.sessions.get(real))
                .map(Self::needs_user)
                .unwrap_or(false);
            if needs {
                self.selected = cand;
                self.preview_scroll = 0;
                self.refresh_preview();
                return;
            }
        }
    }

    /// Quick-approve: send Allow decision through the HTTP response
    /// channel. No-op if the session isn't awaiting approval.
    pub fn approve_selected(&mut self) -> bool {
        let Some(real_idx) = self.real_index() else {
            return false;
        };
        let Some(session) = self.sessions.get(real_idx) else {
            return false;
        };
        if !session.approval {
            return false;
        }
        let name = session.name.clone();
        let cwd = session.cwd.clone();

        // Send Allow decision through the HTTP response channel.
        if let Some(req) = self.pending_requests.remove(&cwd) {
            let _ = req.respond.send(ApprovalDecision::Allow);
        }

        // Clear approval state immediately so the UI reacts.
        if let Some(s) = self.sessions.get_mut(real_idx) {
            s.approval = false;
            s.status = SessionStatus::Working;
        }

        self.status_message = Some((format!("approved {name}"), Instant::now()));
        true
    }

    /// Deny / respond to an approval: opens compose mode so the user can
    /// type a deny reason. On submit, sends Deny through the HTTP channel.
    /// No-op if no active approval.
    pub fn deny_selected(&mut self) -> bool {
        let Some(session) = self.selected_session() else {
            return false;
        };
        if !session.approval {
            return false;
        }
        self.compose_deny_session = Some(session.cwd.clone());
        self.enter_compose();
        true
    }

    /// Return the transient status message if it hasn't expired yet.
    pub fn active_status_message(&self) -> Option<&str> {
        self.status_message.as_ref().and_then(|(msg, when)| {
            if when.elapsed() < STATUS_MESSAGE_TTL {
                Some(msg.as_str())
            } else {
                None
            }
        })
    }

    /// Enter filter mode. Keeps the existing filter text so the user
    /// can refine a previous search.
    pub fn enter_filter(&mut self) {
        self.mode = InputMode::Filter;
    }

    /// Clear the filter and return to normal mode.
    pub fn cancel_filter(&mut self) {
        self.filter.clear();
        self.recompute_visible();
        self.mode = InputMode::Normal;
    }

    /// Keep the current filter active and return to normal mode.
    pub fn apply_filter(&mut self) {
        self.mode = InputMode::Normal;
    }

    /// Append a character to the filter string.
    pub fn filter_push(&mut self, c: char) {
        self.filter.push(c);
        self.recompute_visible();
    }

    /// Delete the last character from the filter string.
    pub fn filter_pop(&mut self) {
        self.filter.pop();
        self.recompute_visible();
    }

    /// Apply pending approval flags to all sessions whose cwd has an
    /// active permission request. Single source of truth for how approval
    /// state maps onto session fields. Joining by cwd — the key both tmux
    /// and the hook payload provide directly — means approvals route to
    /// their row without depending on a successful transcript reparse.
    fn reconcile_approvals(&mut self) {
        for s in &mut self.sessions {
            if self.pending_requests.contains_key(&s.cwd) {
                s.approval = true;
                s.status = SessionStatus::WaitingApproval;
            }
        }
    }

    /// Stable-sort the session list into three tiers so the rows needing the
    /// user rise to the top, where they won't be missed in a long list:
    /// pending permission decisions first, then finished turns awaiting a
    /// reply (`NeedsInput`), then everything else. Within a tier the original
    /// order is preserved (the sort is stable), and selection is preserved by
    /// `pane_id` in [`Self::refresh_sessions`], so the cursor follows its
    /// session as it moves between tiers. Keyed on the `WaitingApproval` and
    /// `NeedsInput` statuses (matching [`Self::needs_user`]), not the
    /// `approval` flag, so a standalone `permission_prompt` floats up too. We
    /// sort only on these two attention signals — not full status — because
    /// they change only at turn boundaries; sorting on Working/Idle would
    /// reshuffle constantly as output streams.
    fn sort_for_attention(&mut self) {
        self.sessions.sort_by_key(|s| match s.status {
            SessionStatus::WaitingApproval => 0,
            SessionStatus::NeedsInput => 1,
            _ => 2,
        });
    }

    /// Rebuild the visible index list from the current filter and session
    /// list. Called after any change to `self.sessions` or `self.filter`.
    ///
    /// The interact target is always kept visible regardless of the filter:
    /// the whole UI (preview capture, stats, title) keys off the selected
    /// row, so pinning the interact pane into the visible set is what keeps
    /// `selected` tracking it — otherwise a mid-interact rename out of the
    /// filter would desync the mirror from the pane actually receiving keys.
    fn recompute_visible(&mut self) {
        let filter_lower = self.filter.to_lowercase();
        let interact = self.interact_pane.clone();
        self.visible_indices = self
            .sessions
            .iter()
            .enumerate()
            .filter(|(_, s)| {
                filter_lower.is_empty()
                    || s.name.to_lowercase().contains(&filter_lower)
                    || interact.as_deref() == Some(s.pane_id.as_str())
            })
            .map(|(i, _)| i)
            .collect();
        if self.visible_indices.is_empty() {
            self.selected = 0;
        } else {
            self.selected = self.selected.min(self.visible_indices.len() - 1);
        }
    }

    /// Re-query tmux for Claude panes and re-derive stats for each.
    /// Preserves the current selection by pane_id when possible so the
    /// cursor doesn't jump around as sessions come and go.
    pub fn refresh_sessions(&mut self) {
        let mut new_sessions = tmux::discover_sessions().unwrap_or_default();

        for s in &mut new_sessions {
            // Prefer the hook-supplied transcript path when we have it;
            // fall back to cwd-based discovery (newest `.jsonl`) otherwise.
            let path = self
                .session_facts
                .get(&s.cwd)
                .and_then(|f| f.transcript_path.clone());
            s.stats = match path {
                Some(p) => parse_stats_at(&p, &s.cwd),
                None => parse_stats(&s.cwd),
            };
            if let Some(stats) = &s.stats {
                s.status = stats.status;
            }
        }

        let old_pane_id = self.selected_session().map(|s| s.pane_id.clone());

        self.sessions = new_sessions;
        self.apply_session_facts();
        self.reconcile_approvals();
        self.sort_for_attention();
        self.recompute_visible();

        // Preserve selection by finding the old pane_id in the visible list.
        if let Some(old) = old_pane_id {
            if let Some(vis_idx) = self
                .visible_indices
                .iter()
                .position(|&real| self.sessions.get(real).map(|s| s.pane_id.as_str()) == Some(&old))
            {
                self.selected = vis_idx;
            }
        }

        // If the interact target pane has disappeared, leave interact mode:
        // selection may now point at a different session and we must never
        // route forwarded keystrokes to the wrong pane.
        if self.mode == InputMode::Interact {
            let alive = self
                .interact_pane
                .as_deref()
                .map(|p| self.sessions.iter().any(|s| s.pane_id == p))
                .unwrap_or(false);
            if !alive {
                self.exit_interact();
            }
        }

        self.last_session_refresh = Instant::now();
    }

    /// Periodic preview tick: capture the pane, refresh stats for the
    /// selected session, and reconcile approval state.
    pub fn refresh_preview(&mut self) {
        self.capture_and_detect_change();
        self.refresh_selected_stats();
        self.reconcile_approvals();
        self.last_preview_refresh = Instant::now();
    }

    /// Capture the selected pane's content. If the content changed since
    /// the last capture and an approval was pending, clear the approval
    /// flag — the user has acted on the prompt.
    fn capture_and_detect_change(&mut self) {
        let Some(real_idx) = self.real_index() else {
            return;
        };
        let Some(session) = self.sessions.get(real_idx) else {
            return;
        };
        let cwd = session.cwd.clone();
        self.preview_bytes = tmux::capture_pane(&session.pane_id).unwrap_or_default();

        let hash = fnv1a(&self.preview_bytes);
        let prev = self.last_preview_hash.insert(cwd.clone(), hash);
        if prev.is_some() && prev != Some(hash) {
            self.pending_requests.remove(&cwd);
            if let Some(s) = self.sessions.get_mut(real_idx) {
                s.approval = false;
            }
        }
    }

    /// Re-parse the selected session's transcript for near-real-time
    /// stats updates without waiting for the full session list refresh.
    fn refresh_selected_stats(&mut self) {
        let Some(real_idx) = self.real_index() else {
            return;
        };
        let Some(session) = self.sessions.get(real_idx) else {
            return;
        };
        let cwd = session.cwd.clone();
        let path = self
            .session_facts
            .get(&cwd)
            .and_then(|f| f.transcript_path.clone());
        let new_stats = match path {
            Some(p) => parse_stats_at(&p, &cwd),
            None => parse_stats(&cwd),
        };
        if let Some(stats) = new_stats {
            if let Some(s) = self.sessions.get_mut(real_idx) {
                s.status = stats.status;
                s.stats = Some(stats);
            }
        }
        // Re-apply facts so a per-session refresh doesn't blow away a
        // still-valid (mtime-gated) status override.
        self.apply_session_facts();
    }

    /// Fold an incoming HTTP permission request into state. Returns
    /// `true` if this is a genuinely new approval, which the caller
    /// uses to ring the terminal bell. Dropping an old request for the
    /// same cwd is safe: its channel closes and the HTTP handler
    /// defaults to Ask.
    ///
    /// Like [`Self::ingest_event`], this only mutates the registry; the
    /// caller must follow a drained batch with [`Self::apply_hook_updates`]
    /// to overlay the change onto the session rows before the next draw.
    pub fn ingest_approval_request(&mut self, req: ApprovalRequest) -> bool {
        // Capture cwd + transcript_path into the facts registry too — a
        // PermissionRequest gives us the authoritative path even if no
        // SessionStart event preceded it.
        let cwd = req.cwd.clone();
        let facts = self.session_facts.entry(cwd.clone()).or_default();
        if facts.session_id.is_none() {
            facts.session_id = Some(req.session_id.clone());
        }
        if let Some(tp) = &req.transcript_path {
            facts.transcript_path = Some(tp.clone());
        }

        let is_new = !self.pending_requests.contains_key(&cwd);
        self.pending_requests.insert(cwd, req);
        is_new
    }

    /// Overlay all pending hook-driven state (lifecycle/notification facts and
    /// permission requests) onto the session rows. Called by the event loop
    /// once after draining the hook channel, so a burst of events triggers a
    /// single re-derive rather than one per event — yet still repaints before
    /// the next draw, keeping hook-driven status changes effectively instant.
    pub fn apply_hook_updates(&mut self) {
        self.apply_session_facts();
        self.reconcile_approvals();
    }

    /// Fold a non-blocking lifecycle / notification event into the per-cwd
    /// facts registry. Returns `true` if the event warrants ringing the
    /// terminal bell (idle nudge or permission-attention notification).
    ///
    /// This only mutates the registry; the caller drains a batch of events
    /// and then calls [`Self::apply_hook_updates`] once to overlay the result
    /// onto the session rows before the next draw. That keeps the repaint
    /// effectively instant while coalescing a burst of events into a single
    /// re-derive.
    ///
    /// Status overrides set here follow a single rule (see
    /// [`set_gated_override`] and [`Self::expire_stale_overrides`]): they hold
    /// until the transcript advances past the moment they were set, at which
    /// point Claude has clearly moved on and transcript inference is trusted
    /// again. This makes a missed resume event self-correcting — a stale
    /// NeedsInput can't outlive the next thing Claude writes — and means an
    /// `Active` override only needs to bridge the gap until the poll catches
    /// up. Compaction is the lone sticky exception, cleared by `PostCompact`.
    pub fn ingest_event(&mut self, event: SessionEvent) -> bool {
        let SessionEvent {
            cwd,
            session_id,
            transcript_path,
            kind,
        } = event;

        // `Ended` is the one event that *removes* facts rather than merging
        // into them, so it short-circuits before we move `cwd` into the
        // entry() below.
        if matches!(kind, EventKind::Ended) {
            self.session_facts.remove(&cwd);
            return false;
        }

        let facts = self.session_facts.entry(cwd).or_default();
        if let Some(id) = session_id {
            facts.session_id = Some(id);
        }
        if let Some(tp) = transcript_path {
            facts.transcript_path = Some(tp);
        }

        match kind {
            EventKind::Started { title } => {
                if let Some(t) = title {
                    facts.title = Some(t);
                }
                // SessionStart only carries metadata; leave status to the
                // first real lifecycle event (or transcript inference).
                false
            }
            EventKind::Active => {
                // Turn started: flip out of any stale NeedsInput/Idle and show
                // Working at once. This override is deliberately transient —
                // it's mtime-gated, so it expires on the next re-derive once
                // the transcript advances (which happens almost immediately as
                // Claude responds), handing back to transcript inference. For
                // the selected row that inference is recomputed in lockstep and
                // also reads Working, so there's no flicker; a non-selected row
                // may briefly show its prior base status until the next poll
                // (≤ --refresh) recomputes it. The override's only job is the
                // instant flip; it isn't meant to persist the Working state.
                set_gated_override(facts, SessionStatus::Working);
                false
            }
            EventKind::Stopped => {
                set_gated_override(facts, SessionStatus::NeedsInput);
                false
            }
            EventKind::Idle => {
                set_gated_override(facts, SessionStatus::Idle);
                true
            }
            EventKind::NeedsAttention => {
                set_gated_override(facts, SessionStatus::WaitingApproval);
                true
            }
            EventKind::CompactStart => {
                // Sticky until CompactEnd: compaction itself writes to the
                // transcript, which would clear a mtime-gated override.
                facts.status_override = Some(SessionStatus::Compacting);
                facts.override_anchor = None;
                false
            }
            EventKind::CompactEnd => {
                if facts.status_override == Some(SessionStatus::Compacting) {
                    facts.status_override = None;
                    facts.override_anchor = None;
                }
                false
            }
            EventKind::Ended => {
                // SAFETY: peeled off in the match at the top of this
                // function, which `return`s before this point. Adding a
                // new variant cannot reach here without also passing the
                // first match.
                unreachable!()
            }
        }
    }

    /// Walk all sessions and overlay hook-derived facts on the
    /// transcript-derived view: title override, then status_override after
    /// expiring stale (mtime-superseded) ones. Approvals are applied
    /// separately by [`reconcile_approvals`] and take top precedence.
    fn apply_session_facts(&mut self) {
        self.expire_stale_overrides();
        for s in &mut self.sessions {
            if let Some(facts) = self.session_facts.get(&s.cwd) {
                if let Some(title) = &facts.title {
                    s.name = title.clone();
                }
                if let Some(status) = facts.status_override {
                    s.status = status;
                }
            }
        }
    }

    /// Drop any mtime-gated `status_override` whose anchor mtime has been
    /// surpassed by the transcript — that is, the session has written
    /// something new since the override was set, so transcript inference is
    /// now the more recent truth. Sticky overrides (anchor `None`,
    /// e.g. Compacting) are left alone and only cleared by their matching
    /// event (PostCompact).
    fn expire_stale_overrides(&mut self) {
        for facts in self.session_facts.values_mut() {
            let Some(anchor) = facts.override_anchor else {
                continue;
            };
            let current = facts
                .transcript_path
                .as_ref()
                .and_then(|p| fs::metadata(p).ok())
                .and_then(|m| m.modified().ok());
            let drop = match current {
                Some(mtime) => mtime > anchor,
                // Can't verify → drop conservatively so a stale Idle
                // override can't mask an active session forever.
                None => true,
            };
            if drop {
                facts.status_override = None;
                facts.override_anchor = None;
            }
        }
    }
}

/// Set an mtime-gated status override on a `SessionFacts`. Anchors at the
/// transcript file's current mtime so [`App::expire_stale_overrides`] can
/// drop the override as soon as the session writes anything new.
///
/// **Precondition:** `facts.transcript_path` must be set and stat-able.
/// **Consequence of failure:** silent no-op. The caller's status assertion
/// (e.g. `Stop` → Idle) is dropped on the floor and the polling backbone
/// alone will determine status until the next event. In practice this only
/// bites if `Stop` arrives before any transcript-bearing hook
/// (`SessionStart` or `PermissionRequest`) — the row stays Working briefly
/// instead of flipping to Idle.
fn set_gated_override(facts: &mut SessionFacts, status: SessionStatus) {
    let Some(path) = facts.transcript_path.as_ref() else {
        return;
    };
    let Ok(mtime) = fs::metadata(path).and_then(|m| m.modified()) else {
        return;
    };
    facts.status_override = Some(status);
    facts.override_anchor = Some(mtime);
}

/// FNV-1a hash — cheap, non-cryptographic, used only to detect
/// "pane content changed between captures".
fn fnv1a(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in bytes {
        h ^= *b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::SessionStats;

    fn mkapp() -> App {
        App::new(Duration::from_millis(2000), Duration::from_millis(500))
    }

    fn mksession(cwd: PathBuf, name: &str) -> Session {
        Session {
            pane_id: format!("test-{name}"),
            cwd,
            name: name.to_string(),
            status: SessionStatus::Working,
            approval: false,
            stats: None,
        }
    }

    fn tempfile(label: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!(
            "claude-watch-app-test-{}-{}-{}.jsonl",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0),
            label
        ));
        fs::write(&p, "{}\n").unwrap();
        p
    }

    #[test]
    fn stop_event_sets_needs_input_and_repaints_immediately() {
        let mut app = mkapp();
        let tp = tempfile("stop");
        let cwd = PathBuf::from(format!("/test-stop-{}", std::process::id()));
        app.sessions.push(mksession(cwd.clone(), "stop"));

        // Mirror the event loop: ingest the drained event, then overlay the
        // batch with apply_hook_updates() — which the loop calls before the
        // next draw, so the status is correct on that draw.
        app.ingest_event(SessionEvent {
            cwd: cwd.clone(),
            session_id: Some("s1".into()),
            transcript_path: Some(tp.clone()),
            kind: EventKind::Stopped,
        });
        app.apply_hook_updates();

        assert_eq!(app.sessions[0].status, SessionStatus::NeedsInput);

        let _ = fs::remove_file(&tp);
    }

    #[test]
    fn active_event_sets_working_override() {
        let mut app = mkapp();
        let tp = tempfile("active");
        let cwd = PathBuf::from(format!("/test-active-{}", std::process::id()));
        let mut sess = mksession(cwd.clone(), "active");
        sess.status = SessionStatus::Idle;
        app.sessions.push(sess);

        // A turn-start event must flip a stale Idle/NeedsInput row to Working.
        app.ingest_event(SessionEvent {
            cwd: cwd.clone(),
            session_id: Some("s1".into()),
            transcript_path: Some(tp.clone()),
            kind: EventKind::Active,
        });
        app.apply_hook_updates();

        assert_eq!(app.sessions[0].status, SessionStatus::Working);

        let _ = fs::remove_file(&tp);
    }

    #[test]
    fn permission_prompt_sets_waiting_approval_override() {
        let mut app = mkapp();
        let tp = tempfile("perm");
        let cwd = PathBuf::from(format!("/test-perm-{}", std::process::id()));
        app.sessions.push(mksession(cwd.clone(), "perm"));

        // A permission_prompt notification (no blocking PermissionRequest)
        // must still show as awaiting approval, not stay Working.
        let bell = app.ingest_event(SessionEvent {
            cwd: cwd.clone(),
            session_id: Some("s1".into()),
            transcript_path: Some(tp.clone()),
            kind: EventKind::NeedsAttention,
        });
        app.apply_hook_updates();

        assert_eq!(app.sessions[0].status, SessionStatus::WaitingApproval);
        // It must also surface: counted in the ⚡ badge even though there's no
        // actionable Y/N (the `approval` flag stays false here).
        assert_eq!(app.attention_count(), 1);
        assert!(!app.sessions[0].approval);
        assert!(bell, "a permission prompt should ring the bell");

        let _ = fs::remove_file(&tp);
    }

    #[test]
    fn override_expires_when_transcript_advances() {
        let mut app = mkapp();
        let tp = tempfile("expire");
        let cwd = PathBuf::from(format!("/test-expire-{}", std::process::id()));

        app.ingest_event(SessionEvent {
            cwd: cwd.clone(),
            session_id: Some("s1".into()),
            transcript_path: Some(tp.clone()),
            kind: EventKind::Stopped,
        });
        assert!(app
            .session_facts
            .get(&cwd)
            .unwrap()
            .status_override
            .is_some());

        // Advance the transcript mtime past the anchor.
        std::thread::sleep(Duration::from_millis(50));
        fs::write(&tp, "{\"new\":true}\n").unwrap();

        app.expire_stale_overrides();
        assert!(app
            .session_facts
            .get(&cwd)
            .unwrap()
            .status_override
            .is_none());

        let _ = fs::remove_file(&tp);
    }

    #[test]
    fn compact_start_override_is_sticky_until_end() {
        let mut app = mkapp();
        let tp = tempfile("compact");
        let cwd = PathBuf::from(format!("/test-compact-{}", std::process::id()));

        app.ingest_event(SessionEvent {
            cwd: cwd.clone(),
            session_id: Some("s1".into()),
            transcript_path: Some(tp.clone()),
            kind: EventKind::CompactStart,
        });
        assert_eq!(
            app.session_facts.get(&cwd).unwrap().status_override,
            Some(SessionStatus::Compacting)
        );

        // Even with the transcript advancing during compaction, the
        // override must persist until CompactEnd.
        std::thread::sleep(Duration::from_millis(50));
        fs::write(&tp, "{\"summary\":true}\n").unwrap();
        app.expire_stale_overrides();
        assert_eq!(
            app.session_facts.get(&cwd).unwrap().status_override,
            Some(SessionStatus::Compacting)
        );

        app.ingest_event(SessionEvent {
            cwd: cwd.clone(),
            session_id: Some("s1".into()),
            transcript_path: Some(tp.clone()),
            kind: EventKind::CompactEnd,
        });
        assert_eq!(app.session_facts.get(&cwd).unwrap().status_override, None);

        let _ = fs::remove_file(&tp);
    }

    #[test]
    fn session_end_drops_facts() {
        let mut app = mkapp();
        let cwd = PathBuf::from(format!("/test-end-{}", std::process::id()));

        app.ingest_event(SessionEvent {
            cwd: cwd.clone(),
            session_id: Some("s1".into()),
            transcript_path: None,
            kind: EventKind::Started {
                title: Some("hi".into()),
            },
        });
        assert!(app.session_facts.contains_key(&cwd));

        app.ingest_event(SessionEvent {
            cwd: cwd.clone(),
            session_id: Some("s1".into()),
            transcript_path: None,
            kind: EventKind::Ended,
        });
        assert!(!app.session_facts.contains_key(&cwd));
    }

    #[test]
    fn started_title_overrides_session_name() {
        let mut app = mkapp();
        let cwd = PathBuf::from(format!("/test-title-{}", std::process::id()));
        app.sessions.push(mksession(cwd.clone(), "original-name"));

        app.ingest_event(SessionEvent {
            cwd: cwd.clone(),
            session_id: Some("s1".into()),
            transcript_path: None,
            kind: EventKind::Started {
                title: Some("My Renamed Session".into()),
            },
        });
        app.apply_session_facts();
        assert_eq!(app.sessions[0].name, "My Renamed Session");
    }

    #[test]
    fn approval_takes_precedence_over_needs_input_override() {
        let mut app = mkapp();
        let tp = tempfile("approval");
        let cwd = PathBuf::from(format!("/test-approval-{}", std::process::id()));
        let mut sess = mksession(cwd.clone(), "approval");
        sess.stats = Some(SessionStats {
            input_tokens: 0,
            context_limit: 200_000,
            cost_usd: 0.0,
            tool_calls: 0,
            status: SessionStatus::Idle,
            model: "test".into(),
            start_time: None,
        });
        app.sessions.push(sess);

        // Hook: Stop → NeedsInput override.
        app.ingest_event(SessionEvent {
            cwd: cwd.clone(),
            session_id: Some("s1".into()),
            transcript_path: Some(tp.clone()),
            kind: EventKind::Stopped,
        });

        // Approval lands.
        let (decision_tx, _decision_rx) = std::sync::mpsc::sync_channel::<ApprovalDecision>(1);
        let req = ApprovalRequest {
            session_id: "s1".into(),
            cwd: cwd.clone(),
            transcript_path: Some(tp.clone()),
            tool_name: "Bash".into(),
            tool_input: serde_json::json!({"command": "ls"}),
            respond: decision_tx,
        };
        app.ingest_approval_request(req);

        // The event loop overlays the drained batch in one call: facts first
        // (could re-stamp NeedsInput), then approvals (highest precedence).
        app.apply_hook_updates();

        assert_eq!(app.sessions[0].status, SessionStatus::WaitingApproval);
        assert!(app.sessions[0].approval);

        let _ = fs::remove_file(&tp);
    }

    #[test]
    fn enter_interact_pins_selected_pane() {
        let mut app = mkapp();
        let cwd = PathBuf::from(format!("/test-interact-{}", std::process::id()));
        app.sessions.push(mksession(cwd, "interact"));
        app.recompute_visible();

        app.enter_interact();
        assert_eq!(app.mode, InputMode::Interact);
        assert_eq!(app.interact_pane.as_deref(), Some("test-interact"));
        assert_eq!(app.effective_preview_rate(), INTERACT_PREVIEW_RATE);

        app.exit_interact();
        assert_eq!(app.mode, InputMode::Normal);
        assert!(app.interact_pane.is_none());
    }

    #[test]
    fn enter_interact_is_noop_without_a_session() {
        let mut app = mkapp();
        app.recompute_visible();
        app.enter_interact();
        assert_eq!(app.mode, InputMode::Normal);
        assert!(app.interact_pane.is_none());
    }

    #[test]
    fn interact_target_stays_visible_under_nonmatching_filter() {
        let mut app = mkapp();
        app.sessions.push(mksession(PathBuf::from("/a"), "alpha"));
        app.sessions.push(mksession(PathBuf::from("/b"), "beta"));
        app.recompute_visible();

        // Pin "alpha" as the interact target, then apply a filter that would
        // otherwise hide it. The mirror keys off the selected row, so the
        // target must remain visible (and selected) to stay in sync.
        app.selected = 0;
        app.enter_interact();
        assert_eq!(app.interact_pane.as_deref(), Some("test-alpha"));

        app.filter = "beta".to_string();
        app.recompute_visible();

        let names: Vec<String> = app
            .visible_sessions()
            .iter()
            .map(|s| s.name.clone())
            .collect();
        assert!(
            names.contains(&"alpha".to_string()),
            "interact target hidden: {names:?}"
        );
        assert!(names.contains(&"beta".to_string()));
    }

    #[test]
    fn effective_rate_honors_a_faster_configured_refresh() {
        // A user who sets --preview-refresh below the interact cap keeps it.
        let mut app = App::new(Duration::from_millis(2000), Duration::from_millis(40));
        app.sessions.push(mksession(PathBuf::from("/c"), "gamma"));
        app.recompute_visible();
        app.enter_interact();
        assert_eq!(app.effective_preview_rate(), Duration::from_millis(40));
    }

    #[test]
    fn sort_for_attention_raises_waiting_sessions_stably() {
        let mut app = mkapp();
        app.sessions.push(mksession(PathBuf::from("/a"), "a"));
        app.sessions.push(mksession(PathBuf::from("/b"), "b"));
        app.sessions.push(mksession(PathBuf::from("/c"), "c"));
        // Only "b" is waiting. `approval` and the `WaitingApproval` status are
        // set together at runtime (see `reconcile_approvals`), so the test
        // constructs that same pair.
        app.sessions[1].approval = true;
        app.sessions[1].status = SessionStatus::WaitingApproval;

        app.sort_for_attention();

        let order: Vec<String> = app.sessions.iter().map(|s| s.name.clone()).collect();
        // Waiting session first; the rest keep their original relative order.
        assert_eq!(order, vec!["b", "a", "c"]);
    }

    #[test]
    fn sort_tiers_approvals_above_needs_input_above_rest() {
        let mut app = mkapp();
        app.sessions.push(mksession(PathBuf::from("/a"), "a")); // plain (Working)
        app.sessions.push(mksession(PathBuf::from("/b"), "b")); // needs input
        app.sessions.push(mksession(PathBuf::from("/c"), "c")); // approval
        app.sessions.push(mksession(PathBuf::from("/d"), "d")); // needs input
        app.sessions[1].status = SessionStatus::NeedsInput;
        app.sessions[2].approval = true;
        app.sessions[2].status = SessionStatus::WaitingApproval;
        app.sessions[3].status = SessionStatus::NeedsInput;

        app.sort_for_attention();

        let order: Vec<String> = app.sessions.iter().map(|s| s.name.clone()).collect();
        // Approval first, then the two needs-input rows in their original
        // order, then the plain row.
        assert_eq!(order, vec!["c", "b", "d", "a"]);
        assert_eq!(app.attention_count(), 1);
        assert_eq!(app.needs_input_count(), 2);
    }

    #[test]
    fn jump_to_attention_includes_needs_input() {
        let mut app = mkapp();
        app.sessions.push(mksession(PathBuf::from("/a"), "a"));
        app.sessions.push(mksession(PathBuf::from("/b"), "b"));
        app.sessions[1].status = SessionStatus::NeedsInput;
        app.recompute_visible();
        app.selected = 0;

        app.jump_to_next_attention();

        assert_eq!(
            app.selected_session().map(|s| s.name.clone()),
            Some("b".to_string())
        );
    }

    #[test]
    fn jump_to_next_attention_selects_the_waiting_session() {
        let mut app = mkapp();
        app.sessions.push(mksession(PathBuf::from("/a"), "a"));
        app.sessions.push(mksession(PathBuf::from("/b"), "b"));
        app.sessions.push(mksession(PathBuf::from("/c"), "c"));
        // "c" is waiting; set the runtime-paired flag + status.
        app.sessions[2].approval = true;
        app.sessions[2].status = SessionStatus::WaitingApproval;
        app.recompute_visible();
        app.selected = 0;

        app.jump_to_next_attention();

        assert_eq!(
            app.selected_session().map(|s| s.name.clone()),
            Some("c".to_string())
        );
        assert_eq!(app.attention_count(), 1);
    }

    #[test]
    fn jump_to_next_attention_is_noop_when_none_waiting() {
        let mut app = mkapp();
        app.sessions.push(mksession(PathBuf::from("/a"), "a"));
        app.sessions.push(mksession(PathBuf::from("/b"), "b"));
        app.recompute_visible();
        app.selected = 1;

        app.jump_to_next_attention();

        assert_eq!(app.selected, 1);
        assert_eq!(app.attention_count(), 0);
    }
}
