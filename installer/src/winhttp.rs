use std::ffi::c_void;
use std::fs::{self, File};
use std::io::Write;
use std::path::Path;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, Ordering};
use windows_sys::Win32::Networking::WinHttp::*;

const USER_AGENT: &str = concat!("MuttstrapSetup/", env!("CARGO_PKG_VERSION"));
const MAX_REDIRECTS: usize = 8;
const MAX_TEXT_BYTES: usize = 2 * 1024 * 1024;
const MAX_EXE_BYTES: u64 = 256 * 1024 * 1024;

pub const SECURE_PROTOCOL_TLS1_2: u32 = 0x0000_0800;
pub const SECURE_PROTOCOL_TLS1_2_AND_1_3: u32 = 0x0000_2800;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpsParts {
    pub host: String,
    pub port: u16,
    pub path: String,
}

pub fn parse_https_url(url: &str) -> Result<HttpsParts, String> {
    let rest = url
        .trim()
        .strip_prefix("https://")
        .ok_or_else(|| format!("Only https:// URLs are allowed (got {url})."))?;
    let (authority, path) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, "/"),
    };
    if authority.is_empty() || authority.contains('@') {
        return Err(format!("Invalid HTTPS authority in URL: {url}"));
    }
    let (host, port) = match authority.rsplit_once(':') {
        Some((h, p)) if !h.contains(']') => {
            let port = p.parse::<u16>().map_err(|_| format!("Invalid port in URL: {url}"))?;
            (h, port)
        }
        _ => (authority, 443),
    };
    Ok(HttpsParts {
        host: host.to_owned(),
        port,
        path: path.to_owned(),
    })
}

pub fn resolve_redirect_url(current_url: &str, location: &str) -> Result<String, String> {
    let loc = location.trim();
    if loc.starts_with("https://") {
        return Ok(loc.to_owned());
    }
    if loc.starts_with("http://") {
        return Err("Refusing redirect downgrade to insecure http:// URL.".into());
    }
    if loc.starts_with('/') {
        let base = parse_https_url(current_url)?;
        return if base.port == 443 {
            Ok(format!("https://{}{loc}", base.host))
        } else {
            Ok(format!("https://{}:{}{loc}", base.host, base.port))
        };
    }
    Err(format!("Unsupported redirect target: {loc}"))
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

pub fn format_win32_error(ctx: &str, code: u32) -> String {
    let hint = match code {
        12175 => {
            " — TLS handshake failed. On Windows 10, ensure TLS 1.2 is enabled, check your system clock, or pause antivirus/VPN HTTPS scanning."
        }
        12157 => {
            " — Secure channel (SChannel) TLS error. Verify TLS 1.2 is enabled in Windows 10 Internet Options and check proxy/antivirus interference."
        }
        12029 => {
            " — Could not connect to GitHub. Check your internet connection, Windows proxy/VPN settings, or firewall/SmartScreen."
        }
        12002 => {
            " — Connection timed out. Check your internet connection, proxy/VPN settings, or firewall."
        }
        12007 => {
            " — DNS lookup failed. Check your internet connection, DNS settings, or VPN/proxy."
        }
        12037 | 12038 | 12044 | 12045 | 12057 => {
            " — SSL certificate check failed. Verify your Windows date/time, root certificates (Windows Update), or proxy/antivirus SSL inspection."
        }
        12015 | 12017 | 12152 => {
            " — Download interrupted or blocked. Check proxy authentication, firewall, or antivirus/SmartScreen."
        }
        5 | 225 => {
            " — Blocked by permissions, antivirus, or Windows Defender SmartScreen (click 'More info' -> 'Run anyway' if prompted)."
        }
        _ => "",
    };
    format!("{ctx} (WinHTTP error {code}){hint}")
}

fn last_win32_err(ctx: &str) -> String {
    let code = unsafe { windows_sys::Win32::Foundation::GetLastError() };
    format_win32_error(ctx, code)
}

struct Handle(*mut c_void);
impl Drop for Handle {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { WinHttpCloseHandle(self.0) };
        }
    }
}

fn query_status_code(req: *mut c_void) -> Result<u32, String> {
    let mut code: u32 = 0;
    let mut size = std::mem::size_of::<u32>() as u32;
    let ok = unsafe {
        WinHttpQueryHeaders(
            req,
            WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
            null(),
            (&raw mut code).cast::<c_void>(),
            &raw mut size,
            null_mut(),
        )
    };
    if ok == 0 {
        return Err(last_win32_err("Reading HTTP status code"));
    }
    Ok(code)
}

fn query_content_length(req: *mut c_void) -> Option<u64> {
    let mut buf = [0u16; 64];
    let mut size = (buf.len() * 2) as u32;
    let ok = unsafe {
        WinHttpQueryHeaders(
            req,
            WINHTTP_QUERY_CONTENT_LENGTH,
            null(),
            buf.as_mut_ptr().cast::<c_void>(),
            &raw mut size,
            null_mut(),
        )
    };
    if ok == 0 || size == 0 {
        return None;
    }
    let len_u16 = (size as usize / 2).min(buf.len());
    String::from_utf16_lossy(&buf[..len_u16]).trim_matches('\0').trim().parse::<u64>().ok()
}

