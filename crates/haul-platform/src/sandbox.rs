//! What a Flatpak sandbox shares with the host's files. A folder outside its `--filesystem`
//! permissions isn't an error to write to: the files land in the sandbox's own private tree
//! (its `/tmp`, or a home folder that only exists inside it) and the user never sees them. So
//! Haul checks first and says so.

use std::path::{Component, Path, PathBuf};

/// The sandbox Haul runs in, as `/.flatpak-info` describes it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sandbox {
    /// The app's ID, e.g. `com.amazynk.Haul`.
    pub app: String,
    /// Folders the host shares for writing.
    shared: Vec<PathBuf>,
    /// The `filesystems=` entries that grant writing, as written there (`xdg-download`…).
    grants: Vec<String>,
    /// System bus names it may talk to (`[System Bus Policy]`, overrides included).
    system_talk: Vec<String>,
}

/// Where the sandbox's user folders are, for its `xdg-*` permissions.
pub trait Places {
    fn home(&self) -> PathBuf;
    /// `download`, `videos`, `documents`…, as in `xdg-download`.
    fn user_dir(&self, name: &str) -> Option<PathBuf>;
}

/// The running user's folders.
#[derive(Debug, Clone, Copy, Default)]
pub struct UserPlaces;

impl Places for UserPlaces {
    fn home(&self) -> PathBuf {
        std::env::home_dir().unwrap_or_default()
    }

    fn user_dir(&self, name: &str) -> Option<PathBuf> {
        let dirs = directories::UserDirs::new()?;
        let dir = match name {
            "desktop" => dirs.desktop_dir(),
            "documents" => dirs.document_dir(),
            "download" => dirs.download_dir(),
            "music" => dirs.audio_dir(),
            "pictures" => dirs.picture_dir(),
            "public-share" => dirs.public_dir(),
            "templates" => dirs.template_dir(),
            "videos" => dirs.video_dir(),
            _ => None,
        };
        dir.map(Path::to_path_buf)
    }
}

impl Sandbox {
    /// The Flatpak sandbox Haul runs in, if it does.
    pub fn flatpak() -> Option<Self> {
        if !cfg!(target_os = "linux") {
            return None;
        }
        let info = std::fs::read_to_string("/.flatpak-info").ok()?;
        Some(Self::parse(&info, &UserPlaces))
    }

    /// Reads `/.flatpak-info`'s `[Application] name`, `[Context] filesystems` and
    /// `[System Bus Policy]` (Flatpak writes the permissions in effect there, the user's
    /// `flatpak override`s included).
    pub fn parse(info: &str, places: &dyn Places) -> Self {
        let mut section = "";
        let (mut app, mut filesystems, mut system_talk) = (String::new(), String::new(), Vec::new());
        for line in info.lines().map(str::trim) {
            if let Some(name) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
                section = name;
            } else if let Some((key, value)) = line.split_once('=') {
                match (section, key.trim()) {
                    ("Application", "name") => value.trim().clone_into(&mut app),
                    ("Context", "filesystems") => value.trim().clone_into(&mut filesystems),
                    ("System Bus Policy", name) if matches!(value.trim(), "talk" | "own") => {
                        system_talk.push(name.to_owned());
                    }
                    _ => {}
                }
            }
        }
        let home = places.home();
        let mut shared = vec![
            // The app's own folder on the host, and files the document portal hands it.
            home.join(".var").join("app").join(&app),
            PathBuf::from("/run/flatpak/doc"),
        ];
        let mut grants = Vec::new();
        for entry in filesystems.split(';').map(str::trim).filter(|e| !e.is_empty() && !e.starts_with('!')) {
            let (place, mode) = entry.rsplit_once(':').unwrap_or((entry, "rw"));
            if mode == "ro" {
                continue;
            }
            let (base, sub) = place.split_once('/').unwrap_or((place, ""));
            let path = match base {
                "host" => Some(PathBuf::from("/")),
                // The host's /usr, /etc, /lib… under /run/host, no user folder: nothing to save in.
                "host-os" | "host-etc" => None,
                "home" => Some(home.clone()),
                "~" => Some(home.join(sub)),
                "" => Some(PathBuf::from(place)),
                xdg if xdg.starts_with("xdg-") => {
                    let name = &xdg[4..];
                    let dir = match name {
                        "config" => Some(home.join(".config")),
                        "data" => Some(home.join(".local/share")),
                        "cache" => Some(home.join(".cache")),
                        _ => places.user_dir(name),
                    };
                    dir.map(|d| if sub.is_empty() { d } else { d.join(sub) })
                }
                _ => None,
            };
            if let Some(path) = path {
                shared.push(path);
                grants.push(place.to_owned());
            }
        }
        Self { app, shared, grants, system_talk }
    }

    /// Whether files written under `path` reach the host, where the user can find them.
    pub fn shares(&self, path: &Path) -> bool {
        let path = normal(path);
        // The document portal's files: /run/user/<uid>/doc/….
        let portal = path.strip_prefix("/run/user").ok().and_then(|rest| rest.components().nth(1))
            == Some(Component::Normal("doc".as_ref()));
        portal || self.shared.iter().any(|s| path.starts_with(normal(s)))
    }

    /// What it may write to, as its permissions say it, e.g. `xdg-download`.
    pub fn grants(&self) -> &[String] {
        &self.grants
    }

    /// Whether it may call `name` on the system bus (a `--system-talk-name`, granted by the
    /// manifest or by the user's override). `org.freedesktop.login1.*` covers its subnames.
    pub fn talks_to_system(&self, name: &str) -> bool {
        self.system_talk.iter().any(|granted| {
            granted == name
                || granted.strip_suffix(".*").is_some_and(|prefix| {
                    name.strip_prefix(prefix).is_some_and(|rest| rest.is_empty() || rest.starts_with('.'))
                })
        })
    }
}

