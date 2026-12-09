#![cfg_attr(not(test), windows_subsystem = "windows")]

mod verify;
mod winhttp;

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use verify::{
    active_verify_key, build_api_url, release_from_tag, select_release_assets, tag_from_release_url,
    verify_release_bundle, web_repo_url, ReleasePayload, DEFAULT_RELEASE_API_URL,
};
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
use windows_sys::Win32::UI::Controls::*;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

const WM_APP_PROGRESS: u32 = WM_APP + 1;
const WM_APP_FINISHED: u32 = WM_APP + 2;
const ID_CANCEL_BTN: usize = 1001;

struct UiStatus {
    text: String,
    percent: u32,
    error: Option<String>,
}

static SHARED_STATUS: OnceLock<Mutex<UiStatus>> = OnceLock::new();
fn shared_status() -> &'static Mutex<UiStatus> {
    SHARED_STATUS.get_or_init(|| {
        Mutex::new(UiStatus {
            text: "Connecting to GitHub Releases...".into(),
            percent: 0,
            error: None,
        })
    })
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

struct CliOptions {
    tag: Option<String>,
    silent: bool,
}

fn parse_cli(args: &[String]) -> CliOptions {
    let mut tag = None;
    let mut silent = false;
    let mut i = 1;
    while i < args.len() {
        let arg = &args[i];
        if arg.eq_ignore_ascii_case("/S") || arg.eq_ignore_ascii_case("--silent") {
            silent = true;
        } else if arg.eq_ignore_ascii_case("--tag") && i + 1 < args.len() {
            tag = Some(args[i + 1].clone());
            i += 1;
        } else if let Some(val) = arg.strip_prefix("--tag=") {
            tag = Some(val.to_owned());
        }
        i += 1;
    }
    CliOptions { tag, silent }
}

fn format_mb(bytes: u64) -> String {
    format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
}

fn run_install(
    tag_opt: Option<&str>,
    cancel: &AtomicBool,
    mut update_ui: impl FnMut(&str, u32),
) -> Result<PathBuf, String> {
    update_ui("Fetching latest signed release info...", 5);
    let api_url = build_api_url(DEFAULT_RELEASE_API_URL, tag_opt);
    let api_result = winhttp::get_text(&api_url, Some("application/vnd.github+json"), cancel).and_then(|json_text| {
        serde_json::from_str::<ReleasePayload>(&json_text).map_err(|e| format!("Invalid GitHub release JSON: {e}"))
    });
    let release = match api_result {
        Ok(release) => release,
        // The REST API allows 60 unauthenticated requests per hour per IP; past that it answers
        // 403. github.com pages are not under that limit, so fall back to them.
        Err(api_err) => release_via_web(tag_opt, cancel).map_err(|web_err| format!("{api_err}; github.com fallback: {web_err}"))?,
    };
    let bundle = select_release_assets(&release)?;

    update_ui(&format!("Fetching checksum & signature for {}...", bundle.tag_name), 12);
    let sha_text = winhttp::get_text(&bundle.sha256_url, None, cancel)?;
    let sig_text = winhttp::get_text(&bundle.sig_url, None, cancel)?;

    let stage_dir = env::temp_dir().join("Muttstrap-setup");
    let part_path = stage_dir.join("Muttstrap.exe.part");
    let final_path = stage_dir.join("Muttstrap.exe");

    winhttp::download_to_file(&bundle.exe_url, &part_path, cancel, |done, total| {
        let pct = total
            .filter(|&t| t > 0)
            .map(|t| (15 + ((done.saturating_mul(75)) / t)).min(90) as u32)
            .unwrap_or(50);
        let msg = match total {
            Some(t) => format!(
                "Downloading Muttstrap {}... ({} / {})",
                bundle.tag_name,
                format_mb(done),
                format_mb(t)
            ),
            None => format!("Downloading Muttstrap {}... ({})", bundle.tag_name, format_mb(done)),
        };
        update_ui(&msg, pct);
    })?;

    update_ui("Verifying SHA-256 and Ed25519 signature...", 93);
    let pubkey = active_verify_key();
    verify_release_bundle(&part_path, &bundle.tag_name, &sha_text, &sig_text, &pubkey)?;

    update_ui("Launching Muttstrap installer...", 100);
    let _ = fs::remove_file(&final_path);
    fs::rename(&part_path, &final_path).map_err(|e| format!("Failed finalizing Muttstrap.exe: {e}"))?;
    Ok(final_path)
}

