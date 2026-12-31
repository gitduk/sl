//! Headless front-end: the same engine, printed as mapping lines.

use std::collections::HashMap;
use std::io::IsTerminal;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use crate::forward::ForwardSpec;
use crate::sessions::{SessionEvent, Sessions, Status};

static SIGNALLED: AtomicBool = AtomicBool::new(false);

/// How long to wait for the next engine event before re-checking the signal.
const IDLE_POLL: Duration = Duration::from_millis(200);

extern "C" fn on_signal(_: libc::c_int) {
    SIGNALLED.store(true, Ordering::SeqCst);
}

pub fn install_signal_handlers() {
    // SAFETY: `libc::sigaction` is plain C data; zero-initializing before
    // setting `sa_sigaction`, `sa_flags`, and `sa_mask` is valid. `on_signal`
    // only sets an AtomicBool, which is async-signal-safe.
    unsafe {
        let mut action: libc::sigaction = std::mem::zeroed();
        action.sa_sigaction = on_signal as *const () as libc::sighandler_t;
        action.sa_flags = 0;
        libc::sigemptyset(&raw mut action.sa_mask);
        libc::sigaction(libc::SIGINT, &raw const action, std::ptr::null_mut());
        libc::sigaction(libc::SIGTERM, &raw const action, std::ptr::null_mut());
        let mut old_hup: libc::sigaction = std::mem::zeroed();
        if libc::sigaction(libc::SIGHUP, std::ptr::null(), &raw mut old_hup) == 0
            && old_hup.sa_sigaction != libc::SIG_IGN
        {
            libc::sigaction(libc::SIGHUP, &raw const action, std::ptr::null_mut());
        }
    }
}

/// Returns true once after a handled termination signal arrived.
pub fn take_signal() -> bool {
    SIGNALLED.swap(false, Ordering::SeqCst)
}

/// Prints status changes until Ctrl-C, or until every row fails during initial
/// startup. Once at least one forward has come up, disconnects keep retrying.
#[must_use]
pub fn run(sessions: &Sessions, specs: &[ForwardSpec]) -> i32 {
    let mut statuses: HashMap<ForwardSpec, Status> = specs
        .iter()
        .map(|spec| (spec.clone(), Status::Starting))
        .collect();
    let mut ever_up = false;
    let use_color = stdout_uses_color();
    let events = sessions.events();

    loop {
        if take_signal() {
            sessions.shutdown();
            return 0;
        }
        match events.recv_timeout(IDLE_POLL) {
            Ok(event) => absorb(&mut statuses, &mut ever_up, event, use_color),
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => return 0,
        }
        while let Ok(event) = events.try_recv() {
            absorb(&mut statuses, &mut ever_up, event, use_color);
        }
        if should_give_up(&statuses, ever_up) {
            eprintln!("sl: no forward is up, giving up");
            sessions.shutdown();
            return 1;
        }
    }
}

fn should_give_up(statuses: &HashMap<ForwardSpec, Status>, ever_up: bool) -> bool {
    if ever_up {
        return false;
    }
    let settled = statuses
        .values()
        .filter(|status| !matches!(status, Status::Starting))
        .count();
    settled == statuses.len() && !statuses.values().any(Status::is_up)
}

fn absorb(
    statuses: &mut HashMap<ForwardSpec, Status>,
    ever_up: &mut bool,
    event: SessionEvent,
    use_color: bool,
) {
    if event.status.is_up() {
        *ever_up = true;
    }
    print_event(&event, use_color);
    statuses.insert(event.spec, event.status);
}

fn stdout_uses_color() -> bool {
    std::io::stdout().is_terminal()
        && std::env::var_os("NO_COLOR").is_none_or(|value| value.is_empty())
}

fn format_event(event: &SessionEvent, use_color: bool) -> (Option<String>, Option<String>) {
    let spec = &event.spec;
    let mark = spec.direction.tag();
    let listen = spec.listen_display();
    let target = spec.target_display();
    match &event.status {
        Status::Starting => (None, None),
        Status::Up { .. } => {
            let line = if use_color {
                format!(
                    "\x1b[32m[{mark}]\x1b[0m \x1b[32m{listen:<10}\x1b[0m ⇒  \x1b[34m{target}\x1b[0m"
                )
            } else {
                format!("[{mark}] {listen:<10} ⇒  {target}")
            };
            (Some(line), None)
        }
        Status::Failed { reason } => {
            let line = if use_color {
                format!("\x1b[31m[x]\x1b[0m \x1b[31m{listen:<10}\x1b[0m ⇒  \x1b[31m{target}\x1b[0m")
            } else {
                format!("[x] {listen:<10} ⇒  {target}")
            };
            let clean = crate::runtime::sanitize_terminal_text(reason);
            (Some(line), Some(format!("    {clean}")))
        }
        Status::Waiting { attempt, retry_at } => {
            let left = retry_at
                .saturating_duration_since(Instant::now())
                .as_secs()
                .max(1);
            (
                None,
                Some(format!("[~] {listen}: retry #{attempt} in {left}s")),
            )
        }
        Status::Stopped => (None, Some(format!("[~] {listen}: stopped"))),
    }
}

fn print_event(event: &SessionEvent, use_color: bool) {
    let (out, err) = format_event(event, use_color);
    if let Some(line) = out {
        println!("{line}");
    }
    if let Some(line) = err {
        eprintln!("{line}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::forward::Direction;
    use std::time::SystemTime;

    fn spec(pattern: &str) -> ForwardSpec {
        ForwardSpec::parse_all(&[pattern.to_string()], Direction::Local)
            .unwrap()
            .remove(0)
    }

    #[test]
    fn gives_up_only_when_initial_startup_fails() {
        let s = spec("alpha:8000");
        let mut statuses = HashMap::new();
        statuses.insert(s.clone(), Status::Starting);
        assert!(!should_give_up(&statuses, false));

        statuses.insert(
            s.clone(),
            Status::Failed {
                reason: "refused".into(),
            },
        );
        assert!(should_give_up(&statuses, false));
        assert!(
            !should_give_up(&statuses, true),
            "after coming up once, disconnects must keep retrying"
        );
    }

    #[test]
    fn format_event_omits_ansi_when_color_is_off() {
        let event = SessionEvent {
            spec: spec("alpha:8000"),
            status: Status::Up {
                since: SystemTime::now(),
            },
        };
        let (plain, _) = format_event(&event, false);
        let plain = plain.unwrap();
        assert!(!plain.contains("\x1b["), "{plain}");
        assert!(plain.contains("[L]"), "{plain}");

        let (colored, _) = format_event(&event, true);
        assert!(colored.unwrap().contains("\x1b[32m"));
    }
}
