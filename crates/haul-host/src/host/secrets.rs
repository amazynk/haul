//! Tasks' own logins and SSH key passphrases, kept in the vault instead of task records.

use haul_ftp::SftpConfig;
use haul_store::{TaskRecord, Vault, task_login};
use haul_types::{Credentials, TaskId};

use super::Host;

/// Vault name of a task's SSH key passphrase, or with `None` of the one remembered for all.
fn passphrase_name(id: Option<TaskId>) -> String {
    id.map_or_else(|| "task * key".to_owned(), |id| format!("{} key", task_login(id)))
}

/// The task's own login: from the vault, or kept in memory if the vault failed.
pub(super) fn own_login(vault: &dyn Vault, record: &TaskRecord) -> Option<Credentials> {
    record.credentials.clone().or_else(|| {
        let saved = record.login_saved.then(|| vault.login(&task_login(record.id)));
        saved?.unwrap_or_else(|e| {
            tracing::warn!(error = %e, "could not read the task's login");
            None
        })
    })
}

impl Host {
    /// Moves a task's login into the vault. If that fails it stays in memory only, until
    /// the app quits.
    pub(super) fn keep_login(&self, record: &mut TaskRecord) {
        let Some(credentials) = &record.credentials else { return };
        match self.vault().save_login(&task_login(record.id), credentials) {
            Ok(()) => {
                record.credentials = None;
                record.login_saved = true;
            }
            Err(e) => tracing::warn!(error = %e, id = %record.id, "could not save the task's login"),
        }
    }

    /// Clean legacy session headers and move older plaintext logins into the vault.
    pub(super) fn migrate_stored_secrets(&mut self) {
        for i in 0..self.tasks.len() {
            let cleared = self.tasks[i].record.clear_stored_session_headers();
            if !cleared && self.tasks[i].record.credentials.is_none() {
                continue;
            }
            let mut record = self.tasks[i].record.clone();
            self.keep_login(&mut record);
            if cleared || record.login_saved {
                self.save(&record);
                self.tasks[i].record = record;
            }
        }
    }

    /// SFTP settings for a task, with the key passphrase given for it or remembered for all.
    pub(super) fn sftp_for(&self, record: &TaskRecord) -> SftpConfig {
        let sftp = std::iter::once(&record.url).chain(&record.mirrors).any(|u| u.starts_with("sftp:"));
        if !sftp {
            return self.config.sftp.clone();
        }
        let vault = self.vault();
        let saved = [Some(record.id), None]
            .into_iter()
            .find_map(|id| vault.login(&passphrase_name(id)).ok().flatten())
            .map(|c| c.password);
        SftpConfig {
            key_passphrase: saved.or_else(|| self.config.sftp.key_passphrase.clone()),
            ..self.config.sftp.clone()
        }
    }

    /// Gives a task its SSH key's passphrase and tries it again.
    pub(super) fn passphrase(&mut self, id: TaskId, passphrase: String, remember: bool) {
        let vault = self.vault();
        let secret = Credentials::new("", passphrase);
        for name in std::iter::once(Some(id)).chain(remember.then_some(None)) {
            if let Err(e) = vault.save_login(&passphrase_name(name), &secret) {
                tracing::warn!(error = %e, "could not save the key passphrase");
            }
        }
        self.resume(id);
    }

    /// A removed task's login and passphrase.
    pub(super) fn forget_secrets(&self, id: TaskId) {
        let vault = self.vault();
        for name in [task_login(id), passphrase_name(Some(id))] {
            if let Err(e) = vault.forget_login(&name) {
                tracing::warn!(error = %e, "could not forget the task's login");
            }
        }
    }
}
