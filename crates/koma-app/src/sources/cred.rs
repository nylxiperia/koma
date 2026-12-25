//! Current-user DPAPI envelope for Windows source credentials.
use base64::prelude::*;
use koma_core::{CoreError, CoreResult};
use serde_json::Value;
use windows::Win32::{
    Foundation::{HLOCAL, LocalFree},
    Security::Cryptography::{
        CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData, CryptUnprotectData,
    },
};

const MARKER: &str = "__koma_dpapi_v1";

fn storage_error(error: impl std::fmt::Display) -> CoreError {
    CoreError::Storage(format!("DPAPI: {error}"))
}

pub(super) fn protect(value: &Value) -> CoreResult<Value> {
    let mut json = serde_json::to_vec(value).map_err(storage_error)?;
    let encrypted = dpapi(&mut json, true);
    secure_zero(&mut json);
    Ok(serde_json::json!({(MARKER): BASE64_STANDARD.encode(encrypted?)}))
}

#[allow(unsafe_code)]
fn secure_zero(bytes: &mut [u8]) {
    use std::sync::atomic::{Ordering, compiler_fence};
    for byte in bytes {
        // SAFETY: each pointer comes from an exclusive live byte in the DPAPI buffer.
        unsafe { std::ptr::write_volatile(byte, 0) };
    }
    compiler_fence(Ordering::SeqCst);
}

pub(super) fn wrapped(value: &Value) -> bool {
    value
        .as_object()
        .is_some_and(|obj| obj.len() == 1 && obj.contains_key(MARKER))
}

pub(super) fn unprotect(value: &Value) -> CoreResult<Value> {
    let encoded = &value[MARKER];
    let encoded = encoded
        .as_str()
        .ok_or_else(|| storage_error("invalid envelope"))?;
    let mut encrypted = BASE64_STANDARD.decode(encoded).map_err(storage_error)?;
    let mut json = dpapi(&mut encrypted, false)?;
    let result = serde_json::from_slice(&json).map_err(storage_error);
    secure_zero(&mut json);
    result
}

#[allow(unsafe_code)]
fn dpapi(bytes: &mut [u8], protect: bool) -> CoreResult<Vec<u8>> {
    let input = CRYPT_INTEGER_BLOB {
        cbData: u32::try_from(bytes.len()).map_err(storage_error)?,
        pbData: bytes.as_mut_ptr(),
    };
    let mut output = CRYPT_INTEGER_BLOB::default();
    let flags = CRYPTPROTECT_UI_FORBIDDEN;
    // SAFETY: input describes a live slice with a checked length. DPAPI writes
    // to our exclusive output descriptor synchronously and retains no pointers.
    unsafe {
        if protect {
            CryptProtectData(
                &raw const input,
                None,
                None,
                None,
                None,
                flags,
                &raw mut output,
            )
        } else {
            CryptUnprotectData(
                &raw const input,
                None,
                None,
                None,
                None,
                flags,
                &raw mut output,
            )
        }
    }
    .map_err(storage_error)?;
    if output.pbData.is_null() {
        return Err(storage_error("empty result"));
    }
    // SAFETY: successful DPAPI calls return an owned LocalAlloc buffer of
    // cbData initialized bytes. Copy and wipe it before freeing exactly once.
    unsafe {
        let data = std::slice::from_raw_parts_mut(output.pbData, output.cbData as usize);
        let mut result = data.to_vec();
        secure_zero(data);
        if !LocalFree(Some(HLOCAL(output.pbData.cast()))).0.is_null() {
            secure_zero(&mut result);
            return Err(storage_error("LocalFree failed"));
        }
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn wipes_every_plaintext_byte() {
        let mut bytes = *b"password";
        super::secure_zero(&mut bytes);
        assert_eq!(bytes, [0; 8]);
    }
}
