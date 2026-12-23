use std::{path::PathBuf, process::ExitCode};

use cockpit::{Daemon, config::Config, hook, server};
use tokio::signal::unix::{SignalKind, signal};
use tracing_subscriber::EnvFilter;

const HELP: &str = "\
Web control plane for Claude Code on this Mac

Usage: cockpit [--env-file <path>]

Options:
      --env-file <path>  Read settings from this file instead of ./.env
  -h, --help             Print help
  -V, --version          Print version

Settings (environment variables win over the file):
  AGENT_AUTH_TOKEN        Required bearer token, 32 or more characters
  WATCH_ROOT              Where choosing a folder to open begins [~/Developer]
  CLAUDE_DIR              Claude Code's data directory [~/.claude]
  BIND_ADDR               Comma-separated loopback or private ip:port [127.0.0.1:4123]
  ALLOWED_ORIGIN          Comma-separated origins of UIs hosted elsewhere
  CLAUDE_BIN              The claude executable [looked up on PATH]
  CLAUDE_PERMISSION_MODE  Passed on as --permission-mode
  COCKPIT_STATE_DIR       Where the daemon keeps its state [~/.cockpit]
  UI_DIR                  The compiled web UI [./dist]
  COCKPIT_TERMINAL_KEEP_MINUTES
                          How long a terminal runs on without a client [30]
  RUST_LOG                Log filter [info]";

enum Action {
    Print(String),
    Run {
        env_file: Option<PathBuf>,
    },
    /// What Claude Code runs. Not in the help, as it is of no use by hand.
    Ask {
        env_file: PathBuf,
    },
}

fn parse_hooks_args(mut args: impl Iterator<Item = String>) -> Result<Action, String> {
    match (args.next().as_deref(), args.next().as_deref(), args.next()) {
        (Some("ask"), Some("--env-file"), Some(path)) => Ok(Action::Ask {
            env_file: path.into(),
        }),
        _ => Err("hooks ask needs --env-file".into()),
    }
}

fn parse_args(mut args: impl Iterator<Item = String>) -> Result<Action, String> {
    let mut env_file = None;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "hooks" if env_file.is_none() => return parse_hooks_args(args),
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
