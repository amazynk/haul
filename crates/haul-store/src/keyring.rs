//! Saved logins in the OS keyring: Secret Service on Linux and BSD, Keychain on macOS, Credential
//! Manager on Windows. The store keeps only which hosts have one.

use std::{
    fmt, io,
    sync::{Arc, OnceLock},
};

use haul_types::Credentials;
use redb::{ReadableDatabase, ReadableTable, TableDefinition, TableError};

use crate::{
    Store, Vault,
    vault::{is_host, key},
};

/// Hosts whose login is in the keyring.
const IN_KEYRING: TableDefinition<&str, ()> = TableDefinition::new("logins_in_keyring");
/// Keyring entries are filed under this service name.
const SERVICE: &str = "Haul";

/// A place for secrets, keyed by name.
pub trait Secrets: Send + Sync {
    fn get(&self, name: &str) -> io::Result<Option<String>>;
    fn set(&self, name: &str, secret: &str) -> io::Result<()>;
    fn delete(&self, name: &str) -> io::Result<()>;
}

/// The platform's keyring.
#[derive(Debug)]
pub struct OsKeyring;

impl OsKeyring {
    /// `None` when the platform has no usable keyring (e.g. no Secret Service running).
    pub fn new() -> Option<Self> {
        match keyring::Entry::store_status() {
            Ok(()) => Some(Self),
            Err(e) => {
                tracing::info!(error = %e, "no OS keyring; logins stay in Haul's own store");
                None
            }
        }
    }
}

fn keyring_error(e: keyring::Error) -> io::Error {
    io::Error::other(e)
}

impl Secrets for OsKeyring {
    fn get(&self, name: &str) -> io::Result<Option<String>> {
        match keyring::Entry::new(SERVICE, name).and_then(|e| e.get_password()) {
            Ok(secret) => Ok(Some(secret)),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(e) => Err(keyring_error(e)),
        }
    }

    fn set(&self, name: &str, secret: &str) -> io::Result<()> {
        keyring::Entry::new(SERVICE, name).and_then(|e| e.set_password(secret)).map_err(keyring_error)
    }

    fn delete(&self, name: &str) -> io::Result<()> {
        match keyring::Entry::new(SERVICE, name).and_then(|e| e.delete_credential()) {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(e) => Err(keyring_error(e)),
        }
    }
}

/// Logins in a keyring, falling back to the store's own table whenever the keyring fails.
/// Logins already in the store move to the keyring when the vault is opened.
pub struct KeyringVault {
    store: Arc<Store>,
    secrets: Box<dyn Secrets>,
}

impl fmt::Debug for KeyringVault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("KeyringVault").finish_non_exhaustive()
    }
}

/// The best vault available: the OS keyring if there is one, else the store itself. The keyring
/// is looked for on first use, so opening it (a D-Bus connection on Linux) costs nothing at startup.
pub fn os_vault(store: Arc<Store>) -> Arc<dyn Vault> {
    Arc::new(OsVault { store, chosen: OnceLock::new() })
}

#[derive(Debug)]
struct OsVault {
    store: Arc<Store>,
    chosen: OnceLock<Arc<dyn Vault>>,
}

impl OsVault {
    fn get(&self) -> &dyn Vault {
        &**self.chosen.get_or_init(|| match OsKeyring::new() {
            Some(keyring) => Arc::new(KeyringVault::new(Arc::clone(&self.store), Box::new(keyring))),
            None => Arc::clone(&self.store) as Arc<dyn Vault>,
        })
    }
}

impl Vault for OsVault {
    fn login(&self, host: &str) -> io::Result<Option<Credentials>> {
        self.get().login(host)
    }

    fn save_login(&self, host: &str, credentials: &Credentials) -> io::Result<()> {
        self.get().save_login(host, credentials)
    }

    fn forget_login(&self, host: &str) -> io::Result<()> {
        self.get().forget_login(host)
    }

    fn hosts(&self) -> io::Result<Vec<String>> {
        self.get().hosts()
    }
}

impl KeyringVault {
    pub fn new(store: Arc<Store>, secrets: Box<dyn Secrets>) -> Self {
        let vault = Self { store, secrets };
        vault.migrate();
        vault
    }

    /// Moves logins kept in the store into the keyring.
    fn migrate(&self) {
        let hosts = self.store.login_names().unwrap_or_default();
        for host in hosts {
            let moved = match self.store.login(&host) {
                Ok(Some(credentials)) => self.save_secret(&host, &credentials),
                _ => continue,
            };
            match moved.and_then(|()| self.store.forget_login(&host)) {
                Ok(()) => tracing::debug!(host, "moved a login to the keyring"),
                Err(e) => {
                    tracing::warn!(error = %e, "could not move logins to the keyring");
                    return;
                }
            }
        }
    }

    fn save_secret(&self, host: &str, credentials: &Credentials) -> io::Result<()> {
        let json = serde_json::to_string(credentials).map_err(io::Error::other)?;
        self.secrets.set(&key(host), &json)?;
        self.store.mark(&key(host), true)
    }

    fn in_keyring(&self, host: &str) -> bool {
        self.store.marked(&key(host)).unwrap_or(false)
    }
}

