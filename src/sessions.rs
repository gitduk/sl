//! The session engine: one supervisor thread per row, at most one ssh child
//! at a time, every state change reported on one channel.

use std::collections::HashMap;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::config::Options;
use crate::error::Result;
use crate::forward::ForwardSpec;
use crate::runtime::{RuntimeDir, SessionRecord};

const TICK: Duration = Duration::from_millis(50);
const IDLE_TICK: Duration = Duration::from_millis(100);
const MAX_RETRY_SECS: u64 = 86_400;
const MAX_UP_GRACE_MS: u64 = 60_000;
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(4);
const SIGTERM_WAIT: Duration = Duration::from_secs(2);

#[derive(Clone, Debug, PartialEq)]
pub enum Status {
    Starting,
    Up { since: SystemTime },
    Failed { reason: String },
    Waiting { attempt: u32, retry_at: Instant },
    Stopped,
}

impl Status {
    #[must_use]
    pub fn is_up(&self) -> bool {
        matches!(self, Status::Up { .. })
    }
}

#[derive(Clone, Debug)]
pub struct SessionEvent {
    pub spec: ForwardSpec,
    pub status: Status,
}

#[derive(Debug)]
pub enum Request {
    SetRunning(ForwardSpec, bool),
    Restart(ForwardSpec),
    Remove(ForwardSpec),
    /// Stops `old` and waits for its ssh to exit before starting `next`, so
    /// switching hosts on one local listen port cannot race over bind(2).
    Replace {
        old: ForwardSpec,
        next: Vec<ForwardSpec>,
    },
    /// Processes all earlier queued requests (notably pending removals), then
    /// marks the engine released so remaining tunnels outlive the panel.
    DrainAndRelease(mpsc::SyncSender<()>),
}

#[derive(Debug, Clone)]
pub struct EngineConfig {
    pub options: Options,
    pub runtime: RuntimeDir,
    pub ssh_program: PathBuf,
    pub batch_mode: bool,
    pub adopt_existing: bool,
}

impl EngineConfig {
    #[must_use]
    pub fn new(options: Options, runtime: RuntimeDir) -> Self {
        EngineConfig {
            options,
            runtime,
            ssh_program: PathBuf::from("ssh"),
            batch_mode: false,
            adopt_existing: true,
        }
    }

    #[must_use]
    pub fn batch_mode(mut self, on: bool) -> Self {
        self.batch_mode = on;
        self
    }

    #[must_use]
    pub fn adopt_existing(mut self, on: bool) -> Self {
        self.adopt_existing = on;
        self
    }
}

struct RowCtl {
    /// What the user asked for: true = should be running.
    running: AtomicBool,
    /// Cut the current ssh and start a fresh one right away.
    restart: AtomicBool,
    /// True once this row has been deleted and its supervisor should exit.
    removed: AtomicBool,
    /// Set by `supervise` on exit so callers can wait cleanly for teardown.
    done: AtomicBool,
    /// True while `pid` belongs to an adopted ssh (re-verified before signalling).
    adopted: AtomicBool,
    pid: AtomicU32,
    shutdown: Arc<AtomicBool>,
    /// Set when the handle is released: supervise stops watching, the ssh stays.
    released: Arc<AtomicBool>,
}

impl RowCtl {
    fn new(running: bool, shutdown: Arc<AtomicBool>, released: Arc<AtomicBool>) -> Self {
        RowCtl {
            running: AtomicBool::new(running),
            restart: AtomicBool::new(false),
            removed: AtomicBool::new(false),
            done: AtomicBool::new(false),
            adopted: AtomicBool::new(false),
            pid: AtomicU32::new(0),
            shutdown,
            released,
        }
    }

    /// True once this row must be left alone: shutting down, removed, or handed over.
    fn finished(&self) -> bool {
        self.shutdown.load(Ordering::SeqCst)
            || self.released.load(Ordering::SeqCst)
            || self.removed.load(Ordering::SeqCst)
    }

    fn is_running(&self) -> bool {
        self.running.load(Ordering::SeqCst)
    }

    fn stopping(&self) -> bool {
        self.shutdown.load(Ordering::SeqCst)
            || self.removed.load(Ordering::SeqCst)
            || !self.is_running()
    }

    fn set_running(&self, on: bool) {
        self.running.store(on, Ordering::SeqCst);
    }

    fn restart(&self) {
        self.restart.store(true, Ordering::SeqCst);
    }

    fn remove(&self) {
        self.removed.store(true, Ordering::SeqCst);
        self.running.store(false, Ordering::SeqCst);
    }
}

struct DoneGuard(Arc<RowCtl>);

impl Drop for DoneGuard {
    fn drop(&mut self) {
        self.0.done.store(true, Ordering::SeqCst);
    }
}

enum Outcome {
    /// Cut short by a stop/restart request, not a failure.
    Interrupted,
    Exited {
        status: Option<std::process::ExitStatus>,
        reason: Option<String>,
    },
    SpawnFailed(String),
}

/// Everything a supervisor needs besides its own row: shared by the dispatcher
/// and by every row thread it starts.
#[derive(Clone)]
struct Engine {
    cfg: EngineConfig,
    shutdown: Arc<AtomicBool>,
    released: Arc<AtomicBool>,
    evt_tx: Sender<SessionEvent>,
    ctls: Arc<Mutex<HashMap<ForwardSpec, Arc<RowCtl>>>>,
    /// Supervisors currently tearing down via `Remove`/`Replace`, retained so
    /// `shutdown()` waits for them to exit too.
    removing: Arc<Mutex<Vec<Arc<RowCtl>>>>,
}

