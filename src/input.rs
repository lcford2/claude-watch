use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Quit,
    NextSession,
    PrevSession,
    FirstSession,
    LastSession,
    Attach,
    Refresh,
    ScrollPreviewUp,
    ScrollPreviewDown,
    EnterCompose,
    EnterInteract,
    ApproveSelected,
    DenySelected,
    EnterFilter,
    /// Jump the selection to the next session awaiting approval.
    JumpAttention,
    /// Open the modal help overlay.
    ShowHelp,
    None,
}

/// Translate a crossterm key event into a high-level action. Follows vim
/// conventions: hjkl + g/G for navigation, Ctrl-u/Ctrl-d for preview scroll.
pub fn handle_key(key: KeyEvent) -> Action {
    match (key.code, key.modifiers) {
        (KeyCode::Char('q'), KeyModifiers::NONE) | (KeyCode::Char('q'), KeyModifiers::SHIFT) => {
            Action::Quit
        }
        (KeyCode::Char('c'), KeyModifiers::CONTROL) => Action::Quit,
        (KeyCode::Char('j'), _) | (KeyCode::Down, _) => Action::NextSession,
        (KeyCode::Char('k'), _) | (KeyCode::Up, _) => Action::PrevSession,
        (KeyCode::Char('g'), KeyModifiers::NONE) => Action::FirstSession,
        (KeyCode::Char('G'), KeyModifiers::SHIFT) | (KeyCode::Char('G'), KeyModifiers::NONE) => {
            Action::LastSession
        }
        (KeyCode::Enter, _) => Action::Attach,
        (KeyCode::Tab, _) => Action::EnterInteract,
        (KeyCode::Char('r'), KeyModifiers::NONE) => Action::Refresh,
        (KeyCode::Char('u'), KeyModifiers::CONTROL) => Action::ScrollPreviewUp,
        (KeyCode::Char('d'), KeyModifiers::CONTROL) => Action::ScrollPreviewDown,
        (KeyCode::Char('i'), KeyModifiers::NONE) => Action::EnterCompose,
        (KeyCode::Char('/'), KeyModifiers::NONE) => Action::EnterFilter,
        (KeyCode::Char('Y'), KeyModifiers::SHIFT) | (KeyCode::Char('Y'), KeyModifiers::NONE) => {
            Action::ApproveSelected
        }
        (KeyCode::Char('N'), KeyModifiers::SHIFT) | (KeyCode::Char('N'), KeyModifiers::NONE) => {
            Action::DenySelected
        }
        (KeyCode::Char('a'), KeyModifiers::NONE) => Action::JumpAttention,
        (KeyCode::Char('?'), _) => Action::ShowHelp,
        _ => Action::None,
    }
}

/// One row in the help overlay: a key (or keys) and what it does, under a
/// section heading. Defined next to the key handlers above so the displayed
/// help and the actual bindings can't silently drift apart.
pub struct KeyHelp {
    pub section: &'static str,
    pub keys: &'static str,
    pub desc: &'static str,
}

/// The complete, authoritative list of keybindings, grouped by section. The
/// footer shows a curated subset; this is the full reference behind `?`.
pub const KEY_HELP: &[KeyHelp] = &[
    KeyHelp {
        section: "Navigate",
        keys: "j / k",
        desc: "next / previous session",
    },
    KeyHelp {
        section: "Navigate",
        keys: "g / G",
        desc: "first / last session",
    },
    KeyHelp {
        section: "Navigate",
        keys: "/",
        desc: "filter sessions by name",
    },
    KeyHelp {
        section: "Navigate",
        keys: "a",
        desc: "jump to next session needing you (approval or reply)",
    },
    KeyHelp {
        section: "Act",
        keys: "Enter",
        desc: "attach (tmux switch-client)",
    },
    KeyHelp {
        section: "Act",
        keys: "Tab",
        desc: "interact in the preview",
    },
    KeyHelp {
        section: "Act",
        keys: "i",
        desc: "compose a message",
    },
    KeyHelp {
        section: "Act",
        keys: "Y / N",
        desc: "approve / respond to a request",
    },
    KeyHelp {
        section: "Preview",
        keys: "Ctrl-u / Ctrl-d",
        desc: "scroll history up / down",
    },
    KeyHelp {
        section: "Preview",
        keys: "r",
        desc: "refresh now",
    },
    KeyHelp {
        section: "Interact mode",
        keys: "Tab / Ctrl-o",
        desc: "exit \u{00b7} all other keys go to Claude",
    },
    KeyHelp {
        section: "General",
        keys: "?",
        desc: "toggle this help",
    },
    KeyHelp {
        section: "General",
        keys: "q / Ctrl-C",
        desc: "quit",
    },
];

