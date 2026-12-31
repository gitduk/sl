//! Runtime state: which sessions are live and where their ssh stderr goes.
//!
//! Nothing here is worth keeping across reboots, so it all lives under
//! `${XDG_RUNTIME_DIR:-/tmp}/sl` and stale records are thrown away on sight.

use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};
use crate::forward::ForwardSpec;

/// A log file past this size is cut back to its most recent half.
pub const LOG_LIMIT: u64 = 64 * 1024;

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionRecord {
    pub spec: ForwardSpec,
    pub ssh_pid: u32,
    pub started_at: u64,
}

#[derive(Debug, Clone)]
pub struct RuntimeDir {
    root: PathBuf,
}

impl RuntimeDir {
    /// Resolves and initializes the shared panel runtime directory under
    /// `$XDG_RUNTIME_DIR/sl`, falling back to `/tmp/sl-<euid>` when unset.
    ///
    /// # Errors
    /// Returns an error if the directory cannot be created, is a symlink, is
    /// owned by another user, or cannot be restricted to mode `0700`.
    pub fn resolve() -> Result<Self> {
        let dir = RuntimeDir::at(base_dir());
        dir.ensure()?;
        Ok(dir)
    }

    /// Resolves an isolated per-invocation runtime directory for headless runs
    /// so they never adopt, overwrite, or kill a panel's tunnels (even on PID reuse).
    ///
    /// # Errors
    /// Returns an error if the directory cannot be created or secured.
    pub fn resolve_headless() -> Result<Self> {
        let parent = RuntimeDir::resolve()?;
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let dir = RuntimeDir::at(
            parent
                .root()
                .join(format!("headless-{}-{nanos}-{seq}", std::process::id())),
        );
        dir.ensure()?;
        Ok(dir)
    }

    #[must_use]
    pub fn at(root: impl Into<PathBuf>) -> Self {
        RuntimeDir { root: root.into() }
    }

    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Ensures the runtime directory exists as a real directory owned by the
    /// current effective user with mode `0700`, using an `O_NOFOLLOW` directory
    /// handle to avoid path-swap TOCTOU races.
    ///
    /// # Errors
    /// Returns an error if creation fails, the path is not a real directory,
    /// belongs to another user, or permissions cannot be updated.
    pub fn ensure(&self) -> Result<()> {
        if let Err(e) = fs::symlink_metadata(&self.root)
            && e.kind() == std::io::ErrorKind::NotFound
        {
            DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(&self.root)?;
        }
        let dir = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(&self.root)
            .map_err(|e| {
                Error::Runtime(format!(
                    "{} is not a real directory: {e}",
                    self.root.display()
                ))
            })?;
        let meta = dir.metadata()?;
        let euid = current_euid();
        if meta.uid() != euid {
            return Err(Error::Runtime(format!(
                "{} is owned by uid {}, expected {euid}",
                self.root.display(),
                meta.uid()
            )));
        }
        // SAFETY: `dir` is an open directory fd we just verified belongs to euid.
        if unsafe { libc::fchmod(dir.as_raw_fd(), 0o700) } != 0 {
            return Err(Error::Io(std::io::Error::last_os_error()));
        }
        Ok(())
    }

    #[must_use]
    pub fn record_path(&self, spec: &ForwardSpec) -> PathBuf {
        self.root.join(format!("{}.json", spec.record_stem()))
    }

    #[must_use]
    pub fn log_path(&self, spec: &ForwardSpec) -> PathBuf {
        self.root.join(format!("{}.log", spec.record_stem()))
    }

    /// Serializes record mutations across concurrent panels with an advisory lock.
    fn with_lock<T>(&self, f: impl FnOnce() -> Result<T>) -> Result<T> {
        let lock_path = self.root.join(".lock");
        let file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .mode(0o600)
            .open(lock_path)?;
        file.lock()?;
        f()
    }