impl Vault for KeyringVault {
    fn login(&self, host: &str) -> io::Result<Option<Credentials>> {
        if self.in_keyring(host) {
            match self.secrets.get(&key(host)) {
                Ok(Some(json)) => return Ok(serde_json::from_str(&json).ok()),
                Ok(None) => {}
                Err(e) => tracing::warn!(error = %e, "could not read the keyring"),
            }
        }
        self.store.login(host)
    }

    fn save_login(&self, host: &str, credentials: &Credentials) -> io::Result<()> {
        match self.save_secret(host, credentials) {
            Ok(()) => self.store.forget_login(host),
            Err(e) => {
                tracing::warn!(error = %e, "keyring unavailable; saving the login in Haul's store");
                self.store.save_login(host, credentials)
            }
        }
    }

    fn forget_login(&self, host: &str) -> io::Result<()> {
        if self.in_keyring(host) {
            self.secrets.delete(&key(host))?;
            self.store.mark(&key(host), false)?;
        }
        self.store.forget_login(host)
    }

    fn hosts(&self) -> io::Result<Vec<String>> {
        let mut hosts = self.store.hosts()?;
        hosts.extend(self.store.marks()?.into_iter().filter(|h| is_host(h)));
        hosts.sort();
        hosts.dedup();
        Ok(hosts)
    }
}

impl Store {
    fn mark(&self, host: &str, on: bool) -> io::Result<()> {
        let txn = self.db.begin_write().map_err(io::Error::other)?;
        {
            let mut table = txn.open_table(IN_KEYRING).map_err(io::Error::other)?;
            if on {
                table.insert(host, ()).map_err(io::Error::other)?;
            } else {
                table.remove(host).map_err(io::Error::other)?;
            }
        }
        txn.commit().map_err(io::Error::other)
    }

    fn marked(&self, host: &str) -> io::Result<bool> {
        let txn = self.db.begin_read().map_err(io::Error::other)?;
        match txn.open_table(IN_KEYRING) {
            Ok(table) => Ok(table.get(host).map_err(io::Error::other)?.is_some()),
            Err(TableError::TableDoesNotExist(_)) => Ok(false),
            Err(e) => Err(io::Error::other(e)),
        }
    }

    fn marks(&self) -> io::Result<Vec<String>> {
        let txn = self.db.begin_read().map_err(io::Error::other)?;
        let table = match txn.open_table(IN_KEYRING) {
            Ok(t) => t,
            Err(TableError::TableDoesNotExist(_)) => return Ok(Vec::new()),
            Err(e) => return Err(io::Error::other(e)),
        };
        let mut hosts = Vec::new();
        for entry in table.iter().map_err(io::Error::other)? {
            hosts.push(entry.map_err(io::Error::other)?.0.value().to_owned());
        }
        Ok(hosts)
    }
}

#[cfg(test)]
mod tests {
    use std::{
        collections::HashMap,
        sync::{
            Mutex,
            atomic::{AtomicBool, Ordering},
        },
    };

    use super::*;

    #[derive(Default)]
    struct Fake {
        entries: Arc<Mutex<HashMap<String, String>>>,
        broken: Arc<AtomicBool>,
    }

    impl Secrets for Fake {
        fn get(&self, name: &str) -> io::Result<Option<String>> {
            Ok(self.entries.lock().unwrap().get(name).cloned())
        }

        fn set(&self, name: &str, secret: &str) -> io::Result<()> {
            if self.broken.load(Ordering::Relaxed) {
                return Err(io::Error::other("locked"));
            }
            self.entries.lock().unwrap().insert(name.to_owned(), secret.to_owned());
            Ok(())
        }

        fn delete(&self, name: &str) -> io::Result<()> {
            self.entries.lock().unwrap().remove(name);
            Ok(())
        }
    }

    #[test]
    fn logins_move_to_the_keyring() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Store::open(&dir.path().join("state.redb")).unwrap());
        store.save_login("old.example", &Credentials::new("u", "p")).unwrap();
        let fake = Fake::default();
        let (entries, broken) = (Arc::clone(&fake.entries), Arc::clone(&fake.broken));
        let vault = KeyringVault::new(Arc::clone(&store), Box::new(fake));

        assert_eq!(store.login("old.example").unwrap(), None, "no plain copy left");
        assert!(entries.lock().unwrap().contains_key("old.example"));
        assert_eq!(vault.login("OLD.example").unwrap(), Some(Credentials::new("u", "p")));

        vault.save_login("new.example", &Credentials::new("v", "q")).unwrap();
        assert_eq!(store.login("new.example").unwrap(), None);
        assert_eq!(vault.hosts().unwrap(), ["new.example", "old.example"]);

        broken.store(true, Ordering::Relaxed);
        vault.save_login("third.example", &Credentials::new("w", "r")).unwrap();
        assert_eq!(store.login("third.example").unwrap(), Some(Credentials::new("w", "r")), "fallback");
        assert_eq!(vault.login("third.example").unwrap(), Some(Credentials::new("w", "r")));

        vault.forget_login("old.example").unwrap();
        assert!(!entries.lock().unwrap().contains_key("old.example"));
        assert_eq!(vault.hosts().unwrap(), ["new.example", "third.example"]);
    }
}
