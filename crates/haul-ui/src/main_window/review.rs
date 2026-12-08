//! Review only the links the user supplied. File checks run off the UI thread.
use std::{
    cell::RefCell,
    collections::{BTreeMap, HashMap, HashSet},
    ffi::OsStr,
    path::{Path, PathBuf},
    rc::Rc,
    sync::mpsc::{self, Receiver, TryRecvError},
};

use haul_ipc::{AddRequest, Command, ReviewLink, Snapshot, State, TaskView, Via};
use haul_types::TaskId;
use haul_ui_markup::main::{AppWindow, ReviewRow, ReviewUi, SettingsUi};
use slint::{ComponentHandle, ModelRc, SharedString, VecModel};

use super::{Controller, Toast, count, format, library, link_name, sync, tr, trn};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Status {
    New,
    Saved,
    Queued,
    Retry,
    NameTaken,
    Unchecked,
}

impl Status {
    fn selectable(self) -> bool {
        matches!(self, Self::New | Self::Retry)
    }

    fn label(self) -> String {
        match self {
            Self::New => String::new(),
            Self::Saved => tr!("Already saved"),
            Self::Queued => tr!("Already in queue"),
            Self::Retry => tr!("Retry in original folder"),
            Self::NameTaken => tr!("Name exists in folder"),
            Self::Unchecked => tr!("Couldn’t check file"),
        }
    }
}

struct Item {
    link: ReviewLink,
    name: String,
    source: String,
    ext: String,
    check: FileCheck,
    status: Status,
    wanted: Option<bool>,
    refresh: Option<TaskId>,
}

impl Item {
    fn checked(&self) -> bool {
        self.status.selectable() && self.wanted.unwrap_or(self.status == Status::New)
    }
}

#[derive(Clone, Default)]
struct FileCheck {
    saved_paths: Vec<(PathBuf, bool)>,
    queued: bool,
    failed: bool,
    filename: Option<String>,
}

impl FileCheck {
    fn status(&self, folder: Option<&Path>) -> Status {
        let mut uncertain = false;
        for (path, allow_folder) in &self.saved_paths {
            match haul_platform::paths::saved_output_exists(path, *allow_folder) {
                Ok(true) => return Status::Saved,
                Ok(false) => {}
                Err(_) => uncertain = true,
            }
        }
        if self.queued {
            return Status::Queued;
        }
        if uncertain {
            return Status::Unchecked;
        }
        if self.failed {
            return Status::Retry;
        }
        if let (Some(dir), Some(name)) = (folder, &self.filename) {
            match dir.join(name).try_exists() {
                Ok(true) => return Status::NameTaken,
                Err(_) => return Status::Unchecked,
                Ok(false) => {}
            }
        }
        Status::New
    }
}

pub(super) struct Review {
    items: Vec<Item>,
    // Index 0 includes every file type. An empty extension after it means an untyped file.
    types: Vec<String>,
    scope: usize,
    folder: Option<PathBuf>,
    default_folder: Option<PathBuf>,
    checks: Option<Receiver<Vec<Status>>>,
    rows: Rc<VecModel<ReviewRow>>,
    from_form: bool,
}

fn key(url: &str) -> String {
    haul_rules::dedupe_key(haul_zynk::resolve_share_url(url).as_deref().unwrap_or(url))
}

