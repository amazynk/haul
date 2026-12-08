//! `haul`: the desktop app (engine host, main window and tray in one process) and its command
//! line. With a command, it runs it. With none, it opens the window when started from the
//! desktop and shows the queue's status when typed in a terminal (see [`front`]); `--gui` and
//! `--cli` choose. Starting `haul` again raises the running app's window.
//!
//! On Windows this is `haul.exe`, a GUI-subsystem program (no console window); `haul.com`, the
//! console build of the command line, sits beside it for terminals (see [`console`]).

#![forbid(unsafe_code)]
// Apple's linker notes that the debug build's unwind tables outgrow its compact format. That
// is harmless, and CI denies warnings, so the note mustn't fail the Mac build.
#![cfg_attr(target_os = "macos", allow(linker_messages))]
#![cfg_attr(all(windows, feature = "gui", not(test)), windows_subsystem = "windows")]

mod autostart;
mod console;
mod front;
#[cfg(feature = "gui")]
mod gui;
mod instance;
mod integration;
mod native;
mod update;

use std::io::IsTerminal;

use anyhow::Result;
use clap::{
    Parser, Subcommand,
    builder::{Resettable, StyledStr},
};

use crate::{
    front::{Front, Surroundings},
    instance::Mode,
};

/// The `--help` footer: where to find the community, once there is an invite.
fn community() -> Resettable<StyledStr> {
    haul_types::DISCORD_URL
        .map_or(Resettable::Reset, |url| Resettable::Value(format!("Community: {url}").into()))
}

#[derive(Parser)]
#[command(
    name = "haul",
    version,
    about = "Fast, adaptive download manager",
    long_about = "Fast, adaptive download manager.\n\nWith no command, `haul` opens the window when started \
                  from the desktop, and shows what's downloading when typed in a terminal or run without \
                  a display. `--gui` and `--cli` choose.",
    after_help = community(),
    args_conflicts_with_subcommands = true
)]
struct Cli {
    #[command(flatten)]
    front: FrontArgs,
    /// Start in the tray without opening a window.
    #[arg(long, conflicts_with = "headless")]
    background: bool,
    /// Run downloads with no UI (servers); other `haul` commands drive it.
    #[arg(long)]
    headless: bool,
    /// Links, magnet links or .torrent files to download (how the desktop opens Haul). `--gui` may
    /// come with them (the desktop file always passes it), the window shows them either way.
    #[arg(value_name = "LINK", conflicts_with_all = ["cli", "background", "headless"])]
    links: Vec<String>,
    #[command(subcommand)]
    command: Option<Command>,
}

/// What a bare `haul` opens, when not left to [`front::choose`].
#[derive(clap::Args)]
struct FrontArgs {
    /// Open the window, even from a terminal.
    #[arg(long, conflicts_with_all = ["cli", "background", "headless"])]
    gui: bool,
    /// Show what's downloading here instead of opening the window (the default in a terminal).
    #[arg(long, conflicts_with_all = ["background", "headless"])]
    cli: bool,
}

#[derive(Subcommand)]
enum Command {
    #[command(flatten)]
    Cli(Box<haul_cli::Command>),
    /// Register the browser extension's native messaging host for this user.
    NativeHost {
        #[command(subcommand)]
        action: native::Action,
    },
    /// Download and install a new version of Haul, if there is one.
    Update {
        /// Only report whether there is one.
        #[arg(long)]
        check: bool,
    },
    /// Start Haul in the tray when you log in.
    Autostart {
        #[arg(value_enum)]
        action: autostart::Action,
    },
    #[command(
        about = "Add the AppImage to the applications menu and as a magnet/.torrent handler (on by default)"
    )]
    DesktopIntegration {
        #[arg(value_enum)]
        action: integration::Action,
    },
}