fn query_location_header(req: *mut c_void) -> Result<String, String> {
    let mut buf = [0u16; 2048];
    let mut size = (buf.len() * 2) as u32;
    let ok = unsafe {
        WinHttpQueryHeaders(
            req,
            WINHTTP_QUERY_LOCATION,
            null(),
            buf.as_mut_ptr().cast::<c_void>(),
            &raw mut size,
            null_mut(),
        )
    };
    if ok == 0 || size == 0 {
        return Err("Redirect response missing Location header.".into());
    }
    let len_u16 = (size as usize / 2).min(buf.len());
    Ok(String::from_utf16_lossy(&buf[..len_u16]).trim_matches('\0').to_owned())
}

unsafe fn open_session_handle(ua_w: &[u16]) -> *mut c_void {
    let h = WinHttpOpen(ua_w.as_ptr(), WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY, null(), null(), 0);
    if !h.is_null() {
        return h;
    }
    WinHttpOpen(ua_w.as_ptr(), WINHTTP_ACCESS_TYPE_DEFAULT_PROXY, null(), null(), 0)
}

unsafe fn configure_secure_protocols(session: *mut c_void) {
    // Prefer TLS 1.2 + TLS 1.3 (0x2800), falling back to TLS 1.2 (0x0800) on older Windows 10 builds
    // that reject the TLS 1.3 flag with ERROR_INVALID_PARAMETER / ERROR_WINHTTP_INVALID_OPTION.
    for mut proto in [SECURE_PROTOCOL_TLS1_2_AND_1_3, SECURE_PROTOCOL_TLS1_2] {
        let ok = WinHttpSetOption(
            session,
            WINHTTP_OPTION_SECURE_PROTOCOLS,
            (&raw mut proto).cast::<c_void>(),
            std::mem::size_of::<u32>() as u32,
        );
        if ok != 0 {
            break;
        }
    }
}

fn open_https_stream(
    initial_url: &str,
    accept_header: Option<&str>,
    cancel: &AtomicBool,
) -> Result<(Handle, Handle, Handle, Option<u64>, String), String> {
    let ua_w = wide(USER_AGENT);
    let session = Handle(unsafe { open_session_handle(&ua_w) });
    if session.0.is_null() {
        return Err(last_win32_err("Opening WinHTTP session"));
    }
    unsafe { configure_secure_protocols(session.0) };
    let _ = unsafe { WinHttpSetTimeouts(session.0, 15_000, 15_000, 30_000, 60_000) };

    let mut current_url = initial_url.to_owned();
    for _ in 0..=MAX_REDIRECTS {
        if cancel.load(Ordering::SeqCst) {
            return Err("Cancelled by user.".into());
        }
        let parts = parse_https_url(&current_url)?;
        let host_w = wide(&parts.host);
        let conn = Handle(unsafe { WinHttpConnect(session.0, host_w.as_ptr(), parts.port, 0) });
        if conn.0.is_null() {
            return Err(last_win32_err("Connecting to HTTPS host"));
        }

        let verb_w = wide("GET");
        let path_w = wide(&parts.path);
        let req = Handle(unsafe {
            WinHttpOpenRequest(
                conn.0,
                verb_w.as_ptr(),
                path_w.as_ptr(),
                null(),
                null(),
                null(),
                WINHTTP_FLAG_SECURE,
            )
        });
        if req.0.is_null() {
            return Err(last_win32_err("Opening HTTPS request"));
        }

        let mut redirect_policy = WINHTTP_OPTION_REDIRECT_POLICY_NEVER;
        let _ = unsafe {
            WinHttpSetOption(
                req.0,
                WINHTTP_OPTION_REDIRECT_POLICY,
                (&raw mut redirect_policy).cast::<c_void>(),
                std::mem::size_of::<u32>() as u32,
            )
        };

        let headers_w = accept_header.map(|a| wide(&format!("Accept: {a}\r\n")));
        let hdr_ptr = headers_w.as_ref().map_or(null(), |w| w.as_ptr());
        let hdr_len = headers_w.as_ref().map_or(0, |w| (w.len() - 1) as u32);

        if unsafe { WinHttpSendRequest(req.0, hdr_ptr, hdr_len, null(), 0, 0, 0) } == 0 {
            return Err(last_win32_err("Sending HTTPS request"));
        }
        if unsafe { WinHttpReceiveResponse(req.0, null_mut()) } == 0 {
            return Err(last_win32_err("Receiving HTTPS response"));
        }

        let status = query_status_code(req.0)?;
        if matches!(status, 301 | 302 | 303 | 307 | 308) {
            let location = query_location_header(req.0)?;
            current_url = resolve_redirect_url(&current_url, &location)?;
            continue;
        }
        if status == 404 {
            return Err("GitHub release not found (HTTP 404). Make sure a public release exists on 4anti/Muttstrap.".into());
        }
        if status >= 400 {
            return Err(format!("Server returned HTTP {status} for {current_url}."));
        }
        let content_len = query_content_length(req.0);
        return Ok((session, conn, req, content_len, current_url));
    }
    Err("Too many HTTPS redirects.".into())
}