impl Review {
    fn new(links: Vec<ReviewLink>, snapshot: &Snapshot, from_form: bool) -> Self {
        let mut history: HashMap<String, Vec<&TaskView>> = HashMap::new();
        for task in &snapshot.tasks {
            history.entry(key(&task.url)).or_default().push(task);
        }
        let failed = snapshot.tasks.iter().any(|t| matches!(t.state, State::Failed(_)));
        let mut seen = HashSet::new();
        let mut items = Vec::new();
        for mut link in links {
            let id = key(&link.request.url);
            let torrent_file = link.request.torrent.is_some();
            if !torrent_file && !seen.insert(id.clone()) {
                continue;
            }
            let matches =
                if torrent_file { &[][..] } else { history.get(&id).map_or(&[][..], Vec::as_slice) };
            let refresh = (failed && matches.is_empty() && link.request.via == Some(Via::Browser))
                .then(|| haul_ipc::stale_browser_task(&link.request, link.size, &snapshot.tasks))
                .flatten();
            let url = url::Url::parse(&link.request.url).ok();
            let mut source = url
                .as_ref()
                .and_then(|u| u.host_str().map(|host| format!("{host}{}", u.path())))
                .unwrap_or_default();
            let name = link
                .request
                .name
                .clone()
                .or_else(|| matches.iter().rev().find_map(|t| t.name.clone()))
                .unwrap_or_else(|| {
                    let tail = link_name(&link.request.url);
                    if tail == link.request.url && !source.is_empty() { source.clone() } else { tail }
                });
            if torrent_file || url.as_ref().is_some_and(|u| u.scheme() == "magnet") {
                source = tr!("Torrent");
            } else if !source.is_empty()
                && name == link_name(&link.request.url)
                && let Some(cut) = source.rfind('/')
            {
                source.truncate(cut);
            }
            let ext = library::ext_of(&name);
            let ext =
                if ext.chars().all(|c| c.is_ascii_alphanumeric() || c == '.') { ext } else { String::new() };
            let mut check = FileCheck {
                filename: (!torrent_file
                    && Path::new(&name).file_name() == Some(OsStr::new(&name))
                    && !name.contains(['/', '\\']))
                .then(|| name.clone()),
                failed: refresh.is_some(),
                ..FileCheck::default()
            };
            for t in matches {
                link.size = link.size.or(t.size);
                match &t.state {
                    State::Done => {
                        if let Some(path) = &t.path {
                            check.saved_paths.push((path.clone(), t.kind == haul_ipc::Kind::Torrent));
                        }
                    }
                    State::Failed(_) => check.failed = true,
                    _ => check.queued = true,
                }
            }
            items.push(Item { link, name, source, ext, check, status: Status::New, wanted: None, refresh });
        }
        let mut types = items.iter().map(|i| i.ext.clone()).collect::<Vec<_>>();
        types.sort_unstable();
        types.dedup();
        types.insert(0, String::new());
        let settings = &snapshot.totals.settings;
        let default_folder = if !settings.rules.is_empty() || settings.categorise {
            None
        } else if settings.download_dir.as_os_str().is_empty() {
            haul_platform::paths::Paths::resolve().ok().map(|p| p.downloads)
        } else {
            Some(settings.download_dir.clone())
        };
        Self {
            items,
            types,
            scope: 0,
            folder: None,
            default_folder,
            checks: None,
            rows: Rc::default(),
            from_form,
        }
    }

    fn begin_checks(&mut self) {
        let folder = self.folder.clone().or_else(|| self.default_folder.clone());
        let checks: Vec<_> = self.items.iter().map(|i| i.check.clone()).collect();
        let (tx, rx) = mpsc::channel();
        self.checks = Some(rx);
        let _ = std::thread::Builder::new().name("haul-review".into()).spawn(move || {
            let statuses = checks.iter().map(|check| check.status(folder.as_deref())).collect();
            let _ = tx.send(statuses);
        });
    }

    fn poll(&mut self) -> bool {
        let Some(checks) = &self.checks else { return false };
        match checks.try_recv() {
            Err(TryRecvError::Empty) => return false,
            Err(TryRecvError::Disconnected) => {
                for item in &mut self.items {
                    item.status = Status::Unchecked;
                }
            }
            Ok(statuses) => {
                for (item, status) in self.items.iter_mut().zip(statuses) {
                    item.status = status;
                }
            }
        }
        self.checks = None;
        true
    }

    fn in_scope(&self, item: &Item) -> bool {
        self.scope == 0 || self.types[self.scope] == item.ext
    }

    fn attach(&self, ui: &AppWindow) {
        let view = ui.global::<ReviewUi>();
        let mut counts = BTreeMap::new();
        for item in &self.items {
            *counts.entry(&item.ext).or_insert(0usize) += 1;
        }
        let mut types = vec![SharedString::from(tr!("All files ({})", self.items.len()))];
        for ext in self.types.iter().skip(1) {
            let name = if ext.is_empty() { tr!("Other") } else { ext.clone() };
            types.push(format!("{name} ({})", counts[ext]).into());
        }
        view.set_types(ModelRc::from(types.as_slice()));
        view.set_rows(ModelRc::from(self.rows.clone()));
        self.render(ui);
        view.set_open(true);
    }

