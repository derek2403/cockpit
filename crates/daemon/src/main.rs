use std::{path::PathBuf, process::ExitCode};

use cockpit::{Daemon, config::Config, hook, hooks, secrets, server, wake};
use tokio::signal::unix::{SignalKind, signal};
use tracing_subscriber::EnvFilter;

const HELP: &str = "\
Web control plane for Claude Code

Usage: cockpit [--env-file <path>]
       cockpit hooks install|uninstall [--dry-run] [--env-file <path>]
                                           [--settings <path>]
       cockpit check-commit
       sudo cockpit wake install|uninstall

Options:
      --env-file <path>  Read settings from this file instead of ./.env
  -h, --help             Print help
  -V, --version          Print version

hooks install lets you answer in the web UI, too, when Claude Code in an editor or a
terminal asks for permission. It adds one hook to Claude Code's settings and keeps a copy
of the file; hooks uninstall removes the hook.
      --dry-run          Only print what would change
      --settings <path>  The file to change [settings.json in Claude Code's directory]
      --env-file <path>  Where the hook finds the token [the installed daemon's file]

check-commit looks for secrets in what is staged in the repository of this folder and names
the places. Agents and terminals that cockpit starts have git run it before every commit.

wake install lets the daemon wake the Mac for scheduled prompts, and nothing more: it
allows you to run pmset for this one purpose without a password. wake uninstall takes
that back.

Settings (environment variables win over the file):
  AGENT_AUTH_TOKEN        Required bearer token, 32 or more characters
  COCKPIT_HOST            mac (default) or server. Server mode disables wake, keep-awake,
                          clipboard, screen sharing and installing updates.
  COCKPIT_ROLE_FILE       Optional path to the role JSON. Unset means always active.
                          With a path but no file, the Mac is active.
  COCKPIT_TAKE_OVER       Set to on, on both paired hosts, to allow manual takeover.
  COCKPIT_PEER_URL        Other host's HTTP(S) origin. Set all three peer settings together.
  COCKPIT_PEER_KEY        Incoming peer bearer key for this host
  COCKPIT_PEER_SEND_KEY   Other host's incoming key. Each key needs at least 32 visible
                          ASCII characters and must differ from AGENT_AUTH_TOKEN.
                          Step-down requires COCKPIT_ROLE_FILE.
  WATCH_ROOT              Where choosing a folder to open begins [~/Developer]
  CLAUDE_DIR              Claude Code's data directory [~/.claude]
  BIND_ADDR               Comma-separated loopback or private ip:port [127.0.0.1:4123]
  ALLOWED_ORIGIN          Comma-separated origins of UIs hosted elsewhere
  CODEX_BIN               Optional codex executable [looked up on PATH]
  CLAUDE_BIN              The claude executable [looked up on PATH]
  CLAUDE_PERMISSION_MODE  Passed on as --permission-mode
  TAILSCALE_BIN           The tailscale executable, for previews [looked up]
  COCKPIT_STATE_DIR       Where the daemon keeps its state [~/.cockpit]
  COCKPIT_COMMIT_CHECK    Set to off to let agents and terminals commit without the check
                          for secrets [on]
  UI_DIR                  The compiled web UI [./dist]
  COCKPIT_TERMINAL_KEEP_MINUTES
                          How long a terminal runs on without a client [30]
  RUST_LOG                Log filter [info]";

enum Action {
    Print(String),
    Run {
        env_file: Option<PathBuf>,
    },
    Hooks(hooks::Request),
    Wake(hooks::Change),
    CheckCommit,
    /// What Claude Code runs. Not in the help, as it is of no use by hand.
    Ask {
        env_file: PathBuf,
    },
}

fn parse_hooks_args(mut args: impl Iterator<Item = String>) -> Result<Action, String> {
    let action = args.next().unwrap_or_default();
    let (mut env_file, mut settings, mut dry_run) = (None, None, false);
    while let Some(arg) = args.next() {
        let mut path = |name: &str| args.next().ok_or(format!("{name} needs a path"));
        match arg.as_str() {
            "--env-file" => env_file = Some(PathBuf::from(path("--env-file")?)),
            "--settings" => settings = Some(PathBuf::from(path("--settings")?)),
            "--dry-run" => dry_run = true,
            other => return Err(format!("unknown argument {other:?}; see --help")),
        }
    }
    let change = match action.as_str() {
        "ask" => {
            let env_file = env_file.ok_or("hooks ask needs --env-file")?;
            return Ok(Action::Ask { env_file });
        }
        "install" => hooks::Change::Install,
        "uninstall" => hooks::Change::Uninstall,
        _ => return Err("hooks needs install or uninstall; see --help".into()),
    };
    Ok(Action::Hooks(hooks::Request {
        change,
        settings,
        env_file,
        dry_run,
    }))
}

fn parse_wake_args(mut args: impl Iterator<Item = String>) -> Result<Action, String> {
    match (args.next().as_deref(), args.next()) {
        (Some("install"), None) => Ok(Action::Wake(hooks::Change::Install)),
        (Some("uninstall"), None) => Ok(Action::Wake(hooks::Change::Uninstall)),
        _ => Err("wake needs install or uninstall, and nothing else; see --help".into()),
    }
}

/// What a command that ends at once has to say.
fn tell(result: Result<String, String>) -> ExitCode {
    match result {
        Ok(report) => {
            println!("{report}");
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("cockpit: {e}");
            ExitCode::FAILURE
        }
    }
}

fn parse_args(mut args: impl Iterator<Item = String>) -> Result<Action, String> {
    let mut env_file = None;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "hooks" if env_file.is_none() => return parse_hooks_args(args),
            "wake" if env_file.is_none() => return parse_wake_args(args),
            "check-commit" if env_file.is_none() => {
                return match args.next() {
                    None => Ok(Action::CheckCommit),
                    Some(_) => Err("check-commit takes nothing else; see --help".into()),
                };
            }
            "-h" | "--help" => return Ok(Action::Print(HELP.into())),
            "-V" | "--version" => {
                return Ok(Action::Print(
                    concat!("cockpit ", env!("CARGO_PKG_VERSION")).into(),
                ));
            }
            "--env-file" => {
                env_file = Some(args.next().ok_or("--env-file needs a path")?.into());
            }
            other => match other.strip_prefix("--env-file=") {
                Some(path) => env_file = Some(path.into()),
                None => return Err(format!("unknown argument {other:?}; see --help")),
            },
        }
    }
    Ok(Action::Run { env_file })
}

