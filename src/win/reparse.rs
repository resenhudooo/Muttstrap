//! Win32 helpers for legacy reparse-point detection/unlinking, verified HKCU registry
//! read-back, process exit waiting, and UTC timestamps.
//!
//! Strictly NEVER creates NTFS junctions or reparse points — `unlink_if_reparse_point` only
//! removes pre-existing legacy links so clients always launch from real directories.
use std::ffi::OsStr;
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::path::Path;
use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_FILE_NOT_FOUND, ERROR_PATH_NOT_FOUND, ERROR_SUCCESS, HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows_sys::Win32::Storage::FileSystem::{
    GetFileAttributesW, RemoveDirectoryW, FILE_ATTRIBUTE_REPARSE_POINT, INVALID_FILE_ATTRIBUTES,
};
use windows_sys::Win32::System::Registry::{
    RegCloseKey, RegCreateKeyExW, RegDeleteTreeW, RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW,
    HKEY, HKEY_CURRENT_USER, KEY_READ, KEY_WRITE, REG_DWORD, REG_EXPAND_SZ, REG_OPTION_NON_VOLATILE, REG_SZ,
};
use windows_sys::Win32::System::SystemInformation::GetSystemTime;
use windows_sys::Win32::System::Threading::{
    OpenProcess, TerminateProcess, WaitForSingleObject, PROCESS_SYNCHRONIZE, PROCESS_TERMINATE,
};

fn wide_str(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

fn wide_os(s: &OsStr) -> Vec<u16> {
    s.encode_wide().chain(Some(0)).collect()
}

/// RAII wrapper around an open Win32 registry key handle.
struct RegKey(HKEY);

impl Drop for RegKey {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: `self.0` was obtained from RegCreateKeyExW or RegOpenKeyExW and is closed once.
            unsafe { RegCloseKey(self.0) };
        }
    }
}

/// RAII wrapper around a Win32 kernel handle.
struct OwnedHandle(HANDLE);

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: `self.0` came from OpenProcess and is closed once.
            unsafe { CloseHandle(self.0) };
        }
    }
}

/// True when `path` exists and has `FILE_ATTRIBUTE_REPARSE_POINT (0x0400)` set.
pub fn is_reparse_point(path: &Path) -> bool {
    let wide = wide_os(path.as_os_str());
    // SAFETY: `wide` is NUL-terminated UTF-16 alive for the duration of the call.
    let attrs = unsafe { GetFileAttributesW(wide.as_ptr()) };
    attrs != INVALID_FILE_ATTRIBUTES && (attrs & FILE_ATTRIBUTE_REPARSE_POINT) != 0
}

/// If `path` is a legacy directory junction/reparse point, removes ONLY the link via
/// `RemoveDirectoryW` (leaving the target directory intact). Returns `Ok(true)` if a link was
/// removed, `Ok(false)` if `path` was not a reparse point.
pub fn unlink_if_reparse_point(path: &Path) -> io::Result<bool> {
    if !is_reparse_point(path) {
        return Ok(false);
    }
    let wide = wide_os(path.as_os_str());
    // SAFETY: `wide` is NUL-terminated UTF-16; RemoveDirectoryW on a reparse point removes only the link.
    let ok = unsafe { RemoveDirectoryW(wide.as_ptr()) };
    if ok != 0 {
        Ok(true)
    } else {
        Err(io::Error::last_os_error())
    }
}