    fn render(&self, ui: &AppWindow) {
        let view = ui.global::<ReviewUi>();
        let ready = self.checks.is_none();
        let mut rows = Vec::new();
        let (mut selected, mut selectable, mut saved, mut queued) = (0usize, 0, 0, 0);
        let (mut known, mut unknown, mut bytes) = (0usize, 0usize, 0u64);
        for (index, item) in self.items.iter().enumerate().filter(|(_, i)| self.in_scope(i)) {
            let checked = ready && item.checked();
            if checked {
                selected += 1;
                if let Some(size) = item.link.size {
                    bytes = bytes.saturating_add(size);
                    known += 1;
                } else {
                    unknown += 1;
                }
            }
            saved += usize::from(item.status == Status::Saved);
            queued += usize::from(item.status == Status::Queued);
            selectable += usize::from(item.status.selectable());
            rows.push(ReviewRow {
                index: count(index),
                name: item.name.as_str().into(),
                source: item.source.as_str().into(),
                kind: library::kind_of_name(&item.name, item.link.request.url.starts_with("magnet:")),
                size: item.link.size.map_or_else(|| tr!("Unknown size"), format::bytes).into(),
                status: if ready { item.status.label().into() } else { SharedString::new() },
                available: ready && item.status.selectable(),
                checked,
            });
        }
        let mut summary = vec![trn!("{n} file", "{n} files", rows.len())];
        if saved > 0 {
            summary.push(tr!("{} already saved", saved));
        }
        if queued > 0 {
            summary.push(tr!("{} already in queue", queued));
        }
        summary.push(tr!("{} selected", selected));
        let total = match (known, unknown) {
            (0, 0) => String::new(),
            (_, 0) => tr!("{} total", format::bytes(bytes)),
            (0, _) => trn!("Size unknown for {n} file", "Size unknown for {n} files", unknown),
            (_, n) => format!(
                "{} · {}",
                tr!("{} known", format::bytes(bytes)),
                trn!("{n} size unknown", "{n} sizes unknown", n)
            ),
        };
        sync(&self.rows, rows);
        view.set_scope(count(self.scope));
        view.set_summary(if ready { summary.join(" · ") } else { tr!("Checking saved files…") }.into());
        view.set_total(total.into());
        view.set_folder(
            self.folder
                .as_ref()
                .or(self.default_folder.as_ref())
                .map_or_else(|| tr!("Use download settings"), |p| p.display().to_string())
                .into(),
        );
        view.set_can_select(ready && selectable > 0);
        view.set_all_checked(ready && selected > 0 && selected == selectable);
        view.set_can_submit(ready && selected > 0);
        view.set_submit_label(
            if selected == 0 {
                tr!("Download")
            } else {
                trn!("Download {n} file", "Download {n} files", selected)
            }
            .into(),
        );
    }

    fn commands(self, tasks: &[TaskView]) -> Vec<Command> {
        if self.checks.is_some() {
            return Vec::new();
        }
        let mut commands = Vec::new();
        let mut adds = Vec::new();
        for item in self.items {
            if (self.scope != 0 && item.ext != self.types[self.scope]) || !item.checked() {
                continue;
            }
            let mut req = item.link.request;
            if let Some(id) = item.refresh
                && let Some(task) = tasks.iter().find(|t| t.id == id)
            {
                if matches!(task.state, State::Failed(_)) {
                    commands.push(Command::RefreshLink { id, url: req.url, headers: req.headers });
                }
            } else {
                if item.status != Status::Retry && self.folder.is_some() {
                    req.dir.clone_from(&self.folder);
                }
                adds.push(req);
            }
        }
        if !adds.is_empty() {
            commands.push(Command::AddReviewed(adds));
        }
        commands
    }
}

pub(super) fn direct(request: AddRequest) -> ReviewLink {
    ReviewLink { request, size: None }
}

impl Controller {
    pub(super) fn review_links(&mut self, ui: &AppWindow, links: Vec<ReviewLink>, from_form: bool) {
        if links.is_empty() {
            return;
        }
        if self.review.is_some() || (!from_form && (ui.get_adding() || ui.global::<SettingsUi>().get_open()))
        {
            if let Err(reason) = self.client.offer_review(links) {
                self.toasts.push(Toast::note(reason.to_owned()));
            }
            return;
        }
        let mut review = self.client.peek(|snapshot| Review::new(links, snapshot, from_form));
        review.begin_checks();
        review.attach(ui);
        self.review = Some(review);
    }