/// The URL `url` ends up at after redirects (body not read).
pub fn resolve_final_url(url: &str, cancel: &AtomicBool) -> Result<String, String> {
    let (_session, _conn, _req, _, final_url) = open_https_stream(url, None, cancel)?;
    Ok(final_url)
}

pub fn get_text(url: &str, accept_header: Option<&str>, cancel: &AtomicBool) -> Result<String, String> {
    let (_session, _conn, req, _, _) = open_https_stream(url, accept_header, cancel)?;
    let mut out = Vec::new();
    let mut buf = [0u8; 16 * 1024];
    loop {
        if cancel.load(Ordering::SeqCst) {
            return Err("Cancelled by user.".into());
        }
        let mut read: u32 = 0;
        let ok = unsafe {
            WinHttpReadData(req.0, buf.as_mut_ptr().cast::<c_void>(), buf.len() as u32, &raw mut read)
        };
        if ok == 0 {
            return Err(last_win32_err("Reading HTTP response body"));
        }
        if read == 0 {
            break;
        }
        if out.len() + read as usize > MAX_TEXT_BYTES {
            return Err("Response exceeded maximum allowed text size.".into());
        }
        out.extend_from_slice(&buf[..read as usize]);
    }
    String::from_utf8(out).map_err(|_| "Response was not valid UTF-8.".to_owned())
}

pub fn download_to_file(
    url: &str,
    dest: &Path,
    cancel: &AtomicBool,
    mut on_progress: impl FnMut(u64, Option<u64>),
) -> Result<u64, String> {
    let (_session, _conn, req, content_len, _) = open_https_stream(url, None, cancel)?;
    if let Some(len) = content_len {
        if len > MAX_EXE_BYTES {
            return Err(format!("Remote binary too large ({len} bytes)."));
        }
    }
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("Failed creating staging directory: {e}"))?;
    }

    let result = (|| -> Result<u64, String> {
        let mut file = File::create(dest).map_err(|e| format!("Failed creating temp file: {e}"))?;
        let mut total: u64 = 0;
        let mut buf = [0u8; 64 * 1024];
        loop {
            if cancel.load(Ordering::SeqCst) {
                return Err("Installation cancelled.".into());
            }
            let mut read: u32 = 0;
            let ok = unsafe {
                WinHttpReadData(req.0, buf.as_mut_ptr().cast::<c_void>(), buf.len() as u32, &raw mut read)
            };
            if ok == 0 {
                return Err(last_win32_err("Downloading Muttstrap.exe"));
            }
            if read == 0 {
                break;
            }
            total = total.saturating_add(u64::from(read));
            if total > MAX_EXE_BYTES {
                return Err("Downloaded binary exceeded safety limit.".into());
            }
            file.write_all(&buf[..read as usize])
                .map_err(|e| format!("Disk write error: {e}"))?;
            on_progress(total, content_len);
        }
        if let Some(expected) = content_len {
            if total != expected {
                return Err(format!("Incomplete download: got {total} of {expected} bytes."));
            }
        }
        file.sync_all().map_err(|e| format!("Failed flushing download to disk: {e}"))?;
        Ok(total)
    })();

    if result.is_err() {
        let _ = fs::remove_file(dest);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enforces_https_only_for_urls_and_redirects() {
        let p = parse_https_url("https://api.github.com/repos/4anti/Muttstrap/releases/latest").unwrap();
        assert_eq!(p.host, "api.github.com");
        assert_eq!(p.port, 443);
        assert_eq!(p.path, "/repos/4anti/Muttstrap/releases/latest");

        assert!(parse_https_url("http://example.com/file.exe").is_err());
        assert!(resolve_redirect_url("https://github.com/a", "http://evil.example/x").is_err());
        assert_eq!(
            resolve_redirect_url("https://github.com/a", "https://objects.githubusercontent.com/b").unwrap(),
            "https://objects.githubusercontent.com/b"
        );
        assert_eq!(
            resolve_redirect_url("https://github.com/a", "/releases/download/v1/Muttstrap.exe").unwrap(),
            "https://github.com/releases/download/v1/Muttstrap.exe"
        );
    }

    #[test]
    fn exposes_tls12_fallback_flags_and_enriches_win10_errors() {
        assert_eq!(SECURE_PROTOCOL_TLS1_2_AND_1_3, 0x0000_2800);
        assert_eq!(SECURE_PROTOCOL_TLS1_2, 0x0000_0800);

        let tls_err = format_win32_error("Sending HTTPS request", 12175);
        assert!(tls_err.contains("WinHTTP error 12175"));
        assert!(tls_err.contains("TLS 1.2"));

        let conn_err = format_win32_error("Sending HTTPS request", 12029);
        assert!(conn_err.contains("WinHTTP error 12029"));
        assert!(conn_err.contains("proxy") && conn_err.contains("SmartScreen"));

        let generic = format_win32_error("Reading HTTP status code", 99999);
        assert_eq!(generic, "Reading HTTP status code (WinHTTP error 99999)");
    }
}
