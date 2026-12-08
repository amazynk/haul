//! Windows: browsers find the manifest through a per-user registry key.

use std::{io, path::Path};

use winreg::{RegKey, enums::HKEY_CURRENT_USER};

use crate::{Browser, ids::NATIVE_HOST};

fn key(browser: Browser) -> String {
    let vendor = match browser {
        Browser::Chrome => r"Google\Chrome",
        Browser::Chromium => "Chromium",
        Browser::Brave => r"BraveSoftware\Brave-Browser",
        Browser::Edge => r"Microsoft\Edge",
        Browser::Vivaldi => "Vivaldi",
        Browser::Firefox => "Mozilla",
    };
    format!(r"Software\{vendor}\NativeMessagingHosts\{NATIVE_HOST}")
}

pub(crate) fn register(browser: Browser, manifest: &Path) -> io::Result<()> {
    let path = manifest.to_str().ok_or_else(|| io::Error::other("manifest path isn't UTF-8"))?;
    let (key, _) = RegKey::predef(HKEY_CURRENT_USER).create_subkey(key(browser))?;
    key.set_value("", &path)
}

pub(crate) fn unregister(browser: Browser) -> io::Result<()> {
    match RegKey::predef(HKEY_CURRENT_USER).delete_subkey_all(key(browser)) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}
