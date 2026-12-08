//! The engine host: owns every download task, runs them in queue order and serves
//! [`haul_ipc`] clients.

#![forbid(unsafe_code)]

mod after;
mod categorise;
mod config;
mod diag;
mod dirs;
mod fetch;
mod host;
mod hosts;
mod media;
mod meta;
mod pace;
mod polite;
mod power;
mod publish;
mod retry;
mod runner;
mod saved;
mod schedule;
mod slots;
mod task;
mod torrent;
mod until;

use std::sync::Arc;

pub use config::HostConfig;
use haul_ipc::Server;
use haul_store::Store;
pub use haul_torrent::Config as TorrentConfig;
pub use polite::{LatencyProbe, TcpProbe};
pub use retry::RetryPolicy;
use tokio::sync::mpsc;

use crate::{host::Host, publish::Publisher};

/// Serves `server` until every client is gone, then stops running downloads (saving their
/// progress) and returns. Tasks restore from `store` on the next run.
pub async fn run(mut server: Server, store: Arc<Store>, config: HostConfig) {
    let (events_tx, mut events) = mpsc::unbounded_channel();
    let (pace_every, balance_every) = (config.pace_every, config.balance_every);
    let mut host = Host::restore(store, config, events_tx);
    let mut publisher = Publisher::default();
    let mut upkeep = tokio::time::interval(pace_every);
    upkeep.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut balance = tokio::time::interval(balance_every);
    balance.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    host.schedule();
    publisher.now(&server, host.snapshot());

    loop {
        tokio::select! {
            command = server.recv_answerable() => {
                let Some((command, answer)) = command else { break };
                let added = match command {
                    // As `apply` does it, keeping what came of it for whoever asked.
                    haul_ipc::Command::Add(request) => {
                        let added = host.add(request);
                        host.schedule();
                        Some(added)
                    }
                    command => {
                        host.apply(command);
                        None
                    }
                };
                publisher.now(&server, host.snapshot());
                // After the snapshot, so whoever asked sees the task when told about it.
                if let (Some(answer), Some(added)) = (answer, added) {
                    answer.send(added);
                }
            }
            Some(event) = events.recv() => {
                if host.on_event(event) {
                    publisher.now(&server, host.snapshot());
                } else {
                    publisher.dirty = true;
                }
            }
            () = tokio::time::sleep_until(publisher.due().into()), if publisher.dirty => {
                publisher.now(&server, host.snapshot());
            }
            _ = upkeep.tick() => {
                if host.tick() {
                    publisher.now(&server, host.snapshot());
                }
            }
            _ = balance.tick(), if host.has_jobs() || host.probing() => {
                if host.balance() {
                    publisher.now(&server, host.snapshot());
                } else {
                    publisher.dirty = true;
                }
            }
        }
    }

    host.close();
    while host.busy() {
        let Some(event) = events.recv().await else { break };
        host.on_event(event);
    }
    host.shut_down_torrents().await;
}
