//! What a bare `haul` prints in a terminal: the running app's queue at a glance, or how to start
//! it. Never starts the app.

use std::fmt::Write as _;

use anyhow::Result;
use haul_ipc::{Snapshot, State, TaskView};

/// How many downloads the summary lists; `haul list` has the rest.
const SHOWN: usize = 5;

/// The last line of every summary: the window is a flag away.
pub const GUI_HINT: &str = "Run `haul --gui` to open the window, or `haul --help` for all commands.";

/// What to try when the app isn't running.
const COMMANDS: &[(&str, &str)] = &[
    ("haul --gui", "Open the window"),
    ("haul add <LINK>", "Add a download (starts Haul in the background)"),
    ("haul get <URL>", "Download here and now, without the app"),
    ("haul --background", "Start Haul in the tray"),
    ("haul --headless", "Run downloads with no window (servers)"),
];

/// Prints the summary: the running app's queue, or that it isn't running.
pub async fn run() -> Result<()> {
    let text = match crate::remote::running().await {
        Some(client) => running(&crate::remote::snapshot(&client).await?),
        None => not_running(),
    };
    print!("{text}");
    Ok(())
}

/// Counts, total speed and the first few downloads in progress.
fn running(snapshot: &Snapshot) -> String {
    let totals = &snapshot.totals;
    let mut out = if totals.active == 0 && totals.queued == 0 {
        "Haul is running, with nothing downloading.\n".to_owned()
    } else {
        format!(
            "Haul is running: {} downloading, {} queued, {} in all.\n",
            totals.active, totals.queued, totals.down
        )
    };
    let busy: Vec<&TaskView> = snapshot.tasks.iter().filter(|t| in_progress(&t.state)).collect();
    if !busy.is_empty() {
        out.push('\n');
        for task in busy.iter().take(SHOWN) {
            let _ = writeln!(out, "{}", crate::remote::row(task));
        }
        if busy.len() > SHOWN {
            let _ = writeln!(out, "… and {} more: `haul list` shows them all.", busy.len() - SHOWN);
        }
    }
    let _ = write!(out, "\n{GUI_HINT}\n");
    out
}

fn in_progress(state: &State) -> bool {
    matches!(state, State::Queued | State::Probing | State::Running | State::Throttled(_))
}

/// That the app isn't running, the commands most worth knowing, and how to open the window.
fn not_running() -> String {
    let width = COMMANDS.iter().map(|(c, _)| c.len()).max().unwrap_or(0);
    let mut out = "Haul isn't running.\n\nUseful commands:\n".to_owned();
    for (command, what) in COMMANDS {
        let _ = writeln!(out, "  {command:<width$}  {what}");
    }
    let _ = write!(out, "\n{GUI_HINT}\n");
    out
}

#[cfg(test)]
mod tests {
    use haul_ipc::Totals;
    use haul_types::{Rate, TaskId};

    use super::*;

    fn task(id: u64, state: State) -> TaskView {
        TaskView { id: TaskId(id), name: Some(format!("file{id}.iso")), state, ..TaskView::default() }
    }

    #[test]
    fn not_running_lists_commands_and_ends_with_the_window() {
        let text = not_running();
        assert!(text.starts_with("Haul isn't running.\n"), "{text}");
        assert!(text.contains("  haul add <LINK>    Add a download"), "{text}");
        assert!(text.ends_with(&format!("\n{GUI_HINT}\n")), "{text}");
    }

    #[test]
    fn running_counts_the_queue_and_lists_the_first_few() {
        let mut tasks: Vec<_> = (1..=8).map(|id| task(id, State::Queued)).collect();
        tasks[0].state = State::Running;
        tasks.push(task(9, State::Done));
        let snapshot = Snapshot {
            tasks,
            totals: Totals { active: 1, queued: 7, down: Rate(4_200_000), ..Totals::default() },
        };
        let text = running(&snapshot);
        assert!(text.starts_with("Haul is running: 1 downloading, 7 queued, 4.2 MB/s in all.\n"), "{text}");
        assert!(text.contains("file1.iso") && text.contains("file5.iso"), "{text}");
        assert!(!text.contains("file6.iso"), "only the first few: {text}");
        assert!(!text.contains("file9.iso"), "finished ones aren't listed: {text}");
        assert!(text.contains("… and 3 more: `haul list` shows them all."), "{text}");
        assert!(text.ends_with(&format!("\n{GUI_HINT}\n")), "{text}");
    }

    #[test]
    fn running_idle() {
        let snapshot = Snapshot { tasks: vec![task(1, State::Done)], totals: Totals::default() };
        assert_eq!(running(&snapshot), format!("Haul is running, with nothing downloading.\n\n{GUI_HINT}\n"));
    }
}