impl Engine {
    fn spawn_row(&self, spec: &ForwardSpec, running: bool) {
        let ctl = Arc::new(RowCtl::new(
            running,
            self.shutdown.clone(),
            self.released.clone(),
        ));
        {
            let mut map = lock_ctls(&self.ctls);
            if map.contains_key(spec) {
                return;
            }
            map.insert(spec.clone(), ctl.clone());
        }
        let spec = spec.clone();
        let cfg = self.cfg.clone();
        let evt_tx = self.evt_tx.clone();
        thread::spawn(move || supervise(&spec, &cfg, &ctl, &evt_tx));
    }
}

pub struct Sessions {
    cmd_tx: Sender<Request>,
    evt_rx: Receiver<SessionEvent>,
    engine: Engine,
}

impl Sessions {
    /// Starts the session dispatcher and one supervisor thread per row.
    ///
    /// # Errors
    /// Returns an error if the runtime directory cannot be created or secured.
    pub fn start(rows: Vec<(ForwardSpec, bool)>, cfg: EngineConfig) -> Result<Sessions> {
        cfg.runtime.ensure()?;
        let (evt_tx, evt_rx) = mpsc::channel::<SessionEvent>();
        let (cmd_tx, cmd_rx) = mpsc::channel::<Request>();
        let shutdown = Arc::new(AtomicBool::new(false));
        let released = Arc::new(AtomicBool::new(false));
        let ctls: Arc<Mutex<HashMap<ForwardSpec, Arc<RowCtl>>>> =
            Arc::new(Mutex::new(HashMap::new()));

        let engine = Engine {
            cfg,
            shutdown: shutdown.clone(),
            released: released.clone(),
            evt_tx: evt_tx.clone(),
            ctls: ctls.clone(),
            removing: Arc::new(Mutex::new(Vec::new())),
        };
        for (spec, running) in rows {
            engine.spawn_row(&spec, running);
        }
        let dispatch_engine = engine.clone();
        thread::spawn(move || dispatch(&cmd_rx, &dispatch_engine));

        Ok(Sessions {
            cmd_tx,
            evt_rx,
            engine,
        })
    }

    #[must_use]
    pub fn events(&self) -> &Receiver<SessionEvent> {
        &self.evt_rx
    }

    pub fn send(&self, request: Request) {
        let _ = self.cmd_tx.send(request);
    }

    pub fn set_running(&self, spec: &ForwardSpec, on: bool) {
        self.send(Request::SetRunning(spec.clone(), on));
    }

    pub fn restart(&self, spec: &ForwardSpec) {
        self.send(Request::Restart(spec.clone()));
    }

    pub fn remove(&self, spec: &ForwardSpec) {
        self.send(Request::Remove(spec.clone()));
    }

    pub fn replace(&self, old: &ForwardSpec, next: Vec<ForwardSpec>) {
        self.send(Request::Replace {
            old: old.clone(),
            next,
        });
    }

    #[must_use]
    pub fn pid_of(&self, spec: &ForwardSpec) -> u32 {
        self.engine
            .ctls
            .lock()
            .ok()
            .and_then(|ctls| ctls.get(spec).map(|ctl| ctl.pid.load(Ordering::SeqCst)))
            .unwrap_or(0)
    }

    /// Drains already-queued removals/replacements, then hands the remaining
    /// running forwards over so they survive panel exit for the next panel to
    /// adopt.
    pub fn release(&self) {
        let (ack_tx, ack_rx) = mpsc::sync_channel(0);
        if self.cmd_tx.send(Request::DrainAndRelease(ack_tx)).is_ok() {
            let _ = ack_rx.recv_timeout(SHUTDOWN_TIMEOUT);
        }
        self.engine.released.store(true, Ordering::SeqCst);
    }

    /// Stops every supervisor (including in-flight removals) and waits
    /// (bounded) for all owned children and records to finish tearing down.
    pub fn shutdown(&self) {
        self.engine.shutdown.store(true, Ordering::SeqCst);
        let mut active: Vec<Arc<RowCtl>> = lock_ctls(&self.engine.ctls).values().cloned().collect();
        if let Ok(removing) = self.engine.removing.lock() {
            active.extend(removing.iter().cloned());
        } else if let Err(poisoned) = self.engine.removing.lock() {
            active.extend(poisoned.into_inner().iter().cloned());
        }
        let deadline = Instant::now() + SHUTDOWN_TIMEOUT;
        for ctl in active {
            wait_done_until(&ctl, deadline);
        }
    }
}

impl Drop for Sessions {
    fn drop(&mut self) {
        if !self.engine.released.load(Ordering::SeqCst) {
            self.shutdown();
        }
    }
}

fn dispatch(rx: &Receiver<Request>, engine: &Engine) {
    while let Ok(request) = rx.recv() {
        if engine.shutdown.load(Ordering::SeqCst) || engine.released.load(Ordering::SeqCst) {
            return;
        }
        match request {
            Request::SetRunning(spec, on) => start_or_toggle(engine, spec, on),
            Request::Restart(spec) => {
                let missing = {
                    let map = lock_ctls(&engine.ctls);
                    match map.get(&spec) {
                        Some(ctl) if ctl.is_running() => {
                            ctl.restart();
                            None
                        }
                        Some(ctl) => {
                            ctl.set_running(true);
                            None
                        }
                        None => Some(spec),
                    }
                };
                if let Some(spec) = missing {
                    engine.spawn_row(&spec, true);
                }
            }
            Request::Remove(spec) => remove_and_wait(engine, &spec),
            Request::Replace { old, next } => {
                remove_and_wait(engine, &old);
                for spec in next {
                    start_or_toggle(engine, spec, true);
                }
            }
            Request::DrainAndRelease(ack) => {
                engine.released.store(true, Ordering::SeqCst);
                let _ = ack.send(());
                return;
            }
        }
    }
}

