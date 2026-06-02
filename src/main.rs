use std::io::{self, Write};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use crossterm::{
    event::{self, Event},
    execute,
    terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen},
};
use ratatui::{backend::CrosstermBackend, Terminal};

mod app;
mod hooks;
mod input;
mod session;
mod stats;
mod tmux;
mod ui;

use app::{App, InputMode};
use input::{Action, ComposeAction, FilterAction, InteractAction};

/// Command-line arguments. Parsed manually so we don't pull in clap for
/// five flags. The spec lists these five and nothing else.
struct Args {
    refresh: u64,
    preview_refresh: u64,
    port: u16,
    install_hook: bool,
    left_width: u16,
}

impl Args {
    fn parse() -> Result<Self> {
        // The session list is now a backstop behind the event-driven status
        // (hooks repaint immediately), so it can poll briskly without the
        // 2s lag that used to dominate non-selected rows.
        let mut refresh: u64 = 1000;
        let mut preview_refresh: u64 = 500;
        let mut port: u16 = 19836;
        let mut install_hook = false;
        let mut left_width: u16 = 30;

        let mut args = std::env::args().skip(1);
        while let Some(arg) = args.next() {
            match arg.as_str() {
                "--refresh" => {
                    refresh = args
                        .next()
                        .context("--refresh needs a value")?
                        .parse()
                        .context("--refresh must be a number of ms")?;
                }
                "--preview-refresh" => {
                    preview_refresh = args
                        .next()
                        .context("--preview-refresh needs a value")?
                        .parse()
                        .context("--preview-refresh must be a number of ms")?;
                }
                "--port" => {
                    port = args
                        .next()
                        .context("--port needs a value")?
                        .parse()
                        .context("--port must be a port number")?;
                }
                "--install-hook" => install_hook = true,
                "--left-width" => {
                    left_width = args
                        .next()
                        .context("--left-width needs a value")?
                        .parse()
                        .context("--left-width must be a percentage")?;
                }
                "--help" | "-h" => {
                    print_help();
                    std::process::exit(0);
                }
                other => anyhow::bail!("unknown argument: {other}"),
            }
        }

        if !(5..=95).contains(&left_width) {
            anyhow::bail!("--left-width must be between 5 and 95");
        }

        Ok(Self {
            refresh,
            preview_refresh,
            port,
            install_hook,
            left_width,
        })
    }
}

fn print_help() {
    println!("claude-watch — monitor Claude Code sessions in tmux");
    println!();
    println!("USAGE:");
    println!("    claude-watch [OPTIONS]");
    println!();
    println!("OPTIONS:");
    println!("    --refresh <ms>          Session list refresh interval [default: 1000]");
    println!("    --preview-refresh <ms>  Preview pane refresh interval [default: 500]");
    println!("    --port <num>            HTTP server port for permission hooks [default: 19836]");
    println!("    --install-hook          Install the Claude Code PermissionRequest hook");
    println!("    --left-width <pct>      Left column width as % of terminal [default: 30]");
    println!("    -h, --help              Print this help");
}

fn main() -> Result<()> {
    let args = Args::parse()?;

    if !tmux::is_available() {
        anyhow::bail!("claude-watch requires tmux. Install it and retry.");
    }

    if args.install_hook {
        prompt_hook_install(args.port)?;
    }

    let hook_rx = hooks::start_hook_server(args.port)?;

    // Restore the terminal on panic so the user isn't left with a broken
    // shell if something blows up mid-render.
    let default_panic = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let _ = restore_terminal();
        default_panic(info);
    }));

    let mut terminal = setup_terminal()?;
    let loop_result = run(
        &mut terminal,
        hook_rx,
        Duration::from_millis(args.refresh),
        Duration::from_millis(args.preview_refresh),
        args.left_width,
    );

    restore_terminal()?;
    loop_result
}

/// Prompt the user to install the Claude Code PermissionRequest hook.
/// Checks if already installed, shows what will change, and writes
/// only on explicit y/N confirmation.
fn prompt_hook_install(port: u16) -> Result<()> {
    let settings = hooks::settings_path();
    if hooks::is_hook_installed(&settings)? {
        return Ok(());
    }
    println!("claude-watch will install Claude Code hooks into:");
    println!("    {}", settings.display());
    println!();
    println!("Hooks installed (all POST to http://localhost:{port}):");
    println!("    PermissionRequest                        → /hooks/permission");
    println!("    SessionStart, SessionEnd, UserPromptSubmit,");
    println!("    PreToolUse, Stop, Notification,");
    println!("    PreCompact, PostCompact                  → /hooks/event");
    println!();
    println!("Re-running this is safe: prior claude-watch entries are replaced,");
    println!("unrelated hooks and settings are left untouched.");
    println!();
    print!("Install now? [y/N] ");
    io::stdout().flush()?;
    let mut input = String::new();
    io::stdin().read_line(&mut input)?;
    if !matches!(input.trim(), "y" | "Y" | "yes") {
        println!("Skipped. Re-run with --install-hook to try again.");
        return Ok(());
    }
    hooks::install_hook(port)?;
    println!("Hook installed.");
    Ok(())
}