    /// Atomically writes a session record file, removing any legacy-stem
    /// duplicates for the same row under the same lock.
    ///
    /// # Errors
    /// Returns an error if the directory cannot be ensured, serialization fails,
    /// scanning legacy records fails, or writing/renaming the file fails.
    pub fn write_record(&self, record: &SessionRecord) -> Result<()> {
        self.ensure()?;
        let body = serde_json::to_vec(record)
            .map_err(|e| Error::Runtime(format!("cannot serialize record: {e}")))?;
        let target = self.record_path(&record.spec);
        self.with_lock(|| {
            write_atomic(&target, &body, 0o600)?;
            for (path, _) in self.matching_records(&record.spec)? {
                if path != target {
                    remove_if_exists(&path)?;
                }
            }
            Ok(())
        })
    }

    /// Removes the session record for `spec` (including legacy-stem files),
    /// ignoring `NotFound`.
    ///
    /// # Errors
    /// Returns an I/O error if locking, scanning, or removing a matching file fails.
    pub fn remove_record(&self, spec: &ForwardSpec) -> Result<()> {
        if !self.root.exists() {
            return Ok(());
        }
        self.with_lock(|| {
            remove_if_exists(&self.record_path(spec))?;
            for (path, _) in self.matching_records(spec)? {
                remove_if_exists(&path)?;
            }
            Ok(())
        })
    }

    /// Removes session records for `spec` (including legacy-stem files) only
    /// when they still belong to `pid`, serialized against concurrent panel
    /// writes so a departing supervisor never deletes a newer panel's record.
    ///
    /// # Errors
    /// Returns an I/O error if locking, scanning, or removing a matching file fails.
    pub fn remove_record_if_pid(&self, spec: &ForwardSpec, pid: u32) -> Result<()> {
        self.remove_matching_if_pid(spec, pid).map(|_| ())
    }

    fn remove_matching_if_pid(&self, spec: &ForwardSpec, pid: u32) -> Result<usize> {
        if !self.root.exists() {
            return Ok(0);
        }
        self.with_lock(|| {
            let mut removed = 0;
            for (path, record) in self.matching_records(spec)? {
                if record.ssh_pid == pid {
                    remove_if_exists(&path)?;
                    removed += 1;
                }
            }
            Ok(removed)
        })
    }