/// Whether a key press dismisses the help overlay. `?`, `Esc`, and `q` close
/// it; any other key is ignored so a stray press doesn't drop the user out.
pub fn handle_help_key(key: KeyEvent) -> bool {
    matches!(
        key.code,
        KeyCode::Char('?') | KeyCode::Char('q') | KeyCode::Esc
    )
}

/// High-level actions possible in compose mode. Mirrors [Action] for
/// normal mode — keeps raw key matching out of the event loop.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ComposeAction {
    /// Discard the compose bar and return to normal mode.
    Cancel,
    /// Send the composed text to the target session.
    Submit,
    /// Insert a literal newline into the compose textarea.
    Newline,
    /// Forward the key event to the textarea widget for normal text editing.
    Forward(KeyEvent),
}

/// High-level actions possible in filter mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FilterAction {
    /// Apply the current filter and return to normal mode.
    Apply,
    /// Clear the filter and return to normal mode.
    Cancel,
    /// Append a character to the filter string.
    Char(char),
    /// Delete the last character from the filter string.
    Backspace,
}

/// Translate a crossterm key event into a filter-mode action.
pub fn handle_filter_key(key: KeyEvent) -> FilterAction {
    match key.code {
        KeyCode::Esc => FilterAction::Cancel,
        KeyCode::Enter => FilterAction::Apply,
        KeyCode::Backspace => FilterAction::Backspace,
        KeyCode::Char(c) => FilterAction::Char(c),
        _ => FilterAction::Apply,
    }
}

/// Translate a crossterm key event into a compose-mode action.
pub fn handle_compose_key(key: KeyEvent) -> ComposeAction {
    match (key.code, key.modifiers) {
        (KeyCode::Esc, _) => ComposeAction::Cancel,
        (KeyCode::Enter, m) if m.contains(KeyModifiers::ALT) => ComposeAction::Newline,
        (KeyCode::Enter, _) => ComposeAction::Submit,
        _ => ComposeAction::Forward(key),
    }
}

/// High-level actions possible in interact mode. Every key is forwarded
/// verbatim to the target pane except the dedicated exit chord, so that
/// Esc, Ctrl-C, arrows, etc. all reach Claude unmodified.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InteractAction {
    /// Leave interact mode and return to normal monitoring.
    Exit,
    /// Forward this key press to the target pane.
    Forward(KeyEvent),
}

