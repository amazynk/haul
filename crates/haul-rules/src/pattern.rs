/// Most links one pattern may expand to.
pub const MAX_EXPANSION: usize = 10_000;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PatternError {
    #[error("the pattern expands to more than {MAX_EXPANSION} links")]
    TooMany,
    #[error("bad range `[{0}]`")]
    BadRange(String),
    #[error("unclosed `{{`")]
    Unclosed,
}

/// One piece of a pattern: fixed text or a set of choices.
#[derive(Debug)]
enum Part {
    Text(String),
    Choices(Vec<String>),
}

/// Expands batch patterns: `[001-120]` (zero-padded like the start), `[1-9:2]` (with a step),
/// `[a-z]` and `{a,b,c}`. Several in one link combine every way, leftmost slowest. Brackets
/// that aren't a range (like an IPv6 host) are kept as they are.
pub fn expand(pattern: &str) -> Result<Vec<String>, PatternError> {
    let parts = parse(pattern)?;
    let total = parts.iter().try_fold(1_usize, |n, p| match p {
        Part::Choices(c) => n.checked_mul(c.len()).filter(|&n| n <= MAX_EXPANSION),
        Part::Text(_) => Some(n),
    });
    if total.is_none() {
        return Err(PatternError::TooMany);
    }
    let mut out = vec![String::new()];
    for part in &parts {
        out = match part {
            Part::Text(t) => out.into_iter().map(|s| s + t).collect(),
            Part::Choices(choices) => {
                out.iter().flat_map(|s| choices.iter().map(move |c| format!("{s}{c}"))).collect()
            }
        };
    }
    Ok(out)
}

fn parse(pattern: &str) -> Result<Vec<Part>, PatternError> {
    let mut parts = Vec::new();
    let mut text = String::new();
    let mut rest = pattern;
    while let Some(c) = rest.chars().next() {
        let choices = match c {
            '[' => rest.find(']').and_then(|end| range(&rest[1..end]).transpose().map(|r| (r, end))),
            '{' => {
                let end = rest.find('}').ok_or(PatternError::Unclosed)?;
                Some((Ok(rest[1..end].split(',').map(str::to_owned).collect()), end))
            }
            _ => None,
        };
        if let Some((choices, end)) = choices {
            parts.push(Part::Text(std::mem::take(&mut text)));
            parts.push(Part::Choices(choices?));
            rest = &rest[end + 1..];
        } else {
            text.push(c);
            rest = &rest[c.len_utf8()..];
        }
    }
    parts.push(Part::Text(text));
    Ok(parts)
}

/// `Ok(None)` when `spec` isn't a range at all.
fn range(spec: &str) -> Result<Option<Vec<String>>, PatternError> {
    let (bounds, step) = match spec.split_once(':') {
        Some((b, s)) => (b, Some(s)),
        None => (spec, None),
    };
    let Some((from, to)) = bounds.split_once('-') else { return Ok(None) };
    let bad = || PatternError::BadRange(spec.to_owned());
    let step = match step {
        Some(s) => s.parse::<usize>().ok().filter(|&s| s > 0).ok_or_else(bad)?,
        None => 1,
    };
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    if digits(from) && digits(to) {
        let (a, b) = (from.parse::<u64>().map_err(|_| bad())?, to.parse::<u64>().map_err(|_| bad())?);
        if a > b {
            return Err(bad());
        }
        if (b - a) / step as u64 >= MAX_EXPANSION as u64 {
            return Err(PatternError::TooMany);
        }
        let width = if from.starts_with('0') && from.len() > 1 { from.len() } else { 0 };
        return Ok(Some((a..=b).step_by(step).map(|n| format!("{n:0width$}")).collect()));
    }
    let letter = |s: &str| {
        let mut chars = s.chars();
        chars.next().filter(|c| c.is_ascii_alphabetic() && chars.next().is_none())
    };
    match (letter(from), letter(to)) {
        (Some(a), Some(b)) if a <= b && a.is_ascii_lowercase() == b.is_ascii_lowercase() => {
            Ok(Some((a..=b).step_by(step).map(String::from).collect()))
        }
        (Some(_), Some(_)) => Err(bad()),
        _ => Ok(None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numeric_ranges_keep_padding() {
        let links = expand("https://x.org/file[001-120].jpg").unwrap();
        assert_eq!(links.len(), 120);
        assert_eq!(links[0], "https://x.org/file001.jpg");
        assert_eq!(links[119], "https://x.org/file120.jpg");
        assert_eq!(expand("a[8-10]").unwrap(), ["a8", "a9", "a10"]);
        assert_eq!(expand("a[0-6:3]").unwrap(), ["a0", "a3", "a6"]);
    }

    #[test]
    fn letters_and_choices_combine() {
        assert_eq!(
            expand("{x,y}[a-b].{iso,sig}").unwrap(),
            ["xa.iso", "xa.sig", "xb.iso", "xb.sig", "ya.iso", "ya.sig", "yb.iso", "yb.sig"]
        );
    }

    #[test]
    fn plain_and_ipv6_links_stay() {
        assert_eq!(expand("http://[::1]:8080/a").unwrap(), ["http://[::1]:8080/a"]);
        assert_eq!(expand("https://x.org/a").unwrap(), ["https://x.org/a"]);
    }

    #[test]
    fn refuses_bad_or_huge() {
        assert_eq!(expand("a[9-1]"), Err(PatternError::BadRange("9-1".into())));
        assert_eq!(expand("a[1-5:0]"), Err(PatternError::BadRange("1-5:0".into())));
        assert_eq!(expand("a{b,c"), Err(PatternError::Unclosed));
        assert_eq!(expand("a[0-99999]"), Err(PatternError::TooMany));
        assert_eq!(expand("[0-999][0-99]"), Err(PatternError::TooMany));
    }
}
