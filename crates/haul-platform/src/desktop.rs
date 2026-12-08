//! Desktop integration for the `AppImage` (Linux), as `appimaged` and `AppImageLauncher` do it: a menu
//! entry that runs the `AppImage` file and offers it for magnet links and `.torrent` files. Distro
//! packages and the Flatpak install their own entry under the same ID; when one is installed the
//! `AppImage` adds none, so it can't hide theirs. An existing default handler is left alone.

use std::{
    env, fs, io,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

use crate::autostart::desktop_quote;

const APP_ID: &str = "com.amazynk.Haul";
const ENTRY: &str = include_str!("../../../packaging/linux/com.amazynk.Haul.desktop");
const ICON: &str = include_str!("../../../packaging/linux/com.amazynk.Haul.svg");
const MIME_TYPES: [&str; 2] = ["x-scheme-handler/magnet", "application/x-bittorrent"];
/// Marks our entry, naming the `AppImage` it runs, so we only ever rewrite or remove our own.
const OWNER_KEY: &str = "X-Haul-AppImage=";
const DEFAULTS: &str = "Default Applications";
const ADDED: &str = "Added Associations";

/// The `AppImage` file this process runs from, if it does.
pub fn running_appimage() -> Option<PathBuf> {
    if !cfg!(target_os = "linux") {
        return None;
    }
    let exe = env::current_exe().ok()?;
    let mounted = env::var_os("APPDIR").is_some_and(|dir| exe.starts_with(dir));
    env::var_os("APPIMAGE").map(PathBuf::from).filter(|p| mounted && p.is_file())
}

/// The per-user XDG locations integration touches.
#[derive(Debug, Clone)]
pub struct Integration {
    /// `$XDG_DATA_HOME`.
    data: PathBuf,
    /// `$XDG_CONFIG_HOME`.
    config: PathBuf,
    /// Other places `mimeapps.list` may set a default: system config and data dirs.
    system: Vec<PathBuf>,
    /// `applications` dirs of `$XDG_DATA_DIRS`, where packages and Flatpak exports put entries.
    packaged: Vec<PathBuf>,
    desktops: Vec<String>,
}

impl Integration {
    pub fn current() -> io::Result<Self> {
        let home =
            env::var_os("HOME").map(PathBuf::from).ok_or_else(|| io::Error::other("HOME is not set"))?;
        let dir = |var: &str, default: &str| {
            env::var_os(var)
                .map(PathBuf::from)
                .filter(|p| p.is_absolute())
                .unwrap_or_else(|| home.join(default))
        };
        let dirs = |var: &str, default: &str| -> Vec<PathBuf> {
            let value = env::var(var).ok().filter(|v| !v.is_empty()).unwrap_or_else(|| default.into());
            value.split(':').map(PathBuf::from).filter(|p| p.is_absolute()).collect()
        };
        let packaged: Vec<PathBuf> = dirs("XDG_DATA_DIRS", "/usr/local/share:/usr/share")
            .into_iter()
            .map(|d| d.join("applications"))
            .collect();
        let mut system = dirs("XDG_CONFIG_DIRS", "/etc/xdg");
        system.extend(packaged.iter().cloned());
        let desktops = env::var("XDG_CURRENT_DESKTOP")
            .unwrap_or_default()
            .split(':')
            .filter(|d| !d.is_empty())
            .map(str::to_lowercase)
            .collect();
        Ok(Self {
            data: dir("XDG_DATA_HOME", ".local/share"),
            config: dir("XDG_CONFIG_HOME", ".config"),
            system,
            packaged,
            desktops,
        })
    }

    /// Under `home` with no system directories, for tests.
    pub fn under(home: &Path) -> Self {
        Self {
            data: home.join(".local/share"),
            config: home.join(".config"),
            system: Vec::new(),
            packaged: Vec::new(),
            desktops: Vec::new(),
        }
    }

    pub fn entry_path(&self) -> PathBuf {
        self.data.join("applications").join(format!("{APP_ID}.desktop"))
    }

    fn icon_path(&self) -> PathBuf {
        self.data.join("icons/hicolor/scalable/apps").join(format!("{APP_ID}.svg"))
    }

    fn mimeapps(&self) -> PathBuf {
        self.config.join("mimeapps.list")
    }

    /// Set by `haul desktop-integration off`.
    fn opt_out_marker(&self) -> PathBuf {
        self.config.join("haul/no-desktop-integration")
    }

    /// Whether the user turned integration off: with Haul, or for all `AppImage`s the way the
    /// `AppImage` desktop integration scripts honour it.
    pub fn opted_out(&self) -> bool {
        let appimagekit = [
            self.data.join("appimagekit/no_desktopintegration"),
            PathBuf::from("/usr/share/appimagekit/no_desktopintegration"),
            PathBuf::from("/etc/appimagekit/no_desktopintegration"),
        ];
        self.opt_out_marker().exists() || appimagekit.iter().any(|p| p.exists())
    }

    /// Our entry, if one is installed: the `AppImage` it runs.
    pub fn integrated(&self) -> Option<PathBuf> {
        let text = fs::read_to_string(self.entry_path()).ok()?;
        text.lines().find_map(|l| l.strip_prefix(OWNER_KEY)).map(PathBuf::from)
    }

    /// A package's (or the Flatpak's) entry, which ours would hide since it has the same ID.
    pub fn packaged_entry(&self) -> Option<PathBuf> {
        let name = format!("{APP_ID}.desktop");
        self.packaged.iter().map(|dir| dir.join(&name)).find(|p| p.is_file())
    }

    /// Installs or refreshes the entry for `image` unless the user opted out, a package provides
    /// one, another tool already integrated it, or someone else's entry has our name. Returns
    /// whether it wrote.
    pub fn ensure(&self, image: &Path) -> io::Result<bool> {
        if self.packaged_entry().is_some() {
            self.retire()?;
            return Ok(false);
        }
        if self.opted_out() || self.integrated_elsewhere(image) {
            return Ok(false);
        }
        let path = self.entry_path();
        if path.exists() && self.integrated().is_none() {
            return Ok(false);
        }
        let entry = entry(image);
        if fs::read_to_string(&path).is_ok_and(|old| old == entry) {
            return Ok(false);
        }
        write(&self.icon_path(), ICON)?;
        write(&path, &entry)?;
        self.claim_types()?;
        refresh_cache(&self.data.join("applications"));
        Ok(true)
    }

    /// Turns integration on (clearing an opt-out) or off (removing our entry and opting out).
    pub fn set(&self, enabled: bool, image: Option<&Path>) -> io::Result<()> {
        if enabled {
            remove(&self.opt_out_marker())?;
            return image.map_or(Ok(()), |image| self.ensure(image).map(drop));
        }
        write(&self.opt_out_marker(), "")?;
        if self.integrated().is_some() {
            remove(&self.entry_path())?;
            remove(&self.icon_path())?;
            self.release_types()?;
            refresh_cache(&self.data.join("applications"));
        }
        Ok(())
    }

    /// Removes our entry so the package's shows; the types stay claimed, now for the package.
    fn retire(&self) -> io::Result<()> {
        if self.integrated().is_some() {
            remove(&self.entry_path())?;
            remove(&self.icon_path())?;
            refresh_cache(&self.data.join("applications"));
        }
        Ok(())
    }

    /// `appimaged` and `AppImageLauncher` name their entries after the file's hash; any entry
    /// other than ours that runs `image` means one of them got there first.
    fn integrated_elsewhere(&self, image: &Path) -> bool {
        let Ok(entries) = fs::read_dir(self.data.join("applications")) else { return false };
        let image = image.to_string_lossy();
        entries.flatten().any(|e| {
            e.path() != self.entry_path()
                && e.path().extension().is_some_and(|x| x == "desktop")
                && fs::read_to_string(e.path())
                    .is_ok_and(|t| t.lines().any(|l| l.starts_with("Exec=") && l.contains(&*image)))
        })
    }

    /// Lists Haul for our types and makes it the default where none is set.
    fn claim_types(&self) -> io::Result<()> {
        let path = self.mimeapps();
        let mut text = fs::read_to_string(&path).unwrap_or_default();
        let ours = format!("{APP_ID}.desktop");
        for mime in MIME_TYPES {
            text = edit(&text, ADDED, mime, |ids| {
                if !ids.contains(&ours) {
                    ids.push(ours.clone());
                }
            });
            if !self.has_default(&text, mime) {
                text = edit(&text, DEFAULTS, mime, |ids| *ids = vec![ours.clone()]);
            }
        }
        write(&path, &text)
    }

    fn release_types(&self) -> io::Result<()> {
        let path = self.mimeapps();
        let Ok(mut text) = fs::read_to_string(&path) else { return Ok(()) };
        let ours = format!("{APP_ID}.desktop");
        for mime in MIME_TYPES {
            for group in [ADDED, DEFAULTS] {
                text = edit(&text, group, mime, |ids| ids.retain(|id| *id != ours));
            }
        }
        write(&path, &text)
    }

    /// Whether `user` (the user's mimeapps.list) or any other list the desktop reads sets one.
    fn has_default(&self, user: &str, mime: &str) -> bool {
        let names: Vec<String> = self
            .desktops
            .iter()
            .map(|d| format!("{d}-mimeapps.list"))
            .chain(["mimeapps.list".into()])
            .collect();
        let others = [self.config.clone(), self.data.join("applications")]
            .into_iter()
            .chain(self.system.iter().cloned());
        let others: Vec<String> = others
            .flat_map(|dir| names.iter().map(move |n| dir.join(n)))
            .filter(|p| *p != self.mimeapps())
            .filter_map(|p| fs::read_to_string(p).ok())
            .collect();
        std::iter::once(user)
            .chain(others.iter().map(String::as_str))
            .any(|t| !ids(t, DEFAULTS, mime).is_empty())
    }
}

/// Our desktop file, running `image`.
fn entry(image: &Path) -> String {
    let quoted = desktop_quote(&image.to_string_lossy());
    let owned = format!("TryExec={}\n{OWNER_KEY}{}", image.display(), image.display());
    let mut lines = Vec::new();
    for line in ENTRY.lines() {
        match line.strip_prefix("Exec=haul") {
            Some(args) => lines.push(format!("Exec={quoted}{args}")),
            None => lines.push(line.to_owned()),
        }
        if line == "[Desktop Entry]" {
            lines.push(owned.clone());
        }
    }
    lines.push(String::new());
    lines.join("\n")
}

/// The desktop IDs `key` lists in `[group]`.
fn ids(text: &str, group: &str, key: &str) -> Vec<String> {
    let mut in_group = false;
    for line in text.lines().map(str::trim) {
        if line.starts_with('[') {
            in_group = line == format!("[{group}]");
        } else if in_group
            && let Some((k, v)) = line.split_once('=')
            && k.trim() == key
        {
            return v.split(';').map(str::trim).filter(|id| !id.is_empty()).map(str::to_owned).collect();
        }
    }
    Vec::new()
}

/// Rewrites `key` in `[group]` of a mimeapps.list with `change` applied to its desktop IDs,
/// keeping everything else; an empty list drops the key.
fn edit(text: &str, group: &str, key: &str, change: impl FnOnce(&mut Vec<String>)) -> String {
    let mut ids = ids(text, group, key);
    change(&mut ids);
    let value = (!ids.is_empty()).then(|| format!("{key}={};", ids.join(";")));
    let mut lines: Vec<String> = text.lines().map(str::to_owned).collect();
    let header = format!("[{group}]");
    match lines.iter().position(|l| l.trim() == header) {
        Some(start) => {
            let end = lines[start + 1..]
                .iter()
                .position(|l| l.trim().starts_with('['))
                .map_or(lines.len(), |i| start + 1 + i);
            let existing =
                (start + 1..end).find(|&i| lines[i].split_once('=').is_some_and(|(k, _)| k.trim() == key));
            match (existing, value) {
                (Some(i), Some(value)) => lines[i] = value,
                (Some(i), None) => {
                    lines.remove(i);
                    drop_if_empty(&mut lines, start);
                }
                (None, Some(value)) => {
                    let last = (start..end).rev().find(|&i| !lines[i].trim().is_empty()).unwrap_or(start);
                    lines.insert(last + 1, value);
                }
                (None, None) => {}
            }
        }
        None => {
            if let Some(value) = value {
                if lines.last().is_some_and(|l| !l.trim().is_empty()) {
                    lines.push(String::new());
                }
                lines.extend([header, value]);
            }
        }
    }
    if lines.is_empty() {
        return String::new();
    }
    let mut out = lines.join("\n");
    out.push('\n');
    out
}

/// Removes the group whose header is at `start` if nothing but blank lines is left in it.
fn drop_if_empty(lines: &mut Vec<String>, start: usize) {
    let end = lines[start + 1..]
        .iter()
        .position(|l| l.trim().starts_with('['))
        .map_or(lines.len(), |i| start + 1 + i);
    if lines[start + 1..end].iter().any(|l| !l.trim().is_empty()) {
        return;
    }
    lines.drain(start..end);
    if start == lines.len() {
        while lines.last().is_some_and(|l| l.trim().is_empty()) {
            lines.pop();
        }
    }
}

/// Updates `mimeinfo.cache`, which some desktops read instead of the entries; best effort.
fn refresh_cache(applications: &Path) {
    let _ = Command::new("update-desktop-database")
        .arg("-q")
        .arg(applications)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

fn write(path: &Path, contents: &str) -> io::Result<()> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    fs::write(path, contents)
}

fn remove(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn setup() -> (tempfile::TempDir, Integration, PathBuf) {
        let home = tempfile::tempdir().unwrap();
        let integration = Integration::under(home.path());
        let image = home.path().join("Apps/Haul x86_64.AppImage");
        fs::create_dir_all(image.parent().unwrap()).unwrap();
        fs::write(&image, "").unwrap();
        (home, integration, image)
    }

    #[test]
    fn entry_runs_the_appimage_and_keeps_our_types() {
        let text = entry(Path::new("/home/u/Apps/Haul x86_64.AppImage"));
        assert!(text.contains("\nExec=\"/home/u/Apps/Haul x86_64.AppImage\" --gui %U\n"));
        assert!(text.contains("\nExec=\"/home/u/Apps/Haul x86_64.AppImage\" --background\n"));
        assert!(text.contains("\nTryExec=/home/u/Apps/Haul x86_64.AppImage\n"));
        assert!(text.contains("\nMimeType=x-scheme-handler/magnet;application/x-bittorrent;\n"));
        assert!(!text.contains("Exec=haul"));
        assert!(text.starts_with("[Desktop Entry]\n"));
    }

    #[test]
    fn integrates_once_and_takes_only_free_defaults() {
        let (_home, integration, image) = setup();
        write(
            &integration.mimeapps(),
            "[Default Applications]\nx-scheme-handler/magnet=org.qbittorrent.qBittorrent.desktop;\ntext/html=firefox.desktop\n\n[Removed Associations]\nimage/png=gimp.desktop;\n",
        )
        .unwrap();
        assert!(integration.ensure(&image).unwrap());
        assert!(!integration.ensure(&image).unwrap(), "idempotent");
        assert_eq!(integration.integrated(), Some(image.clone()));
        assert!(integration.icon_path().is_file());
        assert_eq!(
            fs::read_to_string(integration.mimeapps()).unwrap(),
            "[Default Applications]\nx-scheme-handler/magnet=org.qbittorrent.qBittorrent.desktop;\ntext/html=firefox.desktop\napplication/x-bittorrent=com.amazynk.Haul.desktop;\n\n\
             [Removed Associations]\nimage/png=gimp.desktop;\n\n\
             [Added Associations]\nx-scheme-handler/magnet=com.amazynk.Haul.desktop;\napplication/x-bittorrent=com.amazynk.Haul.desktop;\n"
        );

        integration.set(false, None).unwrap();
        assert!(!integration.entry_path().exists() && !integration.icon_path().exists());
        assert_eq!(
            fs::read_to_string(integration.mimeapps()).unwrap(),
            "[Default Applications]\nx-scheme-handler/magnet=org.qbittorrent.qBittorrent.desktop;\ntext/html=firefox.desktop\n\n\
             [Removed Associations]\nimage/png=gimp.desktop;\n"
        );
        assert!(integration.opted_out());
        assert!(!integration.ensure(&image).unwrap(), "opted out");
        integration.set(true, Some(&image)).unwrap();
        assert_eq!(integration.integrated(), Some(image));
    }

    #[test]
    fn follows_a_moved_appimage() {
        let (home, integration, image) = setup();
        integration.ensure(&image).unwrap();
        let moved = home.path().join("Haul.AppImage");
        fs::rename(&image, &moved).unwrap();
        assert!(integration.ensure(&moved).unwrap());
        assert_eq!(integration.integrated(), Some(moved));
    }

    #[test]
    fn leaves_other_integrations_alone() {
        let (_home, integration, image) = setup();
        let launcher = integration.data.join("applications/appimagekit_0123-Haul.desktop");
        write(&launcher, &format!("[Desktop Entry]\nExec={} %U\n", image.display())).unwrap();
        assert!(!integration.ensure(&image).unwrap());
        fs::remove_file(launcher).unwrap();

        write(&integration.entry_path(), "[Desktop Entry]\nExec=/opt/haul/haul\n").unwrap();
        assert!(!integration.ensure(&image).unwrap(), "someone else's entry");
        integration.set(false, None).unwrap();
        assert!(integration.entry_path().exists());
    }

    #[test]
    fn empty_groups_are_dropped_with_their_last_key() {
        let ours = "com.amazynk.Haul.desktop";
        let text = "[Added Associations]\nx-scheme-handler/magnet=com.amazynk.Haul.desktop;\n\n[Default Applications]\ntext/html=firefox.desktop\n";
        let text = edit(text, ADDED, "x-scheme-handler/magnet", |ids| ids.retain(|id| id != ours));
        assert_eq!(text, "[Default Applications]\ntext/html=firefox.desktop\n");
        let text = edit(&text, DEFAULTS, "text/html", Vec::clear);
        assert_eq!(text, "");
        let kept = "[Added Associations]\n# mine\na/b=x.desktop;\n";
        assert_eq!(edit(kept, ADDED, "a/b", Vec::clear), "[Added Associations]\n# mine\n");
    }

    #[test]
    fn a_packaged_entry_wins() {
        let (home, mut integration, image) = setup();
        integration.ensure(&image).unwrap();
        let mimeapps = fs::read_to_string(integration.mimeapps()).unwrap();
        let system = home.path().join("usr/share/applications");
        integration.packaged = vec![home.path().join("usr/local/share/applications"), system.clone()];
        write(&system.join("com.amazynk.Haul.desktop"), ENTRY).unwrap();
        assert_eq!(integration.packaged_entry(), Some(system.join("com.amazynk.Haul.desktop")));

        assert!(!integration.ensure(&image).unwrap());
        assert!(!integration.entry_path().exists() && !integration.icon_path().exists(), "retired");
        assert_eq!(
            fs::read_to_string(integration.mimeapps()).unwrap(),
            mimeapps,
            "types now go to the package"
        );
        assert!(!integration.ensure(&image).unwrap());
        assert!(!integration.entry_path().exists());
    }

    #[test]
    fn appimagekit_opt_out_counts() {
        let (_home, integration, image) = setup();
        write(&integration.data.join("appimagekit/no_desktopintegration"), "").unwrap();
        assert!(!integration.ensure(&image).unwrap());
        assert!(!integration.entry_path().exists());
    }
}
