# Changelog

## Unreleased

## 0.2.1 - 2026-12-31

## 0.2.0 - 2026-12-31

### Breaking Changes

- Declared Linux-only support at compile time (`compile_error!` on non-Linux targets, since process inspection uses `/proc`).
- `config::config_path()` now returns `Result<PathBuf>` and errors when neither `XDG_CONFIG_HOME` nor `HOME` is set instead of falling back to a relative path.
- `Host::parse()` now rejects leading `-` and control characters to prevent SSH option and terminal escape injection.
- Replaced `runtime::process_carries()` with `runtime::process_carries_forward(pid, spec)` matching executable name, `-L`/`-R`, exact forward argument, and target host.
- Headless runs (`sl <pattern>`) now use an isolated per-invocation runtime directory (`headless-<pid>-<nanos>-<seq>`), never adopt or kill panel tunnels, and keep retrying after disconnects once at least one forward has come up (exiting `1` only if every row fails during initial startup).

### Fixed

- Guarded `libc::kill` against negative/wrapping PIDs (`u32` > `i32::MAX`), switched owned-child termination to an unreaped `try_wait` loop with `SIGTERM` → `SIGKILL` escalation, and used Linux `pidfd` (with cmdline re-check fallback) when terminating adopted processes.
- Added `--` before the destination host, `-o ControlMaster=no -o ControlPath=none`, and `-o IgnoreUnknown=WarnWeakCrypto -o WarnWeakCrypto=no-pq-kex` for SSH option safety and OpenSSH `< 10.1` compatibility.
- Fixed restart during `Waiting` spawning twice without resetting `attempt`, and prevented manual stops from emitting spurious `Failed`/`Waiting` events.
- Fixed record cleanup after `stop`/`restart`/`remove`/`shutdown`, ensured `shutdown()` waits for active and removing supervisors, and drained queued removals/replacements inside `release()` before quitting.
- Used `O_DIRECTORY | O_NOFOLLOW` + `fchmod`, `/tmp/sl-<uid>` fallback, advisory file locking for record updates/pruning, `O_EXCL` atomic temp files preserving `config.toml` permissions, and terminal escape sanitization on `ssh` stderr logs.
- Fixed headless mode installing signal handlers after `Sessions::start()` and leaking temporary dirs on early failure; preserved `SIG_IGN` for `SIGHUP` and disabled ANSI codes when stdout is non-TTY or `NO_COLOR` is set.
- Made TUI config mutations (`save_editor`, `delete_row`, `toggle_selected`, `set_all`) transactional and stopped `toggle_selected`/`set_all` from overwriting save errors; clamped selection when editing hides a row under an active filter.
- Added `TerminalGuard` panic hook and immediate signal exit handling (activating raw-mode cleanup only after `enable_raw_mode()` succeeds); released forwards if `enter()` fails.
- Handled narrow/short terminals (column shrinking and dropping below 47 cols, wrapped hints capped to preserve the status/detail row, tail-truncated filter bar keeping the caret visible, accurate display widths via `ratatui`), fixed stale `"press n"` error text to `"press a"`, removed `.log` on row deletion, guarded `ALT` modifiers, and compared full log contents before redrawing.
- Replaced `DefaultHasher` with deterministic 32-bit FNV-1a for runtime filenames, implemented `Error::source()`, and cleaned up test temp directories.

### Changed

- Set `rust-version = "1.91"`, enabled `[lints.rust]` and `clippy::pedantic`, added `[profile.release]`/`[profile.dist]`, `[package.metadata.release]`, `dist-workspace.toml`, and GitHub Actions CI/Release workflows following `zhis`.
- Updated `README.md` with Linux-only, OpenSSH option, headless isolation, `c`, and `ctrl-c` documentation.
