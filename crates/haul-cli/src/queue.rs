use anyhow::{Result, bail};
use haul_ipc::{Command, Position, Priority};

use crate::remote::{connect, parse_id, snapshot};

#[derive(Debug, clap::Args)]
#[command(group = clap::ArgGroup::new("to").required(true).multiple(false).args(["top", "bottom", "before", "after"]))]
pub struct MoveArgs {
    /// Task id from `haul list`.
    id: String,
    #[arg(long)]
    top: bool,
    #[arg(long)]
    bottom: bool,
    #[arg(long, value_name = "ID")]
    before: Option<String>,
    #[arg(long, value_name = "ID")]
    after: Option<String>,
}

#[derive(Debug, clap::Args)]
pub struct PriorityArgs {
    #[arg(value_enum)]
    level: Level,
    /// Task ids from `haul list`.
    #[arg(required = true)]
    ids: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub(crate) enum Level {
    High,
    Normal,
    Low,
}

impl From<Level> for Priority {
    fn from(level: Level) -> Self {
        match level {
            Level::High => Self::High,
            Level::Normal => Self::Normal,
            Level::Low => Self::Low,
        }
    }
}

impl MoveArgs {
    fn position(&self) -> Result<Position> {
        Ok(match (&self.before, &self.after) {
            (Some(id), _) => Position::Before(parse_id(id)?),
            (_, Some(id)) => Position::After(parse_id(id)?),
            _ if self.bottom => Position::Bottom,
            _ => Position::Top,
        })
    }
}

pub(crate) async fn move_task(args: MoveArgs) -> Result<()> {
    let id = parse_id(&args.id)?;
    let to = args.position()?;
    let client = connect().await?;
    let tasks = snapshot(&client).await?.tasks;
    for wanted in std::iter::once(id).chain(match to {
        Position::Before(other) | Position::After(other) => Some(other),
        Position::Top | Position::Bottom => None,
    }) {
        if !tasks.iter().any(|t| t.id == wanted) {
            bail!("no download {wanted}");
        }
    }
    client.call(Command::Reorder { ids: vec![id], to }).await?;
    Ok(())
}

pub(crate) async fn priority(args: PriorityArgs) -> Result<()> {
    let ids = args.ids.iter().map(|i| parse_id(i)).collect::<Result<Vec<_>>>()?;
    let client = connect().await?;
    let tasks = snapshot(&client).await?.tasks;
    if let Some(missing) = ids.iter().find(|id| !tasks.iter().any(|t| t.id == **id)) {
        bail!("no download {missing}");
    }
    client.call(Command::SetPriority { ids, priority: args.level.into() }).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use clap::Parser;
    use haul_types::TaskId;

    use super::*;

    #[derive(Debug, Parser)]
    struct Cli {
        #[command(subcommand)]
        command: crate::Command,
    }

    fn parse(args: &[&str]) -> Result<crate::Command, clap::Error> {
        Cli::try_parse_from(std::iter::once("haul").chain(args.iter().copied())).map(|c| c.command)
    }

    #[test]
    fn move_and_priority_parse() {
        let crate::Command::Move(m) = parse(&["move", "#3", "--before", "1"]).unwrap() else { panic!() };
        assert_eq!(m.position().unwrap(), Position::Before(TaskId(1)));
        let crate::Command::Move(m) = parse(&["move", "3", "--bottom"]).unwrap() else { panic!() };
        assert_eq!(m.position().unwrap(), Position::Bottom);
        assert!(parse(&["move", "3"]).is_err(), "needs a destination");
        assert!(parse(&["move", "3", "--top", "--bottom"]).is_err());
        let crate::Command::Priority(p) = parse(&["priority", "high", "1", "2"]).unwrap() else { panic!() };
        assert_eq!((Priority::from(p.level), p.ids.len()), (Priority::High, 2));
    }

    #[test]
    fn add_takes_patterns_and_lists() {
        assert!(parse(&["add", "--pattern", "https://x.org/f[1-3].jpg", "--queue", "Night"]).is_ok());
        assert!(parse(&["add", "-i", "links.txt", "--priority", "low"]).is_ok());
        assert!(parse(&["add"]).is_err(), "a link or a list is needed");
    }
}
