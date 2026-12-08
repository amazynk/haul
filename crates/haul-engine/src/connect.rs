use std::{io, net::SocketAddr, time::Duration};

use futures_util::{StreamExt as _, stream::FuturesUnordered};

/// Tries resolved addresses in order, giving the other address family the second attempt.
/// A silent address gets a short head start. Losing handshakes are dropped when one succeeds.
pub async fn connect_addrs<T, F>(
    addresses: impl IntoIterator<Item = SocketAddr>,
    connect: impl Fn(SocketAddr) -> F,
) -> io::Result<T>
where
    F: Future<Output = io::Result<T>>,
{
    let mut addresses: Vec<_> = addresses.into_iter().collect();
    let Some(first) = addresses.first() else {
        return Err(io::Error::new(io::ErrorKind::AddrNotAvailable, "host has no address"));
    };
    if let Some(i) = addresses.iter().position(|a| a.is_ipv4() != first.is_ipv4()) {
        addresses[1..=i].rotate_right(1);
    }
    let mut addresses = addresses.into_iter().peekable();
    let mut pending = FuturesUnordered::new();
    let mut last = io::Error::new(io::ErrorKind::NotConnected, "no connection");
    loop {
        if let Some(addr) = addresses.next() {
            pending.push(connect(addr));
        }
        tokio::select! {
            result = pending.next() => match result {
                Some(Ok(connection)) => return Ok(connection),
                Some(Err(e)) if e.kind() == io::ErrorKind::PermissionDenied => return Err(e),
                Some(Err(e)) => last = e,
                None => return Err(last),
            },
            () = tokio::time::sleep(Duration::from_millis(50)), if addresses.peek().is_some() => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn a_silent_first_family_does_not_hold_up_the_other() {
        let first = SocketAddr::from((std::net::Ipv6Addr::LOCALHOST, 1));
        let next = SocketAddr::from((std::net::Ipv4Addr::LOCALHOST, 1));
        let connected = connect_addrs([first, first, next], |addr| async move {
            if addr == first {
                std::future::pending::<()>().await;
            }
            Ok(addr)
        })
        .await
        .unwrap();
        assert_eq!(connected, next);
    }
}
