//! COM `IShellLinkW` + `IPersistFile` wrapper for creating and removing Windows `.lnk` shortcuts.
//! Uses `windows_sys::Win32::System::Com` directly so no extra crates are needed.
use std::ffi::c_void;
use std::os::windows::ffi::OsStrExt;
use std::path::Path;
use std::ptr;
use windows_sys::core::{GUID, HRESULT};
use windows_sys::Win32::Foundation::{RPC_E_CHANGED_MODE, S_FALSE, S_OK};
use windows_sys::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED,
};

/// `CLSID_ShellLink` = `{00021401-0000-0000-C000-000000000046}`
const CLSID_SHELL_LINK: GUID = GUID::from_u128(0x00021401_0000_0000_c000_000000000046);
/// `IID_IShellLinkW` = `{000214F9-0000-0000-C000-000000000046}`
const IID_ISHELL_LINK_W: GUID = GUID::from_u128(0x000214f9_0000_0000_c000_000000000046);
/// `IID_IPersistFile` = `{0000010b-0000-0000-C000-000000000046}`
const IID_IPERSIST_FILE: GUID = GUID::from_u128(0x0000010b_0000_0000_c000_000000000046);
/// `IID_IPropertyStore` = `{886D8EEB-8CF2-4446-8D02-CDBA1DBDCF99}`
const IID_IPROPERTY_STORE: GUID = GUID::from_u128(0x886d8eeb_8cf2_4446_8d02_cdba1dbdcf99);
/// `PKEY_AppUserModel_ID` = `{9F4C2855-9F79-4B39-A8D0-E1D42DE1D5F3}, 5`
const PKEY_APP_USER_MODEL_ID_FMTID: GUID = GUID::from_u128(0x9f4c2855_9f79_4b39_a8d0_e1d42de1d5f3);
const PKEY_APP_USER_MODEL_ID_PID: u32 = 5;
const VT_LPWSTR: u16 = 31;

#[repr(C)]
struct PropertyKey {
    fmtid: GUID,
    pid: u32,
}

#[repr(C)]
struct PropVariantLpWstr {
    vt: u16,
    reserved1: u16,
    reserved2: u16,
    reserved3: u16,
    pwsz_val: *const u16,
    _pad: usize,
}

#[repr(C)]
struct IPropertyStoreVtbl {
    _query_interface: *const c_void,
    _add_ref: *const c_void,
    release: unsafe extern "system" fn(*mut c_void) -> u32,
    _get_count: *const c_void,
    _get_at: *const c_void,
    _get_value: *const c_void,
    set_value: unsafe extern "system" fn(*mut c_void, *const PropertyKey, *const PropVariantLpWstr) -> HRESULT,
    commit: unsafe extern "system" fn(*mut c_void) -> HRESULT,
}

#[repr(C)]
struct IShellLinkWVtbl {
    query_interface: unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> HRESULT,
    add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
    release: unsafe extern "system" fn(*mut c_void) -> u32,
    _get_path: *const c_void,
    _get_id_list: *const c_void,
    _set_id_list: *const c_void,
    _get_description: *const c_void,
    set_description: unsafe extern "system" fn(*mut c_void, *const u16) -> HRESULT,
    _get_working_directory: *const c_void,
    set_working_directory: unsafe extern "system" fn(*mut c_void, *const u16) -> HRESULT,
    _get_arguments: *const c_void,
    set_arguments: unsafe extern "system" fn(*mut c_void, *const u16) -> HRESULT,
    _get_hotkey: *const c_void,
    _set_hotkey: *const c_void,
    _get_show_cmd: *const c_void,
    _set_show_cmd: *const c_void,
    _get_icon_location: *const c_void,
    set_icon_location: unsafe extern "system" fn(*mut c_void, *const u16, i32) -> HRESULT,
    _set_relative_path: *const c_void,
    _resolve: *const c_void,
    set_path: unsafe extern "system" fn(*mut c_void, *const u16) -> HRESULT,
}

#[repr(C)]
struct IPersistFileVtbl {
    _query_interface: *const c_void,
    _add_ref: *const c_void,
    release: unsafe extern "system" fn(*mut c_void) -> u32,
    _get_class_id: *const c_void,
    _is_dirty: *const c_void,
    _load: *const c_void,
    save: unsafe extern "system" fn(*mut c_void, *const u16, i32) -> HRESULT,
    _save_completed: *const c_void,
    _get_cur_file: *const c_void,
}

