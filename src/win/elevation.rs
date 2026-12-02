//! Win32 UAC elevation helper, hidden subprocess runner, and whitelisted HKCU/HKLM registry API.
//! Every registry write is read back immediately via `RegQueryValueExW` to verify it took effect.
use serde::{Deserialize, Serialize};
use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::process::CommandExt;
use std::process::Command;
use std::ptr;
use windows_sys::Win32::Foundation::{
    CloseHandle, GetLastError, ERROR_CANCELLED, ERROR_FILE_NOT_FOUND, ERROR_NO_MORE_ITEMS, ERROR_SUCCESS, HANDLE,
};
use windows_sys::Win32::Security::{GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY};
use windows_sys::Win32::System::Registry::{
    RegCloseKey, RegCreateKeyExW, RegDeleteValueW, RegEnumKeyExW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW, HKEY,
    HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_ENUMERATE_SUB_KEYS, KEY_READ, KEY_SET_VALUE, KEY_WRITE, REG_BINARY,
    REG_DWORD, REG_EXPAND_SZ, REG_MULTI_SZ, REG_QWORD, REG_SZ, REG_VALUE_TYPE,
};
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, GetExitCodeProcess, OpenProcessToken, WaitForSingleObject, INFINITE,
};
use windows_sys::Win32::UI::Shell::{ShellExecuteExW, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW};
use windows_sys::Win32::UI::WindowsAndMessaging::SW_HIDE;

const CREATE_NO_WINDOW: u32 = 0x0800_0000;

fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn os_to_wide(s: &OsStr) -> Vec<u16> {
    s.encode_wide().chain(std::iter::once(0)).collect()
}

/// True when the current process token is elevated (Administrator).
pub fn is_elevated() -> bool {
    let mut token: HANDLE = ptr::null_mut();
    // SAFETY: GetCurrentProcess returns a pseudo-handle; token out-ptr is valid local storage.
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 || token.is_null() {
        return false;
    }
    let mut elev = TOKEN_ELEVATION { TokenIsElevated: 0 };
    let mut ret_len = 0u32;
    // SAFETY: `token` is valid for TOKEN_QUERY; `elev` matches TOKEN_ELEVATION size.
    let ok = unsafe {
        GetTokenInformation(
            token,
            TokenElevation,
            (&mut elev as *mut TOKEN_ELEVATION).cast(),
            std::mem::size_of::<TOKEN_ELEVATION>() as u32,
            &mut ret_len,
        )
    } != 0;
    // SAFETY: `token` was opened above and is closed once.
    unsafe { CloseHandle(token) };
    ok && elev.TokenIsElevated != 0
}

/// Quotes one argument for Win32 command-line parsing (`CommandLineToArgvW` rules).
pub fn quote_win_arg(arg: &str) -> String {
    if !arg.is_empty() && !arg.chars().any(|c| c == ' ' || c == '\t' || c == '"') {
        return arg.to_owned();
    }
    let mut out = String::with_capacity(arg.len() + 2);
    out.push('"');
    let mut backslashes = 0usize;
    for ch in arg.chars() {
        if ch == '\\' {
            backslashes += 1;
        } else if ch == '"' {
            for _ in 0..backslashes * 2 + 1 {
                out.push('\\');
            }
            out.push('"');
            backslashes = 0;
        } else {
            for _ in 0..backslashes {
                out.push('\\');
            }
            backslashes = 0;
            out.push(ch);
        }
    }
    for _ in 0..backslashes * 2 {
        out.push('\\');
    }
    out.push('"');
    out
}