fn setup_terminal() -> Result<Terminal<CrosstermBackend<io::Stdout>>> {
    enable_raw_mode()?;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen)?;
    let backend = CrosstermBackend::new(stdout);
    Ok(Terminal::new(backend)?)
}

fn restore_terminal() -> Result<()> {
    let mut stdout = io::stdout();
    execute!(stdout, LeaveAlternateScreen)?;
    disable_raw_mode()?;
    Ok(())
}

fn run(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    hook_rx: std::sync::mpsc::Receiver<hooks::HookMessage>,
    session_refresh_rate: Duration,
    preview_refresh_rate: Duration,
    left_width: u16,
) -> Result<()> {
    let mut app = App::new(session_refresh_rate, preview_refresh_rate);
    app.refresh_sessions();
    app.refresh_preview();

    while app.running {
        terminal.draw(|f| ui::render(f, &app, left_width))?;

        // Poll for input with a short timeout so we can still tick.
        if event::poll(Duration::from_millis(50))? {
            if let Event::Key(key) = event::read()? {
                match app.mode {
                    InputMode::Normal => match input::handle_key(key) {
                        Action::Quit => app.running = false,
                        Action::NextSession => app.next(),
                        Action::PrevSession => app.prev(),
                        Action::FirstSession => app.first(),
                        Action::LastSession => app.last(),
                        Action::Attach => app.attach(),
                        Action::Refresh => {
                            app.refresh_sessions();
                            app.refresh_preview();
                        }
                        Action::ScrollPreviewUp => app.scroll_preview_up(),
                        Action::ScrollPreviewDown => app.scroll_preview_down(),
                        Action::EnterCompose => app.enter_compose(),
                        Action::EnterInteract => app.enter_interact(),
                        Action::ApproveSelected => {
                            app.approve_selected();
                        }
                        Action::DenySelected => {
                            app.deny_selected();
                        }
                        Action::EnterFilter => app.enter_filter(),
                        Action::JumpAttention => app.jump_to_next_attention(),
                        Action::ShowHelp => app.enter_help(),
                        Action::None => {}
                    },
                    InputMode::Compose => match input::handle_compose_key(key) {
                        ComposeAction::Cancel => app.cancel_compose(),
                        ComposeAction::Submit => app.submit_compose(),
                        ComposeAction::Newline => app.insert_newline(),
                        ComposeAction::Forward(k) => app.forward_key(k),
                    },
                    InputMode::Filter => match input::handle_filter_key(key) {
                        FilterAction::Cancel => app.cancel_filter(),
                        FilterAction::Apply => app.apply_filter(),
                        FilterAction::Char(c) => app.filter_push(c),
                        FilterAction::Backspace => app.filter_pop(),
                    },
                    InputMode::Interact => match input::handle_interact_key(key) {
                        InteractAction::Exit => app.exit_interact(),
                        InteractAction::Forward(k) => app.forward_interact_key(k),
                    },
                    InputMode::Help => {
                        if input::handle_help_key(key) {
                            app.exit_help();
                        }
                    }
                }
            }
        }

        // Hook messages — approvals and lifecycle events — are produced
        // by the HTTP server thread. Both can warrant a terminal bell;
        // each ingest method returns whether this delivery is bell-worthy
        // (a genuinely new approval, an idle nudge, an attention notice).
        // The ingest calls only update the registry; we overlay the batch
        // onto the session rows once below so a burst of events triggers a
        // single re-derive while still repainting before the next draw.
        let mut got_hook = false;
        while let Ok(msg) = hook_rx.try_recv() {
            got_hook = true;
            let bell = match msg {
                hooks::HookMessage::Approval(req) => app.ingest_approval_request(req),
                hooks::HookMessage::Event(ev) => app.ingest_event(ev),
            };
            if bell {
                let _ = io::stdout().write_all(b"\x07");
                let _ = io::stdout().flush();
            }
        }
        if got_hook {
            app.apply_hook_updates();
        }

        let now = Instant::now();
        if now.duration_since(app.last_session_refresh) >= app.session_refresh_rate {
            app.refresh_sessions();
        }
        if now.duration_since(app.last_preview_refresh) >= app.effective_preview_rate() {
            app.refresh_preview();
        }
    }
    Ok(())
}
