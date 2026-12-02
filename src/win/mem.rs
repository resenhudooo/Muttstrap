//! Safe Win32 external process memory wrapper for the Layer 2 Live FastFlag Engine.
//! All Win32 FFI (`OpenProcess`, `ReadProcessMemory`, `WriteProcessMemory`, `VirtualQueryEx`,
//! `VirtualProtectEx`, `CreateToolhelp32Snapshot(TH32CS_SNAPMODULE)`) is isolated here.
use std::ffi::c_void;
use std::mem::size_of;
use std::path::Path;
use std::ptr;
use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::System::Diagnostics::Debug::{ReadProcessMemory, WriteProcessMemory};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Module32FirstW, Module32NextW, MODULEENTRY32W, TH32CS_SNAPMODULE,
    TH32CS_SNAPMODULE32,
};
use windows_sys::Win32::System::Memory::{
    VirtualProtectEx, VirtualQueryEx, MEMORY_BASIC_INFORMATION, MEM_COMMIT, MEM_IMAGE,
    PAGE_EXECUTE_READWRITE, PAGE_GUARD, PAGE_NOACCESS, PAGE_READWRITE, PAGE_WRITECOPY,
    PAGE_EXECUTE_WRITECOPY,
};
use windows_sys::Win32::System::Threading::{
    OpenProcess, PROCESS_QUERY_INFORMATION, PROCESS_VM_OPERATION, PROCESS_VM_READ, PROCESS_VM_WRITE,
};

/// Describes one virtual memory region returned by `VirtualQueryEx`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MemoryRegion {
    pub base: usize,
    pub size: usize,
    pub state: u32,
    pub protect: u32,
    pub kind: u32,
}

impl MemoryRegion {
    /// Committed and neither `PAGE_NOACCESS` nor `PAGE_GUARD`.
    pub fn is_readable(&self) -> bool {
        self.state == MEM_COMMIT && (self.protect & (PAGE_NOACCESS | PAGE_GUARD)) == 0
    }

    /// Writable `MEM_IMAGE` region (where Roblox's static FFlag map pointer normally lives).
    pub fn is_writable_image(&self) -> bool {
        let writable_mask = PAGE_READWRITE | PAGE_WRITECOPY | PAGE_EXECUTE_READWRITE | PAGE_EXECUTE_WRITECOPY;
        self.kind == MEM_IMAGE && (self.protect & writable_mask) != 0
    }
}

/// RAII wrapper around a Win32 process handle (`CloseHandle` on drop).
pub struct ProcessHandle {
    handle: HANDLE,
}

impl ProcessHandle {
    /// Opens `pid` with read-only memory inspection rights (`PROCESS_VM_READ | PROCESS_QUERY_INFORMATION`).
    pub fn open_read(pid: u32) -> Result<Self, String> {
        Self::open_with(pid, PROCESS_VM_READ | PROCESS_QUERY_INFORMATION)
    }

    /// Opens `pid` with read/write memory rights for applying live FastFlags.
    pub fn open_read_write(pid: u32) -> Result<Self, String> {
        Self::open_with(
            pid,
            PROCESS_VM_READ | PROCESS_VM_WRITE | PROCESS_VM_OPERATION | PROCESS_QUERY_INFORMATION,
        )
    }

    fn open_with(pid: u32, access: u32) -> Result<Self, String> {
        if pid == 0 {
            return Err("Invalid PID 0".into());
        }
        // SAFETY: standard Win32 `OpenProcess`; checked for null before wrapping.
        let handle = unsafe { OpenProcess(access, 0, pid) };
        if handle.is_null() {
            return Err(format!("OpenProcess failed for PID {pid}"));
        }
        Ok(Self { handle })
    }

    /// Reads `size` bytes at `addr`. When `allow_partial` is true, returns whatever prefix was read.
    pub fn read_bytes(&self, addr: usize, size: usize, allow_partial: bool) -> Option<Vec<u8>> {
        if size == 0 || addr == 0 {
            return None;
        }
        let mut buf = vec![0u8; size];
        let mut read: usize = 0;
        // SAFETY: `buf` is valid writable memory of length `size`; `self.handle` is a live process handle.
        let ok = unsafe {
            ReadProcessMemory(
                self.handle,
                addr as *const c_void,
                buf.as_mut_ptr() as *mut c_void,
                size,
                &mut read,
            )
        };
        if ok != 0 && read == size {
            Some(buf)
        } else if allow_partial && read > 0 {
            buf.truncate(read);
            Some(buf)
        } else {
            None
        }
    }

