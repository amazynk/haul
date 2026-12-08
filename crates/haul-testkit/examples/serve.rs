//! `cargo run --release -p haul-testkit --example serve -- [--h3 <ca.der> | --tls <ca.der>] <size-MiB> [per-conn-bytes/s] [max-conns]`
//! `  [--reject-first N] [--pass-first N] [--retry-after S] [--reset-after BYTES] [--stall-after BYTES]`
//! `  [--login USER:PASSWORD]`
//!
//! Prints the URL. With `--h3`, serves HTTP/3; with `--tls`, HTTP/2 and HTTP/1.1 over TLS (rustls).
//! Either writes the CA certificate to trust.

#![allow(clippy::print_stdout)]

use haul_testkit::{Login, QuirkServer, Quirks, Scheme};

#[tokio::main]
async fn main() -> std::io::Result<()> {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    let (h3, ca_out) = match args.first().map(String::as_str) {
        Some(flag @ ("--h3" | "--tls")) if args.len() > 1 => {
            let h3 = flag == "--h3";
            (h3, Some(args.drain(..2).nth(1).unwrap_or_default()))
        }
        _ => (false, None),
    };
    let login = args.iter().position(|a| a == "--login").and_then(|i| {
        let value = args.drain(i..(i + 2).min(args.len())).nth(1)?;
        let (user, password) = value.split_once(':')?;
        Some(Login::new(Scheme::Basic, user, password))
    });
    // Optional `--reject-first N --pass-first N --retry-after S --reset-after BYTES --stall-after BYTES`.
    let mut flag = |name: &str| {
        let i = args.iter().position(|a| a == name)?;
        args.remove(i);
        (i < args.len()).then(|| args.remove(i)).and_then(|v| v.parse::<u64>().ok())
    };
    let reject_first = flag("--reject-first").and_then(|n| usize::try_from(n).ok()).unwrap_or(0);
    let pass_first = flag("--pass-first").and_then(|n| usize::try_from(n).ok()).unwrap_or(0);
    let (retry_after, reset_after, stall_after) =
        (flag("--retry-after"), flag("--reset-after"), flag("--stall-after"));
    let mut nums = args.iter().map(|a| a.parse::<u64>().ok());
    let size = nums.next().flatten().unwrap_or(1024) << 20;
    let quirks = Quirks {
        conn_rate: nums.next().flatten().filter(|&r| r > 0),
        max_conns: nums.next().flatten().and_then(|n| usize::try_from(n).ok()),
        reject_first,
        pass_first,
        retry_after,
        reset_after,
        stall_after,
        login,
        ..Quirks::default()
    };
    let server = match &ca_out {
        Some(path) => {
            let server = if h3 {
                QuirkServer::start_h3(size, quirks)?
            } else {
                QuirkServer::start_tls(size, quirks).await?
            };
            std::fs::write(path, server.ca_der().unwrap_or_default())?;
            server
        }
        None => QuirkServer::start(size, quirks).await?,
    };
    println!("{}", server.url());
    tokio::signal::ctrl_c().await?;
    println!("{:?}", server.stats());
    Ok(())
}
