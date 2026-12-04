//! Windows 10 / 11 WinHTTP system proxy & PAC auto-config resolver (`WinHttpGetIEProxyConfigForCurrentUser`
//! and `WinHttpGetProxyForUrl`). Strictly isolates Win32 FFI under `src/win/`.
use std::ffi::c_void;
use std::ptr;
use windows_sys::Win32::Foundation::GlobalFree;
use windows_sys::Win32::Networking::WinHttp::{
    WinHttpCloseHandle, WinHttpGetIEProxyConfigForCurrentUser, WinHttpGetProxyForUrl, WinHttpOpen,
    WINHTTP_ACCESS_TYPE_NO_PROXY, WINHTTP_AUTOPROXY_AUTO_DETECT, WINHTTP_AUTOPROXY_CONFIG_URL,
    WINHTTP_AUTOPROXY_OPTIONS, WINHTTP_AUTO_DETECT_TYPE_DHCP, WINHTTP_AUTO_DETECT_TYPE_DNS_A,
    WINHTTP_CURRENT_USER_IE_PROXY_CONFIG, WINHTTP_PROXY_INFO,
};

/// Snapshot of Windows 10 / 11 system proxy settings for the current user.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SystemProxyConfig {
    pub auto_detect: bool,
    pub auto_config_url: Option<String>,
    pub proxy: Option<String>,
    pub proxy_bypass: Option<String>,
}

fn wide_str(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Reads a WinHTTP-allocated `LPWSTR` into a Rust `String` and frees it via `GlobalFree`.
unsafe fn take_winhttp_str(ptr_raw: *mut u16) -> Option<String> {
    if ptr_raw.is_null() {
        return None;
    }
    let mut len = 0usize;
    while *ptr_raw.add(len) != 0 {
        len += 1;
        if len > 4096 {
            break;
        }
    }
    let slice = std::slice::from_raw_parts(ptr_raw, len);
    let s = String::from_utf16_lossy(slice).trim().to_owned();
    let _ = GlobalFree(ptr_raw as *mut c_void);
    (!s.is_empty()).then_some(s)
}

/// Reads the current user's Windows 10 / 11 system proxy configuration via WinHTTP.
pub fn current_user_proxy_config() -> SystemProxyConfig {
    // SAFETY: zero-initialized WinHTTP struct; returned string pointers are freed via `GlobalFree`.
    unsafe {
        let mut cfg: WINHTTP_CURRENT_USER_IE_PROXY_CONFIG = std::mem::zeroed();
        if WinHttpGetIEProxyConfigForCurrentUser(&mut cfg) == 0 {
            return SystemProxyConfig::default();
        }
        SystemProxyConfig {
            auto_detect: cfg.fAutoDetect != 0,
            auto_config_url: take_winhttp_str(cfg.lpszAutoConfigUrl),
            proxy: take_winhttp_str(cfg.lpszProxy),
            proxy_bypass: take_winhttp_str(cfg.lpszProxyBypass),
        }
    }
}

/// Resolves the proxy URL for `target_url` using Windows 10 / 11 static proxy settings, bypass rules,
/// and WPAD/PAC (`WinHttpGetProxyForUrl`) when configured. Returns `None` for direct connections.
pub fn resolve_system_proxy_for_url(target_url: &str) -> Option<String> {
    let cfg = current_user_proxy_config();
    if let Some(ref raw_proxy) = cfg.proxy {
        if let Some(host) = extract_host(target_url) {
            if let Some(ref bypass) = cfg.proxy_bypass {
                if matches_bypass_list(&host, bypass) {
                    return None;
                }
            }
        }
        if let Some(chosen) = pick_proxy_entry(raw_proxy, target_url.starts_with("https://")) {
            return Some(chosen);
        }
    }

    if cfg.auto_detect || cfg.auto_config_url.is_some() {
        return resolve_pac_proxy(target_url, cfg.auto_detect, cfg.auto_config_url.as_deref());
    }

    None
}

/// Human-readable one-line summary of detected Windows 10 / 11 proxy state for Settings UI.
pub fn describe_system_proxy() -> String {
    let cfg = current_user_proxy_config();
    if let Some(p) = cfg.proxy {
        return format!("Win10/11 System Proxy active: {p}");
    }
    if let Some(pac) = cfg.auto_config_url {
        return format!("Win10/11 PAC auto-config: {pac}");
    }
    if cfg.auto_detect {
        return "Win10/11 WinHTTP auto-detect (WPAD) enabled".into();
    }
    "Direct connection (no Windows 10 / 11 system proxy configured)".into()
}

fn resolve_pac_proxy(target_url: &str, auto_detect: bool, pac_url: Option<&str>) -> Option<String> {
    let ua = wide_str("Muttstrap/1.0");
    let target_w = wide_str(target_url);
    let pac_w = pac_url.map(wide_str);
    // SAFETY: standard WinHTTP session open/query/close lifecycle with all returned buffers freed.
    unsafe {
        let session = WinHttpOpen(
            ua.as_ptr(),
            WINHTTP_ACCESS_TYPE_NO_PROXY,
            ptr::null(),
            ptr::null(),
            0,
        );
        if session.is_null() {
            return None;
        }
        let mut opts: WINHTTP_AUTOPROXY_OPTIONS = std::mem::zeroed();
        if auto_detect {
            opts.dwFlags |= WINHTTP_AUTOPROXY_AUTO_DETECT;
            opts.dwAutoDetectFlags = WINHTTP_AUTO_DETECT_TYPE_DHCP | WINHTTP_AUTO_DETECT_TYPE_DNS_A;
        }
        if let Some(ref pw) = pac_w {
            opts.dwFlags |= WINHTTP_AUTOPROXY_CONFIG_URL;
            opts.lpszAutoConfigUrl = pw.as_ptr();
        }
        opts.fAutoLogonIfChallenged = 1;

        let mut info: WINHTTP_PROXY_INFO = std::mem::zeroed();
        let ok = WinHttpGetProxyForUrl(session, target_w.as_ptr(), &mut opts, &mut info);
        let _ = WinHttpCloseHandle(session);
        if ok == 0 {
            return None;
        }
        let raw_proxy = take_winhttp_str(info.lpszProxy);
        let _ = take_winhttp_str(info.lpszProxyBypass);
        raw_proxy.and_then(|p| pick_proxy_entry(&p, target_url.starts_with("https://")))
    }
}

/// Parses WinINET/WinHTTP proxy list (`host:port` or `http=a:1;https=b:2;socks=c:3`) into a URL.
pub fn pick_proxy_entry(raw: &str, want_https: bool) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut http_val: Option<&str> = None;
    let mut https_val: Option<&str> = None;
    let mut socks_val: Option<&str> = None;
    let mut bare_val: Option<&str> = None;

    for part in trimmed.split([';', ' ']).map(str::trim).filter(|s| !s.is_empty()) {
        if let Some((scheme, addr)) = part.split_once('=') {
            match scheme.trim().to_ascii_lowercase().as_str() {
                "https" => https_val = Some(addr.trim()),
                "http" => http_val = Some(addr.trim()),
                "socks" | "socks5" => socks_val = Some(addr.trim()),
                _ => {}
            }
        } else if bare_val.is_none() {
            bare_val = Some(part);
        }
    }

    let chosen = if want_https {
        https_val.or(http_val).or(bare_val).or(socks_val)
    } else {
        http_val.or(bare_val).or(https_val).or(socks_val)
    }?;
    if chosen.contains("://") {
        Some(chosen.to_owned())
    } else if socks_val == Some(chosen) && http_val.is_none() && https_val.is_none() && bare_val.is_none() {
        Some(format!("socks5://{chosen}"))
    } else {
        Some(format!("http://{chosen}"))
    }
}