fn remove_and_wait(engine: &Engine, spec: &ForwardSpec) {
    let removed = {
        let mut map = lock_ctls(&engine.ctls);
        let entry = map.remove(spec);
        if let Some(ctl) = &entry {
            let mut removing = match engine.removing.lock() {
                Ok(list) => list,
                Err(poisoned) => poisoned.into_inner(),
            };
            removing.push(ctl.clone());
        }
        entry
    };
    if let Some(ctl) = removed {
        ctl.remove();
        wait_done_until(&ctl, Instant::now() + SHUTDOWN_TIMEOUT);
        let mut removing = match engine.removing.lock() {
            Ok(list) => list,
            Err(poisoned) => poisoned.into_inner(),
        };
        removing.retain(|item| !Arc::ptr_eq(item, &ctl));
    }
}

fn start_or_toggle(engine: &Engine, spec: ForwardSpec, on: bool) {
    let missing = {
        let map = lock_ctls(&engine.ctls);
        match map.get(&spec) {
            Some(ctl) => {
                ctl.set_running(on);
                None
            }
            None if on => Some(spec),
            None => None,
        }
    };
    if let Some(spec) = missing {
        engine.spawn_row(&spec, true);
    }
}

fn lock_ctls(
    ctls: &Mutex<HashMap<ForwardSpec, Arc<RowCtl>>>,
) -> std::sync::MutexGuard<'_, HashMap<ForwardSpec, Arc<RowCtl>>> {
    match ctls.lock() {
        Ok(map) => map,
        Err(poisoned) => poisoned.into_inner(),
    }
}

fn wait_done_until(ctl: &RowCtl, deadline: Instant) {
    while !ctl.done.load(Ordering::SeqCst) && Instant::now() < deadline {
        thread::sleep(TICK);
    }
}

fn terminate_adopted(pid: u32, spec: &ForwardSpec) {
    if let Some(pidfd) = open_pidfd(pid) {
        if !crate::runtime::process_carries_forward(pid, spec) {
            // SAFETY: `pidfd` is an open fd returned by `pidfd_open`.
            unsafe { libc::close(pidfd) };
            return;
        }
        send_pidfd_signal(pidfd, libc::SIGTERM);
        wait_while_alive(&[pid], SIGTERM_WAIT);
        if crate::runtime::process_alive(pid) {
            send_pidfd_signal(pidfd, libc::SIGKILL);
            wait_while_alive(&[pid], Duration::from_millis(500));
        }
        // SAFETY: `pidfd` is an open fd returned by `pidfd_open`.
        unsafe { libc::close(pidfd) };
        return;
    }

    if !crate::runtime::process_carries_forward(pid, spec) {
        return;
    }
    send_signal(pid, libc::SIGTERM);
    wait_while_alive(&[pid], SIGTERM_WAIT);
    if crate::runtime::process_alive(pid) && crate::runtime::process_carries_forward(pid, spec) {
        send_signal(pid, libc::SIGKILL);
        wait_while_alive(&[pid], Duration::from_millis(500));
    }
}

fn open_pidfd(pid: u32) -> Option<libc::c_int> {
    let raw = pid_to_raw(pid)?;
    // SAFETY: SYS_pidfd_open(pid, 0) takes a positive pid and flags=0; returns
    // a new fd or -1 on error (e.g., ENOSYS on older kernels).
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, raw, 0u32) };
    (fd >= 0).then(|| i32::try_from(fd).ok()).flatten()
}

fn send_pidfd_signal(pidfd: libc::c_int, sig: libc::c_int) {
    // SAFETY: `pidfd` is a valid fd from `pidfd_open`; null siginfo and flags=0
    // send `sig` strictly to the process bound to `pidfd` (no PID reuse).
    unsafe {
        libc::syscall(
            libc::SYS_pidfd_send_signal,
            pidfd,
            sig,
            std::ptr::null::<libc::siginfo_t>(),
            0u32,
        );
    }
}

fn wait_while_alive(pids: &[u32], timeout: Duration) {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline && pids.iter().any(|&pid| crate::runtime::process_alive(pid)) {
        thread::sleep(TICK);
    }
}

fn supervise(
    spec: &ForwardSpec,
    cfg: &EngineConfig,
    ctl: &Arc<RowCtl>,
    evt: &Sender<SessionEvent>,
) {
    let _done = DoneGuard(ctl.clone());
    let mut attempt: u32 = 0;
    let mut stopped_announced = false;

    loop {
        if ctl.finished() {
            return;
        }
        if !ctl.is_running() {
            if !stopped_announced {
                publish(evt, spec, Status::Stopped);
                stopped_announced = true;
            }
            thread::sleep(IDLE_TICK);
            continue;
        }
        stopped_announced = false;

        // Clear any restart requested while idle or sleeping so run_child does
        // not spawn a process only to kill it immediately.
        if ctl.restart.swap(false, Ordering::SeqCst) {
            attempt = 0;
        }

        let (outcome, run_pid) = run_session(spec, cfg, ctl, evt);
        ctl.pid.store(0, Ordering::SeqCst);
        ctl.adopted.store(false, Ordering::SeqCst);
        if !ctl.released.load(Ordering::SeqCst) {
            if let Some(pid) = run_pid {
                let _ = cfg.runtime.remove_record_if_pid(spec, pid);
            }
            if ctl.removed.load(Ordering::SeqCst) {
                let _ = cfg.runtime.remove_log(spec);
            }
        }

        if ctl.finished() {
            return;
        }
        let restarted = ctl.restart.swap(false, Ordering::SeqCst);
        if ctl.stopping() {
            continue;
        }
        let failure_reason = match outcome {
            Outcome::Interrupted => {
                if restarted {
                    attempt = 0;
                }
                continue;
            }
            Outcome::SpawnFailed(reason) => reason,
            Outcome::Exited { status, reason } => reason.unwrap_or_else(|| match status {
                Some(status) => format!("ssh exited with {status}"),
                None => "ssh exited".to_string(),
            }),
        };
        if restarted {
            attempt = 0;
            continue;
        }
        fail(evt, spec, failure_reason, &mut attempt, cfg, ctl);
        if ctl.restart.swap(false, Ordering::SeqCst) {
            attempt = 0;
        }
    }
}