/// Queries a `REG_SZ` (or `REG_EXPAND_SZ`) value from an open key.
/// Returns `Ok(None)` when the value does not exist (`ERROR_FILE_NOT_FOUND`).
fn query_key_sz(key: HKEY, name_w: &[u16]) -> Result<Option<String>, u32> {
    let mut reg_type = 0u32;
    let mut byte_len = 0u32;
    // SAFETY: `key` is valid, `name_w` is NUL-terminated, and null data queries the required size.
    let status = unsafe {
        RegQueryValueExW(key, name_w.as_ptr(), std::ptr::null(), &mut reg_type, std::ptr::null_mut(), &mut byte_len)
    };
    if status == ERROR_FILE_NOT_FOUND {
        return Ok(None);
    }
    if status != ERROR_SUCCESS {
        return Err(status);
    }
    if reg_type != REG_SZ && reg_type != REG_EXPAND_SZ {
        return Err(1629); // ERROR_DATATYPE_MISMATCH
    }
    let mut buf = vec![0u16; (byte_len as usize / 2) + 1];
    let mut actual_bytes = (buf.len() * 2) as u32;
    // SAFETY: `buf` has `actual_bytes` capacity and receives UTF-16 characters.
    let status = unsafe {
        RegQueryValueExW(
            key,
            name_w.as_ptr(),
            std::ptr::null(),
            &mut reg_type,
            buf.as_mut_ptr().cast(),
            &mut actual_bytes,
        )
    };
    if status != ERROR_SUCCESS {
        return Err(status);
    }
    let u16_len = (actual_bytes as usize / 2).min(buf.len());
    let slice = &buf[..u16_len];
    let trimmed = slice.iter().rposition(|&c| c != 0).map_or(&[][..], |end| &slice[..=end]);
    Ok(Some(String::from_utf16_lossy(trimmed)))
}

/// Reads a `REG_SZ` / `REG_EXPAND_SZ` value under `HKCU\<subkey>`. Empty `name` reads `(Default)`.
pub fn query_hkcu_sz(subkey: &str, name: &str) -> Option<String> {
    let subkey_w = wide_str(subkey);
    let mut raw: HKEY = std::ptr::null_mut();
    // SAFETY: `subkey_w` is NUL-terminated; handle is wrapped in RegKey immediately.
    let status = unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, subkey_w.as_ptr(), 0, KEY_READ, &mut raw) };
    if status != ERROR_SUCCESS {
        return None;
    }
    let key = RegKey(raw);
    let name_w = wide_str(name);
    query_key_sz(key.0, &name_w).ok().flatten()
}

/// Writes `expected` to `HKCU\<subkey>\<name>` as `REG_SZ` and immediately reads it back to verify.
/// If the read-back disagrees with `expected`, deletes the value via `RegDeleteValueW` and re-reads;
/// returns `Err` if a mismatched/non-LIVE value still persists.
pub fn set_and_verify_hkcu_sz(subkey: &str, name: &str, expected: &str) -> Result<(), String> {
    let subkey_w = wide_str(subkey);
    let mut raw: HKEY = std::ptr::null_mut();
    // SAFETY: `subkey_w` is NUL-terminated; null security attributes use defaults; handle is wrapped in RegKey.
    let status = unsafe {
        RegCreateKeyExW(
            HKEY_CURRENT_USER,
            subkey_w.as_ptr(),
            0,
            std::ptr::null(),
            REG_OPTION_NON_VOLATILE,
            KEY_READ | KEY_WRITE,
            std::ptr::null(),
            &mut raw,
            std::ptr::null_mut(),
        )
    };
    if status != ERROR_SUCCESS {
        return Err(format!("RegCreateKeyExW failed (code {status})"));
    }
    let key = RegKey(raw);
    let name_w = wide_str(name);
    let val_w = wide_str(expected);
    let byte_len = (val_w.len() * std::mem::size_of::<u16>()) as u32;

    // SAFETY: `key.0` is open with KEY_WRITE; `name_w` and `val_w` are NUL-terminated UTF-16 buffers.
    let status = unsafe { RegSetValueExW(key.0, name_w.as_ptr(), 0, REG_SZ, val_w.as_ptr().cast(), byte_len) };
    if status != ERROR_SUCCESS {
        return Err(format!("RegSetValueExW failed (code {status})"));
    }

    match query_key_sz(key.0, &name_w) {
        Ok(Some(actual)) if actual == expected => Ok(()),
        Ok(Some(_)) | Ok(None) | Err(_) => {
            // Mismatch or unreadable after write: delete the value and re-read as fallback.
            // SAFETY: `key.0` is open with KEY_WRITE and `name_w` is NUL-terminated.
            let _ = unsafe { RegDeleteValueW(key.0, name_w.as_ptr()) };
            match query_key_sz(key.0, &name_w) {
                Ok(None) if expected.is_empty() => Ok(()),
                Ok(Some(actual)) if actual == expected => Ok(()),
                Ok(Some(actual)) => Err(format!("registry value persisted after delete: {actual:?}")),
                Ok(None) => Err("registry value missing after write verification".into()),
                Err(code) => Err(format!("RegQueryValueExW re-read failed (code {code})")),
            }
        }
    }
}