/// Spawns the current executable elevated (`runas`, hidden window), waits for completion, and
/// returns its exit code.
pub fn run_elevated_self(args: &[&str]) -> Result<u32, String> {
    let exe = std::env::current_exe().map_err(|e| format!("Could not resolve current exe: {e}"))?;
    let verb = to_wide("runas");
    let file = os_to_wide(exe.as_os_str());
    let joined: String = args.iter().map(|a| quote_win_arg(a)).collect::<Vec<_>>().join(" ");
    let params = to_wide(&joined);

    // SAFETY: all zero-initialized fields are valid defaults for SHELLEXECUTEINFOW.
    let mut sei: SHELLEXECUTEINFOW = unsafe { std::mem::zeroed() };
    sei.cbSize = std::mem::size_of::<SHELLEXECUTEINFOW>() as u32;
    sei.fMask = SEE_MASK_NOCLOSEPROCESS;
    sei.lpVerb = verb.as_ptr();
    sei.lpFile = file.as_ptr();
    sei.lpParameters = params.as_ptr();
    sei.nShow = SW_HIDE;

    // SAFETY: `verb`, `file`, and `params` are NUL-terminated UTF-16 buffers outliving this call.
    if unsafe { ShellExecuteExW(&mut sei) } == 0 {
        // SAFETY: immediate read of Win32 last error after ShellExecuteExW failure.
        let err = unsafe { GetLastError() };
        if err == ERROR_CANCELLED {
            return Err("Elevation was cancelled by the user.".into());
        }
        return Err(format!("Failed to launch elevated helper (Win32 error {err})."));
    }

    if sei.hProcess.is_null() {
        return Err("Elevated helper launched without a waitable process handle.".into());
    }

    // SAFETY: `sei.hProcess` is a live process handle owned by us via SEE_MASK_NOCLOSEPROCESS.
    unsafe { WaitForSingleObject(sei.hProcess, INFINITE) };
    let mut exit_code = 1u32;
    // SAFETY: `sei.hProcess` is valid until CloseHandle below.
    let got_code = unsafe { GetExitCodeProcess(sei.hProcess, &mut exit_code) } != 0;
    // SAFETY: closed exactly once.
    unsafe { CloseHandle(sei.hProcess) };
    if !got_code {
        return Err("Could not read exit code from elevated helper.".into());
    }
    Ok(exit_code)
}

/// Runs a system command with no visible console window, returning `(exit_code, stdout, stderr)`.
pub fn run_hidden(program: &str, args: &[&str]) -> Result<(i32, String, String), String> {
    let out = Command::new(program)
        .args(args)
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map_err(|e| format!("Failed to start {program}: {e}"))?;
    let code = out.status.code().unwrap_or(-1);
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    Ok((code, stdout, stderr))
}

// ---- Whitelisted HKCU / HKLM Win32 Registry API ----

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum RegRoot {
    Hkcu,
    Hklm,
}

impl RegRoot {
    fn hkey(self) -> HKEY {
        match self {
            RegRoot::Hkcu => HKEY_CURRENT_USER,
            RegRoot::Hklm => HKEY_LOCAL_MACHINE,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum RegKind {
    Dword,
    Sz,
    ExpandSz,
    Binary,
    Qword,
    MultiSz,
}

impl RegKind {
    fn from_win32(v: REG_VALUE_TYPE) -> Option<Self> {
        match v {
            REG_DWORD => Some(Self::Dword),
            REG_SZ => Some(Self::Sz),
            REG_EXPAND_SZ => Some(Self::ExpandSz),
            REG_BINARY => Some(Self::Binary),
            REG_QWORD => Some(Self::Qword),
            REG_MULTI_SZ => Some(Self::MultiSz),
            _ => None,
        }
    }

    fn to_win32(self) -> REG_VALUE_TYPE {
        match self {
            Self::Dword => REG_DWORD,
            Self::Sz => REG_SZ,
            Self::ExpandSz => REG_EXPAND_SZ,
            Self::Binary => REG_BINARY,
            Self::Qword => REG_QWORD,
            Self::MultiSz => REG_MULTI_SZ,
        }
    }
}

/// Desired registry value for writing and read-back verification.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RegWriteValue {
    Dword(u32),
    Sz(String),
    ExpandSz(String),
    Binary(Vec<u8>),
    Qword(u64),
    MultiSz(Vec<u8>),
}

impl RegWriteValue {
    pub fn kind(&self) -> RegKind {
        match self {
            Self::Dword(_) => RegKind::Dword,
            Self::Sz(_) => RegKind::Sz,
            Self::ExpandSz(_) => RegKind::ExpandSz,
            Self::Binary(_) => RegKind::Binary,
            Self::Qword(_) => RegKind::Qword,
            Self::MultiSz(_) => RegKind::MultiSz,
        }
    }
}

/// Captured baseline state of one registry value (for exact restore).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RegSnapshotValue {
    pub path: String,
    pub name: String,
    pub existed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<RegKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dword: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bytes: Option<Vec<u8>>,
}

impl RegSnapshotValue {
    pub fn missing(path: &str, name: &str) -> Self {
        Self {
            path: path.to_owned(),
            name: name.to_owned(),
            existed: false,
            kind: None,
            dword: None,
            text: None,
            bytes: None,
        }
    }

    pub fn matches_write(&self, expected: &RegWriteValue) -> bool {
        if !self.existed || self.kind != Some(expected.kind()) {
            return false;
        }
        match expected {
            RegWriteValue::Dword(d) => self.dword == Some(*d),
            RegWriteValue::Sz(s) | RegWriteValue::ExpandSz(s) => self.text.as_deref() == Some(s.as_str()),
            RegWriteValue::Binary(b) | RegWriteValue::MultiSz(b) => self.bytes.as_deref() == Some(b.as_slice()),
            RegWriteValue::Qword(q) => self.bytes.as_deref() == Some(&q.to_le_bytes()[..]),
        }
    }

