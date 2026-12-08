#![allow(clippy::unwrap_used)]

use std::time::{Duration, Instant};

use haul_testkit::{QuirkServer, Quirks, pattern};
use reqwest::{Client, StatusCode, header};

const SIZE: u64 = 1 << 20;

async fn server(quirks: Quirks) -> QuirkServer {
    QuirkServer::start(SIZE, quirks).await.unwrap()
}

#[tokio::test]
async fn full_body() {
    let srv = server(Quirks::default()).await;
    let res = reqwest::get(srv.url()).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(res.content_length(), Some(SIZE));
    let body = res.bytes().await.unwrap();
    assert_eq!(body.len() as u64, SIZE);
    assert_eq!(pattern::first_mismatch(0, &body), None);
}

#[tokio::test]
async fn partial_body() {
    let srv = server(Quirks::default()).await;
    let res = Client::new().get(srv.url()).header(header::RANGE, "bytes=1000-1999").send().await.unwrap();
    assert_eq!(res.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(res.headers()[header::CONTENT_RANGE], format!("bytes 1000-1999/{SIZE}"));
    let body = res.bytes().await.unwrap();
    assert_eq!(body.len(), 1000);
    assert_eq!(pattern::first_mismatch(1000, &body), None);
}

#[tokio::test]
async fn ignores_ranges() {
    let srv = server(Quirks { ignore_ranges: true, ..Quirks::default() }).await;
    let res = Client::new().get(srv.url()).header(header::RANGE, "bytes=10-").send().await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    assert!(res.headers().get(header::ACCEPT_RANGES).is_none());
}

#[tokio::test]
async fn unsatisfiable() {
    let srv = server(Quirks::default()).await;
    let res =
        Client::new().get(srv.url()).header(header::RANGE, format!("bytes={SIZE}-")).send().await.unwrap();
    assert_eq!(res.status(), StatusCode::RANGE_NOT_SATISFIABLE);
}

#[tokio::test]
async fn stale_if_range_sends_full() {
    let srv = server(Quirks::default()).await;
    let res = Client::new()
        .get(srv.url())
        .header(header::RANGE, "bytes=10-")
        .header(header::IF_RANGE, "\"stale\"")
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
}

#[tokio::test]
async fn hides_length() {
    let srv = server(Quirks { hide_length: true, ..Quirks::default() }).await;
    let res = reqwest::get(srv.url()).await.unwrap();
    assert_eq!(res.content_length(), None);
    assert_eq!(res.bytes().await.unwrap().len() as u64, SIZE);
}

#[tokio::test]
async fn resets_mid_body() {
    let srv = server(Quirks { reset_after: Some(100_000), ..Quirks::default() }).await;
    let outcome = match reqwest::get(srv.url()).await {
        Ok(res) => res.bytes().await.map(|_| ()),
        Err(e) => Err(e),
    };
    assert!(outcome.is_err());
}

#[tokio::test]
async fn throttles_per_connection() {
    let srv = server(Quirks { conn_rate: Some(400_000), ..Quirks::default() }).await;
    let started = Instant::now();
    let res = Client::new().get(srv.url()).header(header::RANGE, "bytes=0-199999").send().await.unwrap();
    res.bytes().await.unwrap();
    assert!(started.elapsed() >= Duration::from_millis(450));
}

#[tokio::test]
async fn limits_connections() {
    let srv = server(Quirks { max_conns: Some(1), ..Quirks::default() }).await;
    let addr = srv.url().trim_start_matches("http://").split('/').next().unwrap().to_owned();
    let _held = tokio::net::TcpStream::connect(addr).await.unwrap();
    let res = reqwest::get(srv.url()).await.unwrap();
    assert_eq!(res.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(srv.stats().peak_concurrent, 2);
}
