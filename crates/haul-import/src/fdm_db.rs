use std::{fs, path::Path};

use haul_ipc::AddRequest;
use rusqlite::{Connection, OpenFlags, types::ValueRef};
use serde_json::Value;

use crate::{Collector, Error, is_supported, non_empty};

pub(super) const MAGIC: &[u8] = b"SQLite format 3\0";

/// Field names, lowercase without `_`, in order of preference.
const URL: &[&str] = &["url", "originurl", "sourceurl", "downloadurl", "link", "uri", "fileurl"];
const NAME: &[&str] = &["filename", "outputfilename", "name", "title"];
const DIR: &[&str] = &[
    "outputfolder",
    "targetfolder",
    "downloadfolder",
    "savefolder",
    "folder",
    "directory",
    "savepath",
    "destination",
];
/// Hold the whole file path.
const PATH: &[&str] = &["outputfilepath", "outputpath", "filepath", "localpath", "targetpath", "path"];
const REFERER: &[&str] = &["referer", "referrer", "webpageurl", "webpage", "pageurl", "sourcepage"];

/// FDM's `db.sqlite` (`%LOCALAPPDATA%\Softdeluxe\Free Download Manager`). Its schema isn't
/// documented and changes between versions, so downloads are found by column and JSON field
/// names: tables named like `download` first, every other table only if those hold nothing.
/// FDM may be running, so a copy is read and the original is never opened.
pub(super) fn read(path: &Path, out: &mut Collector) -> Result<(), Error> {
    let copy = tempfile::tempdir()?;
    let db_path = copy.path().join("db.sqlite");
    fs::copy(path, &db_path)?;
    for suffix in ["-wal", "-journal"] {
        let mut side = path.as_os_str().to_owned();
        side.push(suffix);
        if Path::new(&side).is_file() {
            fs::copy(&side, copy.path().join(format!("db.sqlite{suffix}")))?;
        }
    }
    let db = Connection::open_with_flags(&db_path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    let mut tables: Vec<String> = db
        .prepare("SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%'")?
        .query_map([], |row| row.get(0))?
        .collect::<Result<_, _>>()?;
    tables.sort_by_key(|t| !t.to_ascii_lowercase().contains("download"));
    let preferred = tables.iter().filter(|t| t.to_ascii_lowercase().contains("download")).count();
    for (i, table) in tables.iter().enumerate() {
        if i == preferred && !out.requests.is_empty() {
            break;
        }
        read_table(&db, table, out)?;
    }
    Ok(())
}

fn read_table(db: &Connection, table: &str, out: &mut Collector) -> Result<(), Error> {
    let mut statement = db.prepare(&format!("SELECT * FROM \"{}\"", table.replace('"', "\"\"")))?;
    let columns: Vec<String> = statement.column_names().map(key).collect();
    let mut rows = statement.query([])?;
    while let Some(row) = rows.next()? {
        let mut fields = Fields::default();
        for (i, column) in columns.iter().enumerate() {
            let text = match row.get_ref(i)? {
                ValueRef::Text(bytes) | ValueRef::Blob(bytes) => String::from_utf8_lossy(bytes).into_owned(),
                _ => continue,
            };
            if let Ok(json @ (Value::Object(_) | Value::Array(_))) = serde_json::from_str::<Value>(&text) {
                fields.json.push(json);
            } else {
                fields.columns.push((column.clone(), text));
            }
        }
        fields.add(out);
    }
    Ok(())
}

/// One row: its text columns, and whatever JSON documents it holds.
#[derive(Debug, Default)]
struct Fields {
    columns: Vec<(String, String)>,
    json: Vec<Value>,
}

impl Fields {
    /// The first value named in `names` (earlier names win), from columns then JSON.
    fn find(&self, names: &[&str], valid: impl Fn(&str) -> bool) -> Option<String> {
        names.iter().find_map(|name| {
            self.columns
                .iter()
                .find(|(column, value)| column == name && valid(value))
                .map(|(_, value)| value.clone())
                .or_else(|| self.json.iter().find_map(|doc| find_json(doc, name, &valid)))
        })
    }

    fn add(&self, out: &mut Collector) {
        let Some(url) = self.find(URL, |v| is_supported(v.trim())) else {
            if self.find(URL, |v| !v.trim().is_empty()).is_some() {
                out.skip();
            }
            return;
        };
        let not_empty = |v: &str| !v.trim().is_empty();
        let path = self.find(PATH, not_empty);
        let (path_dir, path_name) = path.as_deref().map_or((None, None), split_path);
        let name = self.find(NAME, not_empty).or_else(|| path_name.map(str::to_owned));
        let dir = self.find(DIR, not_empty).or_else(|| path_dir.map(str::to_owned));
        let headers =
            self.find(REFERER, is_supported).map_or_default(|page| vec![("Referer".to_owned(), page)]);
        out.push(AddRequest {
            url: url.trim().to_owned(),
            name: non_empty(name.as_deref()).map(str::to_owned),
            dir: non_empty(dir.as_deref()).map(Into::into),
            headers,
            ..AddRequest::default()
        });
    }
}

fn find_json(value: &Value, name: &str, valid: &impl Fn(&str) -> bool) -> Option<String> {
    match value {
        Value::Object(map) => map
            .iter()
            .find_map(|(k, v)| (key(k) == name).then(|| v.as_str().filter(|s| valid(s))).flatten())
            .map(str::to_owned)
            .or_else(|| map.values().find_map(|v| find_json(v, name, valid))),
        Value::Array(items) => items.iter().find_map(|v| find_json(v, name, valid)),
        _ => None,
    }
}

fn key(name: &str) -> String {
    name.chars().filter(|c| *c != '_' && *c != '-').flat_map(char::to_lowercase).collect()
}

/// A file path, Windows or Unix, into its folder and name.
fn split_path(path: &str) -> (Option<&str>, Option<&str>) {
    match path.trim().rsplit_once(['\\', '/']) {
        Some((dir, name)) => (non_empty(Some(dir)), non_empty(Some(name))),
        None => (None, non_empty(Some(path))),
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use rusqlite::Connection;

    use crate::{Format, read_file};

    /// Shaped like FDM 6's database: plain columns in one table, JSON in another, plus unrelated
    /// tables with URLs that must not be imported. Left open, as by a running FDM, so the last
    /// rows stay in the WAL.
    fn fixture(path: &Path) -> Connection {
        let db = Connection::open(path).unwrap();
        db.execute_batch(
            r#"
            PRAGMA journal_mode = WAL;
            CREATE TABLE settings (key TEXT, value TEXT);
            INSERT INTO settings VALUES ('updateUrl', 'https://fdm.example/update.json');
            CREATE TABLE downloads (id INTEGER PRIMARY KEY, url TEXT, file_name TEXT, output_folder TEXT,
                                    web_page_url TEXT, size INTEGER, state INTEGER);
            INSERT INTO downloads VALUES (1, 'https://cdn.example.com/a.zip', 'a.zip', 'C:\Downloads',
                                          'https://example.com/a', 1024, 3);
            INSERT INTO downloads VALUES (2, 'javascript:void(0)', 'x', NULL, NULL, 0, 0);
            INSERT INTO downloads VALUES (3, 'https://cdn.example.com/a.zip', 'dup.zip', NULL, NULL, 0, 0);
            CREATE TABLE "download ""meta""" (id INTEGER, data BLOB);
            INSERT INTO "download ""meta""" VALUES (4, CAST('{"info": {"originUrl": "ftp://ftp.example.net/b.iso",
                "outputFilePath": "/home/me/Downloads/b.iso", "referrer": "not a url"}}' AS BLOB));
            INSERT INTO "download ""meta""" VALUES (5, '{"state": 1}');
            "#,
        )
        .unwrap();
        db
    }

    #[test]
    fn fdm_database() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("db.sqlite");
        let _fdm = fixture(&path);
        assert!(dir.path().join("db.sqlite-wal").is_file());
        let before = std::fs::read(&path).unwrap();

        let import = read_file(&path).unwrap();
        assert_eq!(import.format, Format::Fdm);
        assert_eq!(import.skipped, 1);
        let urls: Vec<_> = import.requests.iter().map(|r| r.url.as_str()).collect();
        assert_eq!(urls, ["https://cdn.example.com/a.zip", "ftp://ftp.example.net/b.iso"]);
        let a = &import.requests[0];
        assert_eq!(a.name.as_deref(), Some("a.zip"));
        assert_eq!(a.dir.as_deref(), Some(Path::new(r"C:\Downloads")));
        assert_eq!(a.headers, [("Referer".to_owned(), "https://example.com/a".to_owned())]);
        let b = &import.requests[1];
        assert_eq!(b.name.as_deref(), Some("b.iso"));
        assert_eq!(b.dir.as_deref(), Some(Path::new("/home/me/Downloads")));
        assert_eq!(b.headers, Vec::new());
        assert_eq!(std::fs::read(&path).unwrap(), before, "the source is untouched");
    }

    #[test]
    fn other_tables_are_a_fallback() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("db.sqlite");
        let db = Connection::open(&path).unwrap();
        db.execute_batch("CREATE TABLE items (link TEXT, title TEXT); INSERT INTO items VALUES ('https://a.example/x', 'x');")
            .unwrap();
        drop(db);
        let import = read_file(&path).unwrap();
        assert_eq!(import.requests[0].url, "https://a.example/x");
        assert_eq!(import.requests[0].name.as_deref(), Some("x"));
    }
}
