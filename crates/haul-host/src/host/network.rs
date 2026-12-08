//! Logins, proxies and automatic retries.

use std::{sync::Arc, time::Duration};

use haul_http::{HttpConfig, Proxy as HttpProxy};
use haul_ipc::Proxy;
use haul_store::{TaskStatus, Vault};
use haul_types::{Credentials, TaskId};

use super::Host;
use crate::{fetch, retry::Retrying, task::Task};

impl Host {
    pub(super) fn vault(&self) -> Arc<dyn Vault> {
        self.config.vault.clone().unwrap_or_else(|| Arc::clone(&self.store) as Arc<dyn Vault>)
    }

    /// Hosts with a saved login, for clients.
    pub(super) fn logins(&self) -> Vec<String> {
        self.vault().hosts().unwrap_or_else(|e| {
            tracing::warn!(error = %e, "could not list saved logins");
            Vec::new()
        })
    }

    /// Gives a task a login and tries it again.
    pub(super) fn login(&mut self, id: TaskId, credentials: Credentials, remember: bool) {
        let vault = self.vault();
        let Some(task) = self.find(id) else { return };
        if remember
            && let Some(host) = fetch::host(&task.record.url)
            && let Err(e) = vault.save_login(&host, &credentials)
        {
            tracing::warn!(error = %e, "could not save login");
        }
        let mut record = task.record.clone();
        record.credentials = Some(credentials);
        self.keep_login(&mut record);
        self.save(&record);
        if let Some(task) = self.find(id) {
            task.record = record;
        }
        self.resume(id);
    }

    pub(super) fn forget_login(&mut self, host: &str) {
        if let Err(e) = self.vault().forget_login(host) {
            tracing::warn!(error = %e, "could not forget login");
        }
    }

    /// Starts tasks whose retry is due; true if any.
    pub(super) fn retries_due(&mut self) -> bool {
        let due = self.tasks.iter().any(|t| t.job.is_none() && t.retry.as_ref().is_some_and(Retrying::due));
        if due {
            self.schedule();
        }
        due
    }

    /// Base HTTP settings with the user's proxy choices.
    pub(super) fn http_config(&self) -> HttpConfig {
        let pac = self.settings.pac.as_deref().map(str::trim).filter(|p| !p.is_empty());
        HttpConfig {
            proxy: pac.map_or_else(|| proxy(&self.settings.proxy), |pac| HttpProxy::Pac(pac.to_owned())),
            // Host profiles first: they're the more specific choice.
            host_proxies: self
                .settings
                .host_profiles
                .iter()
                .filter_map(|p| Some((p.host.clone(), proxy(p.proxy.as_ref()?))))
                .chain(self.settings.host_proxies.iter().map(|h| (h.host.clone(), proxy(&h.proxy))))
                .collect(),
            ..self.config.http.clone()
        }
    }
}

impl Host {
    /// The task's headers plus its host profile's (the task's own win on a clash).
    pub(super) fn headers_for(&self, i: usize) -> Vec<(String, String)> {
        let record = &self.tasks[i].record;
        let mut headers = record.headers.clone();
        let profile = fetch::host(&record.url)
            .and_then(|h| crate::hosts::profile_for(&self.settings.host_profiles, &h).cloned());
        for (name, value) in profile.map_or_else(Vec::new, |p| p.headers) {
            if !headers.iter().any(|(n, _)| n.eq_ignore_ascii_case(&name)) {
                headers.push((name, value));
            }
        }
        headers
    }
}

fn proxy(p: &Proxy) -> HttpProxy {
    match p {
        Proxy::None => HttpProxy::None,
        Proxy::System => HttpProxy::System,
        Proxy::Url(url) => HttpProxy::Url(url.clone()),
    }
}

/// Queues the task to try again later, or fails it once retries are used up.
pub(super) fn retry_later(
    task: &mut Task,
    policy: &crate::RetryPolicy,
    reason: haul_ipc::Msg,
    after: Option<Duration>,
) {
    if let Some(retry) =
        Retrying::next(task.retry.as_ref(), policy, reason.clone(), after, task.progress.done)
    {
        tracing::debug!(id = %task.record.id, attempt = retry.attempt, %reason, "will retry");
        task.retry = Some(retry);
    } else {
        tracing::debug!(id = %task.record.id, %reason, "giving up");
        task.retry = None;
        task.record.status = TaskStatus::Failed(reason);
    }
}