    /// Finds every valid record file whose `spec` matches, including records
    /// written under legacy filename hashes before FNV-1a.
    fn matching_records(&self, spec: &ForwardSpec) -> Result<Vec<(PathBuf, SessionRecord)>> {
        let entries = match fs::read_dir(&self.root) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(Error::Io(e)),
        };
        let mut matches = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            if let Some(record) = read_record(&path)
                && record.spec == *spec
            {
                matches.push((path, record));
            }
        }
        Ok(matches)
    }

    /// Removes the stderr log file for `spec`, ignoring `NotFound`.
    ///
    /// # Errors
    /// Returns an I/O error if removing an existing log fails.
    pub fn remove_log(&self, spec: &ForwardSpec) -> Result<()> {
        remove_if_exists(&self.log_path(spec))
    }

    /// Live records; anything unreadable is deleted rather than reported.
    ///
    /// # Errors
    /// Returns an I/O error if reading the directory fails (other than `NotFound`).
    pub fn records(&self) -> Result<Vec<SessionRecord>> {
        let entries = match fs::read_dir(&self.root) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(Error::Io(e)),
        };
        let mut records = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            match read_record(&path) {
                Some(record) => records.push(record),
                None => {
                    let _ = fs::remove_file(&path);
                }
            }
        }
        Ok(records)
    }

    #[must_use]
    pub fn record_for(&self, spec: &ForwardSpec) -> Option<SessionRecord> {
        if let Some(record) = read_record(&self.record_path(spec))
            && record.spec == *spec
        {
            return Some(record);
        }
        self.matching_records(spec)
            .ok()?
            .into_iter()
            .map(|(_, record)| record)
            .max_by_key(|record| (process_alive(record.ssh_pid), record.started_at))
    }

    /// Append target for one session's stderr, rotating an oversized log first.
    ///
    /// # Errors
    /// Returns an error if the directory cannot be ensured, rotation fails, or
    /// opening the log file fails.
    pub fn open_log(&self, spec: &ForwardSpec) -> Result<File> {
        self.ensure()?;
        let path = self.log_path(spec);
        if fs::metadata(&path).is_ok_and(|meta| meta.len() > LOG_LIMIT) {
            trim_log(&path)?;
        }
        OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .map_err(Error::Io)
    }

    #[must_use]
    pub fn log_tail(&self, spec: &ForwardSpec, max_lines: usize) -> Vec<String> {
        let path = self.log_path(spec);
        let Ok(mut file) = File::open(&path) else {
            return Vec::new();
        };
        let len = file.metadata().map_or(0, |m| m.len());
        let start = len.saturating_sub(LOG_LIMIT);
        if file.seek(SeekFrom::Start(start)).is_err() {
            return Vec::new();
        }
        let mut buf = Vec::new();
        if file.take(LOG_LIMIT).read_to_end(&mut buf).is_err() {
            return Vec::new();
        }
        let text = String::from_utf8_lossy(&buf);
        let lines: Vec<String> = text
            .lines()
            .map(sanitize_terminal_text)
            .filter(|l| !l.trim().is_empty())
            .collect();
        let skip = lines.len().saturating_sub(max_lines);
        lines[skip..].to_vec()
    }

    #[must_use]
    pub fn last_log_line(&self, spec: &ForwardSpec) -> Option<String> {
        self.log_tail(spec, 1).pop()
    }

    /// Forgets records whose ssh has died. A record whose ssh is still alive
    /// is left alone: that is a forward the next panel adopts.
    #[must_use]
    pub fn prune_dead(&self) -> usize {
        let mut pruned = 0;
        for record in self.records().unwrap_or_default() {
            if !process_alive(record.ssh_pid) {
                pruned += self
                    .remove_matching_if_pid(&record.spec, record.ssh_pid)
                    .unwrap_or(0);
            }
        }
        pruned
    }
}

fn read_record(path: &Path) -> Option<SessionRecord> {
    let raw = fs::read(path).ok()?;
    serde_json::from_slice(&raw).ok()
}

/// Strips ANSI CSI/OSC escape sequences and control characters from untrusted
/// `ssh` stderr before displaying it in a terminal or log pane.
#[must_use]
pub(crate) fn sanitize_terminal_text(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            match chars.peek().copied() {
                Some('[') => {
                    chars.next();
                    for next in chars.by_ref() {
                        if ('@'..='~').contains(&next) || next == '\x1b' {
                            break;
                        }
                    }
                }
                Some(']') => {
                    chars.next();
                    while let Some(next) = chars.next() {
                        if next == '\x07' {
                            break;
                        }
                        if next == '\x1b' && chars.peek() == Some(&'\\') {
                            chars.next();
                            break;
                        }
                    }
                }
                Some(_) => {
                    chars.next();
                }
                None => {}
            }
        } else if c == '\t' {
            out.push(' ');
        } else if !c.is_control() {
            out.push(c);
        }
    }
    out
}