/// Deletes a single named value under `HKCU\<subkey>` (succeeds if missing).
pub fn delete_hkcu_value(subkey: &str, name: &str) -> Result<(), String> {
    let subkey_w = wide_str(subkey);
    let mut raw: HKEY = std::ptr::null_mut();
    // SAFETY: `subkey_w` is NUL-terminated; handle is wrapped in RegKey immediately.
    let status = unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, subkey_w.as_ptr(), 0, KEY_WRITE, &mut raw) };
    if status == ERROR_FILE_NOT_FOUND || status == ERROR_PATH_NOT_FOUND {
        return Ok(());
    }
    if status != ERROR_SUCCESS {
        return Err(format!("RegOpenKeyExW failed (code {status})"));
    }
    let key = RegKey(raw);
    let name_w = wide_str(name);
    // SAFETY: `key.0` is open with KEY_WRITE and `name_w` is NUL-terminated.
    let del = unsafe { RegDeleteValueW(key.0, name_w.as_ptr()) };
    if del == ERROR_SUCCESS || del == ERROR_FILE_NOT_FOUND {
        Ok(())
    } else {
        Err(format!("RegDeleteValueW failed (code {del})"))
    }
}

/// Writes a `REG_DWORD` value under `HKCU\<subkey>`, creating the key if needed.
pub fn set_hkcu_dword(subkey: &str, name: &str, value: u32) -> Result<(), String> {
    let subkey_w = wide_str(subkey);
    let mut raw: HKEY = std::ptr::null_mut();
    // SAFETY: `subkey_w` is NUL-terminated; handle is wrapped in RegKey immediately.
    let status = unsafe {
        RegCreateKeyExW(
            HKEY_CURRENT_USER,
            subkey_w.as_ptr(),
            0,
            std::ptr::null(),
            REG_OPTION_NON_VOLATILE,
            KEY_WRITE,
            std::ptr::null(),
            &mut raw,
            std::ptr::null_mut(),
        )
    };
    if status != ERROR_SUCCESS {
        return Err(format!("RegCreateKeyExW failed (code {status})"));
    }
    let key = RegKey(raw);
    let name_w = wide_str(name);
    let bytes = value.to_le_bytes();
    // SAFETY: `key.0` is valid with KEY_WRITE; `bytes` holds 4 bytes for REG_DWORD.
    let status = unsafe { RegSetValueExW(key.0, name_w.as_ptr(), 0, REG_DWORD, bytes.as_ptr(), bytes.len() as u32) };
    if status == ERROR_SUCCESS {
        Ok(())
    } else {
        Err(format!("RegSetValueExW DWORD failed (code {status})"))
    }
}

/// Recursively deletes `HKCU\<subkey>`. Succeeds if the key does not exist.
pub fn delete_hkcu_tree(subkey: &str) -> Result<(), String> {
    let subkey_w = wide_str(subkey);
    // SAFETY: `subkey_w` is NUL-terminated; HKEY_CURRENT_USER is a predefined root handle.
    let status = unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, subkey_w.as_ptr()) };
    if status == ERROR_SUCCESS || status == ERROR_FILE_NOT_FOUND || status == ERROR_PATH_NOT_FOUND {
        Ok(())
    } else {
        Err(format!("RegDeleteTreeW failed (code {status})"))
    }
}

