use std::{fs, io, path::Path, time::Duration};

use tokio::net::windows::named_pipe::{ClientOptions, NamedPipeClient, NamedPipeServer, ServerOptions};

use crate::Endpoint;

pub(crate) type ServerStream = NamedPipeServer;
pub(crate) type ClientStream = NamedPipeClient;

const ERROR_PIPE_BUSY: i32 = 231;

/// The directory sits in the user's profile, whose ACL already keeps other users out.
pub(crate) fn create_private_dir(dir: &Path) -> io::Result<()> {
    fs::create_dir_all(dir)
}

/// One pipe per endpoint directory; the default pipe ACL only lets this user write.
fn pipe_name(endpoint: &Endpoint) -> String {
    format!(r"\\.\pipe\haul-{:016x}", endpoint.hash())
}

#[derive(Debug)]
pub(crate) struct RawListener {
    next: NamedPipeServer,
    name: String,
}

impl RawListener {
    pub(crate) fn bind(endpoint: &Endpoint) -> io::Result<Self> {
        let name = pipe_name(endpoint);
        let next =
            ServerOptions::new().first_pipe_instance(true).reject_remote_clients(true).create(&name)?;
        Ok(Self { next, name })
    }

    pub(crate) async fn accept(&mut self) -> io::Result<ServerStream> {
        self.next.connect().await?;
        let fresh = ServerOptions::new().reject_remote_clients(true).create(&self.name)?;
        Ok(std::mem::replace(&mut self.next, fresh))
    }
}

pub(crate) async fn connect(endpoint: &Endpoint) -> io::Result<ClientStream> {
    let name = pipe_name(endpoint);
    let mut attempts = 0;
    loop {
        match ClientOptions::new().open(&name) {
            Err(e) if e.raw_os_error() == Some(ERROR_PIPE_BUSY) && attempts < 40 => {
                attempts += 1;
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            result => return result,
        }
    }
}