    pub fn to_write_value(&self) -> Result<RegWriteValue, String> {
        match self.kind {
            Some(RegKind::Dword) => {
                let d = self.dword.ok_or_else(|| format!("Snapshot for {}\\{} missing DWORD data", self.path, self.name))?;
                Ok(RegWriteValue::Dword(d))
            }
            Some(RegKind::Sz) => {
                let s = self.text.clone().unwrap_or_default();
                Ok(RegWriteValue::Sz(s))
            }
            Some(RegKind::ExpandSz) => {
                let s = self.text.clone().unwrap_or_default();
                Ok(RegWriteValue::ExpandSz(s))
            }
            Some(RegKind::Binary) => Ok(RegWriteValue::Binary(self.bytes.clone().unwrap_or_default())),
            Some(RegKind::Qword) => {
                let b = self.bytes.as_deref().unwrap_or(&[]);
                let arr: [u8; 8] = b
                    .try_into()
                    .map_err(|_| format!("Snapshot for {}\\{} has invalid QWORD length", self.path, self.name))?;
                Ok(RegWriteValue::Qword(u64::from_le_bytes(arr)))
            }
            Some(RegKind::MultiSz) => Ok(RegWriteValue::MultiSz(self.bytes.clone().unwrap_or_default())),
            None => Err(format!("Snapshot for {}\\{} has no registry value kind", self.path, self.name)),
        }
    }
}

/// Strict whitelist parser: accepts ONLY `HKCU\...` and `HKLM\...` with a non-empty subkey.
/// Rejects every other hive (`HKCR\`, `HKU\`, `HKCC\`, etc.) or empty subkey.
pub fn parse_reg_path(full: &str) -> Result<(RegRoot, String), String> {
    let trimmed = full.trim();
    let (root, rest) = if trimmed.len() >= 5 && trimmed[..5].eq_ignore_ascii_case(r"HKCU\") {
        (RegRoot::Hkcu, &trimmed[5..])
    } else if trimmed.len() >= 5 && trimmed[..5].eq_ignore_ascii_case(r"HKLM\") {
        (RegRoot::Hklm, &trimmed[5..])
    } else {
        return Err(format!("Unsupported registry path: {full}"));
    };
    let subkey = rest.trim_matches('\\');
    if subkey.is_empty() || subkey.contains('\0') {
        return Err(format!("Unsupported registry path: {full}"));
    }
    Ok((root, subkey.to_owned()))
}

fn decode_utf16_sz(bytes: &[u8]) -> String {
    let mut u16s: Vec<u16> = bytes.as_chunks::<2>().0.iter().map(|&c| u16::from_le_bytes(c)).collect();
    while u16s.last() == Some(&0) {
        u16s.pop();
    }
    String::from_utf16_lossy(&u16s)
}

fn encode_utf16_sz(s: &str) -> Vec<u8> {
    let wide = to_wide(s);
    let mut out = Vec::with_capacity(wide.len() * 2);
    for unit in wide {
        out.extend_from_slice(&unit.to_le_bytes());
    }
    out
}

/// Reads a single registry value under `HKCU\` or `HKLM\`. Missing key/value -> `existed: false`.
pub fn reg_read_value(full_path: &str, name: &str) -> Result<RegSnapshotValue, String> {
    let (root, subkey) = parse_reg_path(full_path)?;
    let subkey_w = to_wide(&subkey);
    let name_w = to_wide(name);
    let mut hkey: HKEY = ptr::null_mut();

    // SAFETY: `subkey_w` is NUL-terminated UTF-16; `hkey` receives the opened handle.
    let open_rc = unsafe { RegOpenKeyExW(root.hkey(), subkey_w.as_ptr(), 0, KEY_READ, &mut hkey) };
    if open_rc == ERROR_FILE_NOT_FOUND {
        return Ok(RegSnapshotValue::missing(full_path, name));
    }
    if open_rc != ERROR_SUCCESS {
        return Err(format!("Could not open {full_path} (Win32 error {open_rc})"));
    }

    let mut reg_type: REG_VALUE_TYPE = 0;
    let mut byte_len: u32 = 0;
    // SAFETY: querying size with null data pointer is documented Win32 usage.
    let q1 = unsafe { RegQueryValueExW(hkey, name_w.as_ptr(), ptr::null(), &mut reg_type, ptr::null_mut(), &mut byte_len) };
    if q1 == ERROR_FILE_NOT_FOUND {
        // SAFETY: closing handle opened above.
        unsafe { RegCloseKey(hkey) };
        return Ok(RegSnapshotValue::missing(full_path, name));
    }
    if q1 != ERROR_SUCCESS {
        // SAFETY: closing handle opened above.
        unsafe { RegCloseKey(hkey) };
        return Err(format!("Could not query {full_path}\\{name} (Win32 error {q1})"));
    }

    let mut buf = vec![0u8; byte_len as usize];
    // SAFETY: `buf` has exact `byte_len` capacity.
    let q2 = unsafe { RegQueryValueExW(hkey, name_w.as_ptr(), ptr::null(), &mut reg_type, buf.as_mut_ptr(), &mut byte_len) };
    // SAFETY: closing handle opened above.
    unsafe { RegCloseKey(hkey) };
    if q2 != ERROR_SUCCESS {
        return Err(format!("Could not read {full_path}\\{name} (Win32 error {q2})"));
    }
    buf.truncate(byte_len as usize);

    let Some(kind) = RegKind::from_win32(reg_type) else {
        return Err(format!("Unsupported registry value type {reg_type} at {full_path}\\{name}"));
    };

    let mut snap = RegSnapshotValue {
        path: full_path.to_owned(),
        name: name.to_owned(),
        existed: true,
        kind: Some(kind),
        dword: None,
        text: None,
        bytes: None,
    };
    match kind {
        RegKind::Dword => {
            if buf.len() >= 4 {
                snap.dword = Some(u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]));
            } else {
                snap.dword = Some(0);
            }
        }
        RegKind::Sz | RegKind::ExpandSz => {
            snap.text = Some(decode_utf16_sz(&buf));
        }
        RegKind::Binary | RegKind::Qword | RegKind::MultiSz => {
            snap.bytes = Some(buf);
        }
    }
    Ok(snap)
}