fn main() -> Result<()> {
    haul_native::set_app_user_model_id("com.amazynk.Haul");
    #[cfg(feature = "gui")]
    haul_ui::timing::launched(std::time::Instant::now());
    tracing_subscriber::fmt()
        // Without HAUL_LOG, a download that keeps failing still says so.
        .with_env_filter(tracing_subscriber::EnvFilter::new(
            std::env::var("HAUL_LOG").unwrap_or_else(|_| "error,haul_engine=warn".to_owned()),
        ))
        // Colour codes only for a terminal: a pipe or a log file gets plain text.
        .with_ansi(std::io::stderr().is_terminal() && std::env::var_os("NO_COLOR").is_none())
        .with_writer(std::io::stderr)
        .init();
    update::startup();
    let cli = gui_without_commands(Cli::parse()).unwrap_or_else(|e| e.exit());
    let exe = std::env::current_exe()?;
    // What commands start when the app isn't running: `haul.exe` when this is `haul.com`.
    let app = console::app_program(&exe);
    match cli.command {
        Some(Command::Cli(command)) => {
            tokio::runtime::Runtime::new()?.block_on(haul_cli::run(*command, &app))
        }
        Some(Command::NativeHost { action }) => native::run(action, &exe),
        Some(Command::Update { check }) => update::run_cli(check),
        Some(Command::Autostart { action }) => autostart::run(action),
        Some(Command::DesktopIntegration { action }) => integration::run(action),
        None if !cli.links.is_empty() => {
            tokio::runtime::Runtime::new()?.block_on(haul_cli::open(cli.links, &app))
        }
        None if cli.headless => instance::run(Mode::Headless, &exe),
        None if cli.background => windowed(Mode::Background, &exe, false),
        None => match front::choose(cli.front.gui, cli.front.cli, &Surroundings::current()) {
            Front::Cli => tokio::runtime::Runtime::new()?.block_on(haul_cli::summary()),
            Front::Window => windowed(Mode::Window, &exe, cli.front.gui),
        },
    }
}

/// The app with its window (`Mode::Window`) or in the tray (`Mode::Background`).
#[cfg(feature = "gui")]
fn windowed(mode: Mode, exe: &std::path::Path, _asked: bool) -> Result<()> {
    software_if_needed(instance::run(mode, exe), exe)
}

/// Built without the window: `haul.com` on Windows hands over to `haul.exe` beside it; elsewhere
/// the app runs without a UI, unless the window was asked for by name.
#[cfg(not(feature = "gui"))]
fn windowed(mode: Mode, exe: &std::path::Path, asked: bool) -> Result<()> {
    if let Some(windowed) = console::windowed_beside_me() {
        let arg = if mode == Mode::Background { "--background" } else { "--gui" };
        return console::hand_over(&windowed, arg);
    }
    if asked {
        anyhow::bail!(
            "this build of Haul has no window (it was built without the `gui` feature); \
             `haul --headless` runs the downloads without one"
        );
    }
    instance::run(mode, exe)
}

/// Refuses `haul --gui list` and the like. Clap takes `list` as a link there, because `--gui` may
/// come with links (the desktop file passes it) and a flag rules out a command after it.
fn gui_without_commands(cli: Cli) -> Result<Cli, clap::Error> {
    use clap::CommandFactory;
    let mut command = Cli::command();
    match cli.links.iter().find(|link| command.find_subcommand(link.as_str()).is_some()) {
        Some(name) if cli.front.gui => Err(command.error(
            clap::error::ErrorKind::ArgumentConflict,
            format!("`--gui` can't be used with the `{name}` command"),
        )),
        _ => Ok(cli),
    }
}

/// After the UI quit because the GPU renderer couldn't draw a window, starts Haul again drawing
/// in software. Everything else has shut down by now, so the new process becomes the instance.
#[cfg(feature = "gui")]
fn software_if_needed(ran: Result<()>, exe: &std::path::Path) -> Result<()> {
    if !haul_ui::software_fallback_needed() {
        return ran;
    }
    if let Err(e) = &ran {
        tracing::warn!(error = %format!("{e:#}"), "while quitting for the software renderer");
    }
    restart(software_restart(exe, std::env::args_os().skip(1)))
}