/// Waits up to `timeout_ms` for process `pid` to exit.
/// When `terminate_on_timeout` is true and the process is still running after `timeout_ms`,
/// terminates it via `TerminateProcess` and waits briefly for cleanup.
/// Returns `true` if the process is no longer running (or was already gone).
pub fn wait_for_process_exit(pid: u32, timeout_ms: u32, terminate_on_timeout: bool) -> bool {
    if pid == 0 || pid == std::process::id() {
        return true;
    }
    let access = if terminate_on_timeout {
        PROCESS_SYNCHRONIZE | PROCESS_TERMINATE
    } else {
        PROCESS_SYNCHRONIZE
    };
    // SAFETY: plain Win32 call; null handle means process already exited or inaccessible.
    let raw = unsafe { OpenProcess(access, 0, pid) };
    if raw.is_null() {
        return true;
    }
    let handle = OwnedHandle(raw);
    // SAFETY: `handle.0` is a valid process handle with SYNCHRONIZE access.
    let waited = unsafe { WaitForSingleObject(handle.0, timeout_ms) };
    if waited == WAIT_OBJECT_0 {
        return true;
    }
    if waited == WAIT_TIMEOUT && terminate_on_timeout {
        // SAFETY: `handle.0` was opened with PROCESS_TERMINATE when `terminate_on_timeout` is true.
        let terminated = unsafe { TerminateProcess(handle.0, 1) } != 0;
        if terminated {
            // SAFETY: wait briefly for kernel teardown after termination.
            let _ = unsafe { WaitForSingleObject(handle.0, 5_000) };
            return true;
        }
    }
    false
}

/// Current UTC timestamp formatted as `YYYYMMDDTHHMMSSZ` (used for `.stale-*` directories).
pub fn utc_timestamp_compact() -> String {
    // SAFETY: SYSTEMTIME is plain data; GetSystemTime populates all fields.
    let t = unsafe {
        let mut t = std::mem::zeroed();
        GetSystemTime(&mut t);
        t
    };
    format!("{:04}{:02}{:02}T{:02}{:02}{:02}Z", t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond)
}

/// Current UTC timestamp formatted as ISO-8601 `YYYY-MM-DDTHH:MM:SSZ`.
pub fn utc_timestamp_iso8601() -> String {
    // SAFETY: SYSTEMTIME is plain data; GetSystemTime populates all fields.
    let t = unsafe {
        let mut t = std::mem::zeroed();
        GetSystemTime(&mut t);
        t
    };
    format!("{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z", t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn channel_lock_write_and_read_back_hkcu() {
        let subkey = format!(r"Software\MuttstrapTest\Channel_{}", std::process::id());
        let _ = delete_hkcu_tree(&subkey);

        // Write a non-empty value, verify read-back, then blank it to "" (LIVE lock) and verify.
        set_and_verify_hkcu_sz(&subkey, "www.roblox.com", "zcanary").unwrap();
        assert_eq!(query_hkcu_sz(&subkey, "www.roblox.com").as_deref(), Some("zcanary"));

        set_and_verify_hkcu_sz(&subkey, "www.roblox.com", "").unwrap();
        assert_eq!(query_hkcu_sz(&subkey, "www.roblox.com").as_deref(), Some(""));

        set_and_verify_hkcu_sz(&subkey, "www.roblox.cn", "").unwrap();
        assert_eq!(query_hkcu_sz(&subkey, "www.roblox.cn").as_deref(), Some(""));

        set_hkcu_dword(&subkey, "NoModify", 1).unwrap();

        delete_hkcu_tree(&subkey).unwrap();
        assert_eq!(query_hkcu_sz(&subkey, "www.roblox.com"), None);
        // Deleting a missing key is a clean no-op.
        delete_hkcu_tree(&subkey).unwrap();
    }

    #[test]
    fn normal_directory_is_not_reparse_point() {
        let dir = std::env::temp_dir().join(format!("muttstrap-reparse-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        assert!(!is_reparse_point(&dir));
        assert!(!unlink_if_reparse_point(&dir).unwrap());
        assert!(dir.is_dir(), "normal directory must stay untouched");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn utc_timestamps_are_well_formed() {
        let compact = utc_timestamp_compact();
        assert_eq!(compact.len(), 16, "{compact}");
        assert!(compact.ends_with('Z') && compact.as_bytes()[8] == b'T');
        let iso = utc_timestamp_iso8601();
        assert_eq!(iso.len(), 20, "{iso}");
        assert!(iso.ends_with('Z') && iso.as_bytes()[10] == b'T');
    }
}
