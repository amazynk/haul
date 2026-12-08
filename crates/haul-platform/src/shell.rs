//! Windows: Haul as a handler for `magnet:` links and `.torrent` files, registered per user by
//! the installer. Elsewhere the desktop file (Linux) and Info.plist (macOS) declare this, so
//! these are no-ops.

use std::{io, path::Path};

/// Registers `exe "%1"` for `magnet:` and `.torrent`, and lists Haul in Default Apps. An
/// existing `magnet:` handler or `.torrent` default is left alone; the user picks in Settings.
pub fn register_handlers(exe: &Path) -> io::Result<()> {
    imp::register(exe)
}

/// Removes everything [`register_handlers`] wrote.
pub fn unregister_handlers() -> io::Result<()> {
    imp::unregister()
}

#[cfg(windows)]
mod imp {
    use std::{io, path::Path};

    use winreg::{RegKey, enums::HKEY_CURRENT_USER};

    const CLASSES: &str = r"Software\Classes";
    const MAGNET_PROGID: &str = "Haul.magnet";
    const TORRENT_PROGID: &str = "Haul.torrent";
    const CAPABILITIES: &str = r"Software\Haul\Capabilities";
    const REGISTERED: &str = r"Software\RegisteredApplications";

    pub(super) fn register(exe: &Path) -> io::Result<()> {
        let user = RegKey::predef(HKEY_CURRENT_USER);
        let (classes, _) = user.create_subkey(CLASSES)?;
        let command = format!("\"{}\" \"%1\"", exe.display());
        let icon = format!("\"{}\",0", exe.display());

        let (magnet, _) = classes.create_subkey(MAGNET_PROGID)?;
        magnet.set_value("", &"Magnet link")?;
        magnet.set_value("URL Protocol", &"")?;
        prog_id(&magnet, &command, &icon)?;
        let (torrent, _) = classes.create_subkey(TORRENT_PROGID)?;
        torrent.set_value("", &"Torrent file")?;
        prog_id(&torrent, &command, &icon)?;

        if RegKey::predef(winreg::enums::HKEY_CLASSES_ROOT).open_subkey("magnet").is_err() {
            let (scheme, _) = classes.create_subkey("magnet")?;
            scheme.set_value("", &"URL:Magnet link")?;
            scheme.set_value("URL Protocol", &"")?;
            prog_id(&scheme, &command, &icon)?;
        }
        let (ext, _) = classes.create_subkey(".torrent")?;
        ext.create_subkey("OpenWithProgids")?.0.set_value(TORRENT_PROGID, &"")?;
        if ext.get_value::<String, _>("").is_err() {
            ext.set_value("", &TORRENT_PROGID)?;
            ext.set_value("Content Type", &"application/x-bittorrent")?;
        }

        let (caps, _) = user.create_subkey(CAPABILITIES)?;
        caps.set_value("ApplicationName", &"Haul")?;
        caps.set_value("ApplicationDescription", &"Fast multi-connection downloads and torrents")?;
        caps.create_subkey("URLAssociations")?.0.set_value("magnet", &MAGNET_PROGID)?;
        caps.create_subkey("FileAssociations")?.0.set_value(".torrent", &TORRENT_PROGID)?;
        user.create_subkey(REGISTERED)?.0.set_value("Haul", &CAPABILITIES)
    }

    fn prog_id(key: &RegKey, command: &str, icon: &str) -> io::Result<()> {
        key.create_subkey("DefaultIcon")?.0.set_value("", &icon)?;
        key.create_subkey(r"shell\open\command")?.0.set_value("", &command)
    }

    pub(super) fn unregister() -> io::Result<()> {
        let user = RegKey::predef(HKEY_CURRENT_USER);
        let classes = user.open_subkey_with_flags(CLASSES, winreg::enums::KEY_ALL_ACCESS)?;
        for key in [MAGNET_PROGID, TORRENT_PROGID] {
            ignore_missing(classes.delete_subkey_all(key))?;
        }
        // Only our own `magnet` scheme key: its command runs haul.
        let ours = classes
            .open_subkey(r"magnet\shell\open\command")
            .and_then(|k| k.get_value::<String, _>(""))
            .is_ok_and(|c| c.to_ascii_lowercase().contains("haul.exe"));
        if ours {
            ignore_missing(classes.delete_subkey_all("magnet"))?;
        }
        if let Ok(ext) = classes.open_subkey_with_flags(".torrent", winreg::enums::KEY_ALL_ACCESS) {
            if let Ok(progids) = ext.open_subkey_with_flags("OpenWithProgids", winreg::enums::KEY_SET_VALUE) {
                ignore_missing(progids.delete_value(TORRENT_PROGID))?;
            }
            if ext.get_value::<String, _>("").is_ok_and(|v| v == TORRENT_PROGID) {
                ignore_missing(ext.delete_value(""))?;
            }
        }
        ignore_missing(user.delete_subkey_all(r"Software\Haul"))?;
        if let Ok(registered) = user.open_subkey_with_flags(REGISTERED, winreg::enums::KEY_SET_VALUE) {
            ignore_missing(registered.delete_value("Haul"))?;
        }
        Ok(())
    }

    fn ignore_missing(result: io::Result<()>) -> io::Result<()> {
        match result {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        }
    }
}

#[cfg(not(windows))]
mod imp {
    use std::{io, path::Path};

    #[expect(clippy::unnecessary_wraps, reason = "the Windows version can fail")]
    pub(super) fn register(_exe: &Path) -> io::Result<()> {
        Ok(())
    }

    #[expect(clippy::unnecessary_wraps, reason = "the Windows version can fail")]
    pub(super) fn unregister() -> io::Result<()> {
        Ok(())
    }
}
