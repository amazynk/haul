//! Registers the native host with each browser for the current user.

use std::{
    fmt, fs, io,
    path::{Path, PathBuf},
    str::FromStr,
};

use haul_ipc::Endpoint;
use serde_json::{Value, json};

use crate::ids::{CHROME_ID, FIREFOX_ID, NATIVE_HOST};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Browser {
    Chrome,
    Chromium,
    Brave,
    Edge,
    Vivaldi,
    Firefox,
}

impl Browser {
    pub const ALL: [Self; 6] =
        [Self::Chrome, Self::Chromium, Self::Brave, Self::Edge, Self::Vivaldi, Self::Firefox];

    fn name(self) -> &'static str {
        match self {
            Self::Chrome => "chrome",
            Self::Chromium => "chromium",
            Self::Brave => "brave",
            Self::Edge => "edge",
            Self::Vivaldi => "vivaldi",
            Self::Firefox => "firefox",
        }
    }

    fn is_firefox(self) -> bool {
        self == Self::Firefox
    }

    /// Where the browser keeps its profile, relative to the config directory.
    #[cfg(not(target_os = "macos"))]
    fn config_subdir(self) -> &'static str {
        match self {
            Self::Chrome => "google-chrome",
            Self::Chromium => "chromium",
            Self::Brave => "BraveSoftware/Brave-Browser",
            Self::Edge => "microsoft-edge",
            Self::Vivaldi => "vivaldi",
            Self::Firefox => "Mozilla",
        }
    }

    #[cfg(target_os = "macos")]
    fn config_subdir(self) -> &'static str {
        match self {
            Self::Chrome => "Google/Chrome",
            Self::Chromium => "Chromium",
            Self::Brave => "BraveSoftware/Brave-Browser",
            Self::Edge => "Microsoft Edge",
            Self::Vivaldi => "Vivaldi",
            Self::Firefox => "Mozilla",
        }
    }
}

impl fmt::Display for Browser {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// `all` or one browser, as given on the command line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Browsers(pub Vec<Browser>);

impl FromStr for Browsers {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, String> {
        if s == "all" {
            return Ok(Self(Browser::ALL.to_vec()));
        }
        Browser::ALL.into_iter().find(|b| b.name() == s).map(|b| Self(vec![b])).ok_or_else(|| {
            let names: Vec<_> = Browser::ALL.iter().map(|b| b.name()).collect();
            format!("expected all, {}", names.join(", "))
        })
    }
}

/// The manifest a browser reads to find and trust the native host.
pub fn manifest(browser: Browser, host: &Path) -> io::Result<Value> {
    let path = host.to_str().ok_or_else(|| io::Error::other("native host path isn't UTF-8"))?;
    let mut manifest = json!({
        "name": NATIVE_HOST,
        "description": "Haul download manager",
        "path": path,
        "type": "stdio",
    });
    let allowed = if browser.is_firefox() {
        ("allowed_extensions", json!([FIREFOX_ID]))
    } else {
        ("allowed_origins", json!([format!("chrome-extension://{CHROME_ID}/")]))
    };
    manifest[allowed.0] = allowed.1;
    Ok(manifest)
}

/// Per-user directories the browsers read manifests from.
#[derive(Debug, Clone)]
pub struct Locations {
    home: PathBuf,
    config: PathBuf,
    /// Windows only: where the manifest files live; the registry points at them.
    data: PathBuf,
}

impl Locations {
    pub fn current() -> io::Result<Self> {
        let dirs = directories::BaseDirs::new().ok_or_else(|| io::Error::other("no home directory"))?;
        let home = dirs.home_dir().to_owned();
        // A Flatpak's config directory is its own; browsers read the host's.
        let config = if cfg!(target_os = "linux") && std::env::var_os("FLATPAK_ID").is_some() {
            std::env::var_os("HOST_XDG_CONFIG_HOME")
                .map(PathBuf::from)
                .filter(|p| p.is_absolute())
                .unwrap_or_else(|| home.join(".config"))
        } else {
            dirs.config_dir().to_owned()
        };
        Ok(Self { home, config, data: dirs.data_local_dir().join("Haul") })
    }

    /// The default layout under `home`, for tests.
    pub fn under(home: &Path) -> Self {
        let config = if cfg!(target_os = "macos") {
            home.join("Library/Application Support")
        } else {
            home.join(".config")
        };
        Self { home: home.to_owned(), config, data: home.join("AppData/Local/Haul") }
    }