/// RAII guard for COM initialization on the current thread.
struct ComGuard {
    should_uninit: bool,
}

impl ComGuard {
    fn init() -> Result<Self, String> {
        // SAFETY: standard COM apartment initialization on the current thread.
        let hr = unsafe { CoInitializeEx(ptr::null(), COINIT_APARTMENTTHREADED as u32) };
        if hr == S_OK || hr == S_FALSE {
            Ok(Self { should_uninit: true })
        } else if hr == RPC_E_CHANGED_MODE {
            // Thread is already initialized as MTA; we can still call CoCreateInstance, do not uninit.
            Ok(Self { should_uninit: false })
        } else {
            Err(format!("CoInitializeEx failed: 0x{:08X}", hr as u32))
        }
    }
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.should_uninit {
            // SAFETY: matches a successful S_OK / S_FALSE CoInitializeEx on this thread.
            unsafe { CoUninitialize() };
        }
    }
}

/// Trait for COM vtables exposing `IUnknown::Release`.
trait ComVtbl {
    unsafe fn release(&self, raw: *mut c_void) -> u32;
}

impl ComVtbl for IShellLinkWVtbl {
    unsafe fn release(&self, raw: *mut c_void) -> u32 {
        unsafe { (self.release)(raw) }
    }
}

impl ComVtbl for IPersistFileVtbl {
    unsafe fn release(&self, raw: *mut c_void) -> u32 {
        unsafe { (self.release)(raw) }
    }
}

impl ComVtbl for IPropertyStoreVtbl {
    unsafe fn release(&self, raw: *mut c_void) -> u32 {
        unsafe { (self.release)(raw) }
    }
}

/// RAII wrapper that calls `IUnknown::Release` on drop.
struct ComPtr<V: ComVtbl> {
    raw: *mut c_void,
    _vtbl: std::marker::PhantomData<V>,
}

impl<V: ComVtbl> ComPtr<V> {
    /// SAFETY: `raw` must be a valid non-null COM interface pointer matching vtable `V`.
    unsafe fn from_raw(raw: *mut c_void) -> Self {
        Self { raw, _vtbl: std::marker::PhantomData }
    }

    /// SAFETY: `self.raw` is a valid COM object whose first field is a pointer to `V`.
    unsafe fn vtbl(&self) -> &V {
        unsafe { &*(*(self.raw as *const *const V)) }
    }
}

impl<V: ComVtbl> Drop for ComPtr<V> {
    fn drop(&mut self) {
        if !self.raw.is_null() {
            // SAFETY: `self.raw` is a live COM interface pointer matching `V`.
            unsafe { self.vtbl().release(self.raw) };
        }
    }
}

