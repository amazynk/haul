//! Embeds the extension and native host IDs from `extension/ids.json`.

use std::{env, error::Error, fs, path::PathBuf};

#[derive(serde::Deserialize)]
struct Ids {
    chrome_id: String,
    firefox_id: String,
    native_host: String,
}

fn main() -> Result<(), Box<dyn Error>> {
    let source = "../../extension/ids.json";
    println!("cargo::rerun-if-changed={source}");
    let ids: Ids = serde_json::from_str(&fs::read_to_string(source)?)?;
    let chrome_ok = ids.chrome_id.len() == 32 && ids.chrome_id.bytes().all(|b| (b'a'..=b'p').contains(&b));
    let host_ok = ids.native_host.split('.').all(|part| {
        !part.is_empty() && part.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
    });
    if !chrome_ok || !host_ok || ids.firefox_id.is_empty() {
        return Err(format!("{source}: malformed IDs").into());
    }
    let code = format!(
        "pub const CHROME_ID: &str = {:?};\npub const FIREFOX_ID: &str = {:?};\npub const NATIVE_HOST: &str = {:?};\n",
        ids.chrome_id, ids.firefox_id, ids.native_host
    );
    fs::write(PathBuf::from(env::var("OUT_DIR")?).join("ids.rs"), code)?;
    Ok(())
}