/// Haul started with `args` again, drawing in software (which also keeps it from happening
/// again). The fallback only happens when a window failed to show, so one was asked for (the
/// tray's Show, the browser extension): `--background` becomes `--gui`, or the new process would
/// sit in the tray and the request would be lost. A bare `haul` gets `--gui` too, so the restart
/// can't pick the command line instead.
#[cfg(feature = "gui")]
fn software_restart(
    exe: &std::path::Path,
    args: impl IntoIterator<Item = std::ffi::OsString>,
) -> std::process::Command {
    let mut args: Vec<_> =
        args.into_iter().map(|a| if a == "--background" { "--gui".into() } else { a }).collect();
    if args.is_empty() {
        args.push("--gui".into());
    }
    let mut command = std::process::Command::new(exe);
    command.args(args).env("HAUL_RENDERER", "software");
    command
}

/// Replaces this process (Unix), or starts it and returns (elsewhere).
#[cfg(all(feature = "gui", unix))]
fn restart(mut command: std::process::Command) -> Result<()> {
    use std::os::unix::process::CommandExt;
    Err(anyhow::Error::new(command.exec()).context("starting Haul again in software"))
}

#[cfg(all(feature = "gui", not(unix)))]
fn restart(mut command: std::process::Command) -> Result<()> {
    command.spawn().map(drop).map_err(|e| anyhow::Error::new(e).context("starting Haul again in software"))
}

#[cfg(all(test, feature = "gui"))]
mod tests {
    use super::*;

    /// The restart adds the software renderer, so it can't happen again, and asks for the
    /// window by name, so a bare `haul` can't come back as the command line.
    #[test]
    fn restarts_in_software() {
        let command = software_restart(std::path::Path::new("/opt/haul/haul"), []);
        assert_eq!(command.get_program(), "/opt/haul/haul");
        assert_eq!(command.get_args().collect::<Vec<_>>(), ["--gui"]);
        let env: Vec<_> = command.get_envs().collect();
        assert_eq!(env, [(std::ffi::OsStr::new("HAUL_RENDERER"), Some(std::ffi::OsStr::new("software")))]);
        let command = software_restart(std::path::Path::new("/opt/haul/haul"), ["--gui".into()]);
        assert_eq!(command.get_args().collect::<Vec<_>>(), ["--gui"]);
    }

    /// Started with `--background`, the window was asked for (the tray's Show) when the GPU
    /// couldn't draw it: the restart opens the window rather than going back to the tray.
    #[test]
    fn a_show_from_the_tray_restarts_with_the_window() {
        let command = software_restart(std::path::Path::new("/opt/haul/haul"), ["--background".into()]);
        assert_eq!(command.get_args().collect::<Vec<_>>(), ["--gui"]);
        let restarted = Cli::try_parse_from(["haul", "--gui"]).unwrap();
        assert!(restarted.front.gui && !restarted.background);
    }

    /// Anything else on the command line is passed on as it was.
    #[test]
    fn other_arguments_are_kept() {
        let args = ["magnet:?xt=urn:btih:abc".into(), "https://example.com/a.iso".into()];
        let command = software_restart(std::path::Path::new("/opt/haul/haul"), args);
        assert_eq!(
            command.get_args().collect::<Vec<_>>(),
            ["magnet:?xt=urn:btih:abc", "https://example.com/a.iso"]
        );
    }
}

#[cfg(test)]
mod flag_tests {
    use super::*;

    fn parses(args: &[&str]) -> bool {
        Cli::try_parse_from(std::iter::once("haul").chain(args.iter().copied()))
            .and_then(gui_without_commands)
            .is_ok()
    }

    #[test]
    fn gui_and_cli() {
        assert!(parses(&["--gui"]));
        assert!(parses(&["--cli"]));
        // The desktop file runs `haul --gui %U`, with and without links.
        assert!(parses(&["--gui", "magnet:?xt=urn:btih:abc"]));
        for clash in [
            &["--gui", "--cli"][..],
            &["--gui", "--background"],
            &["--gui", "--headless"],
            &["--cli", "--background"],
            &["--cli", "--headless"],
            &["--cli", "https://example.com/a.iso"],
            &["--gui", "list"],
            &["--cli", "list"],
        ] {
            assert!(!parses(clash), "{clash:?} should be refused");
        }
    }

    #[test]
    fn help_mentions_both() {
        let help = <Cli as clap::CommandFactory>::command().render_long_help().to_string();
        assert!(help.contains("--gui") && help.contains("--cli"), "{help}");
    }
}