/// Extracts hostname (without port) from an `http://` or `https://` URL.
pub fn extract_host(url: &str) -> Option<String> {
    let rest = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
        .unwrap_or(url);
    let authority = rest.split('/').next()?;
    let host_port = authority.rsplit('@').next().unwrap_or(authority);
    let host = host_port.split(':').next()?.trim();
    (!host.is_empty()).then(|| host.to_ascii_lowercase())
}

/// Evaluates Windows proxy bypass rules (`<local>`, `*.domain.com`, exact hosts separated by `;`).
pub fn matches_bypass_list(host: &str, bypass_list: &str) -> bool {
    let h = host.trim().to_ascii_lowercase();
    if h.is_empty() {
        return false;
    }
    for rule in bypass_list.split([';', ',', ' ']).map(str::trim).filter(|s| !s.is_empty()) {
        let r = rule.to_ascii_lowercase();
        if r == "<local>" {
            if !h.contains('.') || h == "localhost" || h == "127.0.0.1" {
                return true;
            }
        } else if let Some(suffix) = r.strip_prefix("*.") {
            if h == suffix || h.ends_with(&format!(".{suffix}")) {
                return true;
            }
        } else if let Some(suffix) = r.strip_prefix('*') {
            if h.ends_with(suffix) {
                return true;
            }
        } else if h == r {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_wininet_proxy_strings_and_bypass_rules() {
        assert_eq!(
            pick_proxy_entry("127.0.0.1:8888", true),
            Some("http://127.0.0.1:8888".into())
        );
        assert_eq!(
            pick_proxy_entry("http=10.0.0.1:8080;https=10.0.0.2:8443", true),
            Some("http://10.0.0.2:8443".into())
        );
        assert_eq!(
            pick_proxy_entry("http=10.0.0.1:8080;https=10.0.0.2:8443", false),
            Some("http://10.0.0.1:8080".into())
        );
        assert_eq!(
            pick_proxy_entry("socks=127.0.0.1:1080", true),
            Some("socks5://127.0.0.1:1080".into())
        );
        assert!(matches_bypass_list("localhost", "<local>;*.corp.local"));
        assert!(matches_bypass_list("api.corp.local", "<local>;*.corp.local"));
        assert!(!matches_bypass_list("clientsettings.roblox.com", "<local>;*.corp.local"));
        assert_eq!(
            extract_host("https://clientsettings.roblox.com/v2/settings"),
            Some("clientsettings.roblox.com".into())
        );
    }
}
