use std::{sync::Arc, time::Duration};

use anyhow::Result;
use haul_engine::{
    SourceError,
    speedtest::{self, SpeedPhase, SpeedProgress, SpeedReport, SpeedTestConfig},
};
use haul_http::{
    HttpConfig, HttpSource,
    speedtest::{ENDPOINTS, rank_endpoints},
};
use haul_store::Store;
use haul_types::Rate;
use tokio::sync::watch;

use crate::ui;

#[derive(Debug, clap::Args)]
pub struct Args {
    /// Test against this URL instead of the built-in endpoints.
    #[arg(long)]
    url: Option<String>,
    /// Don't remember the result as this network's capacity.
    #[arg(long)]
    no_save: bool,
}

pub(crate) async fn run(args: Args, store: &Store) -> Result<()> {
    let cfg = HttpConfig::default();
    let candidates = if let Some(url) = args.url {
        vec![url]
    } else {
        eprintln!("Finding the nearest endpoint…");
        rank_endpoints(ENDPOINTS, &cfg).await?.into_iter().map(|(url, _)| url).collect()
    };

    let mut last_error = None;
    for url in candidates {
        eprintln!("Testing against {url}");
        match measure(&url, &cfg).await {
            Ok(report) => {
                print_report(&report);
                if !args.no_save {
                    store.set_link_capacity(haul_store::NETWORK, report.multi)?;
                    println!("Saved as this network's capacity; downloads stop adding connections near it.");
                }
                return Ok(());
            }
            Err(e) => {
                eprintln!("  {e}; trying the next endpoint");
                last_error = Some(e);
            }
        }
    }
    Err(last_error.map_or_else(|| anyhow::anyhow!("no endpoint available"), Into::into))
}

async fn measure(url: &str, cfg: &HttpConfig) -> Result<SpeedReport, SourceError> {
    let source = Arc::new(HttpSource::new(url, cfg.clone())?);
    let (tx, rx) =
        watch::channel(SpeedProgress { phase: SpeedPhase::Latency, rate: Rate(0), connections: 0 });
    let display = tokio::spawn(ui::show_speed(rx));
    let report = speedtest::run(source, SpeedTestConfig::default(), Some(tx)).await;
    let _ = display.await;
    report
}

fn print_report(report: &SpeedReport) {
    let ms = |d: Duration| format!("{} ms", d.as_millis());
    let loaded = report.loaded_latency.map_or_else(|| "n/a".to_owned(), ms);
    let plural = if report.connections == 1 { "" } else { "s" };
    println!("Latency       {} idle, {loaded} under load", ms(report.idle_latency));
    println!("1 connection  {}", ui::bits(report.single));
    println!("Best          {} with {} connection{plural}", ui::bits(report.multi), report.connections);
}