    pub(super) fn poll_reviews(&mut self, ui: &AppWindow) {
        if let Some(review) = &mut self.review {
            if review.poll() {
                review.render(ui);
            }
        } else if self.client.has_snapshot()
            && !ui.get_adding()
            && !ui.global::<SettingsUi>().get_open()
            && let Some(links) = self.client.take_review()
        {
            self.pull(ui);
            self.review_links(ui, links, false);
            let _ = crate::look::show_main(ui);
        }
    }
}

pub(super) fn wire(ui: &AppWindow, state: &Rc<RefCell<Controller>>) {
    let view = ui.global::<ReviewUi>();
    let edit = |f: fn(&mut Review, usize)| {
        let (weak, state) = (ui.as_weak(), Rc::clone(state));
        move |index: i32| {
            let (Some(ui), Ok(index), Ok(mut s)) =
                (weak.upgrade(), usize::try_from(index), state.try_borrow_mut())
            else {
                return;
            };
            if let Some(r) = &mut s.review {
                f(r, index);
                r.render(&ui);
            }
        }
    };
    view.on_toggle(edit(|r, index| {
        if r.checks.is_none()
            && let Some(item) = r.items.get_mut(index)
            && item.status.selectable()
        {
            item.wanted = Some(!item.checked());
        }
    }));
    view.on_filter(edit(|r, index| {
        if index < r.types.len() {
            r.scope = index;
        }
    }));
    let all = edit(|r, _| {
        let select = r.items.iter().filter(|i| r.in_scope(i)).any(|i| i.status.selectable() && !i.checked());
        for item in &mut r.items {
            if item.status.selectable() && (r.scope == 0 || r.types[r.scope] == item.ext) {
                item.wanted = Some(select);
            }
        }
    });
    view.on_select_all(move || all(0));

    let (weak, state_for_folder) = (ui.as_weak(), Rc::downgrade(state));
    view.on_choose_folder(move || {
        let Some(state) = state_for_folder.upgrade() else { return };
        let Ok(s) = state.try_borrow() else { return };
        let Some(r) = &s.review else { return };
        let identity = Rc::downgrade(&r.rows);
        let mut dialog = rfd::AsyncFileDialog::new().set_title(tr!("Download folder"));
        if let Some(folder) = r.folder.as_ref().or(r.default_folder.as_ref()) {
            dialog = dialog.set_directory(folder);
        }
        let (weak, state) = (weak.clone(), state_for_folder.clone());
        let _ = slint::spawn_local(async move {
            let Some(folder) = dialog.pick_folder().await else { return };
            let (Some(ui), Some(state), Some(identity)) =
                (weak.upgrade(), state.upgrade(), identity.upgrade())
            else {
                return;
            };
            if let Ok(mut s) = state.try_borrow_mut()
                && let Some(r) = &mut s.review
                && Rc::ptr_eq(&identity, &r.rows)
            {
                r.folder = Some(folder.path().to_owned());
                r.begin_checks();
                r.render(&ui);
            }
        });
    });

    let finish = |confirm: bool| {
        let (weak, state) = (ui.as_weak(), Rc::clone(state));
        move || {
            let (Some(ui), Ok(mut s)) = (weak.upgrade(), state.try_borrow_mut()) else { return };
            if confirm && !ui.global::<ReviewUi>().get_can_submit() {
                return;
            }
            let Some(r) = s.review.take() else { return };
            ui.global::<ReviewUi>().set_open(false);
            if confirm {
                let from_form = r.from_form;
                let commands = s.client.peek(|snapshot| r.commands(&snapshot.tasks));
                for command in commands {
                    s.send(command);
                }
                if from_form {
                    s.finish_form(&ui);
                }
                s.query.clear();
                ui.set_query(SharedString::new());
                s.show(super::Filter::Saving);
                ui.set_filter(s.filter.key().into());
                s.render(&ui);
            }
            ui.invoke_restore_review_focus();
        }
    };
    view.on_dismiss(finish(false));
    view.on_confirm(finish(true));
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use slint::platform::{
        Platform, WindowAdapter,
        software_renderer::{MinimalSoftwareWindow, PremultipliedRgbaColor, RepaintBufferType},
    };

    struct Offscreen(Rc<MinimalSoftwareWindow>);
    impl Platform for Offscreen {
        fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, slint::PlatformError> {
            Ok(self.0.clone())
        }
    }

    use slint::Model as _;

    use super::*;
    use crate::MainWindow;

    fn settle(main: &MainWindow) {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let mut s = main.state.borrow_mut();
            s.poll_reviews(&main.ui);
            if s.review.as_ref().is_some_and(|r| r.checks.is_none()) {
                return;
            }
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    fn save_preview(main: &MainWindow, window: &MinimalSoftwareWindow) {
        let Some(output) = std::env::var_os("HAUL_SNAPSHOT_DIR") else { return };
        main.set_size(1100, 720);
        for (name, theme) in [
            ("review-workshop", crate::ThemeChoice::Dark),
            ("review-workshop-light", crate::ThemeChoice::Light),
        ] {
            crate::look::set(theme);
            let size = window.size();
            let mut pixels = vec![PremultipliedRgbaColor::default(); (size.width * size.height) as usize];
            for _ in 0..2 {
                slint::platform::update_timers_and_animations();
                window.request_redraw();
                window.draw_if_needed(|r| {
                    r.render(&mut pixels, size.width as usize);
                });
            }
            let bytes: Vec<_> = pixels.iter().flat_map(|p| [p.red, p.green, p.blue, p.alpha]).collect();
            let path = PathBuf::from(&output).join(format!("{name}.png"));
            image::save_buffer(path, &bytes, size.width, size.height, image::ColorType::Rgba8).unwrap();
        }
    }

    fn workshop_links(dir: &Path) -> (Vec<ReviewLink>, Snapshot) {
        let names = [
            "Agenda.pdf",
            "Reading list.pdf",
            "Field guide.pdf",
            "Exercises.pdf",
            "Notes.pdf",
            "Workbook.pdf",
            "Slides.zip",
        ];
        let mut links: Vec<_> = names
            .iter()
            .enumerate()
            .map(|(i, name)| ReviewLink {
                request: AddRequest {
                    url: format!("https://workshop.example.org/files/{}", name.replace(' ', "%20")),
                    name: Some((*name).into()),
                    via: Some(Via::Browser),
                    ..AddRequest::default()
                },
                size: (i != 4).then_some(250_000),
            })
            .collect();
        for i in 1..=11 {
            let name = if i <= 7 { format!("Figure-{i}.jpg") } else { format!("Dataset-{i}.zip") };
            links.push(direct(AddRequest {
                url: format!("https://workshop.example.org/files/{name}"),
                name: Some(name),
                ..AddRequest::default()
            }));
        }
        let mut snapshot = Snapshot::default();
        snapshot.totals.settings.download_dir = dir.into();
        for i in 0..3 {
            let path = dir.join(names[i]);
            if i < 2 {
                std::fs::write(&path, b"saved").unwrap();
            }
            snapshot.tasks.push(TaskView {
                id: TaskId(i as u64 + 1),
                url: links[i].request.url.clone(),
                name: Some(names[i].into()),
                state: State::Done,
                path: Some(path),
                ..TaskView::default()
            });
        }
        (links, snapshot)
    }

    #[test]
    fn browser_workshop_filters_saved_files_and_confirms_only_visible_choices() {
        let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
        slint::platform::set_platform(Box::new(Offscreen(window.clone()))).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let workshop = dir.path().join("Workshop");
        std::fs::create_dir(&workshop).unwrap();
        let (links, snapshot) = workshop_links(dir.path());
        let (client, mut server) = haul_ipc::channel();
        server.publish(snapshot);
        let main = MainWindow::new(client.clone()).unwrap();
        main.set_size(960, 560);
        main.show().unwrap();
        let mut selected = links.clone();
        selected.push(ReviewLink {
            request: AddRequest {
                url: format!("{}?utm_source=handout", links[2].request.url),
                ..AddRequest::default()
            },
            size: None,
        });
        client.offer_review(selected).unwrap();
        settle(&main);
        let ui = main.ui.global::<ReviewUi>();
        assert!(ui.get_open());
        let pdf = ui.get_types().iter().position(|s| s.as_str() == "PDF (6)").unwrap();
        if option_env!("SLINT_EMIT_DEBUG_INFO") == Some("1") {
            let chip = i_slint_backend_testing::ElementHandle::find_by_accessible_label(&main.ui, "PDF (6)")
                .next()
                .unwrap();
            let corner = chip.absolute_position();
            let size = chip.size();
            let position =
                slint::LogicalPosition::new(corner.x + size.width / 2.0, corner.y + size.height / 2.0);
            let button = slint::platform::PointerEventButton::Left;
            main.ui
                .window()
                .dispatch_event(slint::platform::WindowEvent::PointerPressed { position, button });
            main.ui
                .window()
                .dispatch_event(slint::platform::WindowEvent::PointerReleased { position, button });
        } else {
            ui.invoke_filter(count(pdf));
        }
        assert_eq!(ui.get_summary(), "6 files · 2 already saved · 4 selected");
        assert_eq!(ui.get_total(), "750 KB known · 1 size unknown");
        assert_eq!(ui.get_submit_label(), "Download 4 files");
        assert_eq!(ui.get_rows().row_count(), 6);
        assert!(!ui.get_rows().row_data(0).unwrap().available);
        assert!(ui.get_rows().row_data(2).unwrap().checked, "a deleted copy can be saved again");
        assert!(server.try_recv().is_none());

        // The same follow-up the native directory picker makes.
        {
            let mut s = main.state.borrow_mut();
            let r = s.review.as_mut().unwrap();
            r.folder = Some(workshop.clone());
            r.begin_checks();
        }
        settle(&main);
        save_preview(&main, &window);

        // Select none, restore the available PDFs, and manually omit one.
        ui.invoke_select_all();
        assert!(!ui.get_can_submit());
        ui.invoke_confirm();
        assert!(ui.get_open());
        ui.invoke_select_all();
        ui.invoke_toggle(4);
        ui.invoke_confirm();
        assert!(!ui.get_open());
        let Some(Command::AddReviewed(requests)) = server.try_recv() else {
            panic!("expected confirmed files");
        };
        assert_eq!(
            requests.iter().filter_map(|r| r.name.as_deref()).collect::<Vec<_>>(),
            ["Field guide.pdf", "Exercises.pdf", "Workbook.pdf"]
        );
        assert!(requests.iter().all(|r| r.dir.as_ref() == Some(&workshop) && r.via == Some(Via::Browser)));
        assert!(server.try_recv().is_none());
    }

    #[test]
    fn paste_and_new_download_keep_the_queue_empty_until_confirmed() {
        i_slint_backend_testing::init_no_event_loop();
        let dir = tempfile::tempdir().unwrap();
        let mut snap = Snapshot::default();
        snap.totals.settings.download_dir = dir.path().into();
        let a = "https://files.example.org/handout.pdf";
        let b = "https://files.example.org/notes.pdf";
        snap.tasks.push(TaskView {
            id: TaskId(1),
            url: a.into(),
            state: State::Paused,
            ..TaskView::default()
        });
        std::fs::write(dir.path().join("notes.pdf"), b"unrelated file").unwrap();
        let (client, mut server) = haul_ipc::channel();
        server.publish(snap);
        let main = MainWindow::new(client).unwrap();
        main.paste(&format!("{a} {b}"));
        settle(&main);
        let view = main.ui.global::<ReviewUi>();
        assert_eq!(view.get_rows().row_data(0).unwrap().status, "Already in queue");
        assert_eq!(view.get_rows().row_data(1).unwrap().status, "Name exists in folder");
        assert!(!view.get_can_submit());
        view.invoke_dismiss();
        assert!(!view.get_open());
        assert!(server.try_recv().is_none());

        std::fs::remove_file(dir.path().join("notes.pdf")).unwrap();
        main.open_add(true);
        let form = super::super::AddForm {
            links: format!("{a}\n{b}").into(),
            queue: "Workshop".into(),
            priority: 2,
            ..Default::default()
        };
        main.ui.invoke_submit_add(form.clone());
        settle(&main);
        view.invoke_dismiss();
        assert!(main.ui.get_adding());
        assert!(server.try_recv().is_none());
        main.ui.invoke_submit_add(form);
        settle(&main);
        view.invoke_confirm();
        assert!(!main.ui.get_adding());
        let Some(Command::AddReviewed(requests)) = server.try_recv() else {
            panic!("expected one PDF");
        };
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].url, b);
        assert_eq!(requests[0].queue.as_deref(), Some("Workshop"));
        assert!(requests[0].dir.is_none(), "normal folder routing applies until a folder is chosen");
    }
}
