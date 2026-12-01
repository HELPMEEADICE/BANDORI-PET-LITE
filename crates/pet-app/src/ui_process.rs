//! Launches and supervises the settings process (spec §2.9).

use std::path::PathBuf;
use std::process::{Child, Command};
use std::time::{Duration, Instant};

use tracing::{info, warn};

const RESTART_DELAY: Duration = Duration::from_secs(3);
const MAX_RESTARTS: u32 = 3;

/// Keeps the settings process alive, restarting it at most once every 3 s.
pub struct UiSupervisor {
    executable: PathBuf,
    pipe: String,
    child: Option<Child>,
    last_start_attempt: Option<Instant>,
    restarts: u32,
    /// Set when the executable is missing so we only complain once.
    warned_missing: bool,
    /// `true` while a settings client is attached to the pipe.
    connected: bool,
}

impl UiSupervisor {
    /// Creates a supervisor for `executable` talking to `pipe`.
    pub fn new(executable: PathBuf, pipe: String) -> Self {
        Self {
            executable,
            pipe,
            child: None,
            last_start_attempt: None,
            restarts: 0,
            warned_missing: false,
            connected: false,
        }
    }

    /// Pipe name the child should connect to.
    pub fn pipe(&self) -> &str {
        &self.pipe
    }

    /// Whether the child process is currently running.
    pub fn is_running(&mut self) -> bool {
        match self.child.as_mut() {
            Some(child) => match child.try_wait() {
                Ok(None) => true,
                Ok(Some(_)) | Err(_) => {
                    self.child = None;
                    false
                }
            },
            None => false,
        }
    }

    /// Marks the child as connected (so `ensure_running` does not spawn a second one).
    pub fn note_connected(&mut self) {
        self.connected = true;
    }

    /// Clears the connected flag when the pipe closes.
    pub fn note_disconnected(&mut self) {
        self.connected = false;
    }

    /// Starts the settings process if it is not running.
    pub fn ensure_running(&mut self) {
        if self.connected || self.is_running() {
            return;
        }
        if !self.executable.exists() {
            if !self.warned_missing {
                warn!(
                    path = %self.executable.display(),
                    "settings executable missing; build `bandori-ui` or run from the install directory"
                );
                self.warned_missing = true;
            }
            return;
        }
        match Command::new(&self.executable)
            .arg("--pipe")
            .arg(&self.pipe)
            .spawn()
        {
            Ok(child) => {
                info!(pid = child.id(), "settings process started");
                self.child = Some(child);
                self.last_start_attempt = Some(Instant::now());
            }
            Err(error) => warn!(%error, "failed to start settings process"),
        }
    }

    /// Restarts a previously launched child after the cooldown and IPC disconnect.
    pub fn tick(&mut self) {
        if self.connected || self.is_running() {
            return;
        }
        let Some(last) = self.last_start_attempt else {
            return;
        };
        if last.elapsed() < RESTART_DELAY {
            return;
        }
        if self.restarts >= MAX_RESTARTS {
            self.last_start_attempt = None;
            warn!("settings process crashed repeatedly; not restarting again");
            return;
        }
        self.restarts += 1;
        self.last_start_attempt = Some(Instant::now());
        info!(attempt = self.restarts, "restarting settings process");
        self.ensure_running();
    }

    /// Reaps the child after IPC Quit, terminating it if it fails to exit promptly.
    pub fn shutdown(&mut self) {
        self.connected = false;
        self.last_start_attempt = None;
        let Some(mut child) = self.child.take() else {
            return;
        };
        let deadline = Instant::now() + Duration::from_secs(1);
        loop {
            match child.try_wait() {
                Ok(Some(_)) => return,
                Ok(None) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                _ => break,
            }
        }
        warn!(
            pid = child.id(),
            "settings process did not exit; terminating it"
        );
        if let Err(error) = child.kill() {
            warn!(%error, "failed to terminate settings process");
        } else if let Err(error) = child.wait() {
            warn!(%error, "failed to reap settings process");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reaped_child_can_restart_after_cooldown_and_disconnect() {
        let root = tempfile::tempdir().unwrap();
        let mut supervisor = UiSupervisor::new(root.path().join("missing-ui"), String::new());
        supervisor.last_start_attempt = Some(Instant::now());
        supervisor.tick();
        assert_eq!(supervisor.restarts, 0);

        supervisor.last_start_attempt = Some(Instant::now() - RESTART_DELAY);
        supervisor.note_connected();
        supervisor.tick();
        assert_eq!(supervisor.restarts, 0);

        supervisor.note_disconnected();
        supervisor.tick();
        assert_eq!(supervisor.restarts, 1);
        supervisor.tick();
        assert_eq!(supervisor.restarts, 1);
    }
}