/// Writes `body` to a freshly created unique sibling temp file (`O_EXCL`),
/// syncs it, and renames it into place atomically. Removes the temp file only
/// if this call created it and a later step failed.
pub(crate) fn write_atomic(path: &Path, body: &[u8], mode: u32) -> Result<()> {
    let file_name = path.file_name().and_then(|n| n.to_str()).unwrap_or("tmp");
    let pid = std::process::id();
    let (tmp, mut file) = loop {
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let candidate = path.with_file_name(format!(".{file_name}.{pid}.{seq}.tmp"));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(mode)
            .open(&candidate)
        {
            Ok(file) => break (candidate, file),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(Error::Io(e)),
        }
    };
    let result = (|| -> std::io::Result<()> {
        file.write_all(body)?;
        file.sync_all()?;
        fs::rename(&tmp, path)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result.map_err(Error::Io)
}

fn base_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("XDG_RUNTIME_DIR").filter(|v| !v.is_empty()) {
        PathBuf::from(dir).join("sl")
    } else {
        PathBuf::from("/tmp").join(format!("sl-{}", current_euid()))
    }
}

fn current_euid() -> u32 {
    // SAFETY: geteuid(2) takes no arguments and cannot fail.
    unsafe { libc::geteuid() }
}

fn remove_if_exists(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(Error::Io(e)),
    }
}

/// Whether a live process is an `ssh` instance carrying this exact forward
/// flag, argument, and target host, so a recycled or unrelated pid is never
/// adopted or signalled by mistake.
#[must_use]
pub fn process_carries_forward(pid: u32, spec: &ForwardSpec) -> bool {
    cmdline_carries_forward(
        &cmdline(pid),
        spec.direction.mode_flag(),
        &spec.forward_arg(),
        spec.host.as_str(),
    )
}

fn cmdline_carries_forward(args: &[String], mode: &str, forward_arg: &str, host: &str) -> bool {
    let Some(program) = args.first() else {
        return false;
    };
    let is_ssh = Path::new(program)
        .file_name()
        .and_then(|name| name.to_str())
        == Some("ssh");
    let has_forward = args
        .windows(2)
        .any(|pair| pair[0] == mode && pair[1] == forward_arg);
    let has_host = args.last().is_some_and(|last| last == host);
    is_ssh && has_forward && has_host
}

fn cmdline(pid: u32) -> Vec<String> {
    let Ok(raw) = fs::read(format!("/proc/{pid}/cmdline")) else {
        return Vec::new();
    };
    raw.split(|b| *b == 0)
        .filter(|s| !s.is_empty())
        .map(|s| String::from_utf8_lossy(s).into_owned())
        .collect()
}

/// A zombie is dead for our purposes: it only waits for its parent to reap it.
#[must_use]
pub fn process_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    let Ok(stat) = fs::read_to_string(format!("/proc/{pid}/stat")) else {
        return false;
    };
    let state = stat
        .rfind(')')
        .and_then(|idx| stat[idx + 1..].split_whitespace().next());
    !matches!(state, Some("Z" | "X" | "x"))
}

