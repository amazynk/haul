//! LAN sharing between two hosts on loopback: pairing, then one fetching from the other.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::net::{Ipv4Addr, SocketAddr};

use common::*;
use haul_ipc::{Client, Command, HostSettings, Snapshot};
use haul_testkit::{QuirkServer, Quirks};

async fn sharing(setup: &Setup, name: &str) -> (Client, tokio::task::JoinHandle<()>, Snapshot) {
    let mut config = setup.config(3);
    config.lan = Some(haul_lan::Config {
        bind: SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
        discovery: false,
        ..haul_lan::Config::new(name, setup.dir.path().join("lan"))
    });
    let (mut client, host) = setup.start_with(config);
    let settings = wait(&mut client, |s| s.totals.settings.max_active > 0).await.totals.settings;
    client.send(Command::Configure(HostSettings { lan_sharing: true, ..settings })).unwrap();
    let snap = wait(&mut client, |s| s.totals.lan.addr.is_some()).await;
    (client, host, snap)
}

#[tokio::test(flavor = "multi_thread")]
async fn paired_hosts_share_downloads() {
    let srv = QuirkServer::start(8 * MIB, Quirks { conn_rate: Some(1_000_000), ..Quirks::default() })
        .await
        .unwrap();
    let (a_setup, b_setup) = (Setup::new(), Setup::new());
    let (mut a, a_host, a_snap) = sharing(&a_setup, "alpha").await;
    let (mut b, b_host, _) = sharing(&b_setup, "beta").await;
    assert!(a_snap.totals.lan.enabled && a_snap.totals.lan.fingerprint.is_some());

    a.send(Command::LanStartPairing).unwrap();
    let code = wait(&mut a, |s| s.totals.lan.pairing_code.is_some()).await.totals.lan.pairing_code.unwrap();
    b.send(Command::LanPair { addr: a_snap.totals.lan.addr.clone().unwrap(), code }).unwrap();
    let b_snap = wait(&mut b, |s| s.totals.lan.peers.len() == 1).await;
    assert_eq!(b_snap.totals.lan.peers[0].name, "alpha");
    wait(&mut a, |s| s.totals.lan.peers.len() == 1).await;

    add(&a, url(&srv, "big.bin"), false);
    wait(&mut a, |s| all_done(s, 1)).await;
    add(&b, url(&srv, "big.bin"), false);
    let done = wait(&mut b, |s| all_done(s, 1)).await;
    assert_pattern(done.tasks[0].path.as_deref().unwrap(), 8 * MIB);
    // The origin alone would take about two seconds; alpha sent part of it.
    wait(&mut a, |s| s.totals.lan.served_bytes > 0).await;

    let fingerprint = b_snap.totals.lan.peers[0].fingerprint.clone();
    b.send(Command::LanUnpair(fingerprint)).unwrap();
    wait(&mut b, |s| s.totals.lan.peers.is_empty()).await;
    shut_down(a, a_host).await;
    shut_down(b, b_host).await;
}