fn main() -> ExitCode {
    let env_file = match parse_args(std::env::args().skip(1)) {
        Ok(Action::Run { env_file }) => env_file,
        Ok(Action::Print(text)) => {
            println!("{text}");
            return ExitCode::SUCCESS;
        }
        Ok(Action::Hooks(request)) => return tell(hooks::run(request)),
        Ok(Action::Wake(change)) => return tell(wake::permission::run(change)),
        Ok(Action::CheckCommit) => return secrets::check_commit(),
        // Always a success: the failure of a hook could show up in the user's chat.
        Ok(Action::Ask { env_file }) => {
            match hook::ask(&env_file) {
                Ok(Some(decision)) => println!("{decision}"),
                Ok(None) => {}
                Err(e) => eprintln!("cockpit does not answer: {e}"),
            }
            return ExitCode::SUCCESS;
        }
        Err(e) => {
            eprintln!("cockpit: {e}");
            return ExitCode::from(2);
        }
    };
    let mut filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    // At trace level these print frames and headers: prompts, terminal data, the token.
    for quiet in [
        "tungstenite=info",
        "tokio_tungstenite=info",
        "hyper=info",
        "hyper_util=info",
    ] {
        filter = filter.add_directive(quiet.parse().expect("a valid directive"));
    }
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .with_ansi(std::io::IsTerminal::is_terminal(&std::io::stderr()))
        .init();

    match run(env_file) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            tracing::error!("{e}");
            ExitCode::FAILURE
        }
    }
}

fn run(env_file: Option<PathBuf>) -> Result<(), String> {
    let config = Config::load(env_file.as_deref())?;
    server::raise_file_limit();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .max_blocking_threads(32)
        .enable_all()
        .build()
        .map_err(|e| e.to_string())?;
    let result = runtime.block_on(async {
        let mut terminate = signal(SignalKind::terminate()).map_err(|e| e.to_string())?;
        let daemon = Daemon::start(config).await.map_err(|e| e.to_string())?;
        tokio::select! {
            _ = daemon.stopping() => {}
            _ = terminate.recv() => {}
            _ = tokio::signal::ctrl_c() => {}
        }
        tracing::info!("stopping");
        daemon.shutdown().await;
        Ok(())
    });
    runtime.shutdown_background();
    result
}