fn trim_log(path: &Path) -> Result<()> {
    let mut file = File::open(path)?;
    let len = file.metadata()?.len();
    let start = len.saturating_sub(LOG_LIMIT / 2);
    file.seek(SeekFrom::Start(start))?;
    let mut buf = Vec::new();
    file.read_to_end(&mut buf)?;
    let body = match buf.iter().position(|b| *b == b'\n') {
        Some(idx) => &buf[idx + 1..],
        None => &buf,
    };
    write_atomic(path, body, 0o600)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::forward::{Direction, ForwardSpec};
    use crate::test_support::TempDir;
    use std::fmt::Write as _;
    use std::os::unix::process::CommandExt;
    use std::time::{Duration, Instant};

    fn spec(pattern: &str) -> ForwardSpec {
        let args = vec![pattern.to_string()];
        ForwardSpec::parse_all(&args, Direction::Local)
            .unwrap()
            .remove(0)
    }

    #[test]
    fn records_round_trip_and_disappear() {
        let temp = TempDir::new("rt-round");
        let dir = RuntimeDir::at(temp.path());
        let spec = spec("alpha:8000");
        let record = SessionRecord {
            spec: spec.clone(),
            ssh_pid: 4242,
            started_at: 1,
        };
        dir.write_record(&record).unwrap();
        assert_eq!(dir.records().unwrap().len(), 1);
        assert_eq!(dir.record_for(&spec).unwrap().ssh_pid, 4242);
        dir.remove_record_if_pid(&spec, 9999).unwrap();
        assert!(
            dir.record_for(&spec).is_some(),
            "wrong pid must keep record"
        );
        dir.remove_record_if_pid(&spec, 4242).unwrap();
        assert!(dir.records().unwrap().is_empty());
        dir.remove_record(&spec).unwrap();
    }

    #[test]
    fn corrupt_records_are_dropped() {
        let temp = TempDir::new("rt-corrupt");
        let dir = RuntimeDir::at(temp.path());
        dir.ensure().unwrap();
        fs::write(dir.root().join("garbage.json"), b"{not json").unwrap();
        assert!(dir.records().unwrap().is_empty());
        assert!(!dir.root().join("garbage.json").exists());
    }

    #[test]
    fn sanitize_terminal_text_strips_escapes_and_controls() {
        assert_eq!(
            sanitize_terminal_text("\x1b[31merr\x1b[0m\t\x1b]0;title\x07ok\r\x00!"),
            "err ok!"
        );
    }

    #[test]
    fn ensure_rejects_symlink_runtime_dir() {
        let temp = TempDir::new("rt-symlink");
        fs::create_dir_all(temp.path()).unwrap();
        let target = temp.path().join("real");
        let link = temp.path().join("link");
        fs::create_dir_all(&target).unwrap();
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert!(RuntimeDir::at(&link).ensure().is_err());
    }

    #[test]
    fn cmdline_matching_requires_ssh_exact_forward_and_host() {
        let ok: Vec<String> = [
            "/usr/bin/ssh",
            "-N",
            "-L",
            "127.0.0.1:80:localhost:8080",
            "--",
            "alpha",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        assert!(cmdline_carries_forward(
            &ok,
            "-L",
            "127.0.0.1:80:localhost:8080",
            "alpha"
        ));
        assert!(!cmdline_carries_forward(
            &ok,
            "-R",
            "127.0.0.1:80:localhost:8080",
            "alpha"
        ));
        assert!(!cmdline_carries_forward(
            &ok,
            "-L",
            "127.0.0.1:80:localhost:8080",
            "beta"
        ));
        assert!(!cmdline_carries_forward(
            &ok,
            "-L",
            "127.0.0.1:80:localhost:808",
            "alpha"
        ));

        let not_ssh: Vec<String> = [
            "/bin/grep",
            "-L",
            "127.0.0.1:80:localhost:8080",
            "--",
            "alpha",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        assert!(!cmdline_carries_forward(
            &not_ssh,
            "-L",
            "127.0.0.1:80:localhost:8080",
            "alpha"
        ));

        let substring: Vec<String> = ["ssh", "-N", "-R", "180:localhost:8080", "--", "alpha"]
            .into_iter()
            .map(String::from)
            .collect();
        assert!(!cmdline_carries_forward(
            &substring,
            "-R",
            "80:localhost:8080",
            "alpha"
        ));
    }

    /// A child is briefly visible with its parent's cmdline before exec.
    fn wait_for_cmdline(pid: u32, spec: &ForwardSpec) -> bool {
        let ceiling = Duration::from_secs(2);
        let deadline = Instant::now() + ceiling;
        while Instant::now() < deadline {
            if process_carries_forward(pid, spec) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        false
    }

    #[test]
    fn prune_dead_forgets_dead_records_only() {
        let temp = TempDir::new("rt-prune");
        let dir = RuntimeDir::at(temp.path());
        dir.ensure().unwrap();
        let live = spec("alpha:8000");

        let mut child = std::process::Command::new("yes")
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
        dir.write_record(&SessionRecord {
            spec: live.clone(),
            ssh_pid: child.id(),
            started_at: 0,
        })
        .unwrap();
        assert!(wait_for_cmdline(child.id(), &live));

        let dead = spec("8001:alpha:8000");
        dir.write_record(&SessionRecord {
            spec: dead.clone(),
            ssh_pid: 999_999,
            started_at: 0,
        })
        .unwrap();

        assert_eq!(dir.prune_dead(), 1);
        assert!(dir.record_for(&dead).is_none());
        assert!(dir.record_for(&live).is_some());

        let _ = child.kill();
        let _ = child.wait();
    }

    #[test]
    fn oversized_log_is_cut_to_its_tail_and_removed() {
        let temp = TempDir::new("rt-rotate");
        let dir = RuntimeDir::at(temp.path());
        let spec = spec("alpha:8000");
        dir.ensure().unwrap();
        let mut body = String::new();
        for i in 0..60_000 {
            let _ = writeln!(body, "line {i}");
        }
        fs::write(dir.log_path(&spec), &body).unwrap();
        drop(dir.open_log(&spec).unwrap());
        assert!(fs::metadata(dir.log_path(&spec)).unwrap().len() <= LOG_LIMIT);
        let tail = dir.log_tail(&spec, 3);
        assert_eq!(tail.len(), 3);
        assert_eq!(tail[2], "line 59999");
        dir.remove_log(&spec).unwrap();
        assert!(!dir.log_path(&spec).exists());
        dir.remove_log(&spec).unwrap();
    }

    #[test]
    fn legacy_stem_records_are_found_replaced_pruned_and_removed() {
        let temp = TempDir::new("rt-legacy");
        let dir = RuntimeDir::at(temp.path());
        dir.ensure().unwrap();
        let spec = spec("alpha:8000");
        let legacy_path = dir.root().join("L-alpha-8000-8000-deadbeef.json");
        let record = SessionRecord {
            spec: spec.clone(),
            ssh_pid: 999_999,
            started_at: 10,
        };
        fs::write(&legacy_path, serde_json::to_vec(&record).unwrap()).unwrap();

        assert_eq!(dir.record_for(&spec).unwrap().ssh_pid, 999_999);

        dir.remove_record_if_pid(&spec, 123_456).unwrap();
        assert!(legacy_path.exists(), "wrong pid must keep legacy record");
        assert_eq!(dir.prune_dead(), 1);
        assert!(!legacy_path.exists(), "prune_dead must remove legacy file");

        fs::write(&legacy_path, serde_json::to_vec(&record).unwrap()).unwrap();
        let newer = SessionRecord {
            spec: spec.clone(),
            ssh_pid: 4242,
            started_at: 20,
        };
        dir.write_record(&newer).unwrap();
        assert!(!legacy_path.exists(), "write_record must clear legacy file");
        assert_eq!(dir.record_for(&spec).unwrap().ssh_pid, 4242);

        fs::write(&legacy_path, serde_json::to_vec(&record).unwrap()).unwrap();
        dir.remove_record(&spec).unwrap();
        assert!(!legacy_path.exists(), "remove_record must clear legacy");
        assert!(!dir.record_path(&spec).exists());
    }

    #[test]
    fn record_for_prefers_live_legacy_record_over_dead_one() {
        let temp = TempDir::new("rt-legacy-live");
        let dir = RuntimeDir::at(temp.path());
        dir.ensure().unwrap();
        let spec = spec("alpha:8000");
        let dead_path = dir.root().join("L-alpha-8000-8000-00000001.json");
        let live_path = dir.root().join("L-alpha-8000-8000-00000002.json");
        let dead = SessionRecord {
            spec: spec.clone(),
            ssh_pid: 999_999,
            started_at: 999,
        };
        let live = SessionRecord {
            spec: spec.clone(),
            ssh_pid: std::process::id(),
            started_at: 10,
        };
        fs::write(&dead_path, serde_json::to_vec(&dead).unwrap()).unwrap();
        fs::write(&live_path, serde_json::to_vec(&live).unwrap()).unwrap();

        assert_eq!(dir.record_for(&spec).unwrap().ssh_pid, std::process::id());
    }
}
