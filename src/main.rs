#![allow(irrefutable_let_patterns)]

mod config;
mod cursor;
mod decorations;
mod dnd;
mod focus;
mod grabs;
mod handlers;
mod input;
mod ipc_bridge;
mod layer_focus;
mod lifecycle;
mod output_config;
mod output_render;
mod screencopy;
mod session_lock;
mod state;
mod udev;
mod window;
mod winit;
mod workspaces;
mod xwayland;

use std::ffi::OsString;

use smithay::reexports::{
    calloop::{
        EventLoop,
        signals::{Signal, Signals},
    },
    wayland_server::Display,
};

pub use state::FoxycatWm;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    init_logging();

    let options = match parse_args(std::env::args_os().skip(1)) {
        Ok(Args::Run(options)) => options,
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
    let backend = options.backend.resolve();
    let greeter_mode = options.greeter;

    let mut event_loop: EventLoop<'static, FoxycatWm> = EventLoop::try_new()?;
    install_signal_handlers(&event_loop)?;
    let display: Display<FoxycatWm> = Display::new()?;
    let mut state = FoxycatWm::new(&mut event_loop, display);
    state.lifecycle.greeter_mode = greeter_mode;

    match backend {
        BackendKind::Udev => {
            crate::udev::init_udev(&mut event_loop, &mut state)?;
        }
        BackendKind::Winit => {
            if matches!(state.config.renderer, crate::config::RendererChoice::Pixman) {
                tracing::warn!(
                    "pixman renderer is not supported by the nested winit backend; using GL"
                );
            }
            crate::winit::init_winit(&mut event_loop, &mut state)?;
        }
    }

    // Point child clients at this compositor before starting XWayland or any
    // child processes. Clear any inherited DISPLAY so children only receive
    // one when this compositor's XWayland is ready (FR-WM-013), and export the
    // FoxyCat session identity for normal desktop sessions (FR-SYS-003).
    unsafe {
        std::env::set_var("WAYLAND_DISPLAY", &state.socket_name);
        std::env::remove_var("DISPLAY");
        if !greeter_mode {
            for (key, value) in session_child_environment() {
                std::env::set_var(key, value);
            }
        }
    }
    eprintln!(
        "foxycat-wm: compositor listening on WAYLAND_DISPLAY={} (backend={}, mode={})",
        state.socket_name.to_string_lossy(),
        match backend {
            BackendKind::Udev => "udev",
            BackendKind::Winit => "winit",
        },
        if greeter_mode { "greeter" } else { "normal" }
    );

    if greeter_mode {
        if let Err(error) = state.spawn_greeter() {
            tracing::error!(%error, "failed to launch greeter process");
            return Err(error.into());
        }
    } else {
        state.pending_command = options.command;
        if !state.start_xwayland() {
            state.on_session_ready();
        }
    }

    let loop_result = event_loop.run(None, &mut state, |state| {
        state.space.refresh();
        state.popups.cleanup();
        let _ = state.display_handle.flush_clients();
    });
    if !state.lifecycle.shutting_down {
        state.shutdown();
    }
    let exit_code = state.lifecycle.exit_code.take();
    drop(state);
    drop(event_loop);
    loop_result?;
    if let Some(code) = exit_code
        && code != 0
    {
        std::process::exit(code);
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BackendChoice {
    Auto,
    Udev,
    Winit,
}

impl BackendChoice {
    fn resolve(self) -> BackendKind {
        match self {
            BackendChoice::Udev => BackendKind::Udev,
            BackendChoice::Winit => BackendKind::Winit,
            BackendChoice::Auto => {
                // Nested winit is used automatically when a host display is
                // available (development inside another Wayland/X11 session);
                // production sessions use the hardware udev backend.
                if std::env::var_os("WAYLAND_DISPLAY").is_some()
                    || std::env::var_os("DISPLAY").is_some()
                {
                    BackendKind::Winit
                } else {
                    BackendKind::Udev
                }
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BackendKind {
    Udev,
    Winit,
}

struct RunOptions {
    backend: BackendChoice,
    command: Option<(OsString, Vec<OsString>)>,
    greeter: bool,
}

enum Args {
    Run(RunOptions),
    Help,
    Version,
}

fn parse_args(args: impl IntoIterator<Item = OsString>) -> Result<Args, String> {
    let mut args = args.into_iter();
    let mut backend = BackendChoice::Auto;
    let mut command = None;
    let mut greeter = false;
    while let Some(arg) = args.next() {
        match arg.to_string_lossy().as_ref() {
            "-h" | "--help" => return Ok(Args::Help),
            "-V" | "--version" => return Ok(Args::Version),
            "--backend" => {
                let value = args
                    .next()
                    .ok_or_else(|| "--backend requires a value (auto, udev, winit)".to_owned())?;
                backend = match value.to_string_lossy().as_ref() {
                    "auto" => BackendChoice::Auto,
                    "udev" => BackendChoice::Udev,
                    "winit" | "nested" => BackendChoice::Winit,
                    other => {
                        return Err(format!(
                            "unknown backend \"{other}\" (expected auto, udev, or winit)"
                        ));
                    }
                };
            }
            "--udev" => backend = BackendChoice::Udev,
            "--winit" | "--nested" => backend = BackendChoice::Winit,
            "--greeter" => greeter = true,
            "-c" | "--command" => {
                let program = args
                    .next()
                    .ok_or_else(|| "-c/--command requires a program".to_owned())?;
                let rest: Vec<OsString> = args.collect();
                command = Some((program, rest));
                break;
            }
            other => return Err(format!("unknown argument: {other}")),
        }
    }
    if greeter && command.is_some() {
        return Err("--greeter cannot be combined with -c/--command".to_owned());
    }
    Ok(Args::Run(RunOptions {
        backend,
        command,
        greeter,
    }))
}

fn print_help() {
    println!(
        "Usage: foxycat-wm [OPTIONS]\n\n\
         Runs the FoxyCat Wayland compositor and window manager.\n\
         \nOptions:\n  \
         --backend <auto|udev|winit>  Backend selection (default: auto; nested winit if\n  \
                                      WAYLAND_DISPLAY or DISPLAY is set, otherwise udev)\n  \
         --udev                       Use the hardware udev/DRM/libseat backend\n  \
         --winit, --nested            Use the nested winit backend (development)\n  \
         --greeter                    Run the minimal greeter compositor (launches\n  \
                                      foxycat-dm greeter, no XWayland/shell)\n  \
         -c, --command PROGRAM [ARGS...]  Spawn a Wayland client inside the compositor\n  \
         -h, --help                   Show this help\n  \
         -V, --version                Show version"
    );
}

fn init_logging() {
    if let Ok(env_filter) = tracing_subscriber::EnvFilter::try_from_default_env() {
        tracing_subscriber::fmt().with_env_filter(env_filter).init();
    } else {
        tracing_subscriber::fmt::init();
    }
}

/// Restores the default signal mask for spawned child processes. Only
/// async-signal-safe libc calls are used (required by `pre_exec`).
pub(crate) fn unblock_child_signals() -> std::io::Result<()> {
    unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        if libc::sigemptyset(&mut set) != 0 {
            return Err(std::io::Error::last_os_error());
        }
        for signal in [libc::SIGHUP, libc::SIGTERM, libc::SIGINT, libc::SIGCHLD] {
            if libc::sigaddset(&mut set, signal) != 0 {
                return Err(std::io::Error::last_os_error());
            }
        }
        if libc::sigprocmask(libc::SIG_UNBLOCK, &set, std::ptr::null_mut()) != 0 {
            return Err(std::io::Error::last_os_error());
        }
    }
    Ok(())
}

/// Installs the signalfd event source before any threads or children inherit
/// the process signal mask: SIGHUP reloads configuration (FR-WM-024),
/// SIGTERM/SIGINT shut down cleanly (FR-WM-006), and SIGCHLD reaps and
/// supervises the shell/greeter children (FR-WM-006/007).
fn install_signal_handlers(
    event_loop: &EventLoop<'static, FoxycatWm>,
) -> Result<(), Box<dyn std::error::Error>> {
    let signals = Signals::new(&[
        Signal::SIGHUP,
        Signal::SIGTERM,
        Signal::SIGINT,
        Signal::SIGCHLD,
    ])?;
    event_loop
        .handle()
        .insert_source(signals, |event, _, state: &mut FoxycatWm| {
            match event.signal() {
                Signal::SIGHUP => {
                    tracing::info!("received SIGHUP; reloading WM configuration");
                    state.reload_config();
                }
                Signal::SIGTERM | Signal::SIGINT => {
                    state.shutdown();
                }
                Signal::SIGCHLD => {
                    state.reap_children();
                }
                _ => {}
            }
        })
        .map_err(|error| -> Box<dyn std::error::Error> { Box::new(error) })?;
    Ok(())
}

fn session_child_environment() -> [(&'static str, &'static str); 2] {
    [
        ("XDG_SESSION_TYPE", "wayland"),
        ("XDG_CURRENT_DESKTOP", "FoxyCat"),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    /// REQ: FR-SYS-003 — normal sessions export the Wayland session type and
    /// FoxyCat desktop name to every child process.
    #[test]
    fn session_environment_exports_foxycat_identity() {
        assert_eq!(
            session_child_environment(),
            [
                ("XDG_SESSION_TYPE", "wayland"),
                ("XDG_CURRENT_DESKTOP", "FoxyCat"),
            ]
        );
    }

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
            Ok(Args::Run(options)) => {
                let (program, rest) = options.command.expect("expected command");
                assert_eq!(program, OsString::from("program"));
                assert_eq!(rest, vec![OsString::from("arg1"), OsString::from("arg2")]);
            }
            _ => panic!("expected command"),
        }
        match parse_args(args(&[])) {
            Ok(Args::Run(options)) => {
                assert_eq!(options.backend, BackendChoice::Auto);
                assert!(options.command.is_none());
            }
            _ => panic!("expected empty run"),
        }
        assert!(parse_args(args(&["--command"])).is_err());
        assert!(parse_args(args(&["--bogus"])).is_err());
    }

    #[test]
    fn parses_backend_selection_flags() {
        match parse_args(args(&["--backend", "udev", "--command", "client"])) {
            Ok(Args::Run(options)) => {
                assert_eq!(options.backend, BackendChoice::Udev);
                assert_eq!(options.command.unwrap().0, OsString::from("client"));
            }
            _ => panic!("expected udev run"),
        }
        match parse_args(args(&["--backend", "winit"])) {
            Ok(Args::Run(options)) => assert_eq!(options.backend, BackendChoice::Winit),
            _ => panic!("expected winit run"),
        }
        match parse_args(args(&["--nested"])) {
            Ok(Args::Run(options)) => assert_eq!(options.backend, BackendChoice::Winit),
            _ => panic!("expected nested run"),
        }
        assert!(parse_args(args(&["--backend"])).is_err());
        assert!(parse_args(args(&["--backend", "headless"])).is_err());
    }

    /// REQ: FR-WM-007 — greeter mode is selected by `--greeter`, works with
    /// the nested test backend, and rejects combining it with user commands.
    #[test]
    fn parses_greeter_mode_flag() {
        match parse_args(args(&["--greeter", "--winit"])) {
            Ok(Args::Run(options)) => {
                assert!(options.greeter);
                assert_eq!(options.backend, BackendChoice::Winit);
                assert!(options.command.is_none());
            }
            _ => panic!("expected greeter run"),
        }
        assert!(parse_args(args(&["--greeter", "-c", "client"])).is_err());
    }
}