/// Writes a registry value under `HKCU\` or `HKLM\` and immediately reads it back via
/// `RegQueryValueExW` to guarantee both value and type match.
pub fn reg_write_and_verify(full_path: &str, name: &str, val: &RegWriteValue) -> Result<(), String> {
    let (root, subkey) = parse_reg_path(full_path)?;
    let subkey_w = to_wide(&subkey);
    let name_w = to_wide(name);
    let mut hkey: HKEY = ptr::null_mut();

    // SAFETY: `subkey_w` is NUL-terminated UTF-16; creates/opens key for write+read.
    let create_rc = unsafe {
        RegCreateKeyExW(
            root.hkey(),
            subkey_w.as_ptr(),
            0,
            ptr::null(),
            0,
            KEY_READ | KEY_WRITE,
            ptr::null(),
            &mut hkey,
            ptr::null_mut(),
        )
    };
    if create_rc != ERROR_SUCCESS {
        return Err(format!("Could not open/create {full_path} for writing (Win32 error {create_rc})"));
    }

    let raw: Vec<u8> = match val {
        RegWriteValue::Dword(d) => d.to_le_bytes().to_vec(),
        RegWriteValue::Sz(s) | RegWriteValue::ExpandSz(s) => encode_utf16_sz(s),
        RegWriteValue::Binary(b) | RegWriteValue::MultiSz(b) => b.clone(),
        RegWriteValue::Qword(q) => q.to_le_bytes().to_vec(),
    };
    // SAFETY: `raw` pointer and length match `val.kind()`.
    let set_rc = unsafe { RegSetValueExW(hkey, name_w.as_ptr(), 0, val.kind().to_win32(), raw.as_ptr(), raw.len() as u32) };
    // SAFETY: closing key opened above.
    unsafe { RegCloseKey(hkey) };
    if set_rc != ERROR_SUCCESS {
        return Err(format!("{full_path}\\{name} was not applied (Win32 error {set_rc})"));
    }

    let readback = reg_read_value(full_path, name)?;
    if !readback.matches_write(val) {
        return Err(format!("{full_path}\\{name} was not applied"));
    }
    Ok(())
}

