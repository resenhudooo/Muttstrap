//! Win32 DPAPI wrapper for user-scoped encryption of secrets at rest (e.g. `accounts.json`).
//! Always sets `CRYPTPROTECT_UI_FORBIDDEN` so Windows never pops a credential dialog,
//! and frees the Win32-allocated output buffer via `LocalFree` on every path.
use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use std::ptr;
use windows_sys::Win32::Foundation::LocalFree;
use windows_sys::Win32::Security::Cryptography::{
    CryptProtectData, CryptUnprotectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB,
};

/// Scope entropy bound into Muttstrap's v1 `accounts.json` DPAPI blobs.
pub const ACCOUNT_ENTROPY: &[u8] = b"Muttstrap.Accounts.v1";

/// RAII guard that releases a Win32 `LocalAlloc`-allocated buffer returned by DPAPI.
struct LocalMem(*mut u8);

impl Drop for LocalMem {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: pointer was allocated by CryptProtectData / CryptUnprotectData and is freed once.
            unsafe {
                LocalFree(self.0.cast());
            }
        }
    }
}

fn make_blob(bytes: &[u8]) -> Result<CRYPT_INTEGER_BLOB, String> {
    let len = u32::try_from(bytes.len()).map_err(|_| "DPAPI buffer exceeds 4 GiB".to_owned())?;
    // Win32 CryptProtectData requires a non-null pbData even when cbData == 0; slice::as_ptr() is always non-null.
    Ok(CRYPT_INTEGER_BLOB { cbData: len, pbData: bytes.as_ptr() as *mut u8 })
}

/// Encrypts `plaintext` with Win32 DPAPI (CurrentUser scope) and returns standard Base64.
/// Never logs plaintext or ciphertext.
pub fn protect(plaintext: &[u8], entropy: Option<&[u8]>) -> Result<String, String> {
    let in_blob = make_blob(plaintext)?;
    let entropy_blob = entropy.map(make_blob).transpose()?;
    let entropy_ptr = entropy_blob.as_ref().map_or(ptr::null(), |b| b as *const CRYPT_INTEGER_BLOB);
    let mut out_blob = CRYPT_INTEGER_BLOB { cbData: 0, pbData: ptr::null_mut() };

    // SAFETY: `in_blob` and optional `entropy_blob` reference valid slices for this synchronous call;
    // `out_blob` is initialized and freed unconditionally via `LocalMem`.
    let ok = unsafe {
        CryptProtectData(
            &in_blob,
            ptr::null(),
            entropy_ptr,
            ptr::null(),
            ptr::null(),
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut out_blob,
        )
    };
    let _guard = LocalMem(out_blob.pbData);
    if ok == 0 {
        return Err("DPAPI CryptProtectData failed".into());
    }
    let slice = if out_blob.cbData == 0 || out_blob.pbData.is_null() {
        &[]
    } else {
        // SAFETY: `CryptProtectData` succeeded and returned `cbData` readable bytes valid until `_guard` drops.
        unsafe { std::slice::from_raw_parts(out_blob.pbData, out_blob.cbData as usize) }
    };
    Ok(STANDARD.encode(slice))
}

/// Decodes standard Base64 and decrypts it with Win32 DPAPI (CurrentUser scope).
/// Never logs ciphertext or plaintext.
pub fn unprotect(b64: &str, entropy: Option<&[u8]>) -> Result<Vec<u8>, String> {
    let raw = STANDARD.decode(b64.trim()).map_err(|_| "DPAPI input is not valid base64".to_owned())?;
    if raw.is_empty() {
        return Err("DPAPI ciphertext is empty".into());
    }
    let in_blob = make_blob(&raw)?;
    let entropy_blob = entropy.map(make_blob).transpose()?;
    let entropy_ptr = entropy_blob.as_ref().map_or(ptr::null(), |b| b as *const CRYPT_INTEGER_BLOB);
    let mut out_blob = CRYPT_INTEGER_BLOB { cbData: 0, pbData: ptr::null_mut() };

    // SAFETY: `in_blob` and optional `entropy_blob` reference valid buffers for this synchronous call;
    // `ppszDataDescr` is null so no description buffer is allocated; `out_blob` is freed via `LocalMem`.
    let ok = unsafe {
        CryptUnprotectData(
            &in_blob,
            ptr::null_mut(),
            entropy_ptr,
            ptr::null(),
            ptr::null(),
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut out_blob,
        )
    };
    let _guard = LocalMem(out_blob.pbData);
    if ok == 0 {
        return Err("DPAPI CryptUnprotectData failed".into());
    }
    let bytes = if out_blob.cbData == 0 || out_blob.pbData.is_null() {
        Vec::new()
    } else {
        // SAFETY: `CryptUnprotectData` succeeded and returned `cbData` readable bytes valid until `_guard` drops.
        unsafe { std::slice::from_raw_parts(out_blob.pbData, out_blob.cbData as usize) }.to_vec()
    };
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dpapi_roundtrip_with_and_without_entropy() {
        let msg = br#"{"selected":1,"accounts":[{"id":1,"name":"test"}]}"#;
        let enc = protect(msg, Some(ACCOUNT_ENTROPY)).expect("protect with entropy");
        assert_ne!(enc.as_bytes(), msg);
        assert_eq!(unprotect(&enc, Some(ACCOUNT_ENTROPY)).expect("unprotect with entropy"), msg);

        let enc_none = protect(msg, None).expect("protect without entropy");
        assert_eq!(unprotect(&enc_none, None).expect("unprotect without entropy"), msg);
    }

    #[test]
    fn dpapi_rejects_wrong_entropy_and_corrupt_data() {
        let enc = protect(b"secret-payload", Some(ACCOUNT_ENTROPY)).expect("protect");
        assert!(unprotect(&enc, None).is_err(), "missing entropy must fail");
        assert!(unprotect(&enc, Some(b"Wrong.Entropy")).is_err(), "wrong entropy must fail");
        assert!(unprotect("!!!not-base64!!!", Some(ACCOUNT_ENTROPY)).is_err());
        assert!(unprotect("", Some(ACCOUNT_ENTROPY)).is_err());
        assert!(unprotect("AAAA", Some(ACCOUNT_ENTROPY)).is_err());
    }

    #[test]
    fn dpapi_handles_empty_plaintext() {
        let enc = protect(b"", Some(ACCOUNT_ENTROPY)).expect("protect empty");
        assert_eq!(unprotect(&enc, Some(ACCOUNT_ENTROPY)).expect("unprotect empty"), b"");
    }
}
