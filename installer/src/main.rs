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
use verify::{active_verify_key, build_api_url, select_release_assets, verify_release_bundle, ReleasePayload, DEFAULT_RELEASE_API_URL};
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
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
    let json_text = winhttp::get_text(&api_url, Some("application/vnd.github+json"), cancel)?;
    let release: ReleasePayload =
        serde_json::from_str(&json_text).map_err(|e| format!("Invalid GitHub release JSON: {e}"))?;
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

fn spawn_muttstrap(exe_path: &Path) -> Result<(), String> {
    Command::new(exe_path)
        .spawn()
        .map(|_| ())
        .map_err(|e| format!("Failed starting Muttstrap.exe: {e}"))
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

        let w = 440;
        let h = 152;
        let sw = GetSystemMetrics(SM_CXSCREEN);
        let sh = GetSystemMetrics(SM_CYSCREEN);
        let x = (sw - w) / 2;
        let y = (sh - h) / 2;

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
            -14,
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
            18,
            18,
            388,
            22,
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
            18,
            48,
            388,
            20,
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
            316,
            80,
            90,
            26,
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
