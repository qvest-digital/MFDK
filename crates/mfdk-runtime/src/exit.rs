//! How a process ends: its exit code and the message it leaves.
//!
//! | code | meaning |
//! |---|---|
//! | 0 | clean, a SIGTERM drained |
//! | 1 | unexpected |
//! | 70 | an invariant broken, such as a second writer of a flow in the process |
//! | 73 | `foreign_writer`: another process writes the replica's own member flow |
//! | 75 | to start again: the MXL domain or an extension's dependency was unreachable at start, or the replica rejoins its set |
//! | 78 | configuration refused: the restart loop is the intended signal |
//!
//! The message goes out as the `exit` log event and to the container's
//! termination log, where Kubernetes shows it as the reason of the last
//! termination.

use std::process::ExitCode;

use mfdk_obs::log::{events, log};
use serde_json::json;

/// Where Kubernetes reads a container's termination message.
pub const TERMINATION_LOG: &str = "/dev/termination-log";

pub const CLEAN: u8 = 0;
pub const ERROR: u8 = 1;
pub const INVARIANT: u8 = 70;
pub const FOREIGN_WRITER: u8 = 73;
pub const UNREACHABLE: u8 = 75;
pub const REFUSED: u8 = 78;

/// An exit code and the message that names its cause; empty for a clean
/// exit with nothing left undone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Exit {
    pub code: u8,
    pub message: String,
}

impl Exit {
    pub fn new(code: u8, message: impl Into<String>) -> Exit {
        Exit {
            code,
            message: message.into(),
        }
    }

    pub fn clean() -> Exit {
        Exit::new(CLEAN, "")
    }

    pub fn error(message: impl Into<String>) -> Exit {
        Exit::new(ERROR, message)
    }

    pub fn refused(message: impl Into<String>) -> Exit {
        Exit::new(REFUSED, message)
    }

    /// Logs the message, if any, and writes it to the termination log, and
    /// gives the code to end `main` with.
    pub fn finish(self) -> ExitCode {
        if !self.message.is_empty() {
            let event = match self.code {
                CLEAN => events::EXIT,
                _ => events::EXIT_FAILED,
            };
            log(
                event,
                &format!("exit {}: {}", self.code, self.message),
                json!({"code": self.code, "reason": self.message}),
            );
            // Outside Kubernetes the file does not exist; the log has it.
            let _ = std::fs::OpenOptions::new()
                .write(true)
                .truncate(true)
                .open(TERMINATION_LOG)
                .and_then(|mut f| std::io::Write::write_all(&mut f, self.message.as_bytes()));
        }
        ExitCode::from(self.code)
    }
}