fn fail(
    evt: &Sender<SessionEvent>,
    spec: &ForwardSpec,
    reason: String,
    attempt: &mut u32,
    cfg: &EngineConfig,
    ctl: &RowCtl,
) {
    publish(evt, spec, Status::Failed { reason });
    *attempt = attempt.saturating_add(1);
    let retry = Duration::from_secs(cfg.options.retry_secs.clamp(1, MAX_RETRY_SECS));
    let retry_at = Instant::now()
        .checked_add(retry)
        .unwrap_or_else(Instant::now);
    publish(
        evt,
        spec,
        Status::Waiting {
            attempt: *attempt,
            retry_at,
        },
    );
    sleep_interruptible(retry, ctl);
}

fn sleep_interruptible(total: Duration, ctl: &RowCtl) {
    let deadline = Instant::now() + total;
    while Instant::now() < deadline {
        if ctl.stopping() || ctl.restart.load(Ordering::SeqCst) {
            return;
        }
        thread::sleep(TICK.min(deadline - Instant::now()));
    }
}

/// Adopts a forward a previous panel left running, otherwise starts a new ssh.
fn run_session(
    spec: &ForwardSpec,
    cfg: &EngineConfig,
    ctl: &RowCtl,
    evt: &Sender<SessionEvent>,
) -> (Outcome, Option<u32>) {
    if cfg.adopt_existing
        && let Some(record) = adopted(&cfg.runtime, spec)
    {
        return watch_adopted(spec, cfg, ctl, evt, &record);
    }
    run_child(spec, cfg, ctl, evt)
}

/// The record of a forward that is already running and belongs to this row:
/// written by a previous panel and matched strictly by executable, flag,
/// forwarding argument, and host.
#[must_use]
pub fn adopted(runtime: &RuntimeDir, spec: &ForwardSpec) -> Option<SessionRecord> {
    let record = runtime.record_for(spec)?;
    if !crate::runtime::process_alive(record.ssh_pid)
        || !crate::runtime::process_carries_forward(record.ssh_pid, spec)
    {
        return None;
    }
    Some(record)
}

/// Watches an adopted ssh that we did not spawn: there is no `Child` to wait
/// on, so liveness is polled and stopping pins/re-verifies the process before
/// signalling and waiting for exit.
fn watch_adopted(
    spec: &ForwardSpec,
    cfg: &EngineConfig,
    ctl: &RowCtl,
    evt: &Sender<SessionEvent>,
    record: &SessionRecord,
) -> (Outcome, Option<u32>) {
    let pid = record.ssh_pid;
    ctl.adopted.store(true, Ordering::SeqCst);
    ctl.pid.store(pid, Ordering::SeqCst);
    publish(
        evt,
        spec,
        Status::Up {
            since: UNIX_EPOCH + Duration::from_secs(record.started_at),
        },
    );
    let mut ticks = 0u8;
    loop {
        if ctl.released.load(Ordering::SeqCst) {
            return (Outcome::Interrupted, Some(pid));
        }
        if ctl.stopping() || ctl.restart.load(Ordering::SeqCst) {
            terminate_adopted(pid, spec);
            return (Outcome::Interrupted, Some(pid));
        }
        if ticks == 0 && !crate::runtime::process_alive(pid) {
            return (
                Outcome::Exited {
                    status: None,
                    reason: cfg.runtime.last_log_line(spec),
                },
                Some(pid),
            );
        }
        ticks = (ticks + 1) % 5;
        thread::sleep(TICK);
    }
}

