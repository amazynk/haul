//! Checks download bottleneck diagnoses against controlled network and disk scenarios.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use common::*;
use haul_ipc::{Bottleneck, Command, HostSettings, Snapshot};
use haul_store::NETWORK;
use haul_testkit::{QuirkServer, Quirks};
use haul_types::Rate;

/// Waits for the first task's verdict to be `expected`; fails on a download that ends first.
async fn verdict(quirks: Quirks, size: u64, expected: Bottleneck, prepare: impl FnOnce(&Setup)) -> Snapshot {
    verdict_with(quirks, size, expected, prepare, |_| {}).await
}

async fn verdict_with(
    quirks: Quirks,
    size: u64,
    expected: Bottleneck,
    prepare: impl FnOnce(&Setup),
    configure: impl FnOnce(&mut HostSettings),
) -> Snapshot {
    let srv = QuirkServer::start(size, quirks).await.unwrap();
    let setup = Setup::new();
    prepare(&setup);
    let (mut client, host) = setup.start(3);
    let mut settings = wait(&mut client, |s| s.totals.settings.max_active > 0).await.totals.settings;
    configure(&mut settings);
    client.send(Command::Configure(settings)).unwrap();
    add(&client, url(&srv, "a.bin"), false);
    let snap = wait(&mut client, |s| {
        assert!(!all_done(s, 1), "finished before a verdict; last: {:?}", s.tasks[0].diagnosis);
        s.tasks.first().and_then(|t| t.diagnosis.as_ref()).is_some_and(|d| d.bottleneck == expected)
    })
    .await;
    let d = snap.tasks[0].diagnosis.clone().unwrap();
    assert!(!d.summary.is_empty() && !d.details.is_empty());
    shut_down(client, host).await;
    snap
}

#[tokio::test(flavor = "multi_thread")]
async fn per_connection_cap() {
    let quirks = Quirks { conn_rate: Some(400_000), ..Quirks::default() };
    verdict_with(quirks, 256 * MIB, Bottleneck::ServerPerConnection, |_| {}, |s| s.max_connections = 6).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn server_connection_limit() {
    let quirks = Quirks { conn_rate: Some(400_000), max_conns: Some(2), ..Quirks::default() };
    let snap = verdict(quirks, 256 * MIB, Bottleneck::ServerConnections, |_| {}).await;
    assert!(snap.tasks[0].diagnosis.as_ref().unwrap().summary.contains('2'));
}

#[tokio::test(flavor = "multi_thread")]
async fn our_limit() {
    let srv = QuirkServer::start(256 * MIB, Quirks::default()).await.unwrap();
    let setup = Setup::new();
    let (mut client, host) = setup.start(3);
    client.send(Command::SetLimit(Some(Rate(1_000_000)))).unwrap();
    add(&client, url(&srv, "a.bin"), false);
    wait(&mut client, |s| {
        s.tasks
            .first()
            .and_then(|t| t.diagnosis.as_ref())
            .is_some_and(|d| d.bottleneck == Bottleneck::OurLimit)
    })
    .await;
    shut_down(client, host).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn throttled_by_the_server() {
    let quirks = Quirks {
        conn_rate: Some(500_000),
        pass_first: 2,
        reject_first: 40,
        retry_after: Some(3),
        ..Quirks::default()
    };
    verdict(quirks, 256 * MIB, Bottleneck::Throttled, |_| {}).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn full_link() {
    let quirks = Quirks { conn_rate: Some(1_000_000), ..Quirks::default() };
    verdict(quirks, 256 * MIB, Bottleneck::Link, |setup| {
        setup.store().set_link_capacity(NETWORK, Rate(2_000_000)).unwrap();
    })
    .await;
}
