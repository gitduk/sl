//! Panel state: the rows on screen, what the engine says about them, and the
//! one overlay that is open.

use std::collections::HashMap;
use std::path::PathBuf;
use std::time::Duration;

use crate::config::{Config, Entry};
use crate::error::Result;
use crate::forward::{Direction, ForwardSpec};
use crate::runtime::RuntimeDir;
use crate::sessions::{EngineConfig, Sessions, Status};

use super::input::TextInput;

pub enum Mode {
    Normal,
    Editor(Editor),
    Confirm(Confirm),
    Help,
}

pub struct Editor {
    pub input: TextInput,
    pub direction: Direction,
    /// The row being edited, when this is not a fresh row.
    pub original: Option<ForwardSpec>,
    pub error: Option<String>,
}

impl Editor {
    #[must_use]
    pub fn for_spec(original: Option<ForwardSpec>) -> Self {
        let (pattern, direction) = match &original {
            Some(spec) => (spec.pattern(), spec.direction),
            None => (String::new(), Direction::Local),
        };
        Editor {
            input: TextInput::new(&pattern),
            direction,
            original,
            error: None,
        }
    }
}

pub enum Confirm {
    Delete(ForwardSpec),
}

pub struct Message {
    pub text: String,
    pub level: Level,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Level {
    Info,
    Success,
    Error,
}

pub struct App {
    pub config: Config,
    pub path: PathBuf,
    pub runtime: RuntimeDir,
    pub statuses: HashMap<ForwardSpec, Status>,
    pub selected: usize,
    pub mode: Mode,
    pub message: Option<Message>,
    pub filter: String,
    pub filtering: bool,
    pub log: Vec<String>,
    pub sessions: Option<Sessions>,
    pub quit: bool,
}

impl App {
    /// Loads config, adopts any live forwards, and starts the session engine.
    ///
    /// # Errors
    /// Returns an error if config loading, runtime directory setup, or engine
    /// startup fails.
    pub fn new(path: PathBuf) -> Result<App> {
        let config = Config::load(&path)?;
        let runtime = RuntimeDir::resolve()?;
        let mut app = App {
            config,
            path,
            runtime,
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
        let _ = app.runtime.prune_dead();
        app.start_engine()?;
        app.drain_events();
        app.refresh_log();
        Ok(app)
    }

    fn start_engine(&mut self) -> Result<()> {
        self.prime_statuses();
        let rows: Vec<(ForwardSpec, bool)> = self
            .config
            .forward
            .iter()
            .map(|entry| (entry.spec.clone(), entry.enabled))
            .collect();
        let cfg =
            EngineConfig::new(self.config.options.clone(), self.runtime.clone()).batch_mode(true);
        self.sessions = Some(Sessions::start(rows, cfg)?);
        Ok(())
    }

    /// Seeds each row with the state it is really in, read from the runtime
    /// records: a forward a previous panel left running is already up, so the
    /// first frame never shows a placeholder for it.
    fn prime_statuses(&mut self) {
        let seeded: Vec<(ForwardSpec, Status)> = self
            .config
            .forward
            .iter()
            .filter(|entry| !self.statuses.contains_key(&entry.spec))
            .map(|entry| {
                let status = match crate::sessions::adopted(&self.runtime, &entry.spec) {
                    Some(record) => Status::Up {
                        since: std::time::UNIX_EPOCH + Duration::from_secs(record.started_at),
                    },
                    None if entry.enabled => Status::Starting,
                    None => Status::Stopped,
                };
                (entry.spec.clone(), status)
            })
            .collect();
        self.statuses.extend(seeded);
    }

    /// Applies every queued engine event; returns how many arrived, which is
    /// also "the screen is now stale" for the caller.
    pub fn drain_events(&mut self) -> usize {
        let Some(sessions) = &self.sessions else {
            return 0;
        };
        let mut applied = 0;
        while let Ok(event) = sessions.events().try_recv() {
            self.statuses.insert(event.spec, event.status);
            applied += 1;
        }
        applied
    }

    #[must_use]
    pub fn status_ref(&self, spec: &ForwardSpec) -> Option<&Status> {
        self.statuses.get(spec)
    }

    #[must_use]
    pub fn status_of(&self, spec: &ForwardSpec) -> Status {
        self.statuses.get(spec).cloned().unwrap_or(Status::Stopped)
    }

    pub fn refresh_log(&mut self) {
        self.log = match self.selected_row() {
            Some(row) => self.runtime.log_tail(&row.spec, 200),
            None => Vec::new(),
        };
    }

    fn matches_filter(entry: &Entry, needle: &str) -> bool {
        if needle.is_empty() {
            return true;
        }
        let spec = &entry.spec;
        spec.host.as_str().to_lowercase().contains(needle)
            || spec.entry.to_string().contains(needle)
            || spec.target.to_string().contains(needle)
    }

    /// Rows in table order: host, then listen port, both ascending.
    #[must_use]
    pub fn visible(&self) -> Vec<usize> {
        let needle = self.filter.to_lowercase();
        let mut rows: Vec<usize> = self
            .config
            .forward
            .iter()
            .enumerate()
            .filter(|(_, entry)| Self::matches_filter(entry, &needle))
            .map(|(idx, _)| idx)
            .collect();
        rows.sort_by(|&a, &b| {
            let (a, b) = (&self.config.forward[a].spec, &self.config.forward[b].spec);
            a.host
                .cmp(&b.host)
                .then_with(|| a.entry.cmp(&b.entry))
                .then_with(|| a.direction.cmp(&b.direction))
        });
        rows
    }

    #[must_use]
    pub fn selected_row(&self) -> Option<&Entry> {
        let visible = self.visible();
        visible
            .get(self.selected)
            .and_then(|idx| self.config.forward.get(*idx))
    }

    fn clamp_selection(&mut self) {
        let count = self.visible().len();
        if self.selected + 1 > count {
            self.selected = count.saturating_sub(1);
        }
    }

    pub fn move_selection(&mut self, delta: isize) {
        let count = self.visible().len();
        if count == 0 {
            self.selected = 0;
            return;
        }
        self.selected = self.selected.saturating_add_signed(delta).min(count - 1);
        self.refresh_log();
    }

    pub fn select(&mut self, index: usize) {
        let count = self.visible().len();
        self.selected = if count == 0 { 0 } else { index.min(count - 1) };
        self.refresh_log();
    }

    pub fn info(&mut self, text: impl Into<String>) {
        self.message = Some(Message {
            text: text.into(),
            level: Level::Info,
        });
    }

    pub fn success(&mut self, text: impl Into<String>) {
        self.message = Some(Message {
            text: text.into(),
            level: Level::Success,
        });
    }

    pub fn error(&mut self, text: impl Into<String>) {
        self.message = Some(Message {
            text: text.into(),
            level: Level::Error,
        });
    }

    /// Validates and writes `next` before touching in-memory config, keeping
    /// disk, UI state, and engine aligned when saving fails.
    fn write_config(&self, next: &Config) -> std::result::Result<(), String> {
        next.validate().map_err(|e| e.to_string())?;
        next.save(&self.path)
            .map_err(|e| format!("cannot save config: {e}"))
    }

    fn save_config(&mut self, next: &Config) -> bool {
        match self.write_config(next) {
            Ok(()) => true,
            Err(message) => {
                self.error(message);
                false
            }
        }
    }

    fn clear_row_state(&mut self, spec: &ForwardSpec) {
        self.statuses.remove(spec);
        // When the engine is running, `supervise` removes the record and log
        // after the child actually exits so quitting early never orphans ssh.
        if self.sessions.is_none() {
            if let Err(e) = self.runtime.remove_record(spec) {
                self.error(format!("cannot remove record: {e}"));
            }
            if let Err(e) = self.runtime.remove_log(spec) {
                self.error(format!("cannot remove log: {e}"));
            }
        }
    }

    /// Writes `enabled` for these rows and saves the config transactionally.
    fn persist_enabled(&mut self, specs: &[ForwardSpec], run: bool) -> bool {
        let mut next = self.config.clone();
        for spec in specs {
            if let Some(entry) = next.forward.iter_mut().find(|e| &e.spec == spec) {
                entry.enabled = run;
            }
        }
        if !self.save_config(&next) {
            return false;
        }
        self.config = next;
        true
    }

    /// Writes `enabled` for these rows, saves the config, and tells the engine.
    /// Returns false when saving fails (leaving the error message intact).
    fn apply_enabled(&mut self, specs: &[ForwardSpec], run: bool) -> bool {
        if !self.persist_enabled(specs, run) {
            return false;
        }
        if let Some(sessions) = &self.sessions {
            for spec in specs {
                sessions.set_running(spec, run);
            }
        }
        self.clamp_selection();
        true
    }

    pub fn toggle_selected(&mut self) {
        let Some(entry) = self.selected_row().cloned() else {
            return;
        };
        let run = !entry.enabled;
        if self.apply_enabled(std::slice::from_ref(&entry.spec), run) {
            self.info(format!(
                "{} {}",
                if run { "started" } else { "stopped" },
                entry.spec
            ));
        }
    }

    pub fn restart_selected(&mut self) {
        let Some(entry) = self.selected_row().cloned() else {
            return;
        };
        if self.restart(std::slice::from_ref(&entry.spec)) {
            self.success(format!("restarting {}", entry.spec));
        }
    }

    pub fn restart_all(&mut self) {
        let specs = self.all_specs();
        if specs.is_empty() {
            return;
        }
        if self.restart(&specs) {
            self.success(format!("restarting {} rows", specs.len()));
        }
    }

    /// Enables these rows and asks the engine for a fresh child each; `Restart`
    /// alone starts a stopped row. False when the save fails, error kept.
    fn restart(&mut self, specs: &[ForwardSpec]) -> bool {
        if !self.persist_enabled(specs, true) {
            return false;
        }
        if let Some(sessions) = &self.sessions {
            for spec in specs {
                sessions.restart(spec);
            }
        }
        self.clamp_selection();
        true
    }

    /// Every configured row's spec, hidden ones included.
    fn all_specs(&self) -> Vec<ForwardSpec> {
        self.config
            .forward
            .iter()
            .map(|entry| entry.spec.clone())
            .collect()
    }

    pub fn set_all(&mut self, run: bool) {
        let specs = self.all_specs();
        if self.apply_enabled(&specs, run) {
            self.info(if run {
                "started all rows"
            } else {
                "stopped all rows"
            });
        }
    }

    pub fn request_delete(&mut self) {
        let Some(row) = self.selected_row().cloned() else {
            return;
        };
        self.mode = Mode::Confirm(Confirm::Delete(row.spec));
    }

    pub fn delete_row(&mut self, spec: &ForwardSpec) {
        let mut next = self.config.clone();
        next.remove(spec);
        if !self.save_config(&next) {
            return;
        }
        self.config = next;
        if let Some(sessions) = &self.sessions {
            sessions.remove(spec);
        }
        self.clear_row_state(spec);
        self.clamp_selection();
        self.refresh_log();
        self.success(format!("removed {spec}"));
    }

    pub fn test_selected(&mut self) {
        let Some(row) = self.selected_row().cloned() else {
            return;
        };
        match row.spec.direction {
            Direction::Local => {
                let addr = std::net::SocketAddr::from(([127, 0, 0, 1], row.spec.entry.get()));
                let probe = std::net::TcpStream::connect_timeout(&addr, Duration::from_millis(250));
                match probe {
                    Ok(_) => self.success(format!("127.0.0.1:{} is listening", row.spec.entry)),
                    Err(e) => {
                        self.error(format!("127.0.0.1:{} not listening: {e}", row.spec.entry));
                    }
                }
            }
            Direction::Remote => {
                self.info("remote rows: the state shown is what ssh reports");
            }
        }
    }

    /// Opens the editor on the selected row, or empty when nothing is selected.
    pub fn open_editor(&mut self) {
        let original = self.selected_row().map(|entry| entry.spec.clone());
        self.mode = Mode::Editor(Editor::for_spec(original));
    }

    pub fn new_editor(&mut self) {
        self.mode = Mode::Editor(Editor::for_spec(None));
    }

    /// Parses the editor's pattern line with the parser the CLI uses and
    /// applies every row it expands to; a rejection changes nothing.
    pub fn save_editor(&mut self) {
        let Mode::Editor(editor) = &self.mode else {
            return;
        };
        let patterns = vec![editor.input.value().trim().to_string()];
        let direction = editor.direction;
        let original = editor.original.clone();
        let specs = match ForwardSpec::parse_all(&patterns, direction) {
            Ok(specs) => specs,
            Err(e) => return self.editor_error(e.to_string()),
        };
        if original.is_some() && specs.len() > 1 {
            return self.editor_error(
                "editing one row takes one pattern; press a to add several".to_string(),
            );
        }

        let mut next = self.config.clone();
        if let Some(old) = &original
            && !specs.contains(old)
        {
            next.remove(old);
        }
        for spec in &specs {
            next.upsert(spec.clone(), true);
        }
        if let Err(message) = self.write_config(&next) {
            return self.editor_error(message);
        }

        self.config = next;
        let replaced = original.as_ref().filter(|old| !specs.contains(old));
        if let Some(old) = replaced {
            if let Some(sessions) = &self.sessions {
                sessions.replace(old, specs.clone());
            }
            self.clear_row_state(old);
        } else if let Some(sessions) = &self.sessions {
            for spec in &specs {
                sessions.set_running(spec, true);
            }
        }

        self.mode = Mode::Normal;
        let first = specs[0].clone();
        let visible = self.visible();
        let first_visible = specs.iter().find_map(|spec| {
            let idx = self.config.position(spec)?;
            visible.iter().position(|&pos| pos == idx)
        });
        let hidden = if let Some(pos) = first_visible {
            self.selected = pos;
            false
        } else {
            self.clamp_selection();
            !self.filter.is_empty()
        };
        self.refresh_log();
        let mut message = match specs.len() {
            1 => format!("saved {first}"),
            count => format!("saved {count} rows for {}", first.host),
        };
        if hidden {
            message.push_str(" (hidden by filter)");
        }
        self.success(message);
    }

    fn editor_error(&mut self, message: String) {
        if let Mode::Editor(editor) = &mut self.mode {
            editor.error = Some(message);
        }
    }

    /// Forwards outlive the panel: quitting leaves them running for the next
    /// panel to adopt.
    pub fn release_forwarding(&mut self) {
        if let Some(sessions) = self.sessions.take() {
            sessions.release();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::process::CommandExt;
    use std::time::SystemTime;

    use super::*;
    use crate::forward::ForwardSpec;
    use crate::runtime::SessionRecord;
    use crate::test_support::TempDir;

    fn spec(pattern: &str) -> ForwardSpec {
        let args = vec![pattern.to_string()];
        ForwardSpec::parse_all(&args, Direction::Local)
            .unwrap()
            .remove(0)
    }

    fn app_with(rows: &[(&str, bool)]) -> (App, TempDir) {
        let dir = TempDir::new("app");
        let mut config = Config::default();
        for (pattern, enabled) in rows {
            config.upsert(spec(pattern), *enabled);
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

    #[test]
    fn first_paint_shows_what_the_engine_is_about_to_do() {
        let (mut app, _dir) = app_with(&[("alpha:8000", true), ("beta:9000", false)]);
        app.prime_statuses();
        assert!(matches!(
            app.status_of(&spec("alpha:8000")),
            Status::Starting
        ));
        assert!(matches!(app.status_of(&spec("beta:9000")), Status::Stopped));

        app.statuses.insert(
            spec("alpha:8000"),
            Status::Up {
                since: SystemTime::now(),
            },
        );
        app.prime_statuses();
        assert!(
            app.status_of(&spec("alpha:8000")).is_up(),
            "priming must not overwrite a known status"
        );
    }

    #[test]
    fn first_paint_reads_a_running_tunnel_from_its_record() {
        let (mut app, _dir) = app_with(&[("alpha:8000", true)]);
        let live = spec("alpha:8000");
        let mut stand_in = std::process::Command::new("yes")
            .arg0("ssh")
            .args([
                "--",
                live.direction.mode_flag(),
                &live.forward_arg(),
                "--",
                live.host.as_str(),
            ])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("spawns yes");
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while !crate::runtime::process_carries_forward(stand_in.id(), &live)
            && std::time::Instant::now() < deadline
        {
            std::thread::sleep(Duration::from_millis(20));
        }
        app.runtime
            .write_record(&SessionRecord {
                spec: live.clone(),
                ssh_pid: stand_in.id(),
                started_at: 1_700_000_000,
            })
            .unwrap();

        app.prime_statuses();
        match app.status_of(&live) {
            Status::Up { since } => assert_eq!(
                since
                    .duration_since(std::time::UNIX_EPOCH)
                    .expect("epoch")
                    .as_secs(),
                1_700_000_000
            ),
            other => panic!("a running tunnel must prime as up: {other:?}"),
        }

        let _ = stand_in.kill();
        let _ = stand_in.wait();
    }

    #[test]
    fn filter_keeps_matching_rows_selectable() {
        let (mut app, _dir) = app_with(&[("alpha:8000", true), ("beta:9000", true)]);
        assert_eq!(app.visible().len(), 2);
        app.filter = "90".into();
        assert_eq!(app.visible(), vec![1]);
        app.select(5);
        assert_eq!(app.selected, 0);
        assert_eq!(app.selected_row().unwrap().spec, spec("beta:9000"));
    }

    #[test]
    fn rows_sort_by_host_then_listen_port() {
        let (app, _dir) = app_with(&[
            ("alpha:10000", true),
            ("beta:9000", true),
            ("alpha:8000", true),
            ("beta:1000", true),
        ]);
        let rows: Vec<ForwardSpec> = app
            .visible()
            .iter()
            .map(|&idx| app.config.forward[idx].spec.clone())
            .collect();
        assert_eq!(
            rows,
            vec![
                spec("alpha:8000"),
                spec("alpha:10000"),
                spec("beta:1000"),
                spec("beta:9000")
            ]
        );
    }

    #[test]
    fn status_falls_back_to_stopped() {
        let (app, _dir) = app_with(&[("alpha:8000", true)]);
        assert!(matches!(
            app.status_of(&spec("alpha:8000")),
            Status::Stopped
        ));
    }

    #[test]
    fn restart_all_enables_every_row() {
        let (mut app, _dir) = app_with(&[("alpha:8000", false), ("beta:9000", false)]);
        app.restart_all();
        assert!(app.config.forward.iter().all(|entry| entry.enabled));
        assert!(app.message.is_some(), "the restart is reported");
    }

    #[test]
    fn restart_all_with_no_rows_reports_nothing() {
        let (mut app, _dir) = app_with(&[]);
        app.restart_all();
        assert!(app.message.is_none());
    }

    #[test]
    fn editor_rejects_bad_pattern_without_touching_config() {
        let (mut app, _dir) = app_with(&[]);
        app.mode = Mode::Editor(Editor {
            input: TextInput::new("alpha:x"),
            direction: Direction::Local,
            original: None,
            error: None,
        });
        app.save_editor();
        assert!(app.config.forward.is_empty());
        match &app.mode {
            Mode::Editor(editor) => assert!(editor.error.is_some()),
            _ => panic!("editor must stay open on a bad pattern"),
        }
    }

    #[test]
    fn editor_expands_a_comma_list_into_one_row_per_port() {
        let (mut app, _dir) = app_with(&[]);
        app.mode = Mode::Editor(Editor {
            input: TextInput::new("alpha:8005,9200,16379,19530,4000,3021,8006,10001"),
            direction: Direction::Local,
            original: None,
            error: None,
        });
        app.save_editor();
        let ports: Vec<u16> = app
            .config
            .forward
            .iter()
            .map(|entry| entry.spec.entry.get())
            .collect();
        assert_eq!(
            ports,
            vec![8005, 9200, 16379, 19530, 4000, 3021, 8006, 10001]
        );
        assert!(matches!(app.mode, Mode::Normal));
        assert_eq!(Config::load(&app.path).unwrap().forward.len(), 8);
    }

    #[test]
    fn editing_one_row_refuses_a_comma_list() {
        let (mut app, _dir) = app_with(&[("alpha:8000", true)]);
        let original = app.config.forward[0].spec.clone();
        app.mode = Mode::Editor(Editor {
            input: TextInput::new("alpha:8000,8001"),
            direction: Direction::Local,
            original: Some(original),
            error: None,
        });
        app.save_editor();
        assert_eq!(app.config.forward.len(), 1);
        match &app.mode {
            Mode::Editor(editor) => {
                let error = editor.error.as_deref().unwrap_or_default();
                assert!(error.contains("press a"), "{error}");
            }
            _ => panic!("editor must stay open"),
        }
    }

    #[test]
    fn editor_refuses_a_port_conflict_and_stays_open() {
        let (mut app, _dir) = app_with(&[("alpha:8000", true)]);
        app.mode = Mode::Editor(Editor {
            input: TextInput::new("beta:8000"),
            direction: Direction::Local,
            original: None,
            error: None,
        });
        app.save_editor();
        assert_eq!(app.config.forward.len(), 1);
        match &app.mode {
            Mode::Editor(editor) => {
                let error = editor.error.as_deref().unwrap_or_default();
                assert!(error.contains("127.0.0.1:8000"), "{error}");
            }
            _ => panic!("editor must stay open on a conflict"),
        }
    }

    #[test]
    fn save_failure_keeps_in_memory_config_unchanged() {
        let (mut app, dir) = app_with(&[("alpha:8000", true)]);
        let bad_path = dir.path().join("is-a-dir");
        std::fs::create_dir_all(&bad_path).unwrap();
        app.path = bad_path;

        app.mode = Mode::Editor(Editor {
            input: TextInput::new("beta:9000"),
            direction: Direction::Local,
            original: None,
            error: None,
        });
        app.save_editor();
        assert_eq!(app.config.forward.len(), 1);
        assert!(matches!(app.mode, Mode::Editor(_)));

        app.delete_row(&spec("alpha:8000"));
        assert_eq!(app.config.forward.len(), 1);
        assert_eq!(app.message.as_ref().unwrap().level, Level::Error);

        app.message = None;
        app.toggle_selected();
        assert!(app.config.forward[0].enabled);
        assert_eq!(app.message.as_ref().unwrap().level, Level::Error);

        app.message = None;
        app.set_all(false);
        assert!(app.config.forward[0].enabled);
        assert_eq!(app.message.as_ref().unwrap().level, Level::Error);

        app.message = None;
        app.restart_selected();
        assert_eq!(app.message.as_ref().unwrap().level, Level::Error);

        app.message = None;
        app.restart_all();
        assert_eq!(app.message.as_ref().unwrap().level, Level::Error);
    }

    #[test]
    fn editing_row_out_of_filter_clamps_selection() {
        let (mut app, _dir) = app_with(&[("alpha:8000", true), ("beta:8000", true)]);
        app.filter = "8000".into();
        app.select(1);
        let original = app.selected_row().unwrap().spec.clone();
        app.mode = Mode::Editor(Editor {
            input: TextInput::new("beta:9000"),
            direction: Direction::Local,
            original: Some(original),
            error: None,
        });
        app.save_editor();
        assert_eq!(app.selected, 0);
        assert_eq!(app.selected_row().unwrap().spec, spec("alpha:8000"));
        assert!(
            app.message
                .as_ref()
                .unwrap()
                .text
                .contains("hidden by filter")
        );
    }

    #[test]
    fn multi_row_save_with_one_visible_row_is_not_marked_hidden() {
        let (mut app, _dir) = app_with(&[]);
        app.filter = "9000".into();
        app.mode = Mode::Editor(Editor {
            input: TextInput::new("beta:8000,9000"),
            direction: Direction::Local,
            original: None,
            error: None,
        });
        app.save_editor();
        let text = &app.message.as_ref().unwrap().text;
        assert!(!text.contains("hidden by filter"), "{text}");
        assert_eq!(app.selected_row().unwrap().spec, spec("beta:9000"));
    }

    #[test]
    fn delete_row_removes_record_and_log() {
        let (mut app, _dir) = app_with(&[("alpha:8000", true)]);
        let row = spec("alpha:8000");
        app.runtime
            .write_record(&SessionRecord {
                spec: row.clone(),
                ssh_pid: 42,
                started_at: 1,
            })
            .unwrap();
        std::fs::write(app.runtime.log_path(&row), b"old error\n").unwrap();

        app.delete_row(&row);
        assert!(app.config.forward.is_empty());
        assert!(!app.runtime.record_path(&row).exists());
        assert!(!app.runtime.log_path(&row).exists());
    }

    #[test]
    fn saving_a_row_hidden_by_filter_says_so() {
        let (mut app, _dir) = app_with(&[("alpha:8000", true)]);
        app.filter = "alpha".into();
        app.mode = Mode::Editor(Editor {
            input: TextInput::new("beta:9000"),
            direction: Direction::Local,
            original: None,
            error: None,
        });
        app.save_editor();
        let text = &app.message.as_ref().unwrap().text;
        assert!(text.contains("hidden by filter"), "{text}");
    }
}