    /// Every install of the browser it might have (regular, snap, Flatpak), each with the manifest
    /// file it reads. A root that exists means that install is present.
    fn places(&self, browser: Browser) -> Vec<Place> {
        let file = format!("{NATIVE_HOST}.json");
        let plain = |root: PathBuf, manifest: PathBuf| Place { root, manifest, sandbox: None };
        if cfg!(windows) {
            let family = if browser.is_firefox() { "firefox" } else { "chromium" };
            let manifest = self.data.join("NativeMessagingHosts").join(family).join(file);
            return vec![plain(self.data.clone(), manifest)];
        }
        if cfg!(target_os = "macos") {
            let root = self.config.join(browser.config_subdir());
            return vec![plain(root.clone(), root.join("NativeMessagingHosts").join(file))];
        }
        let snap = |name: &'static str, profile: &str| {
            let common = self.home.join("snap").join(name).join("common");
            Place {
                root: self.home.join("snap").join(name),
                manifest: common.join(profile).join(&file),
                sandbox: Some((Sandbox::Snap(name), common.join("haul").join(HOST_FILE))),
            }
        };
        let flatpak = |id: &'static str, profile: &str| {
            let root = self.home.join(".var/app").join(id);
            Place {
                manifest: root.join(profile).join(&file),
                sandbox: Some((Sandbox::Flatpak(id), root.join("data/haul").join(HOST_FILE))),
                root,
            }
        };
        if browser.is_firefox() {
            // Snap and Flatpak Firefox usually start hosts through the WebExtensions portal, which
            // reads ~/.mozilla on the host; the sandboxed copies cover the portal being off.
            let mozilla = self.home.join(".mozilla");
            let xdg = self.config.join("mozilla");
            return vec![
                plain(mozilla.clone(), mozilla.join("native-messaging-hosts").join(&file)),
                plain(xdg.clone(), xdg.join("native-messaging-hosts").join(&file)),
                snap("firefox", ".mozilla/native-messaging-hosts"),
                flatpak("org.mozilla.firefox", ".mozilla/native-messaging-hosts"),
                flatpak("io.gitlab.librewolf-community", ".librewolf/native-messaging-hosts"),
                flatpak("app.zen_browser.zen", ".zen/native-messaging-hosts"),
            ];
        }
        let profile = browser.config_subdir();
        let hosts = format!("config/{profile}/NativeMessagingHosts");
        let regular = self.config.join(profile);
        let mut places = vec![plain(regular.clone(), regular.join("NativeMessagingHosts").join(&file))];
        places.extend(match browser {
            Browser::Chrome => vec![flatpak("com.google.Chrome", &hosts)],
            Browser::Chromium => vec![
                snap("chromium", "chromium/NativeMessagingHosts"),
                flatpak("org.chromium.Chromium", &hosts),
                flatpak("io.github.ungoogled_software.ungoogled_chromium", &hosts),
            ],
            Browser::Brave => vec![flatpak("com.brave.Browser", &hosts)],
            Browser::Edge => vec![flatpak("com.microsoft.Edge", &hosts)],
            Browser::Vivaldi => vec![flatpak("com.vivaldi.Vivaldi", &hosts)],
            Browser::Firefox => vec![],
        });
        places
    }

    /// Where the browser's primary install reads the manifest.
    pub fn manifest_path(&self, browser: Browser) -> PathBuf {
        self.places(browser).swap_remove(0).manifest
    }

    /// Manifests to write: every present install, or the primary one if none is. Firefox always
    /// gets the primary one, which the `WebExtensions` portal reads for sandboxed Firefox.
    fn targets(&self, browser: Browser) -> Vec<Place> {
        let places = self.places(browser);
        let present: Vec<_> = places
            .iter()
            .enumerate()
            .filter(|(i, p)| p.root.is_dir() || (*i == 0 && browser.is_firefox()))
            .map(|(_, p)| p.clone())
            .collect();
        if present.is_empty() { places.into_iter().take(1).collect() } else { present }
    }

    /// Browsers that look installed; on Windows registry entries are cheap, so all of them.
    pub fn detected(&self) -> Vec<Browser> {
        Browser::ALL
            .into_iter()
            .filter(|&b| cfg!(windows) || self.places(b).iter().any(|p| p.root.is_dir()))
            .collect()
    }

    /// Sandboxed browsers present: the app also listens inside each, for its copy of the host.
    pub fn sandboxes(&self) -> Vec<Sandbox> {
        Browser::ALL
            .into_iter()
            .flat_map(|b| self.places(b))
            .filter(|p| p.root.is_dir())
            .filter_map(|p| p.sandbox.map(|(sandbox, _)| sandbox))
            .collect()
    }
}