fn run_child(
    spec: &ForwardSpec,
    cfg: &EngineConfig,
    ctl: &RowCtl,
    evt: &Sender<SessionEvent>,
) -> (Outcome, Option<u32>) {
    if ctl.finished() || ctl.stopping() {
        return (Outcome::Interrupted, None);
    }
    // Only a real spawn is "starting"; an adopted forward is already up, and
    // announcing Starting for it would flash a placeholder on the first frame.
    publish(evt, spec, Status::Starting);
    let log = match cfg.runtime.open_log(spec) {
        Ok(log) => log,
        Err(e) => return (Outcome::SpawnFailed(format!("cannot open log: {e}")), None),
    };
    if ctl.finished() || ctl.stopping() {
        return (Outcome::Interrupted, None);
    }
    let mut command = Command::new(&cfg.ssh_program);
    command
        .args(ssh_args(spec, cfg))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::from(log));
    // SAFETY: setsid(2) is async-signal-safe per POSIX and runs between fork
    // and exec with no allocations or locks; it puts ssh in its own session so
    // closing the terminal cannot hang the tunnel up.
    unsafe {
        command.pre_exec(|| {
            let _ = libc::setsid();
            Ok(())
        });
    }

    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(e) => return (Outcome::SpawnFailed(format!("cannot spawn ssh: {e}")), None),
    };
    let pid = child.id();
    ctl.pid.store(pid, Ordering::SeqCst);
    if ctl.finished() || ctl.stopping() {
        terminate_child(&mut child);
        return (Outcome::Interrupted, Some(pid));
    }
    let _ = cfg.runtime.write_record(&SessionRecord {
        spec: spec.clone(),
        ssh_pid: pid,
        started_at: now_secs(),
    });

    let grace = Duration::from_millis(cfg.options.up_grace_ms.clamp(1, MAX_UP_GRACE_MS));
    let deadline = Instant::now()
        .checked_add(grace)
        .unwrap_or_else(Instant::now);
    let mut announced_up = false;
    loop {
        if ctl.released.load(Ordering::SeqCst) {
            return (Outcome::Interrupted, Some(pid));
        }
        if ctl.stopping() || ctl.restart.load(Ordering::SeqCst) {
            terminate_child(&mut child);
            return (Outcome::Interrupted, Some(pid));
        }
        match child.try_wait() {
            Ok(Some(status)) => {
                if ctl.stopping() {
                    return (Outcome::Interrupted, Some(pid));
                }
                return (
                    Outcome::Exited {
                        status: Some(status),
                        reason: cfg.runtime.last_log_line(spec),
                    },
                    Some(pid),
                );
            }
            Ok(None) => {}
            Err(e) => {
                terminate_child(&mut child);
                return (
                    Outcome::Exited {
                        status: None,
                        reason: Some(format!("cannot watch ssh: {e}")),
                    },
                    Some(pid),
                );
            }
        }
        if !announced_up && Instant::now() >= deadline {
            announced_up = true;
            publish(
                evt,
                spec,
                Status::Up {
                    since: SystemTime::now(),
                },
            );
        }
        thread::sleep(TICK);
    }
}

/// Sends SIGTERM to an unreaped `Child`, waits up to 2s via `try_wait`, then
/// escalates to SIGKILL and reaps it — zero PID-reuse race across threads.
fn terminate_child(child: &mut Child) {
    send_signal(child.id(), libc::SIGTERM);
    let deadline = Instant::now() + SIGTERM_WAIT;
    while Instant::now() < deadline {
        if matches!(child.try_wait(), Ok(Some(_)) | Err(_)) {
            return;
        }
        thread::sleep(TICK);
    }
    let _ = child.kill();
    let _ = child.wait();
}

fn ssh_args(spec: &ForwardSpec, cfg: &EngineConfig) -> Vec<String> {
    let mut args: Vec<String> = vec![
        "-N".into(),
        "-o".into(),
        "ExitOnForwardFailure=yes".into(),
        "-o".into(),
        format!("ServerAliveInterval={}", cfg.options.keepalive_secs),
        "-o".into(),
        format!("ServerAliveCountMax={}", cfg.options.keepalive_count_max),
        "-o".into(),
        "ControlMaster=no".into(),
        "-o".into(),
        "ControlPath=none".into(),
        "-o".into(),
        "IgnoreUnknown=WarnWeakCrypto".into(),
        "-o".into(),
        "WarnWeakCrypto=no-pq-kex".into(),
        "-o".into(),
        "ConnectTimeout=10".into(),
    ];
    if cfg.batch_mode {
        args.push("-o".into());
        args.push("BatchMode=yes".into());
    }
    args.push(spec.direction.mode_flag().to_string());
    args.push(spec.forward_arg());
    args.push("--".into());
    args.push(spec.host.to_string());
    args
}

fn publish(evt: &Sender<SessionEvent>, spec: &ForwardSpec, status: Status) {
    let _ = evt.send(SessionEvent {
        spec: spec.clone(),
        status,
    });
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or_default()
}

fn pid_to_raw(pid: u32) -> Option<libc::pid_t> {
    let raw = libc::pid_t::try_from(pid).ok()?;
    (raw > 0).then_some(raw)
}

