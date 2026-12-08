//! "Auto" downloads at once and connections per file.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use common::*;
use haul_ipc::{Command, HostSettings};
use haul_testkit::{QuirkServer, Quirks};

/// Each file comes over one slow connection, so only more downloads at once add speed.
#[tokio::test(flavor = "multi_thread")]
async fn auto_starts_more_downloads_while_that_adds_speed() {
    let quirks = Quirks { ignore_ranges: true, conn_rate: Some(300_000), ..Quirks::default() };
    let srv = QuirkServer::start(64 * MIB, quirks).await.unwrap();
    let setup = Setup::new();
    let mut config = setup.config(3);
    config.auto = true;
    let (mut client, host) = setup.start_with(config);
    let settings: HostSettings =
        wait(&mut client, |s| s.totals.settings.max_active > 0).await.totals.settings;
    assert!(settings.auto_active && settings.auto_connections);
    for i in 0..8 {
        add(&client, url(&srv, &format!("{i}.bin")), false);
    }
    wait(&mut client, |s| s.totals.active == 3 && s.totals.active_limit == 3).await;
    // About 12 s per step: settle, then measure.
    wait(&mut client, |s| s.totals.active_limit >= 4).await;
    let snap = wait(&mut client, |s| s.totals.active_limit >= 5 && s.totals.active >= 5).await;
    assert!(snap.totals.active_limit <= 12);

    // Turning Auto off goes back to the fixed number.
    let fixed = HostSettings { auto_active: false, max_active: 2, ..snap.totals.settings };
    client.send(Command::Configure(fixed)).unwrap();
    wait(&mut client, |s| s.totals.active == 2 && s.totals.active_limit == 2).await;
    client.send(Command::PauseAll).unwrap();
    wait(&mut client, |s| s.totals.active == 0).await;
    shut_down(client, host).await;
}