/// A browser that runs native hosts inside its own sandbox, where they can't see ours.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sandbox {
    Snap(&'static str),
    /// Flatpak app ID.
    Flatpak(&'static str),
}

impl Sandbox {
    /// Where a host inside this sandbox looks for the app, given the user's runtime directory.
    pub fn endpoint(self, runtime: &Path) -> Endpoint {
        match self {
            Self::Snap(name) => Endpoint::snap(runtime, name),
            Self::Flatpak(id) => Endpoint::flatpak(runtime, id),
        }
    }
}

#[derive(Debug, Clone)]
struct Place {
    root: PathBuf,
    manifest: PathBuf,
    /// Hosts run inside the sandbox get a copy of ours here.
    sandbox: Option<(Sandbox, PathBuf)>,
}

const HOST_FILE: &str = "haul-native-host";

/// Writes (or refreshes) the manifests, and the host copies sandboxed browsers run; returns
/// the files that changed.
pub fn install(locations: &Locations, browsers: &[Browser], host: &Path) -> io::Result<Vec<PathBuf>> {
    let mut changed = Vec::new();
    for &browser in browsers {
        for place in locations.targets(browser) {
            let exe = match &place.sandbox {
                Some((_, copy)) => {
                    if copy_host(host, copy)? {
                        changed.push(copy.clone());
                    }
                    copy.as_path()
                }
                None => host,
            };
            let content = serde_json::to_string_pretty(&manifest(browser, exe)?)?;
            let path = &place.manifest;
            if fs::read_to_string(path).ok().as_deref() != Some(content.as_str()) {
                if let Some(dir) = path.parent() {
                    fs::create_dir_all(dir)?;
                }
                fs::write(path, &content)?;
                changed.push(path.clone());
            }
            #[cfg(windows)]
            crate::registry::register(browser, path)?;
        }
    }
    Ok(changed)
}

/// Copies the host unless an identical copy is there. A new file is renamed into place, so a
/// running copy is never rewritten underneath itself.
pub(crate) fn copy_host(host: &Path, copy: &Path) -> io::Result<bool> {
    let same = fs::metadata(host)?.len() == fs::metadata(copy).map_or(u64::MAX, |m| m.len())
        && fs::read(host)? == fs::read(copy)?;
    if same {
        return Ok(false);
    }
    let dir = copy.parent().ok_or_else(|| io::Error::other("host copy has no directory"))?;
    fs::create_dir_all(dir)?;
    let temp = dir.join(format!(".{HOST_FILE}.new"));
    fs::copy(host, &temp)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&temp, fs::Permissions::from_mode(0o755))?;
    }
    fs::rename(&temp, copy)?;
    Ok(true)
}

/// Removes the manifests and host copies; returns the files removed.
pub fn uninstall(locations: &Locations, browsers: &[Browser]) -> io::Result<Vec<PathBuf>> {
    let mut removed = Vec::new();
    for &browser in browsers {
        #[cfg(windows)]
        crate::registry::unregister(browser)?;
        // On Windows a browser family shares one file; keep it while any member still uses it.
        let shared_in_use = cfg!(windows)
            && Browser::ALL.iter().any(|b| b.is_firefox() == browser.is_firefox() && !browsers.contains(b));
        if shared_in_use {
            continue;
        }
        for place in locations.places(browser) {
            let copy = place.sandbox.map(|(_, copy)| copy);
            for path in std::iter::once(place.manifest).chain(copy.clone()) {
                match fs::remove_file(&path) {
                    Ok(()) => removed.push(path),
                    Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                    Err(e) => return Err(e),
                }
            }
            if let Some(dir) = copy.as_deref().and_then(Path::parent) {
                let _ = fs::remove_dir(dir);
            }
        }
    }
    Ok(removed)
}