fn release_via_web(tag_opt: Option<&str>, cancel: &AtomicBool) -> Result<ReleasePayload, String> {
    let repo = web_repo_url(DEFAULT_RELEASE_API_URL).ok_or_else(|| "no github.com URL for this release source".to_owned())?;
    let tag = match tag_opt.map(str::trim).filter(|t| !t.is_empty()) {
        Some(t) if t.starts_with(['v', 'V']) => t.to_owned(),
        Some(t) => format!("v{t}"),
        None => {
            let final_url = winhttp::resolve_final_url(&format!("{repo}/releases/latest"), cancel)?;
            tag_from_release_url(&final_url).ok_or_else(|| format!("no release tag in {final_url}"))?
        }
    };
    Ok(release_from_tag(&repo, &tag))
}

fn spawn_muttstrap(exe_path: &Path) -> Result<(), String> {
    Command::new(exe_path).spawn().map(|_| ()).map_err(|e| {
        let hint = match e.raw_os_error() {
            Some(5) | Some(225) | Some(1260) => {
                " (Windows Defender SmartScreen or antivirus may have blocked it — click 'More info' -> 'Run anyway' or check protection history)."
            }
            _ => "",
        };
        format!("Failed starting Muttstrap.exe: {e}{hint}")
    })
}

fn scale_px(px: i32, dpi: u32) -> i32 {
    let dpi = if dpi == 0 { 96 } else { dpi as i32 };
    if px >= 0 {
        (px * dpi + 48) / 96
    } else {
        -((-px * dpi + 48) / 96)
    }
}

fn center_in_work_area(left: i32, top: i32, right: i32, bottom: i32, w: i32, h: i32) -> (i32, i32) {
    let avail_w = (right - left).max(0);
    let avail_h = (bottom - top).max(0);
    let x = left + ((avail_w - w) / 2).max(0);
    let y = top + ((avail_h - h) / 2).max(0);
    (x, y)
}

fn system_dpi() -> u32 {
    unsafe {
        let user32_w = wide("user32.dll");
        let user32 = GetModuleHandleW(user32_w.as_ptr());
        if !user32.is_null() {
            if let Some(proc_ptr) = GetProcAddress(user32, c"GetDpiForSystem".as_ptr().cast()) {
                type GetDpiForSystemFn = unsafe extern "system" fn() -> u32;
                let get_dpi: GetDpiForSystemFn =
                    std::mem::transmute::<unsafe extern "system" fn() -> isize, GetDpiForSystemFn>(proc_ptr);
                let dpi = get_dpi();
                if dpi > 0 {
                    return dpi;
                }
            }
        }
        let hdc = GetDC(null_mut());
        if !hdc.is_null() {
            let dpi = GetDeviceCaps(hdc, LOGPIXELSX as i32);
            ReleaseDC(null_mut(), hdc);
            if dpi > 0 {
                return dpi as u32;
            }
        }
    }
    96
}

fn primary_work_area() -> (i32, i32, i32, i32) {
    unsafe {
        let hmon = MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY);
        if !hmon.is_null() {
            let mut mi: MONITORINFO = std::mem::zeroed();
            mi.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
            if GetMonitorInfoW(hmon, &raw mut mi) != 0
                && mi.rcWork.right > mi.rcWork.left
                && mi.rcWork.bottom > mi.rcWork.top
            {
                return (mi.rcWork.left, mi.rcWork.top, mi.rcWork.right, mi.rcWork.bottom);
            }
        }
        let sw = GetSystemMetrics(SM_CXSCREEN).max(640);
        let sh = GetSystemMetrics(SM_CYSCREEN).max(480);
        (0, 0, sw, sh)
    }
}

#[allow(dead_code)]
fn main() {
    let args: Vec<String> = env::args().collect();
    let opts = parse_cli(&args);

    if opts.silent {
        let cancel = AtomicBool::new(false);
        let exit_code = match run_install(opts.tag.as_deref(), &cancel, |_, _| {}) {
            Ok(exe) => i32::from(spawn_muttstrap(&exe).is_err()),
            Err(_) => 1,
        };
        std::process::exit(exit_code);
    }

    let ok = run_gui(opts.tag);
    if !ok {
        std::process::exit(1);
    }
}

