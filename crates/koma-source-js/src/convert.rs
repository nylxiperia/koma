use aes::cipher::{BlockModeDecrypt, KeyInit, KeyIvInit, block_padding::Pkcs7};
use base64::prelude::*;
use encoding_rs::GBK;
use hmac::{Hmac, Mac};
use md5::Md5;
use sha1::Sha1;
use sha2::{Digest, Sha256, Sha512};
use std::fmt::Write;

type Result<T> = std::result::Result<T, &'static str>;

pub enum Output {
    Bytes(Vec<u8>),
    Text(String),
}

fn decrypt(mut bytes: Vec<u8>, key: &[u8], iv: Option<&[u8]>) -> Result<Vec<u8>> {
    macro_rules! decrypt_with {
        ($cipher:ty) => {
            if let Some(iv) = iv {
                cbc::Decryptor::<$cipher>::new_from_slices(key, iv)
                    .map_err(|_| "invalid CBC key or IV")?
                    .decrypt_padded::<Pkcs7>(&mut bytes)
            } else {
                ecb::Decryptor::<$cipher>::new_from_slice(key)
                    .map_err(|_| "invalid ECB key")?
                    .decrypt_padded::<Pkcs7>(&mut bytes)
            }
        };
    }
    let len = match key.len() {
        16 => decrypt_with!(aes::Aes128),
        24 => decrypt_with!(aes::Aes192),
        32 => decrypt_with!(aes::Aes256),
        _ => return Err("invalid AES key length"),
    }
    .map_err(|_| "invalid ciphertext length or PKCS7 padding")?
    .len();
    bytes.truncate(len);
    Ok(bytes)
}

fn hmac(key: &[u8], value: &[u8], hash: &str) -> Result<Vec<u8>> {
    macro_rules! sign {
        ($digest:ty) => {{
            let mut mac = Hmac::<$digest>::new_from_slice(key).map_err(|_| "invalid HMAC key")?;
            mac.update(value);
            mac.finalize().into_bytes().to_vec()
        }};
    }
    Ok(match hash.to_ascii_lowercase().as_str() {
        "md5" => sign!(Md5),
        "sha1" => sign!(Sha1),
        "sha256" => sign!(Sha256),
        "sha512" => sign!(Sha512),
        _ => return Err("unknown HMAC digest"),
    })
}

pub fn hex(bytes: &[u8]) -> String {
    let mut text = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(text, "{byte:02x}");
    }
    text
}

pub fn convert(
    kind: &str,
    encode: bool,
    mut bytes: Vec<u8>,
    key: &[u8],
    iv: &[u8],
    hash: &str,
    string: bool,
) -> Result<Output> {
    Ok(match (kind, encode) {
        ("utf8", true) => Output::Bytes(bytes),
        ("utf8", false) => Output::Text(String::from_utf8_lossy(&bytes).into_owned()),
        ("gbk", true) => Output::Bytes(GBK.encode(&String::from_utf8_lossy(&bytes)).0.into_owned()),
        ("gbk", false) => Output::Text(GBK.decode(&bytes).0.into_owned()),
        ("base64", true) => Output::Text(BASE64_STANDARD.encode(bytes)),
        ("base64", false) => {
            bytes.retain(|b| !b.is_ascii_whitespace());
            bytes.resize(bytes.len().next_multiple_of(4), b'=');
            Output::Bytes(
                BASE64_STANDARD
                    .decode(bytes)
                    .map_err(|_| "invalid base64")?,
            )
        }
        ("hex", _) => Output::Text(hex(&bytes)),
        ("md5", _) => Output::Bytes(Md5::digest(bytes).to_vec()),
        ("sha1", _) => Output::Bytes(Sha1::digest(bytes).to_vec()),
        ("sha256", _) => Output::Bytes(Sha256::digest(bytes).to_vec()),
        ("sha512", _) => Output::Bytes(Sha512::digest(bytes).to_vec()),
        ("hmac", _) => {
            let digest = hmac(key, &bytes, hash)?;
            if string {
                Output::Text(hex(&digest))
            } else {
                Output::Bytes(digest)
            }
        }
        ("aes-ecb", _) => Output::Bytes(decrypt(bytes, key, None)?),
        ("aes-cbc", _) => Output::Bytes(decrypt(bytes, key, Some(iv))?),
        _ => return Err("unsupported conversion"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(kind: &str, encode: bool, input: &[u8]) -> Result<Vec<u8>> {
        Ok(
            match convert(kind, encode, input.to_vec(), &[], &[], "", false)? {
                Output::Text(s) => s.into_bytes(),
                Output::Bytes(b) => b,
            },
        )
    }

    #[test]
    fn codecs() -> Result<()> {
        let text = "漫画".as_bytes();
        assert_eq!(run("gbk", true, text)?, [0xc2, 0xfe, 0xbb, 0xad]);
        for kind in ["gbk", "utf8", "base64"] {
            assert_eq!(run(kind, false, &run(kind, true, text)?)?, text);
        }
        assert_eq!(run("base64", false, b" Z g\n")?, b"f");
        Ok(())
    }

    #[test]
    fn digests() -> Result<()> {
        for (kind, expected) in [
            ("md5", "900150983cd24fb0d6963f7d28e17f72"),
            ("sha1", "a9993e364706816aba3e25717850c26c9cd0d89d"),
            (
                "sha256",
                "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
            ),
            (
                "sha512",
                concat!(
                    "ddaf35a193617abacc417349ae20413112e6fa4e89a97ea20a9eeee64b55d39a",
                    "2192992a274fc1a836ba3c23a3feebbd454d4423643ce80e2a9ac94fa54ca49f"
                ),
            ),
        ] {
            assert_eq!(hex(&run(kind, true, b"abc")?), expected);
        }
        assert_eq!(
            hex(&hmac(&[0x0b; 20], b"Hi There", "sha256")?),
            "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7"
        );
        Ok(())
    }

    #[test]
    fn aes_modes() -> Result<()> {
        use aes::cipher::BlockModeEncrypt;
        let iv = [5; 16];
        macro_rules! check {
            ($ty:ty,$len:literal) => {{
                let key = [7; $len];
                let mut buf = [0; 16];
                buf[..3].copy_from_slice(b"abc");
                let enc = ecb::Encryptor::<$ty>::new(&key.into())
                    .encrypt_padded::<Pkcs7>(&mut buf, 3)
                    .map_err(|_| "ECB")?;
                assert_eq!(decrypt(enc.to_vec(), &key, None)?, b"abc");
                buf[..3].copy_from_slice(b"abc");
                let enc = cbc::Encryptor::<$ty>::new(&key.into(), &iv.into())
                    .encrypt_padded::<Pkcs7>(&mut buf, 3)
                    .map_err(|_| "CBC")?;
                assert_eq!(decrypt(enc.to_vec(), &key, Some(&iv))?, b"abc");
            }};
        }
        check!(aes::Aes128, 16);
        check!(aes::Aes192, 24);
        check!(aes::Aes256, 32);
        assert!(decrypt(vec![0; 3], &[1; 16], None).is_err());
        Ok(())
    }
}