/// `haul-native-host` next to the `haul` binary at `app`.
pub fn host_beside(app: &Path) -> PathBuf {
    app.with_file_name(format!("haul-native-host{}", std::env::consts::EXE_SUFFIX))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manifests_name_our_extensions() {
        let host = Path::new("/opt/haul/haul-native-host");
        let chrome = manifest(Browser::Chrome, host).unwrap();
        assert_eq!(chrome["name"], NATIVE_HOST);
        assert_eq!(chrome["path"], "/opt/haul/haul-native-host");
        assert_eq!(chrome["type"], "stdio");
        assert_eq!(chrome["allowed_origins"], json!([format!("chrome-extension://{CHROME_ID}/")]));
        assert!(chrome.get("allowed_extensions").is_none());

        let firefox = manifest(Browser::Firefox, host).unwrap();
        assert_eq!(firefox["allowed_extensions"], json!(["haul@amazynk.com"]));
        assert!(firefox.get("allowed_origins").is_none());
    }

    #[test]
    fn ids_come_from_the_extension() {
        let ids: Value = serde_json::from_str(include_str!("../../../extension/ids.json")).unwrap();
        assert_eq!(ids["chrome_id"], CHROME_ID);
        assert_eq!(ids["firefox_id"], FIREFOX_ID);
        assert_eq!(ids["native_host"], NATIVE_HOST);
    }

    #[test]
    fn parses_browser_choice() {
        assert_eq!("all".parse(), Ok(Browsers(Browser::ALL.to_vec())));
        assert_eq!("edge".parse(), Ok(Browsers(vec![Browser::Edge])));
        assert!("netscape".parse::<Browsers>().is_err());
    }

    /// The Flatpak manifests share exactly the folder each browser reads, created if missing
    /// (browsers don't make it), so installing from inside the sandbox reaches the browser.
    #[cfg(target_os = "linux")]
    #[test]
    fn flatpak_manifests_share_each_browsers_folder() {
        let home = Path::new("/home/me");
        let locations = Locations::under(home);
        for (name, yml) in [
            ("com.amazynk.Haul.yml", include_str!("../../../packaging/linux/com.amazynk.Haul.yml")),
            ("flathub", include_str!("../../../packaging/linux/flathub/com.amazynk.Haul.yml")),
        ] {
            let shared: Vec<(PathBuf, &str)> = yml
                .lines()
                .filter_map(|l| l.trim().strip_prefix("- --filesystem="))
                .map(|grant| {
                    let (place, mode) = grant.rsplit_once(':').unwrap_or((grant, "rw"));
                    let path = place.strip_prefix("xdg-config/").map_or_else(
                        || place.strip_prefix("~/").map_or_else(|| PathBuf::from(place), |p| home.join(p)),
                        |p| home.join(".config").join(p),
                    );
                    (path, mode)
                })
                .collect();
            for browser in Browser::ALL {
                let dir = locations.manifest_path(browser).parent().unwrap().to_owned();
                let grant = shared.iter().find(|(path, _)| *path == dir);
                assert_eq!(grant.map(|g| g.1), Some("create"), "{name}: {browser} needs {}", dir.display());
            }
            let browsers = shared.iter().filter(|(path, _)| path.starts_with(home)).count();
            assert_eq!(browsers, Browser::ALL.len(), "{name}: only the browsers' folders besides downloads");
        }
    }

    /// From inside the sandbox only the shared folders exist: a manifest is written into each
    /// one, its parents included, and nothing else is needed.
    #[cfg(target_os = "linux")]
    #[test]
    fn installs_into_the_folders_a_flatpak_shares() {
        let home = tempfile::tempdir().unwrap();
        let locations = Locations::under(home.path());
        let host = home.path().join(".var/app/com.amazynk.Haul/data/haul/bin/haul-native-host");
        fs::create_dir_all(host.parent().unwrap()).unwrap();
        fs::write(&host, b"#!/bin/sh\n").unwrap();
        // What `--filesystem=…:create` leaves in the sandbox: the empty folders and their parents.
        for browser in Browser::ALL {
            fs::create_dir_all(locations.manifest_path(browser).parent().unwrap()).unwrap();
        }
        let written = install(&locations, &Browser::ALL, &host).unwrap();
        assert_eq!(written.len(), Browser::ALL.len());
        for browser in Browser::ALL {
            let on_disk: Value =
                serde_json::from_str(&fs::read_to_string(locations.manifest_path(browser)).unwrap()).unwrap();
            assert_eq!(on_disk, manifest(browser, &host).unwrap(), "{browser}");
        }
    }

    #[cfg(not(windows))]
    #[test]
    fn installs_into_home() {
        let home = tempfile::tempdir().unwrap();
        let locations = Locations::under(home.path());
        let host = home.path().join("bin/haul-native-host");
        fs::create_dir_all(home.path().join("bin")).unwrap();
        fs::write(&host, b"#!/bin/sh\n").unwrap();
        assert_eq!(locations.detected(), []);
        fs::create_dir_all(home.path().join(".mozilla")).unwrap();
        fs::create_dir_all(home.path().join("Library/Application Support/Mozilla")).unwrap();
        assert_eq!(locations.detected(), [Browser::Firefox]);

        let written = install(&locations, &Browser::ALL, &host).unwrap();
        assert_eq!(written.len(), Browser::ALL.len());
        let chrome = locations.manifest_path(Browser::Chrome);
        let expected = if cfg!(target_os = "macos") {
            "Library/Application Support/Google/Chrome/NativeMessagingHosts/com.amazynk.haul.json"
        } else {
            ".config/google-chrome/NativeMessagingHosts/com.amazynk.haul.json"
        };
        assert_eq!(chrome, home.path().join(expected));
        let firefox = locations.manifest_path(Browser::Firefox);
        if cfg!(target_os = "linux") {
            assert_eq!(firefox, home.path().join(".mozilla/native-messaging-hosts/com.amazynk.haul.json"));
        }
        let on_disk: Value = serde_json::from_str(&fs::read_to_string(&firefox).unwrap()).unwrap();
        assert_eq!(on_disk, manifest(Browser::Firefox, &host).unwrap());

        assert_eq!(install(&locations, &Browser::ALL, &host).unwrap(), Vec::<PathBuf>::new(), "idempotent");

        if cfg!(target_os = "linux") {
            fs::create_dir_all(home.path().join("snap/firefox")).unwrap();
            fs::create_dir_all(home.path().join("snap/chromium")).unwrap();
            fs::create_dir_all(home.path().join(".var/app/com.google.Chrome")).unwrap();
            let snapped = install(&locations, &Browser::ALL, &host).unwrap();
            let chrome_copy = home.path().join(".var/app/com.google.Chrome/data/haul/haul-native-host");
            let chromium_copy = home.path().join("snap/chromium/common/haul/haul-native-host");
            assert_eq!(
                snapped,
                [
                    chrome_copy.clone(),
                    home.path().join(
                        ".var/app/com.google.Chrome/config/google-chrome/NativeMessagingHosts/com.amazynk.haul.json"
                    ),
                    chromium_copy.clone(),
                    home.path()
                        .join("snap/chromium/common/chromium/NativeMessagingHosts/com.amazynk.haul.json"),
                    home.path().join("snap/firefox/common/haul/haul-native-host"),
                    home.path()
                        .join("snap/firefox/common/.mozilla/native-messaging-hosts/com.amazynk.haul.json"),
                ]
            );
            let sandboxed: Value = serde_json::from_str(
                &fs::read_to_string(
                    home.path()
                        .join("snap/chromium/common/chromium/NativeMessagingHosts/com.amazynk.haul.json"),
                )
                .unwrap(),
            )
            .unwrap();
            assert_eq!(sandboxed["path"], chromium_copy.to_str().unwrap());
            assert_eq!(fs::read(&chromium_copy).unwrap(), b"#!/bin/sh\n");
            assert_eq!(
                locations.sandboxes(),
                [Sandbox::Flatpak("com.google.Chrome"), Sandbox::Snap("chromium"), Sandbox::Snap("firefox")]
            );
            fs::write(&host, b"#!/bin/sh\n# v2\n").unwrap();
            assert_eq!(
                install(&locations, &[Browser::Chromium], &host).unwrap(),
                std::slice::from_ref(&chromium_copy)
            );
            assert_eq!(uninstall(&locations, &[Browser::Chromium]).unwrap().len(), 3);
            assert!(!chromium_copy.exists() && chrome_copy.exists());
        }
        assert!(uninstall(&locations, &[Browser::Chrome]).unwrap().contains(&chrome));
        assert!(!chrome.exists() && firefox.exists());
        let rest = uninstall(&locations, &Browser::ALL).unwrap();
        assert!(rest.contains(&firefox) && !rest.contains(&chrome));
    }
}
