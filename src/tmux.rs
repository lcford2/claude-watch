use std::path::PathBuf;
use std::process::Command;

use anyhow::{Context, Result};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use crate::session::{Session, SessionStatus};

/// Check whether the tmux binary is on PATH.
pub fn is_available() -> bool {
    Command::new("tmux")
        .arg("-V")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

/// List every Claude Code pane across every tmux session and window.
///
/// The query format is
/// `#{session_name}:#{window_index}.#{pane_index} #{pane_pid} #{pane_current_command} #{pane_current_path}`
/// so each record is four whitespace-separated fields; only the final field
/// (the working directory) may contain spaces, so we use `splitn(4, ' ')`.
pub fn discover_sessions() -> Result<Vec<Session>> {
    let output = Command::new("tmux")
        .args([
            "list-panes",
            "-a",
            "-F",
            "#{session_name}:#{window_index}.#{pane_index} #{pane_pid} #{pane_current_command} #{pane_current_path}",
        ])
        .output()
        .context("failed to run tmux list-panes")?;

    if !output.status.success() {
        // No tmux server running, or no panes — not an error, just empty.
        return Ok(Vec::new());
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut sessions = Vec::new();

    for line in stdout.lines() {
        let mut parts = line.splitn(4, ' ');
        let Some(pane_id) = parts.next() else {
            continue;
        };
        let Some(_pid) = parts.next() else { continue };
        let Some(command) = parts.next() else {
            continue;
        };
        let Some(cwd_str) = parts.next() else {
            continue;
        };

        if command != "claude" {
            continue;
        }

        let cwd = PathBuf::from(cwd_str);
        let name = cwd
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| "<unknown>".to_string());

        sessions.push(Session {
            pane_id: pane_id.to_string(),
            cwd,
            name,
            status: SessionStatus::Idle,
            approval: false,
            stats: None,
        });
    }

    Ok(sessions)
}

/// Capture the last 200 lines of scrollback from a tmux pane, preserving
/// ANSI escape sequences so the preview widget can render colours.
pub fn capture_pane(pane_id: &str) -> Result<Vec<u8>> {
    let output = Command::new("tmux")
        .args(["capture-pane", "-t", pane_id, "-p", "-e", "-S", "-200"])
        .output()
        .context("failed to run tmux capture-pane")?;

    if !output.status.success() {
        return Ok(Vec::new());
    }
    Ok(output.stdout)
}

/// Focus the given pane. If claude-watch is itself running inside tmux this
/// will switch the client to that pane; otherwise it's a best-effort no-op
/// (the user needs to be in tmux to "attach").
pub fn attach_pane(pane_id: &str) {
    let _ = Command::new("tmux")
        .args(["select-pane", "-t", pane_id])
        .output();
    let _ = Command::new("tmux")
        .args(["switch-client", "-t", pane_id])
        .output();
}

/// Send literal text to a tmux pane followed by Enter. The text is sent
/// via `send-keys -l` so metacharacters are not interpreted by tmux.
pub fn send_keys(pane_id: &str, text: &str) {
    if !text.is_empty() {
        let _ = Command::new("tmux")
            .args(["send-keys", "-t", pane_id, "-l", text])
            .output();
    }
    let _ = Command::new("tmux")
        .args(["send-keys", "-t", pane_id, "Enter"])
        .output();
}

/// Forward a single key press to a tmux pane, translating the crossterm key
/// event into tmux's `send-keys` syntax. Printable characters are sent
/// literally (`-l`) so metacharacters aren't interpreted as key names;
/// every other key maps to a tmux key name with `C-`/`M-` modifier prefixes.
/// Keys we can't represent are silently ignored.
pub fn send_key(pane_id: &str, key: &KeyEvent) {
    let Some(trailing) = key_to_tmux_args(key) else {
        return;
    };
    let mut args: Vec<String> = vec!["send-keys".into(), "-t".into(), pane_id.into()];
    args.extend(trailing);
    let _ = Command::new("tmux").args(&args).output();
}

/// Translate a crossterm key event into the trailing arguments for
/// `tmux send-keys -t <pane>`. Returns the args to append (e.g. `["-l", "a"]`
/// for a literal character or `["C-c"]` for a named key), or `None` for keys
/// with no tmux representation.
fn key_to_tmux_args(key: &KeyEvent) -> Option<Vec<String>> {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);

    // A printable character with no Ctrl/Alt is sent literally so tmux does
    // not interpret metacharacters (`$`, `;`, names like "Up") as key names.
    if let KeyCode::Char(c) = key.code {
        if !ctrl && !alt {
            return Some(vec!["-l".into(), c.to_string()]);
        }
    }

    // Otherwise build a tmux key name with modifier prefixes.
    let mut name = String::new();
    if ctrl {
        name.push_str("C-");
    }
    if alt {
        name.push_str("M-");
    }
    let base = match key.code {
        KeyCode::Char(' ') => "Space".into(),
        KeyCode::Char(c) if c.is_ascii_alphanumeric() => c.to_ascii_lowercase().to_string(),
        // Ctrl/Alt + punctuation has no portable tmux key-name form; drop it
        // rather than emit a spec tmux would reject (e.g. the literal "C- ").
        KeyCode::Char(_) => return None,
        KeyCode::Enter => "Enter".into(),
        KeyCode::Esc => "Escape".into(),
        KeyCode::Backspace => "BSpace".into(),
        KeyCode::Tab => "Tab".into(),
        KeyCode::BackTab => "BTab".into(),
        KeyCode::Left => "Left".into(),
        KeyCode::Right => "Right".into(),
        KeyCode::Up => "Up".into(),
        KeyCode::Down => "Down".into(),
        KeyCode::Home => "Home".into(),
        KeyCode::End => "End".into(),
        KeyCode::PageUp => "PPage".into(),
        KeyCode::PageDown => "NPage".into(),
        KeyCode::Delete => "DC".into(),
        KeyCode::Insert => "IC".into(),
        KeyCode::F(n) => format!("F{n}"),
        _ => return None,
    };
    name.push_str(&base);
    Some(vec![name])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(code: KeyCode, mods: KeyModifiers) -> Option<Vec<String>> {
        key_to_tmux_args(&KeyEvent::new(code, mods))
    }

    #[test]
    fn printable_char_is_sent_literally() {
        // Metacharacters must go through `-l` so tmux doesn't treat them as
        // key names or shell-special tokens.
        assert_eq!(
            args(KeyCode::Char('$'), KeyModifiers::NONE),
            Some(vec!["-l".to_string(), "$".to_string()])
        );
        assert_eq!(
            args(KeyCode::Char(' '), KeyModifiers::NONE),
            Some(vec!["-l".to_string(), " ".to_string()])
        );
    }

    #[test]
    fn control_and_alt_chars_become_named_keys() {
        assert_eq!(
            args(KeyCode::Char('c'), KeyModifiers::CONTROL),
            Some(vec!["C-c".to_string()])
        );
        // Uppercase from a Shift+Ctrl combo still lowercases the base name.
        assert_eq!(
            args(KeyCode::Char('C'), KeyModifiers::CONTROL),
            Some(vec!["C-c".to_string()])
        );
        assert_eq!(
            args(KeyCode::Char('b'), KeyModifiers::ALT),
            Some(vec!["M-b".to_string()])
        );
    }

    #[test]
    fn special_keys_map_to_tmux_names() {
        assert_eq!(
            args(KeyCode::Enter, KeyModifiers::NONE),
            Some(vec!["Enter".to_string()])
        );
        assert_eq!(
            args(KeyCode::Esc, KeyModifiers::NONE),
            Some(vec!["Escape".to_string()])
        );
        assert_eq!(
            args(KeyCode::Backspace, KeyModifiers::NONE),
            Some(vec!["BSpace".to_string()])
        );
        assert_eq!(
            args(KeyCode::Up, KeyModifiers::NONE),
            Some(vec!["Up".to_string()])
        );
        assert_eq!(
            args(KeyCode::PageDown, KeyModifiers::NONE),
            Some(vec!["NPage".to_string()])
        );
        assert_eq!(
            args(KeyCode::F(5), KeyModifiers::NONE),
            Some(vec!["F5".to_string()])
        );
    }

    #[test]
    fn modifier_prefixes_apply_to_named_keys() {
        assert_eq!(
            args(KeyCode::Enter, KeyModifiers::ALT),
            Some(vec!["M-Enter".to_string()])
        );
        assert_eq!(
            args(KeyCode::Up, KeyModifiers::CONTROL),
            Some(vec!["C-Up".to_string()])
        );
    }

    #[test]
    fn ctrl_space_uses_the_space_key_name() {
        // A modified space must become "C-Space", never the malformed "C- ".
        assert_eq!(
            args(KeyCode::Char(' '), KeyModifiers::CONTROL),
            Some(vec!["C-Space".to_string()])
        );
        // An unmodified space is still sent literally.
        assert_eq!(
            args(KeyCode::Char(' '), KeyModifiers::NONE),
            Some(vec!["-l".to_string(), " ".to_string()])
        );
    }

    #[test]
    fn modified_punctuation_with_no_tmux_name_is_dropped() {
        // Ctrl/Alt + punctuation has no portable tmux key name; we drop it
        // rather than emit something tmux would reject.
        assert_eq!(args(KeyCode::Char(';'), KeyModifiers::CONTROL), None);
        assert_eq!(args(KeyCode::Char('/'), KeyModifiers::ALT), None);
    }

    #[test]
    fn unmappable_keys_are_ignored() {
        assert_eq!(args(KeyCode::Null, KeyModifiers::NONE), None);
    }
}
