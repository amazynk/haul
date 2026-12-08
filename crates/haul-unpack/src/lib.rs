//! Unpacking finished downloads with baler, the family's archiver: which files are archives,
//! when a split set is complete, where baler is installed, and running it through a
//! [`Runner`] (tests use a fake; nothing here runs a real baler by itself).

#![forbid(unsafe_code)]

pub mod archive;
pub mod baler;

use std::{ffi::OsString, fmt, future::Future, io, pin::Pin, process::Stdio};

pub use archive::{Readiness, archives_in, is_archive, readiness, set_members};
pub use baler::{Install, Invocation, Outcome, Places, Problem, Secret, Source, Unpack};
use tokio::io::AsyncReadExt as _;

/// How a program ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ran {
    pub success: bool,
    pub stderr: String,
}

/// Starts programs. [`ProcessRunner`] runs them for real; tests record calls instead.
pub trait Runner: Send + Sync + fmt::Debug {
    /// Runs `call` to the end; dropping the future stops it.
    fn run(&self, call: Invocation) -> Pin<Box<dyn Future<Output = io::Result<Ran>> + Send + '_>>;
    /// Starts `call` and leaves it running (a window).
    fn spawn(&self, call: Invocation) -> io::Result<()>;
}

/// Runs programs as child processes, with stdin closed and stdout discarded.
#[derive(Debug, Clone, Default)]
pub struct ProcessRunner {
    /// Added to every program's environment.
    pub env: Vec<(OsString, OsString)>,
}

/// More stderr than this is cut from the front; only the end says how it went.
const STDERR_KEPT: usize = 64 << 10;

impl ProcessRunner {
    fn command(&self, call: &Invocation) -> tokio::process::Command {
        let mut command = tokio::process::Command::new(&call.program);
        command.args(&call.args).envs(self.env.iter().map(|(k, v)| (k, v)));
        for (key, value) in &call.env {
            command.env(key, value.reveal());
        }
        command.stdin(Stdio::null()).stdout(Stdio::null());
        command
    }
}

impl Runner for ProcessRunner {
    fn run(&self, call: Invocation) -> Pin<Box<dyn Future<Output = io::Result<Ran>> + Send + '_>> {
        Box::pin(async move {
            let mut child = self.command(&call).stderr(Stdio::piped()).kill_on_drop(true).spawn()?;
            let mut stderr = Vec::new();
            if let Some(mut pipe) = child.stderr.take() {
                let mut chunk = [0u8; 8192];
                loop {
                    let n = pipe.read(&mut chunk).await?;
                    if n == 0 {
                        break;
                    }
                    stderr.extend_from_slice(&chunk[..n]);
                    if stderr.len() > STDERR_KEPT {
                        stderr.drain(..stderr.len() - STDERR_KEPT);
                    }
                }
            }
            let status = child.wait().await?;
            Ok(Ran { success: status.success(), stderr: String::from_utf8_lossy(&stderr).into_owned() })
        })
    }

    fn spawn(&self, call: Invocation) -> io::Result<()> {
        let mut child = self.command(&call).stderr(Stdio::null()).spawn()?;
        // Reaped in the background so it never lingers as a zombie.
        tokio::spawn(async move {
            let _ = child.wait().await;
        });
        Ok(())
    }
}