struct WindowHandles {
    status_hwnd: HWND,
    progress_hwnd: HWND,
    font: HFONT,
    cancel: Arc<AtomicBool>,
    succeeded: bool,
}

unsafe extern "system" fn wnd_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let state_ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut WindowHandles;
    match msg {
        WM_COMMAND if (wparam & 0xffff) == ID_CANCEL_BTN => {
            if !state_ptr.is_null() {
                (*state_ptr).cancel.store(true, Ordering::SeqCst);
            }
            DestroyWindow(hwnd);
            0
        }
        WM_CLOSE => {
            if !state_ptr.is_null() {
                (*state_ptr).cancel.store(true, Ordering::SeqCst);
            }
            DestroyWindow(hwnd);
            0
        }
        WM_APP_PROGRESS => {
            if !state_ptr.is_null() {
                let st = shared_status().lock().unwrap_or_else(|p| p.into_inner());
                let text_w = wide(&st.text);
                SetWindowTextW((*state_ptr).status_hwnd, text_w.as_ptr());
                SendMessageW((*state_ptr).progress_hwnd, PBM_SETPOS, st.percent as WPARAM, 0);
            }
            0
        }
        WM_APP_FINISHED => {
            if !state_ptr.is_null() {
                let st = shared_status().lock().unwrap_or_else(|p| p.into_inner());
                if let Some(ref err) = st.error {
                    let cancelled = (*state_ptr).cancel.load(Ordering::SeqCst);
                    if !cancelled {
                        let msg_w = wide(err);
                        let cap_w = wide("Muttstrap Setup Error");
                        MessageBoxW(hwnd, msg_w.as_ptr(), cap_w.as_ptr(), MB_OK | MB_ICONERROR);
                    }
                    (*state_ptr).succeeded = false;
                } else {
                    (*state_ptr).succeeded = true;
                }
            }
            DestroyWindow(hwnd);
            0
        }
        WM_DESTROY => {
            if !state_ptr.is_null() && !(*state_ptr).font.is_null() {
                DeleteObject((*state_ptr).font);
                (*state_ptr).font = null_mut();
            }
            PostQuitMessage(0);
            0
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

fn run_gui(tag_opt: Option<String>) -> bool {
    unsafe {
        let icc = INITCOMMONCONTROLSEX {
            dwSize: std::mem::size_of::<INITCOMMONCONTROLSEX>() as u32,
            dwICC: ICC_PROGRESS_CLASS,
        };
        InitCommonControlsEx(&icc);

        let hinstance = GetModuleHandleW(null());
        let class_name = wide("MuttstrapSetupWindow");
        let title = wide("Muttstrap Setup");

        let wc = WNDCLASSW {
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(wnd_proc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: hinstance,
            hIcon: LoadIconW(hinstance, std::ptr::without_provenance::<u16>(1)),
            hCursor: LoadCursorW(null_mut(), IDC_ARROW),
            hbrBackground: (COLOR_WINDOW + 1) as HBRUSH,
            lpszMenuName: null(),
            lpszClassName: class_name.as_ptr(),
        };
        RegisterClassW(&wc);

        let dpi = system_dpi();
        let w = scale_px(440, dpi);
        let h = scale_px(152, dpi);
        let (wl, wt, wr, wb) = primary_work_area();
        let (x, y) = center_in_work_area(wl, wt, wr, wb, w, h);

        let hwnd = CreateWindowExW(
            0,
            class_name.as_ptr(),
            title.as_ptr(),
            WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_VISIBLE,
            x,
            y,
            w,
            h,
            null_mut(),
            null_mut(),
            hinstance,
            null(),
        );
        if hwnd.is_null() {
            return false;
        }

        let static_cls = wide("STATIC");
        let prog_cls = wide("msctls_progress32");
        let btn_cls = wide("BUTTON");
        let init_text = wide("Preparing Muttstrap download...");
        let cancel_text = wide("Cancel");
        let font_name = wide("Segoe UI");

        let font = CreateFontW(
            scale_px(-14, dpi),
            0,
            0,
            0,
            FW_NORMAL as i32,
            0,
            0,
            0,
            DEFAULT_CHARSET as u32,
            OUT_DEFAULT_PRECIS as u32,
            CLIP_DEFAULT_PRECIS as u32,
            CLEARTYPE_QUALITY as u32,
            FF_DONTCARE as u32,
            font_name.as_ptr(),
        );

        const SS_LEFTNOWORDWRAP: u32 = 0x0000_000C;
        const SS_ENDELLIPSIS: u32 = 0x0000_4000;
        let status_hwnd = CreateWindowExW(
            0,
            static_cls.as_ptr(),
            init_text.as_ptr(),
            WS_CHILD | WS_VISIBLE | SS_LEFTNOWORDWRAP | SS_ENDELLIPSIS,
            scale_px(18, dpi),
            scale_px(18, dpi),
            scale_px(388, dpi),
            scale_px(22, dpi),
            hwnd,
            null_mut(),
            hinstance,
            null(),
        );
        let progress_hwnd = CreateWindowExW(
            0,
            prog_cls.as_ptr(),
            null(),
            WS_CHILD | WS_VISIBLE | PBS_SMOOTH,
            scale_px(18, dpi),
            scale_px(48, dpi),
            scale_px(388, dpi),
            scale_px(20, dpi),
            hwnd,
            null_mut(),
            hinstance,
            null(),
        );
        let cancel_hwnd = CreateWindowExW(
            0,
            btn_cls.as_ptr(),
            cancel_text.as_ptr(),
            WS_CHILD | WS_VISIBLE | (BS_PUSHBUTTON as u32),
            scale_px(316, dpi),
            scale_px(80, dpi),
            scale_px(90, dpi),
            scale_px(26, dpi),
            hwnd,
            ID_CANCEL_BTN as HMENU,
            hinstance,
            null(),
        );

        for ctrl in [status_hwnd, cancel_hwnd] {
            SendMessageW(ctrl, WM_SETFONT, font as WPARAM, 1);
        }
        SendMessageW(progress_hwnd, PBM_SETRANGE, 0, 100 << 16);

        let cancel = Arc::new(AtomicBool::new(false));
        let mut state = Box::new(WindowHandles {
            status_hwnd,
            progress_hwnd,
            font,
            cancel: cancel.clone(),
            succeeded: false,
        });
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, (&raw mut *state) as isize);

        let hwnd_raw = hwnd as isize;
        std::thread::spawn(move || {
            let outcome = run_install(tag_opt.as_deref(), &cancel, |msg, pct| {
                if let Ok(mut st) = shared_status().lock() {
                    st.text = msg.to_owned();
                    st.percent = pct;
                }
                PostMessageW(hwnd_raw as HWND, WM_APP_PROGRESS, 0, 0);
            })
            .and_then(|exe| spawn_muttstrap(&exe));

            if let Err(err) = outcome {
                if let Ok(mut st) = shared_status().lock() {
                    st.error = Some(err);
                }
            }
            PostMessageW(hwnd_raw as HWND, WM_APP_FINISHED, 0, 0);
        });

        let mut msg = std::mem::zeroed::<MSG>();
        while GetMessageW(&raw mut msg, null_mut(), 0, 0) > 0 {
            TranslateMessage(&raw const msg);
            DispatchMessageW(&raw const msg);
        }

        SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
        state.succeeded
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dpi_scaling_handles_100_125_150_and_font_heights() {
        assert_eq!(scale_px(440, 96), 440);
        assert_eq!(scale_px(152, 96), 152);
        assert_eq!(scale_px(-14, 96), -14);

        assert_eq!(scale_px(440, 120), 550);
        assert_eq!(scale_px(152, 120), 190);
        assert_eq!(scale_px(-14, 120), -18);

        assert_eq!(scale_px(440, 144), 660);
        assert_eq!(scale_px(152, 144), 228);
        assert_eq!(scale_px(-14, 144), -21);

        // Zero DPI falls back safely to 96
        assert_eq!(scale_px(440, 0), 440);
    }

    #[test]
    fn centers_window_inside_work_area_including_taskbar_offsets() {
        // 1920x1080 with 40px taskbar at bottom
        assert_eq!(center_in_work_area(0, 0, 1920, 1040, 440, 152), (740, 444));
        // Left-docked 64px taskbar + top-docked 40px bar
        assert_eq!(center_in_work_area(64, 40, 2560, 1440, 660, 228), (982, 626));
        // Smaller than window clamps cleanly to work area origin
        assert_eq!(center_in_work_area(10, 20, 310, 120, 440, 152), (10, 20));
    }
}
