//! A Metalink listing several files: each file becomes a task of its own, so each can be
//! paused, retried and resumed alone.

use haul_store::{TaskRecord, TaskStatus};
use haul_types::TaskId;

use super::{Host, safe_name, secrets::own_login};
use crate::{task::Task, until::unix_now};

impl Host {
    /// Task `id`'s Metalink lists the files `names`: it keeps the first, and a task is added for
    /// each of the others. Once only, so a restart doesn't add them again.
    pub(super) fn metalink_files(&mut self, id: TaskId, names: Vec<String>) {
        let Some(task) = self.find(id) else { return };
        if task.record.metalink_file.is_some() {
            return;
        }
        task.record.metalink_file = Some(0);
        let parent = task.record.clone();
        self.save(&parent);
        let login = own_login(&*self.vault(), &parent);
        let document = parent.url.split('#').next().unwrap_or(&parent.url).to_owned();
        for (index, name) in names.into_iter().enumerate().skip(1) {
            let Ok(file) = u32::try_from(index) else { break };
            let id = self.store.next_task_id().unwrap_or_else(|e| {
                tracing::warn!(error = %e, "could not allocate a persistent task id");
                TaskId(self.tasks.iter().map(|t| t.record.id.0).max().unwrap_or(0) + 1)
            });
            let mut record = TaskRecord {
                id,
                // The fragment isn't sent; it keeps each file's saved progress apart.
                url: format!("{document}#file-{}", index + 1),
                name: safe_name(&name),
                status: TaskStatus::Queued,
                size: None,
                added_at: unix_now(),
                path: None,
                finished_at: None,
                credentials: login.clone(),
                login_saved: false,
                metalink_file: Some(file),
                verified: None,
                ..parent.clone()
            };
            self.keep_login(&mut record);
            self.save(&record);
            self.tasks.push(Task::new(record, 0));
        }
        self.save_meta();
        self.schedule();
    }
}
