//! The panel: terminal setup, the event loop, and the render cadence.

pub mod dialogs;
pub mod editor;
pub mod input;
pub mod keys;
pub mod logs;
pub mod state;
pub mod table;
pub mod theme;
pub mod view;

use std::io;
use std::path::PathBuf;
use std::sync::Once;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crossterm::event::{self, DisableBracketedPaste, EnableBracketedPaste, Event, KeyEventKind};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;

use crate::error::Result;
use state::App;

const EVENT_POLL: Duration = Duration::from_millis(100);
const LOG_REFRESH: Duration = Duration::from_millis(500);
/// Uptimes and retry countdowns tick in seconds, so one repaint a second is
/// enough when nothing else happens.
const IDLE_REPAINT: Duration = Duration::from_secs(1);

static TERMINAL_ACTIVE: AtomicBool = AtomicBool::new(false);
static PANIC_HOOK: Once = Once::new();

struct TerminalGuard {
    active: bool,
}

impl TerminalGuard {
    fn install() -> Self {
        PANIC_HOOK.call_once(|| {
            let previous = std::panic::take_hook();
            std::panic::set_hook(Box::new(move |info| {
                if TERMINAL_ACTIVE.swap(false, Ordering::SeqCst) {
                    let _ = restore();
                }
                previous(info);
            }));
        });
        TERMINAL_ACTIVE.store(true, Ordering::SeqCst);
        TerminalGuard { active: true }
    }

    fn finish(mut self) -> Result<()> {
        self.active = false;
        if TERMINAL_ACTIVE.swap(false, Ordering::SeqCst) {
            restore()?;
        }
        Ok(())
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        if self.active && TERMINAL_ACTIVE.swap(false, Ordering::SeqCst) {
            let _ = restore();
        }
    }
}

/// Runs the interactive terminal panel until the user quits or a termination
/// signal arrives. Running forwards outlive the panel.
///
/// # Errors
/// Returns an error if config loading, runtime directory setup, terminal
/// setup/teardown, or drawing fails.
pub fn run(path: PathBuf) -> Result<i32> {
    let mut app = App::new(path)?;
    crate::report::install_signal_handlers();
    let (mut terminal, guard) = match enter() {
        Ok(pair) => pair,
        Err(e) => {
            app.release_forwarding();
            return Err(e);
        }
    };
    let outcome = event_loop(&mut terminal, &mut app);
    let restored = guard.finish();
    app.release_forwarding();
    outcome?;
    restored?;
    Ok(0)
}

fn enter() -> Result<(Terminal<CrosstermBackend<io::Stdout>>, TerminalGuard)> {
    enable_raw_mode()?;
    let guard = TerminalGuard::install();
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen, EnableBracketedPaste)?;
    let mut terminal = Terminal::new(CrosstermBackend::new(stdout))?;
    terminal.clear()?;
    Ok((terminal, guard))
}

fn restore() -> Result<()> {
    let raw = disable_raw_mode();
    let screen = execute!(io::stdout(), LeaveAlternateScreen, DisableBracketedPaste);
    raw?;
    screen?;
    Ok(())
}