/// Deletes a registry value under `HKCU\` or `HKLM\`. Missing key or missing value counts as `Ok`.
pub fn reg_delete_value(full_path: &str, name: &str) -> Result<(), String> {
    let (root, subkey) = parse_reg_path(full_path)?;
    let subkey_w = to_wide(&subkey);
    let name_w = to_wide(name);
    let mut hkey: HKEY = ptr::null_mut();

    // SAFETY: `subkey_w` is NUL-terminated UTF-16.
    let open_rc = unsafe { RegOpenKeyExW(root.hkey(), subkey_w.as_ptr(), 0, KEY_SET_VALUE, &mut hkey) };
    if open_rc == ERROR_FILE_NOT_FOUND {
        return Ok(());
    }
    if open_rc != ERROR_SUCCESS {
        return Err(format!("Could not open {full_path} to delete {name} (Win32 error {open_rc})"));
    }

    // SAFETY: `hkey` is open with KEY_SET_VALUE; `name_w` is NUL-terminated.
    let del_rc = unsafe { RegDeleteValueW(hkey, name_w.as_ptr()) };
    // SAFETY: closing key opened above.
    unsafe { RegCloseKey(hkey) };
    if del_rc == ERROR_SUCCESS || del_rc == ERROR_FILE_NOT_FOUND {
        Ok(())
    } else {
        Err(format!("Could not delete {full_path}\\{name} (Win32 error {del_rc})"))
    }
}

/// Restores one captured registry snapshot value exactly (deletes when `!existed`).
pub fn reg_restore_value(snap: &RegSnapshotValue) -> Result<(), String> {
    let _ = parse_reg_path(&snap.path)?;
    if !snap.existed {
        return reg_delete_value(&snap.path, &snap.name);
    }
    let write_val = snap.to_write_value()?;
    reg_write_and_verify(&snap.path, &snap.name, &write_val)
}

/// Lists direct subkey names under `full_path` (`HKCU\` or `HKLM\`). Missing key -> empty vec.
pub fn reg_enum_subkeys(full_path: &str) -> Result<Vec<String>, String> {
    let (root, subkey) = parse_reg_path(full_path)?;
    let subkey_w = to_wide(&subkey);
    let mut hkey: HKEY = ptr::null_mut();

    // SAFETY: `subkey_w` is NUL-terminated UTF-16.
    let open_rc = unsafe { RegOpenKeyExW(root.hkey(), subkey_w.as_ptr(), 0, KEY_ENUMERATE_SUB_KEYS, &mut hkey) };
    if open_rc == ERROR_FILE_NOT_FOUND {
        return Ok(Vec::new());
    }
    if open_rc != ERROR_SUCCESS {
        return Err(format!("Could not enumerate subkeys of {full_path} (Win32 error {open_rc})"));
    }

    let mut out = Vec::new();
    let mut idx = 0u32;
    let mut name_buf = [0u16; 256];
    loop {
        let mut len = name_buf.len() as u32;
        // SAFETY: `name_buf` holds `len` UTF-16 units; `hkey` is open for enumeration.
        let rc = unsafe {
            RegEnumKeyExW(
                hkey,
                idx,
                name_buf.as_mut_ptr(),
                &mut len,
                ptr::null(),
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null_mut(),
            )
        };
        if rc == ERROR_NO_MORE_ITEMS {
            break;
        }
        if rc != ERROR_SUCCESS {
            break;
        }
        out.push(String::from_utf16_lossy(&name_buf[..len as usize]));
        idx += 1;
    }
    // SAFETY: closing handle opened above.
    unsafe { RegCloseKey(hkey) };
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_reg_path_whitelists_hkcu_and_hklm_only() {
        assert_eq!(parse_reg_path(r"HKCU\Software\Microsoft\GameBar").unwrap(), (RegRoot::Hkcu, r"Software\Microsoft\GameBar".into()));
        assert_eq!(parse_reg_path(r"hkcu\Control Panel\Mouse").unwrap(), (RegRoot::Hkcu, r"Control Panel\Mouse".into()));
        assert_eq!(
            parse_reg_path(r"HKLM\SYSTEM\CurrentControlSet\Control\GraphicsDrivers").unwrap(),
            (RegRoot::Hklm, r"SYSTEM\CurrentControlSet\Control\GraphicsDrivers".into())
        );

        for bad in [
            r"HKCR\Software\Foo",
            r"HKU\.DEFAULT\Software\Foo",
            r"HKCC\System\Foo",
            r"HKEY_CLASSES_ROOT\Foo",
            r"HKCU\",
            r"HKLM\",
            "",
            r"Software\NoRoot",
        ] {
            let err = parse_reg_path(bad).unwrap_err();
            assert!(err.starts_with("Unsupported registry path"), "expected whitelist rejection for {bad}, got {err}");
        }
    }

    #[test]
    fn quote_win_arg_handles_spaces_and_quotes() {
        assert_eq!(quote_win_arg("--optimizer"), "--optimizer");
        assert_eq!(quote_win_arg("GameMode"), "GameMode");
        assert_eq!(quote_win_arg(r"C:\Program Files\App\a.exe"), r#""C:\Program Files\App\a.exe""#);
    }
}
