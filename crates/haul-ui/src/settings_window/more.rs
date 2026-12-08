//! Settings for queues, sites, rules, nearby computers, safety, the schedule, remote control and
//! polite mode, and the import preview: the `More` global of the Settings panel.

use std::{cell::RefCell, path::PathBuf, rc::Rc};

use haul_ipc::{
    Actions, AddRequest, Command, DuplicateAction, Hook, HookEvent, HostProfile, HostSettings, Match, Polite,
    PriorityMode, QueueConfig, Rule, Safety, Scanner, ScheduledStart, Totals, UnpackMode, UnpackSettings,
};
use haul_ui_markup::main::{
    AppWindow, ImportRow, LanFoundRow, LanPeerRow, More, QueueRow, RuleForm, RuleRow, SiteRow,
};
use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel};

use super::{Panel as _, State, host_proxy, source};
use crate::{
    clock,
    i18n::{tr, trn},
    main_window::format,
    speed,
};

/// Bytes in the megabytes rules are written in.
const MB: f64 = 1e6;

pub(super) fn wire(ui: &AppWindow, state: &Rc<RefCell<State>>) {
    wire_queues(ui, state);
    wire_rules(ui, state);
    wire_automation(ui, state);
    wire_lan(ui, state);
    wire_import(ui, state);
    let more = ui.global::<More<'_>>();
    let get = with(ui, state, |_, s, ()| {
        if let Some(command) = crate::main_window::get_baler(&s.totals.baler) {
            s.send(command);
        }
    });
    more.on_get_baler(move || get(()));
    let unpack = with(ui, state, |m, s, (choice, trash, nested, suggest): (i32, bool, bool, bool)| {
        change(s, m, More::set_baler_error, |c| {
            let when = match choice {
                0 => UnpackMode::Off,
                2 => UnpackMode::Auto,
                _ => UnpackMode::Ask,
            };
            c.unpack = UnpackSettings { mode: when, trash_archive: trash, nested, suggest_baler: suggest };
            Ok(())
        });
    });
    more.on_set_unpack(move |a, b, c, d| unpack((a, b, c, d)));
}

