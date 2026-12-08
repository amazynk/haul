use crate::{Collector, is_supported};

/// FDM's CSV export. Its columns aren't documented, so they are found by their header names;
/// without a header the first URL-looking cell of each row is used.
pub(super) fn parse(text: &str, out: &mut Collector) {
    let mut lines = text.lines().map(str::trim).filter(|l| !l.is_empty());
    let Some(first) = lines.next() else {
        return;
    };
    let separator = separator(first);
    let first_cells = cells(first, separator);
    let columns = Columns::from_header(&first_cells);
    if columns.is_none() {
        add_row(&first_cells, None, out);
    }
    for line in lines {
        add_row(&cells(line, separator), columns.as_ref(), out);
    }
}

/// A header row naming a URL column.
pub(super) fn is_header(line: &str) -> bool {
    Columns::from_header(&cells(line, separator(line))).is_some()
}

#[derive(Debug)]
struct Columns {
    url: usize,
    page: Option<usize>,
    dir: Option<usize>,
    name: Option<usize>,
}

impl Columns {
    fn from_header(cells: &[String]) -> Option<Self> {
        if cells.len() < 2 || cells.iter().any(|c| is_supported(c)) {
            return None;
        }
        let names: Vec<String> = cells.iter().map(|c| c.to_lowercase()).collect();
        let position = |pred: &dyn Fn(&str) -> bool| names.iter().position(|n| pred(n));
        Some(Self {
            url: position(&|n| (n.contains("url") || n.contains("link")) && !n.contains("page"))?,
            page: position(&|n| n.contains("page")),
            dir: position(&|n| n.contains("folder") || n.contains("directory")),
            name: position(&|n| n.contains("name") && !n.contains("url") && !n.contains("package")),
        })
    }
}

fn add_row(cells: &[String], columns: Option<&Columns>, out: &mut Collector) {
    let Some(columns) = columns else {
        let url = cells.iter().find(|c| is_supported(c)).or(cells.first());
        out.add(url.map_or("", String::as_str), None, None, Vec::new());
        return;
    };
    let cell = |i: Option<usize>| i.and_then(|i| cells.get(i)).map(String::as_str).filter(|c| !c.is_empty());
    let headers = cell(columns.page)
        .filter(|page| is_supported(page))
        .map_or_default(|page| vec![("Referer".to_owned(), page.to_owned())]);
    out.add(cell(Some(columns.url)).unwrap_or_default(), cell(columns.dir), cell(columns.name), headers);
}

fn separator(line: &str) -> char {
    if line.contains(';') && !line.contains(',') { ';' } else { ',' }
}

/// One CSV row; quoted cells may contain the separator and `""`.
fn cells(line: &str, separator: char) -> Vec<String> {
    let mut cells = Vec::new();
    let mut cell = String::new();
    let mut quoted = false;
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '"' if quoted && chars.peek() == Some(&'"') => {
                chars.next();
                cell.push('"');
            }
            '"' => quoted = !quoted,
            c if c == separator && !quoted => cells.push(std::mem::take(&mut cell).trim().to_owned()),
            c => cell.push(c),
        }
    }
    cells.push(cell.trim().to_owned());
    cells
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::cells;
    use crate::{Format, parse};

    #[test]
    fn fdm_csv_with_header() {
        let text = "\
\"File name\",\"URL\",\"Web page URL\",\"Folder\",\"Size\"
\"a, b.zip\",\"https://cdn.example/a%2C%20b.zip\",\"https://example.com/page\",\"D:\\Downloads\",\"1024\"
\"x.bin\",\"\",\"\",\"\",\"0\"
\"c.iso\",\"ftp://ftp.example/c.iso\",\"\",\"\",\"\"
";
        let import = parse(text, Some("downloads.csv")).unwrap();
        assert_eq!(import.format, Format::Fdm);
        assert_eq!(import.requests.len(), 2);
        assert_eq!(import.skipped, 1);
        let first = &import.requests[0];
        assert_eq!(first.url, "https://cdn.example/a%2C%20b.zip");
        assert_eq!(first.dir.as_deref(), Some(Path::new("D:\\Downloads")));
        assert_eq!(first.headers, [("Referer".to_owned(), "https://example.com/page".to_owned())]);
        assert_eq!(first.name.as_deref(), Some("a, b.zip"));
        assert_eq!(import.requests[1].headers, Vec::new());
    }

    #[test]
    fn fdm_csv_without_header() {
        let import = parse("file.zip;https://a.example/file.zip;100\n", Some("list.csv")).unwrap();
        assert_eq!(import.requests[0].url, "https://a.example/file.zip");
    }

    #[test]
    fn fdm_plain_text_export_is_a_url_list() {
        let import = parse("https://a.example/1\nhttps://a.example/2\n", Some("fdm-export.txt")).unwrap();
        assert_eq!(import.format, Format::UrlList);
        assert_eq!(import.requests.len(), 2);
    }

    #[test]
    fn csv_quotes() {
        assert_eq!(cells(r#"a,"b,""c""",d"#, ','), ["a", "b,\"c\"", "d"]);
    }
}