fn wide_str(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn wide_path(p: &Path) -> Vec<u16> {
    p.as_os_str().encode_wide().chain(std::iter::once(0)).collect()
}

fn check_hr(step: &str, hr: HRESULT) -> Result<(), String> {
    if hr >= 0 {
        Ok(())
    } else {
        Err(format!("{step} failed: 0x{:08X}", hr as u32))
    }
}

/// Creates (or overwrites) a Windows `.lnk` file using COM `IShellLinkW` and `IPersistFile`.
pub fn create_shortcut(
    lnk_path: &Path,
    target: &Path,
    args: &str,
    working_dir: Option<&Path>,
    description: &str,
    icon: Option<(&Path, i32)>,
) -> Result<(), String> {
    if let Some(parent) = lnk_path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("create shortcut dir: {e}"))?;
    }

    let _com = ComGuard::init()?;

    let mut link_raw: *mut c_void = ptr::null_mut();
    // SAFETY: `CLSID_SHELL_LINK` and `IID_ISHELL_LINK_W` are standard ShellLink GUIDs;
    // `link_raw` receives a newly created COM interface pointer on success.
    let hr = unsafe { CoCreateInstance(&CLSID_SHELL_LINK, ptr::null_mut(), CLSCTX_INPROC_SERVER, &IID_ISHELL_LINK_W, &mut link_raw) };
    check_hr("CoCreateInstance(ShellLink)", hr)?;
    if link_raw.is_null() {
        return Err("CoCreateInstance returned null IShellLinkW".into());
    }
    // SAFETY: `link_raw` was just returned by CoCreateInstance for IID_IShellLinkW.
    let link = unsafe { ComPtr::<IShellLinkWVtbl>::from_raw(link_raw) };

    let target_w = wide_path(target);
    // SAFETY: `target_w` is NUL-terminated UTF-16 and outlives the synchronous COM call.
    check_hr("IShellLinkW::SetPath", unsafe { (link.vtbl().set_path)(link.raw, target_w.as_ptr()) })?;

    if !args.is_empty() {
        let args_w = wide_str(args);
        // SAFETY: `args_w` is NUL-terminated UTF-16 and outlives the call.
        check_hr("IShellLinkW::SetArguments", unsafe { (link.vtbl().set_arguments)(link.raw, args_w.as_ptr()) })?;
    }

    if let Some(dir) = working_dir {
        let dir_w = wide_path(dir);
        // SAFETY: `dir_w` is NUL-terminated UTF-16 and outlives the call.
        check_hr("IShellLinkW::SetWorkingDirectory", unsafe {
            (link.vtbl().set_working_directory)(link.raw, dir_w.as_ptr())
        })?;
    }

    if !description.is_empty() {
        let desc_w = wide_str(description);
        // SAFETY: `desc_w` is NUL-terminated UTF-16 and outlives the call.
        check_hr("IShellLinkW::SetDescription", unsafe {
            (link.vtbl().set_description)(link.raw, desc_w.as_ptr())
        })?;
    }

    if let Some((icon_path, icon_index)) = icon {
        let icon_w = wide_path(icon_path);
        // SAFETY: `icon_w` is NUL-terminated UTF-16 and outlives the call.
        check_hr("IShellLinkW::SetIconLocation", unsafe {
            (link.vtbl().set_icon_location)(link.raw, icon_w.as_ptr(), icon_index)
        })?;
    }

    // Stamp `System.AppUserModel.ID` = `Muttstrap.App` via IPropertyStore so Windows 11 Start Menu
    // shortcuts and native Action Center toasts bind cleanly to Muttstrap.
    let mut prop_raw: *mut c_void = ptr::null_mut();
    // SAFETY: QueryInterface for IID_IPropertyStore on our live IShellLinkW instance.
    let hr_prop = unsafe { (link.vtbl().query_interface)(link.raw, &IID_IPROPERTY_STORE, &mut prop_raw) };
    if hr_prop >= 0 && !prop_raw.is_null() {
        // SAFETY: `prop_raw` was returned by QueryInterface for IID_IPropertyStore.
        let props = unsafe { ComPtr::<IPropertyStoreVtbl>::from_raw(prop_raw) };
        let app_id_w = wide_str(crate::win::tray::APP_USER_MODEL_ID);
        let key = PropertyKey {
            fmtid: PKEY_APP_USER_MODEL_ID_FMTID,
            pid: PKEY_APP_USER_MODEL_ID_PID,
        };
        let pv = PropVariantLpWstr {
            vt: VT_LPWSTR,
            reserved1: 0,
            reserved2: 0,
            reserved3: 0,
            pwsz_val: app_id_w.as_ptr(),
            _pad: 0,
        };
        // SAFETY: `key`, `pv`, and `app_id_w` remain valid across the synchronous SetValue + Commit calls.
        unsafe {
            let _ = (props.vtbl().set_value)(props.raw, &key, &pv);
            let _ = (props.vtbl().commit)(props.raw);
        }
    }

    let mut persist_raw: *mut c_void = ptr::null_mut();
    // SAFETY: QueryInterface for IID_IPersistFile on our live IShellLinkW instance.
    let hr = unsafe { (link.vtbl().query_interface)(link.raw, &IID_IPERSIST_FILE, &mut persist_raw) };
    check_hr("IShellLinkW::QueryInterface(IPersistFile)", hr)?;
    if persist_raw.is_null() {
        return Err("QueryInterface returned null IPersistFile".into());
    }
    // SAFETY: `persist_raw` was just returned by QueryInterface for IID_IPersistFile.
    let persist = unsafe { ComPtr::<IPersistFileVtbl>::from_raw(persist_raw) };

    let lnk_w = wide_path(lnk_path);
    // SAFETY: `lnk_w` is NUL-terminated UTF-16; fRemember = 1 (TRUE).
    check_hr("IPersistFile::Save", unsafe { (persist.vtbl().save)(persist.raw, lnk_w.as_ptr(), 1) })?;

    Ok(())
}

/// Removes a `.lnk` file if it exists. Missing files are treated as success.
pub fn remove_shortcut(lnk_path: &Path) -> Result<(), String> {
    match std::fs::remove_file(lnk_path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("remove shortcut {}: {e}", lnk_path.display())),
    }
}
