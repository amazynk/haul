//! The quirk server over HTTP/3, with a throwaway CA.

use std::{
    io,
    net::{Ipv4Addr, SocketAddr},
    sync::{Arc, atomic::Ordering},
};

use bytes::Bytes;
use http::Response;
use http_body_util::BodyExt;
use quinn::{Endpoint, crypto::rustls::QuicServerConfig};
use rcgen::{BasicConstraints, CertificateParams, DnType, IsCa, Issuer, KeyPair};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};

use crate::server::{Counters, File, handle};

/// A CA certificate (DER) to trust, and a server config for `localhost` signed by it.
pub(crate) fn tls() -> io::Result<(Vec<u8>, quinn::ServerConfig)> {
    let (ca, mut tls) = certified()?;
    tls.alpn_protocols = vec![b"h3".to_vec()];
    let crypto = QuicServerConfig::try_from(tls).map_err(io::Error::other)?;
    Ok((ca, quinn::ServerConfig::with_crypto(Arc::new(crypto))))
}

/// A throwaway CA (DER) and a TLS config for `localhost` signed by it.
pub(crate) fn certified() -> io::Result<(Vec<u8>, rustls::ServerConfig)> {
    let ca_key = KeyPair::generate().map_err(io::Error::other)?;
    let mut ca_params = CertificateParams::new(Vec::new()).map_err(io::Error::other)?;
    ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    // Windows finds an issuer by name, so the CA must not share the leaf's default one.
    ca_params.distinguished_name.push(DnType::CommonName, "Haul test CA");
    let ca = ca_params.self_signed(&ca_key).map_err(io::Error::other)?;
    let issuer = Issuer::new(ca_params, ca_key);

    let key = KeyPair::generate().map_err(io::Error::other)?;
    let leaf = CertificateParams::new(vec!["localhost".to_owned()])
        .map_err(io::Error::other)?
        .signed_by(&key, &issuer);
    let leaf = leaf.map_err(io::Error::other)?;

    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let tls = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(io::Error::other)?
        .with_no_client_auth()
        .with_single_cert(
            vec![CertificateDer::from(leaf.der().to_vec())],
            PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key.serialize_der())),
        )
        .map_err(io::Error::other)?;
    Ok((ca.der().to_vec(), tls))
}

pub(crate) fn bind(config: quinn::ServerConfig) -> io::Result<Endpoint> {
    Endpoint::server(config, SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
}

pub(crate) async fn accept_loop(endpoint: Endpoint, file: Arc<File>, counters: Arc<Counters>) {
    while let Some(incoming) = endpoint.accept().await {
        let (over_limit, number) = counters.open(&file);
        let (file, counters) = (Arc::clone(&file), Arc::clone(&counters));
        tokio::spawn(async move {
            if let Ok(conn) = incoming.await {
                serve(conn, &file, &counters, (over_limit, number)).await;
            }
            counters.active.fetch_sub(1, Ordering::Relaxed);
        });
    }
}

async fn serve(
    conn: quinn::Connection,
    file: &Arc<File>,
    counters: &Arc<Counters>,
    (over_limit, number): (bool, usize),
) {
    let Ok(mut h3) = h3::server::Connection::<_, Bytes>::new(h3_quinn::Connection::new(conn)).await else {
        return;
    };
    while let Ok(Some(resolver)) = h3.accept().await {
        let (file, counters) = (Arc::clone(file), Arc::clone(counters));
        tokio::spawn(async move {
            let Ok((req, mut stream)) = resolver.resolve_request().await else { return };
            let (parts, mut body) =
                handle(&req, &file, counters.refusal(&file, over_limit), number).into_parts();
            if stream.send_response(Response::from_parts(parts, ())).await.is_err() {
                return;
            }
            while let Some(frame) = body.frame().await {
                // A body error is a quirk-induced reset: drop the stream unfinished.
                let Ok(frame) = frame else { return };
                if let Ok(data) = frame.into_data()
                    && stream.send_data(data).await.is_err()
                {
                    return;
                }
            }
            let _ = stream.finish().await;
        });
    }
}
