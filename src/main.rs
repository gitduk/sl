use clap::Parser;
use sl::config::{self, Config};
use sl::error::Result;
use sl::forward::{Direction, ForwardSpec};
use sl::report;
use sl::runtime::RuntimeDir;
use sl::sessions::{EngineConfig, Sessions};

#[derive(Parser)]
#[command(name = "sl", version, about = "SSH port forwarding with a panel")]
struct Cli {
    /// Patterns: <host>:<port>[,<port>...] or <entry>:<host>:<target>
    patterns: Vec<String>,

    /// Forward in the remote direction
    #[arg(short = 'r', long)]
    remote: bool,
}

fn main() {
    let cli = Cli::parse();
    let code = match dispatch(&cli) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("sl: {e}");
            2
        }
    };
    std::process::exit(code);
}

fn dispatch(cli: &Cli) -> Result<i32> {
    if cli.patterns.is_empty() {
        return sl::tui::run(config::config_path()?);
    }
    headless(&cli.patterns, cli.remote)
}

struct CleanupDir(std::path::PathBuf);

impl Drop for CleanupDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Without a panel: the same engine, isolated from panel runtime state,
/// printed as mapping lines until Ctrl-C.
fn headless(patterns: &[String], remote: bool) -> Result<i32> {
    let direction = if remote {
        Direction::Remote
    } else {
        Direction::Local
    };
    let specs = ForwardSpec::parse_all(patterns, direction)?;
    let options = load_options();
    report::install_signal_handlers();
    let runtime = RuntimeDir::resolve_headless()?;
    let _cleanup = CleanupDir(runtime.root().to_path_buf());
    let cfg = EngineConfig::new(options, runtime).adopt_existing(false);
    let sessions = Sessions::start(specs.iter().map(|s| (s.clone(), true)).collect(), cfg)?;
    let code = report::run(&sessions, &specs);
    drop(sessions);
    Ok(code)
}

fn load_options() -> config::Options {
    let path = match config::config_path() {
        Ok(path) => path,
        Err(e) => {
            eprintln!("sl: ignoring config: {e}");
            return config::Options::default();
        }
    };
    match Config::load(&path) {
        Ok(config) => config.options,
        Err(e) => {
            eprintln!("sl: ignoring config: {e}");
            config::Options::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_parses_panel_local_and_remote_modes() {
        let panel = Cli::try_parse_from(["sl"]).unwrap();
        assert!(panel.patterns.is_empty());
        assert!(!panel.remote);

        let local = Cli::try_parse_from(["sl", "wk:8000", "8001:wk:8000"]).unwrap();
        assert_eq!(local.patterns, vec!["wk:8000", "8001:wk:8000"]);
        assert!(!local.remote);

        let remote = Cli::try_parse_from(["sl", "-r", "5056:wk:8080"]).unwrap();
        assert_eq!(remote.patterns, vec!["5056:wk:8080"]);
        assert!(remote.remote);

        let dash = Cli::try_parse_from(["sl", "--", "-oProxyCommand=id:8000"]).unwrap();
        assert!(ForwardSpec::parse_all(&dash.patterns, Direction::Local).is_err());
    }
}
