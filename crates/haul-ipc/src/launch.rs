use std::{
    io,
    path::Path,
    process::{Child, Command, Stdio},
    time::Duration,
};

use tokio::time::Instant;

use crate::{ConnectError, Endpoint, RemoteClient};

/// Connects to the running app, or starts `program --background` and waits up to `timeout`
/// for it. `program` must resolve the same endpoint (it inherits our environment).
pub async fn connect_or_start(
    endpoint: &Endpoint,
    program: &Path,
    timeout: Duration,
) -> Result<RemoteClient, ConnectError> {
    match RemoteClient::connect(endpoint).await {
        Err(ConnectError::NotRunning(_)) => {}
        connected => return connected,
    }
    let mut child = start(program).map_err(ConnectError::Start)?;
    let deadline = Instant::now() + timeout;
    loop {
        tokio::time::sleep(Duration::from_millis(100)).await;
        match RemoteClient::connect(endpoint).await {
            Err(ConnectError::NotRunning(_)) => {}
            connected => return connected,
        }
        // Success means another instance won the race to start; keep waiting for it.
        if let Ok(Some(status)) = child.try_wait()
            && !status.success()
        {
            let message = format!("{} --background exited with {status}", program.display());
            return Err(ConnectError::Start(io::Error::other(message)));
        }
        if Instant::now() >= deadline {
            return Err(ConnectError::Timeout);
        }
    }
}

/// Starts `program --background` in its own process group, so the browser or terminal that
/// started us doesn't take it down.
pub fn start(program: &Path) -> io::Result<Child> {
    let mut command = Command::new(program);
    command.arg("--background").stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;
        // Browsers run native hosts in a job that is killed with them; leave it if allowed.
        command.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP | CREATE_BREAKAWAY_FROM_JOB);
        if let Ok(child) = command.spawn() {
            return Ok(child);
        }
        command.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
    }
    command.spawn()
}
