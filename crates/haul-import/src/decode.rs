use crate::Error;

/// UTF-8 (with or without BOM) or UTF-16 (BOM, or guessed from a leading ASCII character).
pub(super) fn text(bytes: &[u8]) -> Result<String, Error> {
    let text = if let Some(rest) = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]) {
        String::from_utf8_lossy(rest).into_owned()
    } else if let Some(rest) = bytes.strip_prefix(&[0xFF, 0xFE]) {
        utf16(rest, u16::from_le_bytes)
    } else if let Some(rest) = bytes.strip_prefix(&[0xFE, 0xFF]) {
        utf16(rest, u16::from_be_bytes)
    } else {
        match bytes {
            [first, 0, ..] if *first != 0 => utf16(bytes, u16::from_le_bytes),
            [0, second, ..] if *second != 0 => utf16(bytes, u16::from_be_bytes),
            _ => String::from_utf8_lossy(bytes).into_owned(),
        }
    };
    if text.contains('\0') {
        return Err(Error::Binary);
    }
    Ok(text)
}

fn utf16(bytes: &[u8], unit: fn([u8; 2]) -> u16) -> String {
    let units = bytes.as_chunks::<2>().0.iter().map(|&pair| unit(pair));
    char::decode_utf16(units).map(|c| c.unwrap_or(char::REPLACEMENT_CHARACTER)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utf16_without_bom_is_guessed() {
        let bytes: Vec<u8> = "http://a".encode_utf16().flat_map(u16::to_le_bytes).collect();
        assert_eq!(text(&bytes).unwrap(), "http://a");
    }

    #[test]
    fn lone_surrogate_is_replaced() {
        assert_eq!(text(&[0xFF, 0xFE, 0x00, 0xD8, b'a', 0]).unwrap(), "\u{fffd}a");
    }

    #[test]
    fn invalid_utf8_is_replaced() {
        assert_eq!(text(b"a\xFFb").unwrap(), "a\u{fffd}b");
    }
}
