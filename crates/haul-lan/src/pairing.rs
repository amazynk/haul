//! Pairing with a 6-digit code. SPAKE2 turns the code into a shared key without revealing it to
//! an eavesdropper, so it can't be guessed offline; each side then MACs both certificate
//! fingerprints with that key, which a man in the middle (holding other certificates) can't do.
//! The code allows a few attempts and expires.

use std::time::{Duration, Instant};

use hmac::{Hmac, KeyInit, Mac};
use sha2::Sha256;
use spake2::{Ed25519Group, Identity, Password, Spake2};

use crate::identity::Fingerprint;

pub(crate) const VALID_FOR: Duration = Duration::from_secs(120);
pub(crate) const ATTEMPTS: u32 = 3;
const CONTEXT: &[u8] = b"haul-lan pairing v1";

/// An open pairing window on the instance showing the code.
#[derive(Debug)]
pub(crate) struct Window {
    code: String,
    expires: Instant,
    attempts: u32,
}

impl Window {
    pub(crate) fn new(code: String) -> Self {
        Self { code, expires: Instant::now() + VALID_FOR, attempts: ATTEMPTS }
    }

    /// Takes an attempt and returns the code; `None` once expired or out of attempts.
    pub(crate) fn attempt(&mut self) -> Option<&str> {
        if Instant::now() >= self.expires || self.attempts == 0 {
            return None;
        }
        self.attempts -= 1;
        Some(&self.code)
    }
}

/// A random 6-digit code from the OS generator (through the TLS provider).
pub(crate) fn new_code() -> std::io::Result<String> {
    let mut bytes = [0; 8];
    rustls::crypto::aws_lc_rs::default_provider()
        .secure_random
        .fill(&mut bytes)
        .map_err(|_| std::io::Error::other("no random numbers"))?;
    Ok(format!("{:06}", u64::from_le_bytes(bytes) % 1_000_000))
}

pub(crate) fn start(code: &str) -> (Spake2<Ed25519Group>, Vec<u8>) {
    Spake2::<Ed25519Group>::start_symmetric(&Password::new(code.trim().as_bytes()), &Identity::new(CONTEXT))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Role {
    Client,
    Server,
}

/// Binds the key to who is talking: the role and both certificates.
pub(crate) fn mac(key: &[u8], role: Role, server: Fingerprint, client: Fingerprint) -> Vec<u8> {
    tag(key, role, server, client).map_or_else(Vec::new, |t| t.finalize().into_bytes().to_vec())
}

pub(crate) fn verify(key: &[u8], role: Role, server: Fingerprint, client: Fingerprint, mac: &[u8]) -> bool {
    tag(key, role, server, client).is_some_and(|t| t.verify_slice(mac).is_ok())
}

fn tag(key: &[u8], role: Role, server: Fingerprint, client: Fingerprint) -> Option<Hmac<Sha256>> {
    let mut mac = <Hmac<Sha256> as KeyInit>::new_from_slice(key).ok()?;
    mac.update(CONTEXT);
    mac.update(match role {
        Role::Client => b"client",
        Role::Server => b"server",
    });
    mac.update(&server.0);
    mac.update(&client.0);
    Some(mac)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn same_code_same_key_and_macs_bind_certificates() {
        let (one, msg_one) = start("123456");
        let (two, msg_two) = start("123456");
        let (ka, kb) = (one.finish(&msg_two).unwrap(), two.finish(&msg_one).unwrap());
        assert_eq!(ka, kb);
        let (server, client) = (Fingerprint([1; 32]), Fingerprint([2; 32]));
        let tag = mac(&ka, Role::Client, server, client);
        assert!(verify(&kb, Role::Client, server, client, &tag));
        assert!(!verify(&kb, Role::Server, server, client, &tag), "roles differ");
        assert!(!verify(&kb, Role::Client, server, Fingerprint([3; 32]), &tag), "another certificate");

        let (wrong, msg_wrong) = start("654321");
        let (right, msg_right) = start("123456");
        assert_ne!(wrong.finish(&msg_right).unwrap(), right.finish(&msg_wrong).unwrap());
    }

    #[test]
    fn window_limits_attempts() {
        let mut window = Window::new(new_code().unwrap());
        assert_eq!(window.code.len(), 6);
        assert!((0..ATTEMPTS).all(|_| window.attempt().is_some()));
        assert!(window.attempt().is_none());
    }
}