/// `path` without `.` and `..`, absolute (from the current folder), symlinks left alone.
fn normal(path: &Path) -> PathBuf {
    let path = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let mut out = PathBuf::new();
    for part in path.components() {
        match part {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fake;

    impl Places for Fake {
        fn home(&self) -> PathBuf {
            PathBuf::from("/home/me")
        }

        fn user_dir(&self, name: &str) -> Option<PathBuf> {
            (name == "download").then(|| PathBuf::from("/home/me/Downloads"))
        }
    }

    const INFO: &str = "[Application]\nname=com.amazynk.Haul\nruntime=runtime/org.freedesktop.Platform/x86_64/25.08\n\n\
        [Context]\nshared=network;ipc;\nfilesystems=xdg-download;~/.mozilla/native-messaging-hosts:create;\
        xdg-config/chromium/NativeMessagingHosts:create;/media/disk:ro;!home;\n";

    #[test]
    #[cfg_attr(windows, ignore = "Flatpak paths are Unix paths")]
    fn shares_only_what_it_was_granted() {
        let sandbox = Sandbox::parse(INFO, &Fake);
        assert_eq!(sandbox.app, "com.amazynk.Haul");
        assert_eq!(
            sandbox.grants(),
            ["xdg-download", "~/.mozilla/native-messaging-hosts", "xdg-config/chromium/NativeMessagingHosts"]
        );
        for shared in [
            "/home/me/Downloads",
            "/home/me/Downloads/iso/a",
            "/home/me/.var/app/com.amazynk.Haul/data",
            "/run/user/1000/doc/a1b2/Films",
        ] {
            assert!(sandbox.shares(Path::new(shared)), "{shared}");
        }
        for private in [
            "/tmp/x",
            "/home/me/Videos",
            "/home/me",
            "/media/disk/films",
            "/home/me/Downloads/../Videos",
            "/run/user/1000/app",
        ] {
            assert!(!sandbox.shares(Path::new(private)), "{private}");
        }
    }

    #[test]
    fn home_and_host_share_everything_under_them() {
        let home = Sandbox::parse("[Application]\nname=x\n[Context]\nfilesystems=home;\n", &Fake);
        assert!(home.shares(Path::new("/home/me/Videos")));
        assert!(!home.shares(Path::new("/srv/files")));
        let host = Sandbox::parse("[Application]\nname=x\n[Context]\nfilesystems=host;\n", &Fake);
        assert!(host.shares(Path::new("/srv/files")));
    }

    #[test]
    fn host_os_shares_no_folders() {
        let os = Sandbox::parse("[Application]\nname=x\n[Context]\nfilesystems=host-os;host-etc;\n", &Fake);
        assert_eq!(os.grants(), [] as [String; 0]);
        for path in ["/srv/files", "/home/me/Videos", "/usr/share", "/etc"] {
            assert!(!os.shares(Path::new(path)), "{path}");
        }
        assert!(os.shares(Path::new("/home/me/.var/app/x/data")), "its own folder still");
    }

    #[test]
    fn reads_the_system_bus_policy() {
        let manifest = Sandbox::parse(INFO, &Fake);
        assert!(!manifest.talks_to_system("org.freedesktop.login1"), "not granted by the manifest");
        let overridden = Sandbox::parse(
            &format!(
                "{INFO}\n[Session Bus Policy]\norg.freedesktop.login1=talk\n\n[System Bus Policy]\n\
                 org.freedesktop.NetworkManager=talk\norg.freedesktop.login1=talk\norg.example.Seen=see\n"
            ),
            &Fake,
        );
        assert!(overridden.talks_to_system("org.freedesktop.login1"));
        assert!(overridden.talks_to_system("org.freedesktop.NetworkManager"));
        assert!(!overridden.talks_to_system("org.example.Seen"), "see isn't talk");
        let wildcard = Sandbox::parse(
            "[Application]\nname=x\n[System Bus Policy]\norg.freedesktop.login1.*=talk\n",
            &Fake,
        );
        assert!(wildcard.talks_to_system("org.freedesktop.login1"));
        assert!(!wildcard.talks_to_system("org.freedesktop.login10"));
    }
}