fn event_loop(terminal: &mut Terminal<CrosstermBackend<io::Stdout>>, app: &mut App) -> Result<()> {
    let mut next_log = Instant::now();
    let mut next_repaint = Instant::now();
    let mut redraw = true;
    loop {
        if crate::report::take_signal() {
            app.quit = true;
            return Ok(());
        }
        if redraw {
            terminal.draw(|frame| view::draw(frame, app))?;
            redraw = false;
        }

        if event::poll(EVENT_POLL)? {
            match event::read()? {
                Event::Key(key) if key.kind == KeyEventKind::Press => {
                    keys::handle(app, key);
                    redraw = true;
                }
                Event::Paste(text) => {
                    keys::handle_paste(app, &text);
                    redraw = true;
                }
                _ => {}
            }
        }
        let events = app.drain_events();
        redraw |= events > 0;

        let now = Instant::now();
        if now >= next_log {
            let log_before = app.log.clone();
            app.refresh_log();
            redraw |= app.log != log_before;
            next_log = now + LOG_REFRESH;
        }
        if now >= next_repaint {
            redraw = true;
            next_repaint = now + IDLE_REPAINT;
        }
        if app.quit {
            return Ok(());
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    use super::keys;
    use super::state::{App, Editor, Mode};
    use super::view;
    use crate::config::Config;
    use crate::forward::{Direction, ForwardSpec};
    use crate::runtime::RuntimeDir;
    use crate::sessions::Status;

    fn spec(pattern: &str) -> ForwardSpec {
        let args = vec![pattern.to_string()];
        ForwardSpec::parse_all(&args, Direction::Local)
            .unwrap()
            .remove(0)
    }

    /// A panel with rows but no engine, so a draw cannot touch ssh.
    fn panel(rows: &[&str]) -> (App, crate::test_support::TempDir) {
        let dir = crate::test_support::TempDir::new("tui");
        let mut config = Config::default();
        for pattern in rows {
            config.upsert(spec(pattern), true);
        }
        let app = App {
            config,
            path: dir.path().join("config.toml"),
            runtime: RuntimeDir::at(dir.path().join("rt")),
            statuses: HashMap::new(),
            selected: 0,
            mode: Mode::Normal,
            message: None,
            filter: String::new(),
            filtering: false,
            log: Vec::new(),
            sessions: None,
            quit: false,
        };
        (app, dir)
    }

    fn screen(app: &mut App, width: u16, height: u16) -> String {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal.draw(|frame| view::draw(frame, app)).unwrap();
        let buffer = terminal.backend().buffer();
        let mut text = String::new();
        for y in 0..buffer.area.height {
            for x in 0..buffer.area.width {
                text.push_str(buffer[(x, y)].symbol());
            }
            text.push('\n');
        }
        text
    }

    #[test]
    fn empty_panel_explains_how_to_add_a_row() {
        let (mut app, _dir) = panel(&[]);
        let text = screen(&mut app, 90, 24);
        assert!(text.contains("No forwards yet"), "{text}");
        assert!(text.contains("host:8000"), "{text}");
    }

    #[test]
    fn table_shows_rows_status_and_key_hints() {
        let (mut app, _dir) = panel(&["alpha:8000", "8001:beta:8080"]);
        app.statuses.insert(
            spec("alpha:8000"),
            Status::Up {
                since: std::time::SystemTime::now(),
            },
        );
        let text = screen(&mut app, 100, 30);
        assert!(text.contains("alpha"), "{text}");
        assert!(text.contains(":8000"), "{text}");
        assert!(text.contains("beta:8080"), "{text}");
        assert!(text.contains("up"), "{text}");
        assert!(text.contains("stopped"), "{text}");
        assert!(text.contains("restart"), "{text}");
    }

    #[test]
    fn narrow_terminal_keeps_state_and_all_hints_visible() {
        let (mut app, _dir) = panel(&["very-long-hostname.internal:8000"]);
        app.statuses.insert(
            spec("very-long-hostname.internal:8000"),
            Status::Up {
                since: std::time::SystemTime::now(),
            },
        );
        let text_80 = screen(&mut app, 80, 24);
        assert!(text_80.contains("up"), "{text_80}");
        for binding in super::keys::BINDINGS {
            if let Some(label) = binding.bar {
                assert!(text_80.contains(label), "missing {label} in:\n{text_80}");
            }
        }

        let text_60 = screen(&mut app, 60, 20);
        assert!(text_60.contains("up"), "{text_60}");
        assert!(text_60.contains("q quit"), "{text_60}");

        app.error("SAVE_ERR_VISIBLE");
        let text_20 = screen(&mut app, 20, 10);
        assert!(
            text_20.contains("SAVE_ERR_VISIBLE"),
            "detail line must stay visible on 20x10:\n{text_20}"
        );
        assert!(
            text_20.contains("up"),
            "State must stay visible:\n{text_20}"
        );
    }

    #[test]
    fn cjk_hostname_renders_with_state_visible() {
        let (mut app, _dir) = panel(&["开发测试机:8000"]);
        app.statuses.insert(
            spec("开发测试机:8000"),
            Status::Up {
                since: std::time::SystemTime::now(),
            },
        );
        let text = screen(&mut app, 80, 24);
        assert!(text.contains("up"), "{text}");
    }

    #[test]
    fn editor_overlay_shows_the_pattern_and_errors() {
        let (mut app, _dir) = panel(&[]);
        app.mode = Mode::Editor(Editor {
            input: super::input::TextInput::new("alpha:8x"),
            direction: Direction::Remote,
            original: None,
            error: Some("invalid port '8x'".into()),
        });
        let text = screen(&mut app, 100, 30);
        assert!(text.contains("new forward"), "{text}");
        assert!(text.contains("alpha:8x"), "{text}");
        assert!(text.contains("remote"), "{text}");
        assert!(text.contains("invalid port '8x'"), "{text}");
    }

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn text(value: &str) -> Vec<KeyEvent> {
        value
            .chars()
            .map(|c| KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE))
            .collect()
    }

    #[test]
    fn typing_edits_at_the_cursor() {
        let (mut app, _dir) = panel(&[]);
        app.new_editor();
        for event in text("8000") {
            keys::handle(&mut app, event);
        }
        keys::handle(&mut app, key(KeyCode::Home));
        for event in text("alpha:") {
            keys::handle(&mut app, event);
        }
        keys::handle(&mut app, key(KeyCode::End));
        keys::handle(&mut app, key(KeyCode::Left));
        keys::handle(&mut app, key(KeyCode::Delete));
        match &app.mode {
            Mode::Editor(editor) => assert_eq!(editor.input.value(), "alpha:800"),
            _ => panic!("editor must stay open"),
        }
    }

    #[test]
    fn pasting_a_list_reaches_the_editor_in_one_piece() {
        let (mut app, _dir) = panel(&[]);
        app.new_editor();
        keys::handle_paste(&mut app, "alpha:8005,9200,16379\n");
        match &app.mode {
            Mode::Editor(editor) => assert_eq!(editor.input.value(), "alpha:8005,9200,16379"),
            _ => panic!("editor must stay open"),
        }
        app.save_editor();
        assert_eq!(app.config.forward.len(), 3);
    }

    #[test]
    fn q_quits_without_asking_even_with_forwards_running() {
        let (mut app, _dir) = panel(&["alpha:8000"]);
        app.statuses.insert(
            spec("alpha:8000"),
            Status::Up {
                since: std::time::SystemTime::now(),
            },
        );
        keys::handle(&mut app, key(KeyCode::Char('q')));
        assert!(app.quit);
        assert!(matches!(app.mode, Mode::Normal));
    }

    #[test]
    fn pasting_into_the_filter_filters_and_shows_caret() {
        let (mut app, _dir) = panel(&["alpha:8000", "beta:9000"]);
        app.filtering = true;
        keys::handle_paste(&mut app, " beta ");
        assert_eq!(app.filter, "beta");
        assert_eq!(app.visible().len(), 1);
        let text = screen(&mut app, 90, 24);
        assert!(text.contains("/beta▏"), "{text}");

        app.filter = "x".repeat(40);
        let narrow = screen(&mut app, 20, 10);
        assert!(narrow.contains('▏'), "caret must stay visible:\n{narrow}");
    }

    #[test]
    fn c_clears_status_and_ctrl_c_quits_from_overlays() {
        let (mut app, _dir) = panel(&["alpha:8000"]);
        app.info("hello");
        keys::handle(&mut app, key(KeyCode::Char('c')));
        assert!(app.message.is_none());

        app.new_editor();
        keys::handle(
            &mut app,
            KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
        );
        assert!(app.quit);
    }

    #[test]
    fn capital_r_restarts_every_row() {
        let (mut app, _dir) = panel(&["alpha:8000", "beta:9000"]);
        app.config.forward[1].enabled = false;
        keys::handle(&mut app, key(KeyCode::Char('R')));
        assert!(app.config.forward.iter().all(|entry| entry.enabled));
    }

    #[test]
    fn modified_letters_do_not_reach_single_letter_actions() {
        let (mut app, _dir) = panel(&["alpha:8000"]);
        keys::handle(
            &mut app,
            KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL),
        );
        assert!(app.message.is_none(), "ctrl+r must not restart the row");
        keys::handle(
            &mut app,
            KeyEvent::new(KeyCode::Char('q'), KeyModifiers::ALT),
        );
        assert!(!app.quit, "alt+q must not quit");
    }

    #[test]
    fn help_overlay_lists_the_keys() {
        let (mut app, _dir) = panel(&["alpha:8000"]);
        app.mode = Mode::Help;
        let text = screen(&mut app, 100, 34);
        assert!(text.contains("restart the selected forward"), "{text}");
        assert!(text.contains("clear status message"), "{text}");
    }
}
