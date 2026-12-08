//! HLS clear-key AES-128: CBC with PKCS#7 padding (RFC 8216 §5.2).

use aes::cipher::{BlockModeDecrypt, KeyIvInit, block_padding::Pkcs7};

use crate::Error;

type Decryptor = cbc::Decryptor<aes::Aes128>;

/// Without an explicit IV, the segment's media sequence number is the IV.
pub(crate) fn iv_for(iv: Option<[u8; 16]>, sequence: u64) -> [u8; 16] {
    iv.unwrap_or_else(|| u128::from(sequence).to_be_bytes())
}

pub(crate) fn decrypt(key: &[u8], iv: [u8; 16], data: &[u8]) -> Result<Vec<u8>, Error> {
    let key: [u8; 16] =
        key.try_into().map_err(|_| Error::Unsupported("AES-128 key isn't 16 bytes".into()))?;
    let mut buf = data.to_vec();
    let len = Decryptor::new(&key.into(), &iv.into())
        .decrypt_padded::<Pkcs7>(&mut buf)
        .map_err(|_| Error::Unsupported("segment didn't decrypt (wrong key?)".into()))?
        .len();
    buf.truncate(len);
    Ok(buf)
}

#[cfg(test)]
mod tests {
    use aes::cipher::BlockModeEncrypt;

    use super::*;

    #[test]
    fn round_trip_with_sequence_iv() {
        let key = [7u8; 16];
        let iv = iv_for(None, 258);
        assert_eq!(&iv[14..], [1, 2]);
        let plain = b"0123456789abcdefXYZ".to_vec();
        let sealed =
            cbc::Encryptor::<aes::Aes128>::new(&key.into(), &iv.into()).encrypt_padded_vec::<Pkcs7>(&plain);
        assert_eq!(decrypt(&key, iv, &sealed).unwrap(), plain);
        assert!(decrypt(&[0; 16], iv, &sealed).is_err() || decrypt(&[0; 16], iv, &sealed).unwrap() != plain);
        assert!(decrypt(&[0; 15], iv, &sealed).is_err());
    }
}
