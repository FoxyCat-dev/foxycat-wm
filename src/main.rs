#![allow(irrefutable_let_patterns)]

mod config;
mod decorations;
mod grabs;
mod handlers;
mod input;
mod ipc_bridge;
mod state;
mod window;
mod winit;
mod workspaces;

use std::ffi::OsString;
use std::process::Command;

use smithay::reexports::{calloop::EventLoop, wayland_server::Display};

pub use state::FoxycatWm;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    init_logging();

    let command = match parse_args(std::env::args_os().skip(1)) {
        Ok(Args::Run(command)) => command,
        Ok(Args::Help) => {
            print_help();
            return Ok(());
        }
        Ok(Args::Version) => {
            println!("foxycat-wm {}", env!("CARGO_PKG_VERSION"));
            return Ok(());
        }
        Err(message) => {
            eprintln!("foxycat-wm: {message}");
            print_help();
            std::process::exit(2);
        }
    };

    let mut event_loop: EventLoop<FoxycatWm> = EventLoop::try_new()?;
    let display: Display<FoxycatWm> = Display::new()?;
    let mut state = FoxycatWm::new(&mut event_loop, display);

    // Nested/winit backend (development and integration testing milestone).
    crate::winit::init_winit(&mut event_loop, &mut state)?;

    // Point child clients at this compositor.
    unsafe { std::env::set_var("WAYLAND_DISPLAY", &state.socket_name) };
    eprintln!(
        "foxycat-wm: nested compositor listening on WAYLAND_DISPLAY={}",
        state.socket_name.to_string_lossy()
    );

    if let Some((program, args)) = command {
        let mut child = Command::new(&program);
        child.args(&args);
        match child.spawn() {
            Ok(child) => eprintln!("foxycat-wm: spawned {:?} (pid {})", program, child.id()),
            Err(error) => eprintln!("foxycat-wm: failed to spawn {program:?}: {error}"),
        }
    }

    event_loop.run(None, &mut state, move |_| {
        // FoxycatWm is running.
    })?;

    Ok(())
}

enum Args {
    Run(Option<(OsString, Vec<OsString>)>),
    Help,
    Version,
}

fn parse_args(args: impl IntoIterator<Item = OsString>) -> Result<Args, String> {
    let mut args = args.into_iter();
    let Some(arg) = args.next() else {
        return Ok(Args::Run(None));
    };
    match arg.to_string_lossy().as_ref() {
        "-h" | "--help" => Ok(Args::Help),
        "-V" | "--version" => Ok(Args::Version),
        "-c" | "--command" => {
            let program = args
                .next()
                .ok_or_else(|| "-c/--command requires a program".to_owned())?;
            let rest: Vec<OsString> = args.collect();
            Ok(Args::Run(Some((program, rest))))
        }
        other => Err(format!("unknown argument: {other}")),
    }
}

fn print_help() {
    println!(
        "Usage: foxycat-wm [-c|--command PROGRAM [ARGS...]]\n\n\
         Runs the FoxyCat compositor with the nested winit backend and optionally spawns a client.\n\
         \nOptions:\n  -c, --command PROGRAM [ARGS...]  Spawn a Wayland client inside the compositor\n  -h, --help                       Show this help\n  -V, --version                    Show version"
    );
}

fn init_logging() {
    if let Ok(env_filter) = tracing_subscriber::EnvFilter::try_from_default_env() {
        tracing_subscriber::fmt().with_env_filter(env_filter).init();
    } else {
        tracing_subscriber::fmt::init();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(items: &[&str]) -> Vec<OsString> {
        items.iter().map(OsString::from).collect()
    }

    #[test]
    fn parses_help_and_version() {
        assert!(matches!(parse_args(args(&["--help"])), Ok(Args::Help)));
        assert!(matches!(parse_args(args(&["-V"])), Ok(Args::Version)));
    }

    #[test]
    fn parses_command_with_arguments() {
        match parse_args(args(&["-c", "program", "arg1", "arg2"])) {
            Ok(Args::Run(Some((program, rest)))) => {
                assert_eq!(program, OsString::from("program"));
                assert_eq!(rest, vec![OsString::from("arg1"), OsString::from("arg2")]);
            }
            _ => panic!("expected command"),
        }
        match parse_args(args(&[])) {
            Ok(Args::Run(None)) => {}
            _ => panic!("expected empty run"),
        }
        assert!(parse_args(args(&["--command"])).is_err());
        assert!(parse_args(args(&["--bogus"])).is_err());
    }
}