    /// Writes `data` at `addr`, temporarily toggling page protection with `VirtualProtectEx` only if needed.
    pub fn write_bytes(&self, addr: usize, data: &[u8]) -> Result<(), String> {
        if data.is_empty() || addr == 0 {
            return Err("Invalid write target".into());
        }
        let mut written: usize = 0;
        // SAFETY: `data` points to `data.len()` readable bytes; `self.handle` has VM write permission.
        let ok = unsafe {
            WriteProcessMemory(
                self.handle,
                addr as *mut c_void,
                data.as_ptr() as *const c_void,
                data.len(),
                &mut written,
            )
        };
        if ok != 0 && written == data.len() {
            return Ok(());
        }

        // Fallback: temporarily grant PAGE_READWRITE, write, and restore original protection.
        let mut old_prot: u32 = 0;
        // SAFETY: restores `old_prot` immediately after the write attempt.
        let prot_ok = unsafe {
            VirtualProtectEx(
                self.handle,
                addr as *const c_void,
                data.len(),
                PAGE_READWRITE,
                &mut old_prot,
            )
        };
        if prot_ok == 0 {
            return Err(format!("WriteProcessMemory & VirtualProtectEx failed at 0x{addr:x}"));
        }
        let mut written2: usize = 0;
        let write_ok = unsafe {
            WriteProcessMemory(
                self.handle,
                addr as *mut c_void,
                data.as_ptr() as *const c_void,
                data.len(),
                &mut written2,
            )
        };
        let mut dummy: u32 = 0;
        unsafe {
            let _ = VirtualProtectEx(self.handle, addr as *const c_void, data.len(), old_prot, &mut dummy);
        }
        if write_ok != 0 && written2 == data.len() {
            Ok(())
        } else {
            Err(format!("WriteProcessMemory failed at 0x{addr:x}"))
        }
    }

    /// Queries the virtual memory region containing `addr`.
    pub fn query_region(&self, addr: usize) -> Option<MemoryRegion> {
        // SAFETY: zero-initialized `MEMORY_BASIC_INFORMATION` populated by `VirtualQueryEx`.
        unsafe {
            let mut mbi: MEMORY_BASIC_INFORMATION = std::mem::zeroed();
            let ret = VirtualQueryEx(
                self.handle,
                addr as *const c_void,
                &mut mbi,
                size_of::<MEMORY_BASIC_INFORMATION>(),
            );
            if ret == 0 {
                return None;
            }
            Some(MemoryRegion {
                base: mbi.BaseAddress as usize,
                size: mbi.RegionSize,
                state: mbi.State,
                protect: mbi.Protect,
                kind: mbi.Type,
            })
        }
    }
}

impl Drop for ProcessHandle {
    fn drop(&mut self) {
        if !self.handle.is_null() {
            // SAFETY: `self.handle` was returned by `OpenProcess` and is closed exactly once.
            unsafe {
                let _ = CloseHandle(self.handle);
            }
            self.handle = ptr::null_mut();
        }
    }
}

/// Finds `(base_address, image_size)` of `module_name` (case-insensitive) inside `pid`.
pub fn module_info(pid: u32, module_name: &str) -> Option<(usize, usize)> {
    // SAFETY: standard Toolhelp module snapshot iteration with guaranteed `CloseHandle`.
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPMODULE | TH32CS_SNAPMODULE32, pid);
        if snap == INVALID_HANDLE_VALUE || snap.is_null() {
            return None;
        }
        let mut entry: MODULEENTRY32W = std::mem::zeroed();
        entry.dwSize = size_of::<MODULEENTRY32W>() as u32;
        let mut result = None;
        if Module32FirstW(snap, &mut entry) != 0 {
            loop {
                let end = entry.szModule.iter().position(|&c| c == 0).unwrap_or(entry.szModule.len());
                let name = String::from_utf16_lossy(&entry.szModule[..end]);
                if name.eq_ignore_ascii_case(module_name) {
                    result = Some((entry.modBaseAddr as usize, entry.modBaseSize as usize));
                    break;
                }
                if Module32NextW(snap, &mut entry) == 0 {
                    break;
                }
            }
        }
        let _ = CloseHandle(snap);
        result
    }
}

/// Extracts `version-<hash>` from a Roblox executable path (`...\version-<hash>\RobloxPlayerBeta.exe`).
pub fn extract_build_from_path(exe_path: &Path) -> Option<String> {
    for comp in exe_path.components() {
        let s = comp.as_os_str().to_string_lossy();
        if s.to_ascii_lowercase().starts_with("version-") && crate::install::is_valid_version_guid(&s) {
            return Some(s.into_owned());
        }
    }
    None
}

/// Extracts the exact running Roblox build GUID (`version-...`) directly from `pid`'s executable image path.
pub fn extract_build_version_from_pid(pid: u32) -> Option<String> {
    let exe = crate::win::process_image(pid)?;
    extract_build_from_path(&exe)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_build_guid_from_roblox_paths() {
        assert_eq!(
            extract_build_from_path(Path::new(
                r"C:\Users\Alex\AppData\Local\Muttstrap\version\version-1a2b3c4d5e6f7a8b\RobloxPlayerBeta.exe"
            )),
            Some("version-1a2b3c4d5e6f7a8b".into())
        );
        assert_eq!(
            extract_build_from_path(Path::new(r"C:\Windows\System32\notepad.exe")),
            None
        );
    }
}
