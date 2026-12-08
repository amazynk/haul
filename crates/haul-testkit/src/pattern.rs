//! Content of every served file is a pure function of the offset, so data can be checked without storing it.

pub fn byte_at(offset: u64) -> u8 {
    offset.wrapping_mul(0x9E37_79B9_7F4A_7C15).to_be_bytes()[0]
}

pub fn fill(start: u64, buf: &mut [u8]) {
    for (b, offset) in buf.iter_mut().zip(start..) {
        *b = byte_at(offset);
    }
}

/// First offset whose byte differs from the pattern.
pub fn first_mismatch(start: u64, data: &[u8]) -> Option<u64> {
    data.iter().zip(start..).find(|&(&b, off)| b != byte_at(off)).map(|(_, off)| off)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip() {
        let mut buf = vec![0; 4096];
        fill(12_345, &mut buf);
        assert_eq!(first_mismatch(12_345, &buf), None);
        buf[100] ^= 1;
        assert_eq!(first_mismatch(12_345, &buf), Some(12_445));
    }
}