/// Runs `f` with the window's `More` global and the state, for a callback.
fn with<A>(
    ui: &AppWindow,
    state: &Rc<RefCell<State>>,
    f: impl Fn(&More<'_>, &mut State, A) + 'static,
) -> impl Fn(A) + 'static {
    let (weak, state) = (ui.as_weak(), Rc::clone(state));
    move |arg| {
        let (Some(ui), Ok(mut s)) = (weak.upgrade(), state.try_borrow_mut()) else { return };
        f(&ui.global::<More<'_>>(), &mut s, arg);
    }
}

/// [`with`] for a callback that answers; `false` when the window or state is gone.
fn with_result<A>(
    ui: &AppWindow,
    state: &Rc<RefCell<State>>,
    f: impl Fn(&More<'_>, &mut State, A) -> bool + 'static,
) -> impl Fn(A) -> bool + 'static {
    let (weak, state) = (ui.as_weak(), Rc::clone(state));
    move |arg| {
        let (Some(ui), Ok(mut s)) = (weak.upgrade(), state.try_borrow_mut()) else { return false };
        f(&ui.global::<More<'_>>(), &mut s, arg)
    }
}

fn show_rule_hooks(m: &More<'_>, hooks: &[Hook]) {
    let rows: Vec<SharedString> = hooks.iter().map(|h| hook_text(h).into()).collect();
    m.set_rule_hooks(ModelRc::new(VecModel::from(rows)));
}

/// Applies `change` to a copy of the host's settings and sends it; an error goes to `show`.
fn change<'m>(
    s: &State,
    m: &More<'m>,
    show: fn(&More<'m>, SharedString),
    change: impl FnOnce(&mut HostSettings) -> Result<(), String>,
) -> bool {
    let mut settings = s.totals.settings.clone();
    match change(&mut settings) {
        Ok(()) => {
            show(m, SharedString::new());
            s.configure(settings);
            true
        }
        Err(e) => {
            show(m, e.into());
            false
        }
    }
}

fn wire_queues(ui: &AppWindow, state: &Rc<RefCell<State>>) {
    let more = ui.global::<More<'_>>();
    more.on_set_priority_mode(with(ui, state, |m, s, i: i32| {
        let weighted = if i == 1 { PriorityMode::Weighted } else { PriorityMode::Strict };
        change(s, m, More::set_queue_error, |c| {
            c.priority_mode = weighted;
            Ok(())
        });
    }));
    let save = with(ui, state, |m, s, (i, name, max, limit): (i32, SharedString, i32, SharedString)| {
        change(s, m, More::set_queue_error, |c| {
            let queue = queue(&name, max, &limit)?;
            let at = usize::try_from(i).ok().filter(|&i| i < c.queues.len());
            if c.queues.iter().enumerate().any(|(k, q)| Some(k) != at && q.name == queue.name) {
                return Err(tr!("There's a queue called {} already.", queue.name));
            }
            match at {
                Some(i) => c.queues[i] = queue,
                None => c.queues.push(queue),
            }
            Ok(())
        });
    });
    more.on_save_queue(move |i, name, max, limit| save((i, name, max, limit)));
    more.on_remove_queue(with(ui, state, |m, s, i: i32| {
        change(s, m, More::set_queue_error, |c| {
            if let Ok(i) = usize::try_from(i)
                && i < c.queues.len()
            {
                c.queues.remove(i);
            }
            Ok(())
        });
    }));

    let save = with(
        ui,
        state,
        |m,
         s,
         (host, conns, limit, proxy, headers): (
            SharedString,
            SharedString,
            SharedString,
            SharedString,
            SharedString,
        )| {
            change(s, m, More::set_site_error, |c| {
                let profile = profile(&host, &conns, &limit, &proxy, &headers)?;
                c.host_profiles.retain(|p| p.host != profile.host);
                if profile != (HostProfile { host: profile.host.clone(), ..HostProfile::default() }) {
                    c.host_profiles.push(profile);
                }
                Ok(())
            });
        },
    );
    more.on_save_site(move |a, b, c, d, e| save((a, b, c, d, e)));
    more.on_reset_site(with(ui, state, |m, s, host: SharedString| {
        change(s, m, More::set_site_error, |c| {
            c.host_profiles.retain(|p| p.host != host.as_str());
            Ok(())
        });
    }));
}

fn wire_rules(ui: &AppWindow, state: &Rc<RefCell<State>>) {
    let more = ui.global::<More<'_>>();
    more.on_rule_toggle(with(ui, state, |m, s, i: i32| {
        change(s, m, More::set_rule_error, |c| {
            if let Some(rule) = usize::try_from(i).ok().and_then(|i| c.rules.get_mut(i)) {
                rule.enabled = !rule.enabled;
            }
            Ok(())
        });
    }));
    let moved = with(ui, state, |m, s, (i, by): (i32, i32)| {
        change(s, m, More::set_rule_error, |c| {
            let from = usize::try_from(i).ok();
            let to = i.checked_add(by).and_then(|t| usize::try_from(t).ok());
            if let (Some(from), Some(to)) = (from, to)
                && from < c.rules.len()
                && to < c.rules.len()
            {
                c.rules.swap(from, to);
            }
            Ok(())
        });
    });
    more.on_rule_move(move |i, by| moved((i, by)));
    more.on_rule_remove(with(ui, state, |m, s, i: i32| {
        change(s, m, More::set_rule_error, |c| {
            if let Ok(i) = usize::try_from(i)
                && i < c.rules.len()
            {
                c.rules.remove(i);
            }
            Ok(())
        });
        m.set_rule_editing(-2);
    }));
    more.on_rule_edit(with(ui, state, |m, s, i: i32| {
        let old = usize::try_from(i).ok().and_then(|i| s.totals.settings.rules.get(i));
        s.rule_hooks = old.map_or_default(|r| r.then.hooks.clone());
        show_rule_hooks(m, &s.rule_hooks);
        m.set_rule_hook_error(SharedString::new());
        m.set_rule_error(SharedString::new());
        m.set_rule_editing(if old.is_some() { i } else { -1 });
    }));
    let add = with_result(
        ui,
        state,
        |m, s, (on, program, args, timeout): (i32, SharedString, SharedString, SharedString)| match hook(
            on, &program, &args, &timeout,
        ) {
            Ok(h) => {
                s.rule_hooks.push(h);
                show_rule_hooks(m, &s.rule_hooks);
                m.set_rule_hook_error(SharedString::new());
                true
            }
            Err(e) => {
                m.set_rule_hook_error(e.into());
                false
            }
        },
    );
    more.on_rule_add_hook(move |a, b, c, d| add((a, b, c, d)));
    more.on_rule_remove_hook(with(ui, state, |m, s, i: i32| {
        if let Some(i) = usize::try_from(i).ok().filter(|&i| i < s.rule_hooks.len()) {
            s.rule_hooks.remove(i);
            show_rule_hooks(m, &s.rule_hooks);
        }
    }));
    let save = with(ui, state, |m, s, (i, form): (i32, RuleForm)| {
        let hooks = s.rule_hooks.clone();
        let saved = change(s, m, More::set_rule_error, |c| {
            let at = usize::try_from(i).ok().filter(|&i| i < c.rules.len());
            let old = at.and_then(|i| c.rules.get(i));
            let rule = rule(&form, old, hooks)?;
            match at {
                Some(i) => c.rules[i] = rule,
                None => c.rules.push(rule),
            }
            Ok(())
        });
        if saved {
            m.set_rule_editing(-2);
        }
    });
    more.on_rule_save(move |i, form| save((i, form)));
}

#[expect(clippy::too_many_lines, reason = "one callback per setting, each short")]
fn wire_automation(ui: &AppWindow, state: &Rc<RefCell<State>>) {
    let more = ui.global::<More<'_>>();
    more.on_set_duplicates(with(ui, state, |m, s, i: i32| {
        change(s, m, More::set_safety_error, |c| {
            c.duplicates = match i {
                0 => DuplicateAction::Warn,
                2 => DuplicateAction::Rename,
                _ => DuplicateAction::Skip,
            };
            Ok(())
        });
    }));
    let safety = with(ui, state, |m, s, (mark, warn, scanner, command): (bool, bool, i32, SharedString)| {
        change(s, m, More::set_safety_error, |c| {
            let scanner = match scanner {
                0 => Scanner::None,
                1 => Scanner::Auto,
                _ => match split_args(&command) {
                    words if words.is_empty() => {
                        // The command field opens empty; nothing to check until one is entered.
                        if matches!(c.safety.scanner, Scanner::Command(_)) {
                            return Err(tr!("Enter the scanner's command, with {{path}} for the file."));
                        }
                        Scanner::Command(Vec::new())
                    }
                    words => Scanner::Command(words),
                },
            };
            c.safety = Safety { mark_origin: mark, scanner, warn_executables: warn };
            Ok(())
        });
    });
    more.on_set_safety(move |a, b, c, d| safety((a, b, c, d)));
    let add = with(
        ui,
        state,
        |m, s, (on, program, args, timeout): (i32, SharedString, SharedString, SharedString)| {
            change(s, m, More::set_hook_error, |c| {
                c.hooks.push(hook(on, &program, &args, &timeout)?);
                Ok(())
            });
        },
    );
    more.on_add_hook(move |a, b, c, d| add((a, b, c, d)));
    more.on_remove_hook(with(ui, state, |m, s, i: i32| {
        change(s, m, More::set_hook_error, |c| {
            if let Ok(i) = usize::try_from(i)
                && i < c.hooks.len()
            {
                c.hooks.remove(i);
            }
            Ok(())
        });
    }));
    let add =
        with(ui, state, |m, s, (time, daily, queue, wake): (SharedString, bool, SharedString, bool)| {
            change(s, m, More::set_schedule_error, |c| {
                let at = start_at(&time)?;
                let queue = Some(queue.to_string()).filter(|q| !q.is_empty());
                c.schedule.push(ScheduledStart { at, daily, queue, wake });
                Ok(())
            });
        });
    more.on_add_schedule(move |a, b, c, d| add((a, b, c, d)));
    more.on_remove_schedule(with(ui, state, |m, s, i: i32| {
        change(s, m, More::set_schedule_error, |c| {
            if let Ok(i) = usize::try_from(i)
                && i < c.schedule.len()
            {
                c.schedule.remove(i);
            }
            Ok(())
        });
    }));
    let rpc = with(ui, state, |m, s, (on, port, secret): (bool, SharedString, SharedString)| {
        change(s, m, More::set_rpc_error, |c| {
            let port = port
                .trim()
                .parse::<u16>()
                .ok()
                .filter(|&p| p > 0)
                .ok_or_else(|| tr!("The port is a number from 1 to 65535."))?;
            c.rpc = haul_ipc::RpcSettings { enabled: on, port, secret: secret.trim().to_owned() };
            Ok(())
        });
    });
    more.on_set_rpc(move |a, b, c| rpc((a, b, c)));
    let polite = with(ui, state, |m, s, (on, rise, max, when_active, idle): PoliteForm| {
        change(s, m, More::set_polite_error, |c| {
            let rise = match rise.trim() {
                "" => Polite::default().rise_ms,
                t => t
                    .parse::<u32>()
                    .ok()
                    .filter(|&r| (1..=5000).contains(&r))
                    .ok_or_else(|| tr!("Enter the latency rise in milliseconds, like 40."))?,
            };
            let max_per_host = match max.trim() {
                "" => None,
                t => Some(
                    t.parse::<u32>()
                        .ok()
                        .filter(|&n| n > 0)
                        .ok_or_else(|| tr!("Enter a number of connections, or leave it empty."))?,
                ),
            };
            let idle_after_s = match idle.trim() {
                "" => Polite::default().idle_after_s,
                t => t
                    .parse::<u32>()
                    .ok()
                    .filter(|&n| (5..=86_400).contains(&n))
                    .ok_or_else(|| tr!("Enter the seconds before you count as away, like 120."))?,
            };
            c.polite = Polite { enabled: on, rise_ms: rise, max_per_host, when_active, idle_after_s };
            Ok(())
        });
    });
    more.on_set_polite(move |a, b, c, d, e| polite((a, b, c, d, e)));
    more.on_set_pac(with(ui, state, |m, s, text: SharedString| {
        change(s, m, More::set_pac_error, |c| {
            c.pac = Some(text.trim().to_owned()).filter(|t| !t.is_empty());
            Ok(())
        });
    }));
}

fn wire_lan(ui: &AppWindow, state: &Rc<RefCell<State>>) {
    let more = ui.global::<More<'_>>();
    more.on_set_lan(with(ui, state, |m, s, on: bool| {
        s.lan_error = None;
        change(
            s,
            m,
            |_, _| {},
            |c| {
                c.lan_sharing = on;
                Ok(())
            },
        );
    }));
    more.on_set_lan_name(with(ui, state, |m, s, name: SharedString| {
        change(
            s,
            m,
            |_, _| {},
            |c| {
                name.trim().clone_into(&mut c.lan_name);
                Ok(())
            },
        );
    }));
    let start = with(ui, state, |_, s, ()| s.send(Command::LanStartPairing));
    more.on_lan_start_pairing(move || start(()));
    let stop = with(ui, state, |_, s, ()| s.send(Command::LanStopPairing));
    more.on_lan_stop_pairing(move || stop(()));
    let pair = with(ui, state, |m, s, (addr, code): (SharedString, SharedString)| {
        let code: String = code.chars().filter(|c| !c.is_whitespace() && *c != '-').collect();
        if code.len() == 6 && code.chars().all(|c| c.is_ascii_digit()) {
            s.lan_error = None;
            s.send(Command::LanPair { addr: addr.to_string(), code });
        } else {
            s.lan_error = Some(tr!("The pairing code is the six digits the other computer shows."));
        }
        render_lan(m, &s.totals, s.lan_error.as_deref());
    });
    more.on_lan_pair(move |a, b| pair((a, b)));
    more.on_lan_unpair(with(ui, state, |_, s, fingerprint: SharedString| {
        s.send(Command::LanUnpair(fingerprint.to_string()));
    }));
}

fn wire_import(ui: &AppWindow, state: &Rc<RefCell<State>>) {
    let more = ui.global::<More<'_>>();
    let (weak, st) = (ui.as_weak(), Rc::clone(state));
    more.on_import_folder(move || pick_import(&st, weak.clone(), true));
    more.on_import_toggle(with(ui, state, |m, s, i: i32| {
        if let (Some(preview), Ok(i)) = (s.import.as_mut(), usize::try_from(i)) {
            let on = preview.entries.get(i).is_some_and(|e| !e.include);
            preview.set_included(i, on);
        }
        render_import(m, s);
    }));
    more.on_import_all(with(ui, state, |m, s, on: bool| {
        if let Some(preview) = s.import.as_mut() {
            preview.set_all_included(on);
        }
        render_import(m, s);
    }));
    let (weak, st) = (ui.as_weak(), Rc::clone(state));
    more.on_import_apply(move |start| {
        let (Some(ui), Ok(mut s)) = (weak.upgrade(), st.try_borrow_mut()) else { return };
        let Some((preview, name)) = s.import.take().zip(s.import_source.take()) else { return };
        let requests = preview.requests(&haul_import::Apply { start, dir: None });
        let n = requests.len();
        for request in requests {
            s.send(Command::Add(AddRequest { via: Some(haul_ipc::Via::Import), ..request }));
        }
        let text = if start {
            trn!("Added {n} download from {}", "Added {n} downloads from {}", n, name)
        } else {
            trn!("Added {n} paused download from {}", "Added {n} paused downloads from {}", n, name)
        };
        ui.panel().set_import_status(text.into());
        render_import(&ui.global::<More<'_>>(), &s);
    });
    let cancel = with(ui, state, |m, s, ()| {
        s.import = None;
        s.import_source = None;
        render_import(m, s);
    });
    more.on_import_cancel(move || cancel(()));
}

/// Asks for an export file, or IDM's `DwnlData` folder, and previews what it lists.
pub(super) fn pick_import(state: &Rc<RefCell<State>>, ui: slint::Weak<AppWindow>, folder: bool) {
    let state = Rc::downgrade(state);
    let dialog = rfd::AsyncFileDialog::new();
    let picked = slint::spawn_local(async move {
        let path = if folder {
            dialog.set_title(tr!("Choose IDM's DwnlData folder")).pick_folder().await
        } else {
            dialog
                .set_title(tr!("Import downloads"))
                .add_filter(
                    tr!("Download lists"),
                    &[
                        "ef2", "txt", "json", "crawljob", "session", "aria2", "lst", "csv", "reg", "sqlite",
                        "db",
                    ],
                )
                .add_filter(tr!("All files"), &["*"])
                .pick_file()
                .await
        };
        let Some(path) = path else { return };
        let (Some(state), Some(ui)) = (state.upgrade(), ui.upgrade()) else { return };
        let Ok(mut s) = state.try_borrow_mut() else { return };
        open_preview(&mut s, &ui, path.path());
    });
    if let Err(e) = picked {
        tracing::warn!(error = %e, "could not open the file picker");
    }
}

/// Reads `path` into the preview list, or says why nothing can be imported.
pub(super) fn open_preview(s: &mut State, ui: &AppWindow, path: &std::path::Path) {
    match haul_import::preview(path) {
        Ok(mut preview) => {
            let snapshot = s.client.latest();
            preview.mark_existing(snapshot.tasks.iter().map(|t| t.url.as_str()));
            s.import_source = Some(source(preview.format));
            s.import = Some(preview);
            ui.panel().set_import_status(SharedString::new());
        }
        Err(e) => {
            s.import = None;
            ui.panel().set_import_status(
                match e {
                    haul_import::Error::Empty => tr!("Nothing imported: the file lists no downloads."),
                    haul_import::Error::Binary => tr!("Nothing imported: that isn't a download list."),
                    e => tr!("Nothing imported: {}", e),
                }
                .into(),
            );
        }
    }
    render_import(&ui.global::<More<'_>>(), s);
}

fn render_import(m: &More<'_>, s: &State) {
    m.set_import_open(s.import.is_some());
    let Some(preview) = &s.import else {
        m.set_import_rows(ModelRc::default());
        return;
    };
    let rows: Vec<ImportRow> = preview
        .entries
        .iter()
        .map(|e| ImportRow {
            name: e.request.name.clone().unwrap_or_else(|| link_name(&e.request.url)).into(),
            url: e.request.url.as_str().into(),
            include: e.include,
            existing: e.existing,
        })
        .collect();
    let n = rows.len();
    let existing = preview.entries.iter().filter(|e| e.existing).count();
    let mut parts = vec![
        trn!("{n} download in {}", "{n} downloads in {}", n, s.import_source.clone().unwrap_or_default()),
        trn!("{n} selected", "{n} selected", preview.included()),
    ];
    if existing > 0 {
        parts.push(trn!("{n} already in Haul", "{n} already in Haul", existing));
    }
    if preview.skipped > 0 {
        parts.push(trn!(
            "{n} entry without a link skipped",
            "{n} entries without a link skipped",
            preview.skipped
        ));
    }
    m.set_import_summary(parts.join(" · ").into());
    set_model(&m.get_import_rows(), rows, |r| m.set_import_rows(r));
}

fn link_name(url: &str) -> String {
    let path = url.split(['?', '#']).next().unwrap_or(url);
    path.rsplit('/').find(|p| !p.is_empty()).unwrap_or(url).to_owned()
}

/// Replaces a list model only when its rows changed, so a redraw doesn't reset scrolling.
fn set_model<T: Clone + PartialEq + 'static>(old: &ModelRc<T>, rows: Vec<T>, set: impl FnOnce(ModelRc<T>)) {
    if old.row_count() == rows.len() {
        if old.iter().ne(rows.iter().cloned()) {
            for (i, row) in rows.into_iter().enumerate() {
                if old.row_data(i).as_ref() != Some(&row) {
                    old.set_row_data(i, row);
                }
            }
        }
        return;
    }
    set(ModelRc::new(VecModel::from(rows)));
}

/// Fills the `More` global from the host's settings; fields the user types in are only
/// refreshed when the host's value changed since `seen` (always when `seen` is `None`).
pub(super) fn render(ui: &AppWindow, s: &State, seen: Option<&HostSettings>) {
    let m = ui.global::<More<'_>>();
    let t = &s.totals;
    let c = &t.settings;
    m.set_priority_mode(i32::from(c.priority_mode == PriorityMode::Weighted));
    let names: Vec<SharedString> = c.queues.iter().map(|q| q.name.as_str().into()).collect();
    set_model(&m.get_queue_names(), names, |r| m.set_queue_names(r));
    let queues: Vec<QueueRow> = c.queues.iter().map(queue_row).collect();
    set_model(&m.get_queues(), queues, |r| m.set_queues(r));
    set_model(&m.get_sites(), sites(t), |r| m.set_sites(r));
    let rules: Vec<RuleRow> = c.rules.iter().map(rule_row).collect();
    set_model(&m.get_rules(), rules, |r| m.set_rules(r));

    m.set_duplicates(match c.duplicates {
        DuplicateAction::Warn => 0,
        DuplicateAction::Skip => 1,
        DuplicateAction::Rename => 2,
    });
    m.set_mark_origin(c.safety.mark_origin);
    m.set_warn_executables(c.safety.warn_executables);
    m.set_scanner(match c.safety.scanner {
        Scanner::None => 0,
        Scanner::Auto => 1,
        Scanner::Command(_) => 2,
    });
    let changed = |f: fn(&HostSettings) -> String| seen.is_none_or(|old| f(old) != f(c));
    if changed(|c| scanner_text(&c.safety.scanner)) {
        m.set_scanner_command(scanner_text(&c.safety.scanner).into());
    }
    let hooks: Vec<SharedString> = c.hooks.iter().map(|h| hook_text(h).into()).collect();
    set_model(&m.get_hooks(), hooks, |r| m.set_hooks(r));

    let now = clock::now();
    let starts: Vec<SharedString> = c.schedule.iter().map(|st| schedule_text(st, &now).into()).collect();
    set_model(&m.get_schedule(), starts, |r| m.set_schedule(r));
    m.set_next_wake(
        t.next_wake.map_or_default(|at| tr!("wakes the computer {}", clock::describe(&now, at))).into(),
    );
    m.set_can_wake(!crate::system::sandboxed());

    m.set_rpc_on(c.rpc.enabled);
    if changed(|c| c.rpc.port.to_string()) {
        m.set_rpc_port(c.rpc.port.to_string().into());
    }
    if changed(|c| c.rpc.secret.clone()) {
        m.set_rpc_secret(c.rpc.secret.as_str().into());
    }
    m.set_polite_on(c.polite.enabled);
    if changed(|c| c.polite.rise_ms.to_string()) {
        m.set_polite_rise(c.polite.rise_ms.to_string().into());
    }
    if changed(|c| c.polite.max_per_host.map_or_default(|n| n.to_string())) {
        m.set_polite_max(c.polite.max_per_host.map_or_default(|n| n.to_string()).into());
    }
    m.set_polite_active(c.polite.when_active);
    if changed(|c| c.polite.idle_after_s.to_string()) {
        m.set_polite_idle(c.polite.idle_after_s.to_string().into());
    }
    m.set_polite_state(polite_state(t).into());
    if changed(|c| c.pac.clone().unwrap_or_default()) {
        m.set_pac(c.pac.clone().unwrap_or_default().into());
    }
    if changed(|c| c.lan_name.clone()) {
        m.set_lan_name(c.lan_name.as_str().into());
    }
    render_lan(&m, t, s.lan_error.as_deref());
    render_import(&m, s);
    render_unpack(&m, t);
}

fn render_unpack(m: &More<'_>, t: &Totals) {
    let u = &t.settings.unpack;
    m.set_unpack_mode(match u.mode {
        UnpackMode::Off => 0,
        UnpackMode::Ask => 1,
        UnpackMode::Auto => 2,
    });
    m.set_unpack_trash(u.trash_archive);
    m.set_unpack_nested(u.nested);
    m.set_baler_suggest(u.suggest_baler);
    m.set_baler_text(crate::main_window::baler_text(&t.baler).into());
    let missing = !t.baler.cli && !t.baler.installing;
    m.set_baler_action(if missing { tr!("Get Baler") } else { String::new() }.into());
    m.set_baler_error(
        t.baler.error.as_ref().map_or_default(|e| tr!("Baler: {}", crate::i18n::msg(e))).into(),
    );
}

/// Nearby computers; also redrawn each second while a pairing code counts down.
pub(super) fn render_lan(m: &More<'_>, t: &Totals, local_error: Option<&str>) {
    let lan = &t.lan;
    m.set_lan_on(t.settings.lan_sharing);
    let me = match (&lan.fingerprint, &lan.addr) {
        (Some(f), Some(a)) => tr!("This computer: {} · {}", f, a),
        (Some(f), None) => tr!("This computer: {}", f),
        _ => String::new(),
    };
    m.set_lan_me(me.into());
    m.set_lan_code(lan.pairing_code.clone().unwrap_or_default().into());
    m.set_lan_countdown(countdown(lan.pairing_expires.filter(|_| lan.pairing_code.is_some())).into());
    m.set_lan_served(
        if lan.served_bytes > 0 {
            tr!("{} shared with them", format::bytes(lan.served_bytes))
        } else {
            String::new()
        }
        .into(),
    );
    m.set_lan_error(local_error.map(str::to_owned).or_else(|| lan.error.clone()).unwrap_or_default().into());
    let peers: Vec<LanPeerRow> = lan
        .peers
        .iter()
        .map(|p| LanPeerRow {
            name: p.name.as_str().into(),
            short: p.short.as_str().into(),
            addr: p.addr.clone().unwrap_or_default().into(),
            fingerprint: p.fingerprint.as_str().into(),
            online: p.online,
        })
        .collect();
    set_model(&m.get_lan_peers(), peers, |r| m.set_lan_peers(r));
    let found: Vec<LanFoundRow> = lan
        .discovered
        .iter()
        .map(|f| LanFoundRow {
            name: f.name.as_str().into(),
            short: f.short.as_str().into(),
            addr: f.addrs.first().cloned().unwrap_or_default().into(),
            paired: f.paired,
        })
        .collect();
    set_model(&m.get_lan_found(), found, |r| m.set_lan_found(r));
}

/// "code expires in 1:43" while a pairing code is shown.
fn countdown(expires: Option<u64>) -> String {
    let Some(at) = expires else { return String::new() };
    let left = at.saturating_sub(clock::unix(&clock::now()));
    tr!("code expires in {}", format!("{}:{:02}", left / 60, left % 60))
}

/// Polite mode's form: on, latency rise, connections per site, back off while active, seconds
/// before away.
type PoliteForm = (bool, SharedString, SharedString, bool, SharedString);

fn polite_state(t: &Totals) -> String {
    let p = &t.polite;
    let watching = t.settings.polite.enabled && t.settings.polite.when_active;
    match (p.cap, p.latest_ms, p.baseline_ms) {
        (Some(cap), _, _) if p.user_active == Some(true) => {
            tr!("Backing off to {} while you're using the computer", format::rate(cap.0))
        }
        (None, Some(now), Some(quiet)) if watching && p.user_active.is_none() => format!(
            "{} · {}",
            tr!("Latency {} ms, {} ms when quiet", now, quiet),
            tr!("this desktop doesn't report keyboard and mouse use")
        ),
        (Some(cap), Some(now), Some(quiet)) => {
            tr!("Backing off to {} · latency {} ms, {} ms when quiet", format::rate(cap.0), now, quiet)
        }
        (Some(cap), _, _) => tr!("Backing off to {}", format::rate(cap.0)),
        (None, Some(now), Some(quiet)) if t.settings.polite.enabled => {
            tr!("Latency {} ms, {} ms when quiet", now, quiet)
        }
        _ => String::new(),
    }
}

fn queue(name: &str, max: i32, limit: &str) -> Result<QueueConfig, String> {
    let name = name.trim();
    if name.is_empty() {
        return Err(tr!("Give the queue a name."));
    }
    let limit = speed::parse_mb(limit).map_err(|_| tr!("Enter a speed in MB/s, like 2 or 0.5."))?;
    Ok(QueueConfig { name: name.to_owned(), max_active: u32::try_from(max).unwrap_or(1).max(1), limit })
}

fn queue_row(q: &QueueConfig) -> QueueRow {
    let at_once = trn!("up to {n} at once", "up to {n} at once", q.max_active);
    let detail = match q.limit {
        Some(limit) => format!("{at_once} · {}", tr!("max {}", format::rate(limit.0))),
        None => at_once,
    };
    QueueRow {
        name: q.name.as_str().into(),
        max_active: i32::try_from(q.max_active).unwrap_or(i32::MAX),
        limit: q.limit.map_or_default(speed::mb_text).into(),
        detail: detail.into(),
    }
}

/// Learned hosts first (as the host orders them), then profiles for hosts not seen yet.
fn sites(t: &Totals) -> Vec<SiteRow> {
    let mut out: Vec<SiteRow> = t
        .hosts
        .iter()
        .map(|h| {
            let profile = h
                .profile
                .clone()
                .or_else(|| t.settings.host_profiles.iter().find(|p| p.host == h.host).cloned());
            let mut learned = Vec::new();
            learned.extend(
                h.best_connections.map(|n| trn!("best with {n} connection", "best with {n} connections", n)),
            );
            learned.extend(h.server_cap.map(|n| trn!("the server allows {n}", "the server allows {n}", n)));
            learned.extend(h.best_rate.map(|r| tr!("fastest {}", format::rate(r.0))));
            if h.downloads > 0 {
                learned.push(trn!("{n} download", "{n} downloads", h.downloads));
            }
            site_row(&h.host, learned.join(" · "), profile.as_ref())
        })
        .collect();
    for p in &t.settings.host_profiles {
        if !out.iter().any(|r| r.host == p.host.as_str()) {
            out.push(site_row(&p.host, tr!("nothing learned yet"), Some(p)));
        }
    }
    out
}

fn site_row(host: &str, learned: String, p: Option<&HostProfile>) -> SiteRow {
    let mut yours = Vec::new();
    if let Some(p) = p {
        yours.extend(p.max_connections.map(|n| trn!("at most {n} connection", "at most {n} connections", n)));
        yours.extend(p.speed_limit.map(|r| tr!("max {}", format::rate(r.0))));
        yours.extend(p.proxy.as_ref().map(|x| tr!("proxy: {}", super::describe(x))));
        if !p.headers.is_empty() {
            yours.push(trn!("{n} header", "{n} headers", p.headers.len()));
        }
    }
    SiteRow {
        host: host.into(),
        learned: learned.into(),
        overrides: if yours.is_empty() { String::new() } else { tr!("Yours: {}", yours.join(" · ")) }.into(),
        max_conn: p.and_then(|p| p.max_connections).map_or_default(|n| n.to_string()).into(),
        limit: p.and_then(|p| p.speed_limit).map_or_default(speed::mb_text).into(),
        proxy: p.and_then(|p| p.proxy.as_ref()).map_or_default(super::describe).into(),
        headers: p
            .map_or_default(|p| {
                p.headers.iter().map(|(k, v)| format!("{k}: {v}")).collect::<Vec<_>>().join("\n")
            })
            .into(),
        has_profile: p.is_some(),
    }
}

fn profile(host: &str, conns: &str, limit: &str, proxy: &str, headers: &str) -> Result<HostProfile, String> {
    let entry = host_proxy(host, if proxy.trim().is_empty() { "direct" } else { proxy })?;
    let max_connections = match conns.trim() {
        "" => None,
        t => Some(
            t.parse::<u32>()
                .ok()
                .filter(|n| (1..=64).contains(n))
                .ok_or_else(|| tr!("Connections is a number from 1 to 64."))?,
        ),
    };
    let speed_limit = speed::parse_mb(limit).map_err(|_| tr!("Enter a speed in MB/s, like 2 or 0.5."))?;
    let headers = headers
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(|l| match l.split_once(':') {
            Some((k, v)) if !k.trim().is_empty() && !k.contains(' ') => {
                Ok((k.trim().to_owned(), v.trim().to_owned()))
            }
            _ => Err(tr!("Write headers as Name: value, one per line.")),
        })
        .collect::<Result<Vec<_>, _>>()?;
    Ok(HostProfile {
        host: entry.host,
        max_connections,
        speed_limit,
        headers,
        proxy: (!proxy.trim().is_empty()).then_some(entry.proxy),
    })
}

fn list(text: &str) -> Vec<String> {
    text.split(',').map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned).collect()
}

fn text(value: &str) -> Option<String> {
    Some(value.trim().to_owned()).filter(|v| !v.is_empty())
}

#[expect(clippy::cast_possible_truncation, clippy::cast_sign_loss, reason = "checked positive and finite")]
fn size(text: &str) -> Result<Option<u64>, String> {
    match text.trim().replace(',', ".").as_str() {
        "" => Ok(None),
        t => t
            .parse::<f64>()
            .ok()
            .filter(|v| v.is_finite() && *v >= 0.0)
            .map(|mb| Some((mb * MB).round() as u64))
            .ok_or_else(|| tr!("Sizes are in megabytes, like 100 or 1.5.")),
    }
}

#[expect(clippy::cast_precision_loss, reason = "display only")]
fn size_text(bytes: Option<u64>) -> String {
    bytes.map_or_default(|b| {
        let mb = b as f64 / MB;
        format::fixed(mb, usize::from(mb.fract() != 0.0))
    })
}

/// The rule as the form has it, running `hooks` afterwards; `old` is the rule it replaces.
fn rule(f: &RuleForm, old: Option<&Rule>, hooks: Vec<Hook>) -> Result<Rule, String> {
    let name = text(&f.name).ok_or_else(|| tr!("Give the rule a name."))?;
    let url = text(&f.url);
    if let Some(re) = &url {
        haul_rules_check(re)?;
    }
    let connections = match f.connections.trim() {
        "" => None,
        t => Some(
            t.parse::<u32>()
                .ok()
                .filter(|n| (1..=64).contains(n))
                .ok_or_else(|| tr!("Connections is a number from 1 to 64."))?,
        ),
    };
    let when = Match {
        hosts: list(&f.hosts),
        url,
        name: text(&f.file_name),
        extensions: list(&f.extensions)
            .into_iter()
            .map(|e| e.trim_start_matches('.').to_ascii_lowercase())
            .collect(),
        types: list(&f.types),
        min_size: size(&f.min_size)?,
        max_size: size(&f.max_size)?,
        referrer: text(&f.referrer),
    };
    let then = Actions {
        category: text(&f.category),
        folder: text(&f.folder).map(PathBuf::from),
        queue: text(&f.queue),
        priority: (f.priority >= 0).then(|| crate::main_window::priority_of(f.priority)),
        speed_limit: speed::parse_mb(&f.limit).map_err(|_| tr!("Enter a speed in MB/s, like 2 or 0.5."))?,
        connections,
        start_paused: (f.paused >= 0).then_some(f.paused == 1),
        unpack: (f.unpack >= 0).then_some(f.unpack == 1),
        zynk: crate::main_window::parse_zynk_action(f.zynk_mode, &f.zynk_target)?,
        hooks,
    };
    Ok(Rule { name, enabled: old.is_none_or(|r| r.enabled), when, then })
}

fn haul_rules_check(re: &str) -> Result<(), String> {
    haul_rules::check_regex(re).map_err(|e| tr!("The link pattern isn't a valid regular expression: {}", e))
}

fn rule_row(r: &Rule) -> RuleRow {
    let w = &r.when;
    let mut when = Vec::new();
    if !w.hosts.is_empty() {
        when.push(tr!("from {}", w.hosts.join(", ")));
    }
    if !w.types.is_empty() {
        when.push(w.types.join(", "));
    }
    if !w.extensions.is_empty() {
        when.push(w.extensions.iter().map(|e| format!(".{e}")).collect::<Vec<_>>().join(" "));
    }
    if let Some(min) = w.min_size {
        when.push(format!("≥ {}", format::bytes(min)));
    }
    if let Some(max) = w.max_size {
        when.push(format!("≤ {}", format::bytes(max)));
    }
    if let Some(name) = &w.name {
        when.push(name.clone());
    }
    if let Some(url) = &w.url {
        when.push(tr!("link ~ {}", url));
    }
    if let Some(referrer) = &w.referrer {
        when.push(tr!("found on {}", referrer));
    }
    let t = &r.then;
    let mut then = Vec::new();
    if let Some(folder) = &t.folder {
        then.push(tr!("to {}", folder.display()));
    }
    if let Some(category) = &t.category {
        then.push(tr!("subfolder {}", category));
    }
    if let Some(queue) = &t.queue {
        then.push(tr!("queue {}", queue));
    }
    if let Some(p) = t.priority {
        then.push(match p {
            haul_ipc::Priority::High => tr!("high priority"),
            haul_ipc::Priority::Normal => tr!("normal priority"),
            haul_ipc::Priority::Low => tr!("low priority"),
        });
    }
    if let Some(limit) = t.speed_limit {
        then.push(tr!("max {}", format::rate(limit.0)));
    }
    if let Some(n) = t.connections {
        then.push(trn!("{n} connection", "{n} connections", n));
    }
    match t.start_paused {
        Some(true) => then.push(tr!("added paused")),
        Some(false) => then.push(tr!("starts right away")),
        None => {}
    }
    match t.unpack {
        Some(true) => then.push(tr!("unpacks with Baler")),
        Some(false) => then.push(tr!("never unpacks on its own")),
        None => {}
    }
    match &t.zynk {
        Some(haul_ipc::ZynkAction::SendPrompt) => then.push(tr!("sends with Zynk")),
        Some(haul_ipc::ZynkAction::SharePrompt) => then.push(tr!("shares link with Zynk")),
        Some(haul_ipc::ZynkAction::SendTo(target)) => then.push(tr!("sends to {} via Zynk", target)),
        Some(haul_ipc::ZynkAction::CreateWebLink) => then.push(tr!("creates Zynk web link")),
        None => {}
    }
    if !t.hooks.is_empty() {
        let n = t.hooks.len();
        then.push(trn!("runs {n} program", "runs {n} programs", n));
    }
    let when = if when.is_empty() { tr!("Every download") } else { when.join(" · ") };
    let summary = if then.is_empty() { when } else { format!("{when} → {}", then.join(" · ")) };
    let (zynk_mode, zynk_target) = zynk_form_fields(t.zynk.as_ref());
    RuleRow {
        name: r.name.as_str().into(),
        enabled: r.enabled,
        summary: summary.into(),
        form: RuleForm {
            name: r.name.as_str().into(),
            hosts: w.hosts.join(", ").into(),
            url: w.url.clone().unwrap_or_default().into(),
            file_name: w.name.clone().unwrap_or_default().into(),
            extensions: w.extensions.join(", ").into(),
            types: w.types.join(", ").into(),
            min_size: size_text(w.min_size).into(),
            max_size: size_text(w.max_size).into(),
            referrer: w.referrer.clone().unwrap_or_default().into(),
            category: t.category.clone().unwrap_or_default().into(),
            folder: t.folder.as_ref().map_or_default(|f| f.display().to_string()).into(),
            queue: t.queue.clone().unwrap_or_default().into(),
            limit: t.speed_limit.map_or_default(speed::mb_text).into(),
            connections: t.connections.map_or_default(|n| n.to_string()).into(),
            priority: t.priority.map_or(-1, crate::main_window::priority_index),
            paused: t.start_paused.map_or(-1, i32::from),
            unpack: t.unpack.map_or(-1, i32::from),
            zynk_mode,
            zynk_target,
        },
    }
}

fn zynk_form_fields(action: Option<&haul_ipc::ZynkAction>) -> (i32, SharedString) {
    match action {
        None => (-1, SharedString::new()),
        Some(haul_ipc::ZynkAction::SendPrompt) => (1, SharedString::new()),
        Some(haul_ipc::ZynkAction::SharePrompt) => (2, SharedString::new()),
        Some(haul_ipc::ZynkAction::SendTo(target)) => (3, target.as_str().into()),
        Some(haul_ipc::ZynkAction::CreateWebLink) => (4, SharedString::new()),
    }
}

/// Words of a command line; double or single quotes keep spaces in one word.
fn split_args(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut word = String::new();
    let (mut quote, mut any) = (None, false);
    for c in text.chars() {
        match (quote, c) {
            (Some(q), c) if c == q => quote = None,
            (None, '"' | '\'') => {
                quote = Some(c);
                any = true;
            }
            (None, c) if c.is_whitespace() => {
                if any || !word.is_empty() {
                    out.push(std::mem::take(&mut word));
                }
                any = false;
            }
            (_, c) => word.push(c),
        }
    }
    if any || !word.is_empty() {
        out.push(word);
    }
    out
}

fn join_args(words: &[String]) -> String {
    words
        .iter()
        .map(|w| if w.is_empty() || w.contains(char::is_whitespace) { format!("\"{w}\"") } else { w.clone() })
        .collect::<Vec<_>>()
        .join(" ")
}

fn scanner_text(s: &Scanner) -> String {
    match s {
        Scanner::Command(words) => join_args(words),
        _ => String::new(),
    }
}

fn hook(on: i32, program: &str, args: &str, timeout: &str) -> Result<Hook, String> {
    let program = text(program).ok_or_else(|| tr!("Enter the program to run."))?;
    let timeout_secs = match timeout.trim() {
        "" => Hook::default().timeout_secs,
        t => t
            .parse::<u32>()
            .ok()
            .filter(|&n| n > 0)
            .ok_or_else(|| tr!("The timeout is a number of seconds, like 60."))?,
    };
    let on = match on {
        1 => HookEvent::Failed,
        2 => HookEvent::Finished,
        _ => HookEvent::Done,
    };
    Ok(Hook { on, program, args: split_args(args), timeout_secs })
}

fn hook_text(h: &Hook) -> String {
    let when = match h.on {
        HookEvent::Done => tr!("When finished"),
        HookEvent::Failed => tr!("When failed"),
        HookEvent::Finished => tr!("Either way"),
    };
    let command =
        std::iter::once(h.program.clone()).chain(std::iter::once(join_args(&h.args))).collect::<Vec<_>>();
    format!("{when}: {} · {}", command.join(" ").trim(), tr!("stopped after {} s", h.timeout_secs))
}

/// The next time the clock shows `HH:MM`, as Unix seconds.
fn start_at(time: &str) -> Result<u64, String> {
    let bad = || tr!("Enter the time as hours and minutes, like 01:30.");
    let (h, m) = time.trim().split_once([':', '.']).ok_or_else(bad)?;
    let (h, m) = (h.trim().parse::<u32>().map_err(|_| bad())?, m.trim().parse::<u32>().map_err(|_| bad())?);
    if h > 23 || m > 59 {
        return Err(bad());
    }
    clock::next(&clock::now(), h, m).ok_or_else(bad)
}

fn schedule_text<Tz: chrono::TimeZone>(s: &ScheduledStart, now: &chrono::DateTime<Tz>) -> String
where
    Tz::Offset: std::fmt::Display,
{
    let when = if s.daily {
        tr!("Every day at {}", clock::clock(now, s.at))
    } else {
        tr!("Once, {}", clock::describe(now, s.at))
    };
    let mut parts = vec![when];
    parts.push(s.queue.as_ref().map_or_else(|| tr!("everything paused"), |q| tr!("queue {}", q)));
    if s.wake && !crate::system::sandboxed() {
        parts.push(tr!("wakes the computer"));
    }
    parts.join(" · ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_lines() {
        assert_eq!(split_args(r#"a "b c" '' d"#), ["a", "b c", "", "d"]);
        assert_eq!(join_args(&split_args(r#"x "y z""#)), r#"x "y z""#);
        assert_eq!(split_args("  "), Vec::<String>::new());
    }

    #[test]
    fn rules_round_trip_through_the_form() {
        let form = RuleForm {
            name: "Videos".into(),
            hosts: "*.example.com, b.org".into(),
            extensions: ".MP4, mkv".into(),
            min_size: "100".into(),
            queue: "Night".into(),
            limit: "2.5".into(),
            priority: 2,
            paused: 1,
            unpack: 1,
            ..RuleForm::default()
        };
        let rule = rule(&form, None, Vec::new()).unwrap();
        assert_eq!(rule.when.extensions, ["mp4", "mkv"]);
        assert_eq!(rule.when.min_size, Some(100_000_000));
        assert_eq!(rule.then.start_paused, Some(true));
        assert_eq!(rule.then.unpack, Some(true));
        assert!(rule.enabled);
        let row = rule_row(&rule);
        assert_eq!(row.form.min_size, "100");
        assert_eq!(super::rule(&row.form, Some(&rule), Vec::new()).unwrap(), rule);
        assert!(super::rule(&RuleForm { url: "(".into(), ..form.clone() }, None, Vec::new()).is_err());
        assert!(super::rule(&RuleForm { name: " ".into(), ..form.clone() }, None, Vec::new()).is_err());

        // A rule's programs are the ones edited with it, in place of what it had.
        let run = hook(2, "notify-send", r#""Got it" {name}"#, "").unwrap();
        assert_eq!((run.on, run.timeout_secs), (HookEvent::Finished, 60));
        assert_eq!(run.args, ["Got it", "{name}"]);
        let with_hooks = super::rule(&form, Some(&rule), vec![run.clone()]).unwrap();
        assert_eq!(with_hooks.then.hooks, [run]);
        assert!(rule_row(&with_hooks).summary.contains("runs 1 program"));
        assert_eq!(super::rule(&form, Some(&with_hooks), Vec::new()).unwrap().then.hooks, []);
        assert!(hook(0, " ", "", "").is_err() && hook(0, "x", "", "0").is_err());
    }

    #[test]
    fn site_profiles() {
        let p = profile("https://Files.Example.com/x", "8", "", "", "X-Token: abc").unwrap();
        assert_eq!(p.host, "files.example.com");
        assert_eq!(p.max_connections, Some(8));
        assert_eq!(p.headers, [("X-Token".to_owned(), "abc".to_owned())]);
        assert_eq!(p.proxy, None);
        assert!(profile("a.org", "0", "", "", "").is_err());
        assert!(profile("a.org", "", "", "", "no colon").is_err());
    }

    #[test]
    fn times_and_queues() {
        assert!(start_at("01:30").is_ok() && start_at("7.05").is_ok());
        assert!(start_at("25:00").is_err() && start_at("noon").is_err());
        assert!(queue(" ", 1, "").is_err());
        assert_eq!(queue("Night", 0, "1").unwrap().max_active, 1);
    }
}
