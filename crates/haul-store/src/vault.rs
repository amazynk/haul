use std::{fmt, io};

use haul_types::{Credentials, TaskId};
use redb::{ReadableDatabase, ReadableTable, TableDefinition, TableError};

use crate::{Store, decode};

const LOGINS: TableDefinition<&str, &[u8]> = TableDefinition::new("logins");

/// Saved site logins by host. [`Store`] keeps them as plain JSON in its database; an OS keyring
/// can implement this instead.
pub trait Vault: Send + Sync + fmt::Debug {
    fn login(&self, host: &str) -> io::Result<Option<Credentials>>;
    fn save_login(&self, host: &str, credentials: &Credentials) -> io::Result<()>;
    fn forget_login(&self, host: &str) -> io::Result<()>;
    /// Hosts with a saved login, sorted.
    fn hosts(&self) -> io::Result<Vec<String>>;
}

/// Hosts are matched case-insensitively.
pub(crate) fn key(host: &str) -> String {
    host.trim().to_ascii_lowercase()
}

/// Where one task's own login is kept, apart from the per-host ones.
pub fn task_login(id: TaskId) -> String {
    format!("{TASK_PREFIX}{}", id.0)
}

const TASK_PREFIX: &str = "task ";

/// Vault names starting with this hold the password remembered for archives from a host
/// (`archive example.com`), not a login.
pub const ARCHIVE_PREFIX: &str = "archive ";

/// Names that are hosts, not tasks' own logins or archive passwords.
pub(crate) fn is_host(name: &str) -> bool {
    !name.starts_with(TASK_PREFIX) && !name.starts_with(ARCHIVE_PREFIX)
}

impl Vault for Store {
    fn login(&self, host: &str) -> io::Result<Option<Credentials>> {
        self.get(LOGINS, &key(host))
    }

    fn save_login(&self, host: &str, credentials: &Credentials) -> io::Result<()> {
        self.put(LOGINS, &key(host), credentials)
    }

    fn forget_login(&self, host: &str) -> io::Result<()> {
        self.delete(LOGINS, &key(host))
    }

    fn hosts(&self) -> io::Result<Vec<String>> {
        Ok(self.login_names()?.into_iter().filter(|n| is_host(n)).collect())
    }
}

impl Store {
    /// Every saved login's name, hosts and tasks alike, sorted.
    pub(crate) fn login_names(&self) -> io::Result<Vec<String>> {
        let txn = self.db.begin_read().map_err(io::Error::other)?;
        let table = match txn.open_table(LOGINS) {
            Ok(t) => t,
            Err(TableError::TableDoesNotExist(_)) => return Ok(Vec::new()),
            Err(e) => return Err(io::Error::other(e)),
        };
        let mut names = Vec::new();
        for entry in table.iter().map_err(io::Error::other)? {
            let (name, value) = entry.map_err(io::Error::other)?;
            if decode::<Credentials>(value.value()).is_some() {
                names.push(name.value().to_owned());
            }
        }
        Ok(names)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn logins_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("state.redb")).unwrap();
        assert_eq!(store.login("a.example").unwrap(), None);
        assert_eq!(store.hosts().unwrap(), Vec::<String>::new());
        store.save_login("A.example", &Credentials::new("u", "p")).unwrap();
        store.save_login("b.example", &Credentials::new("v", "q")).unwrap();
        assert_eq!(store.login("a.EXAMPLE").unwrap(), Some(Credentials::new("u", "p")));
        assert_eq!(store.hosts().unwrap(), ["a.example", "b.example"]);
        store.forget_login("a.example").unwrap();
        assert_eq!(store.hosts().unwrap(), ["b.example"]);
    }
}
