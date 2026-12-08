use haul_types::ByteRange;

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Requested {
    Full,
    Partial(ByteRange),
    Unsatisfiable,
}

/// Parses a single-range `Range` header; multi-range requests are served in full.
pub(crate) fn parse(header: Option<&str>, size: u64) -> Requested {
    let Some(spec) = header.and_then(|h| h.strip_prefix("bytes=")) else {
        return Requested::Full;
    };
    if spec.contains(',') {
        return Requested::Full;
    }
    let Some((first, last)) = spec.split_once('-') else {
        return Requested::Unsatisfiable;
    };
    let bounds = match (first.trim(), last.trim()) {
        ("", suffix) => suffix.parse::<u64>().ok().map(|n| (size.saturating_sub(n), size)),
        (start, "") => start.parse().ok().map(|s| (s, size)),
        (start, end) => {
            start.parse().ok().zip(end.parse::<u64>().ok()).map(|(s, e)| (s, e.saturating_add(1).min(size)))
        }
    };
    match bounds.and_then(|(s, e)| ByteRange::new(s, e)) {
        Some(r) if r.start() < size && !r.is_empty() => Requested::Partial(r),
        _ => Requested::Unsatisfiable,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn partial(s: u64, e: u64) -> Requested {
        Requested::Partial(ByteRange::new(s, e).unwrap())
    }

    #[test]
    fn forms() {
        assert_eq!(parse(None, 100), Requested::Full);
        assert_eq!(parse(Some("bytes=0-9"), 100), partial(0, 10));
        assert_eq!(parse(Some("bytes=90-"), 100), partial(90, 100));
        assert_eq!(parse(Some("bytes=-10"), 100), partial(90, 100));
        assert_eq!(parse(Some("bytes=50-500"), 100), partial(50, 100));
        assert_eq!(parse(Some("bytes=0-1,5-6"), 100), Requested::Full);
    }

    #[test]
    fn unsatisfiable() {
        assert_eq!(parse(Some("bytes=100-"), 100), Requested::Unsatisfiable);
        assert_eq!(parse(Some("bytes=9-3"), 100), Requested::Unsatisfiable);
        assert_eq!(parse(Some("bytes=x-"), 100), Requested::Unsatisfiable);
    }
}