fn send_signal(pid: u32, sig: libc::c_int) {
    let Some(raw) = pid_to_raw(pid) else {
        return;
    };
    // SAFETY: `raw` is strictly positive (> 0), so kill(2) targets one process
    // only (never 0, -1, or a negative process group); ESRCH is benign on race.
    unsafe {
        libc::kill(raw, sig);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::forward::{Direction, ForwardSpec};
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;

    fn spec(pattern: &str) -> ForwardSpec {
        let args = vec![pattern.to_string()];
        ForwardSpec::parse_all(&args, Direction::Local)
            .unwrap()
            .remove(0)
    }

    fn fake_ssh(dir: &Path, body: &str) -> PathBuf {
        std::fs::create_dir_all(dir).unwrap();
        let path = dir.join("ssh");
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    fn engine(tag: &str, dir: &Path, program: PathBuf, retry_secs: u64) -> EngineConfig {
        let runtime = RuntimeDir::at(dir.join(format!("rt-{tag}")));
        let options = Options {
            retry_secs,
            up_grace_ms: 50,
            ..Options::default()
        };
        let mut cfg = EngineConfig::new(options, runtime);
        cfg.ssh_program = program;
        cfg
    }

    fn next_status(
        rx: &Receiver<SessionEvent>,
        wanted: fn(&Status) -> bool,
        ceiling: Duration,
    ) -> Status {
        let deadline = Instant::now() + ceiling;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            assert!(!left.is_zero(), "no matching status within {ceiling:?}");
            match rx.recv_timeout(left) {
                Ok(event) => {
                    if wanted(&event.status) {
                        return event.status;
                    }
                }
                Err(e) => panic!("no matching status within {ceiling:?}: {e}"),
            }
        }
    }

    #[test]
    fn pid_to_raw_rejects_zero_and_wrapping_values() {
        assert_eq!(pid_to_raw(0), None);
        assert_eq!(pid_to_raw(1), Some(1));
        assert_eq!(pid_to_raw(i32::MAX as u32), Some(i32::MAX));
        assert_eq!(pid_to_raw(i32::MAX as u32 + 1), None);
        assert_eq!(pid_to_raw(u32::MAX), None);
    }

    #[test]
    fn failed_spawn_reports_the_ssh_reason_then_waits() {
        let temp = crate::test_support::TempDir::new("sess-fail");
        let program = fake_ssh(
            temp.path(),
            "echo 'bind [127.0.0.1]:8000: Address already in use' >&2\nexit 255",
        );
        let cfg = engine("fail", temp.path(), program, 1);
        let spec = spec("alpha:8000");
        let sessions = Sessions::start(vec![(spec.clone(), true)], cfg).unwrap();
        let rx = sessions.events();

        let failed = next_status(
            rx,
            |s| matches!(s, Status::Failed { .. }),
            Duration::from_secs(5),
        );
        match failed {
            Status::Failed { reason } => {
                assert!(reason.contains("Address already in use"), "{reason}");
            }
            other => panic!("unexpected {other:?}"),
        }
        let waiting = next_status(
            rx,
            |s| matches!(s, Status::Waiting { .. }),
            Duration::from_secs(2),
        );
        match waiting {
            Status::Waiting { attempt, .. } => assert_eq!(attempt, 1),
            other => panic!("unexpected {other:?}"),
        }
        sessions.shutdown();
    }

    #[test]
    fn restart_during_waiting_spawns_once_and_resets_attempt() {
        let temp = crate::test_support::TempDir::new("sess-wait-restart");
        let counter = temp.path().join("count");
        let body = format!(
            "echo x >> '{}'\necho 'connection refused' >&2\nexit 255",
            counter.display()
        );
        let program = fake_ssh(temp.path(), &body);
        let cfg = engine("wait-restart", temp.path(), program, 30);
        let spec = spec("alpha:8000");
        let sessions = Sessions::start(vec![(spec.clone(), true)], cfg).unwrap();
        let rx = sessions.events();

        next_status(
            rx,
            |s| matches!(s, Status::Waiting { attempt: 1, .. }),
            Duration::from_secs(5),
        );
        sessions.restart(&spec);
        let waiting = next_status(
            rx,
            |s| matches!(s, Status::Waiting { .. }),
            Duration::from_secs(5),
        );
        match waiting {
            Status::Waiting { attempt, .. } => {
                assert_eq!(attempt, 1, "restart during wait must reset attempt");
            }
            other => panic!("unexpected {other:?}"),
        }
        let lines = std::fs::read_to_string(&counter).unwrap().lines().count();
        assert_eq!(
            lines, 2,
            "must spawn exactly once after restart during wait"
        );
        sessions.shutdown();
    }

    #[test]
    fn running_child_comes_up_then_stops_on_request() {
        let temp = crate::test_support::TempDir::new("sess-up");
        let program = fake_ssh(temp.path(), "sleep 30");
        let cfg = engine("up", temp.path(), program, 1);
        let runtime = cfg.runtime.clone();
        let spec = spec("8001:alpha:8000");
        let sessions = Sessions::start(vec![(spec.clone(), true)], cfg).unwrap();
        let rx = sessions.events();

        next_status(rx, Status::is_up, Duration::from_secs(5));
        assert!(sessions.pid_of(&spec) != 0);
        assert!(runtime.record_for(&spec).is_some());

        sessions.set_running(&spec, false);
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut saw_stopped = false;
        while Instant::now() < deadline {
            let left = deadline.saturating_duration_since(Instant::now());
            match rx.recv_timeout(left) {
                Ok(ev) => {
                    assert!(
                        !matches!(ev.status, Status::Failed { .. } | Status::Waiting { .. }),
                        "manual stop must not emit {:?}",
                        ev.status
                    );
                    if matches!(ev.status, Status::Stopped) {
                        saw_stopped = true;
                        break;
                    }
                }
                Err(e) => panic!("expected Stopped: {e}"),
            }
        }
        assert!(saw_stopped);
        assert_eq!(sessions.pid_of(&spec), 0);
        assert!(
            runtime.record_for(&spec).is_none(),
            "stop must remove the session record"
        );
        sessions.shutdown();
    }

    #[test]
    fn restart_replaces_the_child() {
        let temp = crate::test_support::TempDir::new("sess-restart");
        let program = fake_ssh(temp.path(), "sleep 30");
        let cfg = engine("restart", temp.path(), program, 1);
        let spec = spec("alpha:8000");
        let sessions = Sessions::start(vec![(spec.clone(), true)], cfg).unwrap();
        let rx = sessions.events();

        next_status(rx, Status::is_up, Duration::from_secs(5));
        let first = sessions.pid_of(&spec);
        sessions.restart(&spec);
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut second = first;
        while Instant::now() < deadline {
            second = sessions.pid_of(&spec);
            if second != 0 && second != first {
                break;
            }
            thread::sleep(TICK);
        }
        assert_ne!(first, second, "restart must spawn a new child");
        sessions.shutdown();
    }

    #[test]
    fn stopped_row_waits_for_a_start_request() {
        let temp = crate::test_support::TempDir::new("sess-idle");
        let program = fake_ssh(temp.path(), "sleep 30");
        let cfg = engine("idle", temp.path(), program, 1);
        let spec = spec("alpha:8000");
        let sessions = Sessions::start(vec![(spec.clone(), false)], cfg).unwrap();
        let rx = sessions.events();

        next_status(rx, |s| matches!(s, Status::Stopped), Duration::from_secs(5));
        sessions.set_running(&spec, true);
        next_status(rx, Status::is_up, Duration::from_secs(5));
        sessions.shutdown();
    }

    #[test]
    fn remove_stops_the_child_and_drops_its_supervisor() {
        let temp = crate::test_support::TempDir::new("sess-remove");
        let program = fake_ssh(temp.path(), "exec sleep 30");
        let cfg = engine("remove", temp.path(), program, 1);
        let runtime = cfg.runtime.clone();
        let spec = spec("alpha:8000");
        let sessions = Sessions::start(vec![(spec.clone(), true)], cfg).unwrap();
        let rx = sessions.events();

        next_status(rx, Status::is_up, Duration::from_secs(5));
        let pid = sessions.pid_of(&spec);
        sessions.remove(&spec);
        sessions.release();
        drop(sessions);
        assert!(
            !crate::runtime::process_alive(pid),
            "release must drain queued remove"
        );
        assert!(runtime.record_for(&spec).is_none());
        assert!(!runtime.log_path(&spec).exists());
    }

    #[test]
    fn replace_stops_old_before_starting_new() {
        let temp = crate::test_support::TempDir::new("sess-replace");
        let program = fake_ssh(temp.path(), "exec sleep 30");
        let cfg = engine("replace", temp.path(), program, 1);
        let runtime = cfg.runtime.clone();
        let old = spec("alpha:8000");
        let new = spec("beta:8000");
        let sessions = Sessions::start(vec![(old.clone(), true)], cfg).unwrap();
        let rx = sessions.events();

        next_status(rx, Status::is_up, Duration::from_secs(5));
        let old_pid = sessions.pid_of(&old);
        sessions.replace(&old, vec![new.clone()]);
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            let left = deadline.saturating_duration_since(Instant::now());
            if let Ok(ev) = rx.recv_timeout(left)
                && ev.spec == new
                && ev.status.is_up()
            {
                break;
            }
        }
        assert!(!crate::runtime::process_alive(old_pid));
        assert!(runtime.record_for(&old).is_none());
        assert!(runtime.record_for(&new).is_some());
        sessions.shutdown();
    }

    #[test]
    fn adopt_existing_false_ignores_recorded_process() {
        let temp = crate::test_support::TempDir::new("sess-no-adopt");
        let spec = spec("8004:alpha:8000");
        let mut stand_in = std::process::Command::new("yes")
            .arg0("ssh")
            .args([
                "--",
                spec.direction.mode_flag(),
                &spec.forward_arg(),
                "--",
                spec.host.as_str(),
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawns yes");
        let runtime = RuntimeDir::at(temp.path().join("rt-no-adopt"));
        runtime
            .write_record(&SessionRecord {
                spec: spec.clone(),
                ssh_pid: stand_in.id(),
                started_at: 1_700_000_000,
            })
            .unwrap();

        let mut cfg = EngineConfig::new(
            Options {
                retry_secs: 1,
                up_grace_ms: 50,
                ..Options::default()
            },
            runtime,
        )
        .adopt_existing(false);
        cfg.ssh_program = fake_ssh(temp.path(), "exec sleep 30");
        let sessions = Sessions::start(vec![(spec.clone(), true)], cfg).unwrap();
        next_status(sessions.events(), Status::is_up, Duration::from_secs(5));
        assert_ne!(sessions.pid_of(&spec), stand_in.id());
        sessions.shutdown();
        assert!(crate::runtime::process_alive(stand_in.id()));
        let _ = stand_in.kill();
        let _ = stand_in.wait();
    }

    #[test]
    fn huge_option_values_are_clamped_without_panicking() {
        let temp = crate::test_support::TempDir::new("sess-clamp");
        let program = fake_ssh(temp.path(), "exit 255");
        let runtime = RuntimeDir::at(temp.path().join("rt-clamp"));
        let mut cfg = EngineConfig::new(
            Options {
                retry_secs: u64::MAX,
                up_grace_ms: u64::MAX,
                ..Options::default()
            },
            runtime,
        );
        cfg.ssh_program = program;
        let spec = spec("alpha:8000");
        let sessions = Sessions::start(vec![(spec, true)], cfg).unwrap();
        next_status(
            sessions.events(),
            |s| matches!(s, Status::Waiting { .. }),
            Duration::from_secs(5),
        );
        sessions.shutdown();
    }

    #[test]
    fn adopts_a_running_forward_instead_of_spawning_a_second_ssh() {
        let temp = crate::test_support::TempDir::new("sess-adopt");
        let spec = spec("8002:alpha:8000");
        let started_at = 1_700_000_000;

        // A stand-in for the ssh a previous panel left running.
        let mut stand_in = std::process::Command::new("yes")
            .arg0("ssh")
            .args([
                "--",
                spec.direction.mode_flag(),
                &spec.forward_arg(),
                "--",
                spec.host.as_str(),
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawns yes");
        let runtime = RuntimeDir::at(temp.path().join("rt-adopt"));
        runtime
            .write_record(&SessionRecord {
                spec: spec.clone(),
                ssh_pid: stand_in.id(),
                started_at,
            })
            .unwrap();

        let options = Options {
            retry_secs: 1,
            up_grace_ms: 50,
            ..Options::default()
        };
        let mut cfg = EngineConfig::new(options, runtime).batch_mode(true);
        cfg.ssh_program = fake_ssh(temp.path(), "exit 99");
        let sessions = Sessions::start(vec![(spec.clone(), true)], cfg).unwrap();
        let rx = sessions.events();

        let first = rx
            .recv_timeout(Duration::from_secs(5))
            .expect("engine event");
        match first.status {
            Status::Up { since } => {
                let seconds = since
                    .duration_since(UNIX_EPOCH)
                    .expect("start time")
                    .as_secs();
                assert_eq!(seconds, started_at);
            }
            other => panic!("an adopted row must not announce {other:?}"),
        }
        assert_eq!(
            sessions.pid_of(&spec),
            stand_in.id(),
            "must adopt, not respawn"
        );

        // Stopping an adopted forward must terminate it before returning.
        sessions.set_running(&spec, false);
        let stop_deadline = Instant::now() + Duration::from_secs(5);
        while crate::runtime::process_alive(stand_in.id()) && Instant::now() < stop_deadline {
            thread::sleep(TICK);
        }
        assert!(!crate::runtime::process_alive(stand_in.id()));
        let _ = stand_in.wait();
        sessions.shutdown();
    }

    #[test]
    fn a_released_forward_outlives_its_handle() {
        let temp = crate::test_support::TempDir::new("sess-release");
        let program = fake_ssh(temp.path(), "exec sleep 30");
        let cfg = engine("release", temp.path(), program, 1);
        let runtime = cfg.runtime.clone();
        let spec = spec("8003:alpha:8000");
        let sessions = Sessions::start(vec![(spec.clone(), true)], cfg).unwrap();
        let rx = sessions.events();

        next_status(rx, Status::is_up, Duration::from_secs(5));
        let pid = sessions.pid_of(&spec);
        sessions.release();
        drop(sessions);
        assert!(
            crate::runtime::process_alive(pid),
            "a released forward must survive the handle"
        );
        assert!(
            runtime.record_for(&spec).is_some(),
            "release must keep the session record"
        );

        send_signal(pid, libc::SIGTERM);
        let deadline = Instant::now() + Duration::from_secs(2);
        while crate::runtime::process_alive(pid) && Instant::now() < deadline {
            thread::sleep(TICK);
        }
        assert!(
            !crate::runtime::process_alive(pid),
            "no respawn after release"
        );
    }

    #[test]
    fn ssh_args_carry_safety_and_compat_options() {
        let cfg =
            EngineConfig::new(Options::default(), RuntimeDir::at("/tmp/unused")).batch_mode(true);
        let args = ssh_args(&spec("8001:alpha:8000"), &cfg);
        assert!(args.contains(&"-L".to_string()));
        assert!(args.contains(&"127.0.0.1:8001:localhost:8000".to_string()));
        assert!(args.contains(&"ControlMaster=no".to_string()));
        assert!(args.contains(&"ControlPath=none".to_string()));
        assert!(args.contains(&"IgnoreUnknown=WarnWeakCrypto".to_string()));
        assert!(args.contains(&"WarnWeakCrypto=no-pq-kex".to_string()));
        assert!(args.contains(&"BatchMode=yes".to_string()));
        assert_eq!(&args[args.len() - 2..], &["--", "alpha"]);
    }

    #[test]
    fn adopts_and_removes_a_legacy_stem_record() {
        let temp = crate::test_support::TempDir::new("sess-adopt-legacy");
        let spec = spec("8005:alpha:8000");
        let started_at = 1_700_000_123;
        let mut stand_in = std::process::Command::new("yes")
            .arg0("ssh")
            .args([
                "--",
                "-N",
                "-o",
                "WarnWeakCrypto=no",
                "-L",
                &spec.forward_arg(),
                spec.host.as_str(),
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawns yes");
        let wait_deadline = Instant::now() + Duration::from_secs(2);
        while !crate::runtime::process_carries_forward(stand_in.id(), &spec)
            && Instant::now() < wait_deadline
        {
            thread::sleep(Duration::from_millis(20));
        }
        assert!(crate::runtime::process_carries_forward(
            stand_in.id(),
            &spec
        ));
        let runtime = RuntimeDir::at(temp.path().join("rt-adopt-legacy"));
        runtime.ensure().unwrap();
        let legacy_path = runtime.root().join("L-alpha-8005-8000-eccef02d.json");
        std::fs::write(
            &legacy_path,
            serde_json::to_vec(&SessionRecord {
                spec: spec.clone(),
                ssh_pid: stand_in.id(),
                started_at,
            })
            .unwrap(),
        )
        .unwrap();

        let mut cfg = EngineConfig::new(
            Options {
                retry_secs: 1,
                up_grace_ms: 50,
                ..Options::default()
            },
            runtime,
        )
        .batch_mode(true);
        cfg.ssh_program = fake_ssh(temp.path(), "exit 99");
        let sessions = Sessions::start(vec![(spec.clone(), true)], cfg).unwrap();
        let first = sessions
            .events()
            .recv_timeout(Duration::from_secs(5))
            .expect("engine event");
        assert!(matches!(first.status, Status::Up { .. }), "{first:?}");
        assert_eq!(sessions.pid_of(&spec), stand_in.id());

        sessions.set_running(&spec, false);
        let deadline = Instant::now() + Duration::from_secs(5);
        while crate::runtime::process_alive(stand_in.id()) && Instant::now() < deadline {
            thread::sleep(TICK);
        }
        assert!(!crate::runtime::process_alive(stand_in.id()));
        next_status(
            sessions.events(),
            |s| matches!(s, Status::Stopped),
            Duration::from_secs(5),
        );
        let cleanup_deadline = Instant::now() + Duration::from_secs(2);
        while legacy_path.exists() && Instant::now() < cleanup_deadline {
            thread::sleep(TICK);
        }
        assert!(
            !legacy_path.exists(),
            "stopping an adopted legacy forward must remove its legacy record"
        );
        let _ = stand_in.wait();
        sessions.shutdown();
    }
}