/// Translate a crossterm key event into an interact-mode action. Ctrl-o and
/// Tab both exit; Tab mirrors the normal-mode binding that enters interact
/// mode, so it toggles back out. Everything else (including Esc, Ctrl-C, and
/// Shift-Tab — which Claude uses for mode switching) is forwarded so it
/// reaches Claude rather than being intercepted by claude-watch.
pub fn handle_interact_key(key: KeyEvent) -> InteractAction {
    match (key.code, key.modifiers) {
        (KeyCode::Char('o'), KeyModifiers::CONTROL) => InteractAction::Exit,
        // Plain Tab exits; Shift-Tab must reach Claude. Terminals encode
        // Shift-Tab as either `BackTab` (won't match here) or Tab+SHIFT, so
        // exclude the SHIFT case to cover both.
        (KeyCode::Tab, m) if !m.contains(KeyModifiers::SHIFT) => InteractAction::Exit,
        _ => InteractAction::Forward(key),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ev(code: KeyCode, mods: KeyModifiers) -> KeyEvent {
        KeyEvent::new(code, mods)
    }

    #[test]
    fn tab_enters_interact_mode() {
        assert_eq!(
            handle_key(ev(KeyCode::Tab, KeyModifiers::NONE)),
            Action::EnterInteract
        );
    }

    #[test]
    fn ctrl_o_exits_interact_mode() {
        assert_eq!(
            handle_interact_key(ev(KeyCode::Char('o'), KeyModifiers::CONTROL)),
            InteractAction::Exit
        );
    }

    #[test]
    fn tab_toggles_out_of_interact_mode() {
        // Tab enters interact mode from normal mode and exits it from interact
        // mode, so the two bindings form a toggle.
        assert_eq!(
            handle_key(ev(KeyCode::Tab, KeyModifiers::NONE)),
            Action::EnterInteract
        );
        assert_eq!(
            handle_interact_key(ev(KeyCode::Tab, KeyModifiers::NONE)),
            InteractAction::Exit
        );
    }

    #[test]
    fn shift_tab_is_forwarded_to_claude_not_intercepted() {
        // Shift-Tab drives Claude's mode switching, so it must reach the pane
        // regardless of which encoding the terminal uses for it.
        let back_tab = ev(KeyCode::BackTab, KeyModifiers::SHIFT);
        assert_eq!(
            handle_interact_key(back_tab),
            InteractAction::Forward(back_tab)
        );
        let tab_shift = ev(KeyCode::Tab, KeyModifiers::SHIFT);
        assert_eq!(
            handle_interact_key(tab_shift),
            InteractAction::Forward(tab_shift)
        );
    }

    #[test]
    fn esc_and_ctrl_c_are_forwarded_not_intercepted() {
        let esc = ev(KeyCode::Esc, KeyModifiers::NONE);
        assert_eq!(handle_interact_key(esc), InteractAction::Forward(esc));
        let ctrl_c = ev(KeyCode::Char('c'), KeyModifiers::CONTROL);
        assert_eq!(handle_interact_key(ctrl_c), InteractAction::Forward(ctrl_c));
    }

    #[test]
    fn esc_no_longer_quits_in_normal_mode() {
        // Esc is reserved for forwarding to Claude / dismissing overlays; it
        // must not quit the whole app any more. `q` and Ctrl-C still do.
        assert_eq!(
            handle_key(ev(KeyCode::Esc, KeyModifiers::NONE)),
            Action::None
        );
        assert_eq!(
            handle_key(ev(KeyCode::Char('q'), KeyModifiers::NONE)),
            Action::Quit
        );
        assert_eq!(
            handle_key(ev(KeyCode::Char('c'), KeyModifiers::CONTROL)),
            Action::Quit
        );
    }

    #[test]
    fn help_and_attention_bindings() {
        assert_eq!(
            handle_key(ev(KeyCode::Char('?'), KeyModifiers::SHIFT)),
            Action::ShowHelp
        );
        assert_eq!(
            handle_key(ev(KeyCode::Char('a'), KeyModifiers::NONE)),
            Action::JumpAttention
        );
    }

    #[test]
    fn help_is_dismissed_by_question_esc_or_q() {
        assert!(handle_help_key(ev(KeyCode::Char('?'), KeyModifiers::SHIFT)));
        assert!(handle_help_key(ev(KeyCode::Esc, KeyModifiers::NONE)));
        assert!(handle_help_key(ev(KeyCode::Char('q'), KeyModifiers::NONE)));
        assert!(!handle_help_key(ev(KeyCode::Char('j'), KeyModifiers::NONE)));
    }
}
