//! Session process lifecycle (`SPEC-WM-001` FR-WM-006/007).
//!
//! Normal mode launches `foxycat-shell` after XWayland has settled, restarts
//! it after a one-second backoff when it exits unexpectedly, and terminates
//! tracked children on shutdown. Greeter mode launches `foxycat-dm greeter`
//! instead, propagates its exit status to `foxycat-wm`'s exit code, and never
//! starts the shell, XWayland, or pending user commands.

use std::{
    process::{Child, Command as ProcessCommand, ExitStatus},
    time::{Duration, Instant},
};

use smithay::reexports::calloop::{
    RegistrationToken,
    timer::{TimeoutAction, Timer},
};

use crate::FoxycatWm;

/// Child process and shutdown state owned by the compositor.
#[derive(Default)]
pub(crate) struct LifecycleState {
    pub greeter_mode: bool,
    pub shutting_down: bool,
    pub exit_code: Option<i32>,
    pub shell_child: Option<Child>,
    pub greeter_child: Option<Child>,
    pub aux_children: Vec<Child>,
    pub shell_restart_token: Option<RegistrationToken>,
}

/// Restores the default signal mask for spawned child processes. The
/// compositor blocks SIGHUP/SIGTERM/SIGINT/SIGCHLD on its signalfd source;
/// children must not inherit those blocked signals.
pub(crate) fn configure_child_command(command: &mut ProcessCommand) {
    unsafe {
        std::os::unix::process::CommandExt::pre_exec(command, crate::unblock_child_signals);
    }
}

fn terminate_child(child: &mut Child) {
    unsafe {
        libc::kill(child.id() as libc::pid_t, libc::SIGTERM);
    }
    let deadline = Instant::now() + Duration::from_millis(200);
    while Instant::now() < deadline {
        match child.try_wait() {
            Ok(Some(_)) => return,
            Ok(None) => std::thread::sleep(Duration::from_millis(10)),
            Err(_) => break,
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}

impl FoxycatWm {
    /// Called once XWayland is ready or confirmed unavailable in normal
    /// session mode. Spawns the optional `-c` command and launches the shell.
    pub(crate) fn on_session_ready(&mut self) {
        if self.lifecycle.greeter_mode || self.lifecycle.shutting_down {
            return;
        }
        self.spawn_pending_command();
        self.spawn_shell();
    }

    fn spawn_shell(&mut self) {
        if self.lifecycle.greeter_mode
            || self.lifecycle.shutting_down
            || self.lifecycle.shell_child.is_some()
        {
            return;
        }
        let mut command = ProcessCommand::new("foxycat-shell");
        configure_child_command(&mut command);
        match command.spawn() {
            Ok(child) => {
                tracing::info!(pid = child.id(), "launched foxycat-shell");
                self.lifecycle.shell_child = Some(child);
            }
            Err(error) => {
                tracing::warn!(
                    %error,
                    "failed to launch foxycat-shell; retrying in 1 second"
                );
                self.schedule_shell_restart();
            }
        }
    }

    fn schedule_shell_restart(&mut self) {
        if self.lifecycle.shutting_down
            || self.lifecycle.greeter_mode
            || self.lifecycle.shell_restart_token.is_some()
        {
            return;
        }
        let timer = Timer::from_duration(Duration::from_secs(1));
        match self
            .loop_handle
            .insert_source(timer, |_, _, state: &mut FoxycatWm| {
                state.lifecycle.shell_restart_token = None;
                if !state.lifecycle.shutting_down && !state.lifecycle.greeter_mode {
                    state.spawn_shell();
                }
                TimeoutAction::Drop
            }) {
            Ok(token) => self.lifecycle.shell_restart_token = Some(token),
            Err(error) => {
                tracing::warn!(?error, "failed to schedule foxycat-shell restart");
            }
        }
    }

    fn handle_shell_exit(&mut self, status: ExitStatus) {
        if self.lifecycle.shutting_down || self.lifecycle.greeter_mode {
            return;
        }
        tracing::warn!(
            ?status,
            "foxycat-shell exited unexpectedly; restarting in 1 second"
        );
        self.schedule_shell_restart();
    }

    /// Launches the greeter client (`foxycat-dm greeter`) in greeter mode.
    pub(crate) fn spawn_greeter(&mut self) -> Result<(), String> {
        let mut command = ProcessCommand::new("foxycat-dm");
        command.arg("greeter");
        configure_child_command(&mut command);
        let child = command
            .spawn()
            .map_err(|error| format!("failed to launch foxycat-dm greeter: {error}"))?;
        tracing::info!(pid = child.id(), "launched foxycat-dm greeter");
        self.lifecycle.greeter_child = Some(child);
        Ok(())
    }

    fn finish_greeter(&mut self, status: ExitStatus) {
        let exit_code = if status.success() {
            0
        } else {
            status.code().unwrap_or(1)
        };
        tracing::info!(?status, exit_code, "foxycat-dm greeter exited");
        self.lifecycle.shutting_down = true;
        self.terminate_children();
        self.lifecycle.exit_code = Some(exit_code);
        self.loop_signal.stop();
    }

    /// Reaps tracked children after SIGCHLD: restarts the shell with backoff
    /// and propagates the greeter exit status.
    pub(crate) fn reap_children(&mut self) {
        let shell_exit = self
            .lifecycle
            .shell_child
            .as_mut()
            .and_then(|child| child.try_wait().ok().flatten());
        if let Some(status) = shell_exit {
            if let Some(mut child) = self.lifecycle.shell_child.take() {
                let _ = child.wait();
            }
            self.handle_shell_exit(status);
        }

        let greeter_exit = self
            .lifecycle
            .greeter_child
            .as_mut()
            .and_then(|child| child.try_wait().ok().flatten());
        if let Some(status) = greeter_exit {
            if let Some(mut child) = self.lifecycle.greeter_child.take() {
                let _ = child.wait();
            }
            self.finish_greeter(status);
            return;
        }

        let mut index = 0;
        while index < self.lifecycle.aux_children.len() {
            match self.lifecycle.aux_children[index].try_wait() {
                Ok(Some(_)) => {
                    let mut child = self.lifecycle.aux_children.remove(index);
                    let _ = child.wait();
                }
                _ => index += 1,
            }
        }
    }

    /// Terminates tracked children on SIGTERM/SIGINT and stops the event loop.
    pub(crate) fn shutdown(&mut self) {
        if self.lifecycle.shutting_down {
            return;
        }
        self.lifecycle.shutting_down = true;
        tracing::info!("shutting down compositor");
        self.terminate_children();
        self.loop_signal.stop();
    }

    fn terminate_children(&mut self) {
        if let Some(mut child) = self.lifecycle.shell_child.take() {
            terminate_child(&mut child);
        }
        if let Some(mut child) = self.lifecycle.greeter_child.take() {
            terminate_child(&mut child);
        }
        for mut child in self.lifecycle.aux_children.drain(..) {
            terminate_child(&mut child);
        }
    }
}
