//! Centralized HTTP agent builder honoring Windows 11 WinHTTP system proxy (`System`),
//! direct connections (`Direct`), or explicit manual proxy URL (`Manual`).
use crate::settings::Settings;
use crate::win;
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProxyMode {
    System,
    Direct,
    Manual,
}

impl ProxyMode {
    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "direct" => Self::Direct,
            "manual" => Self::Manual,
            _ => Self::System,
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::System => "System",
            Self::Direct => "Direct",
            Self::Manual => "Manual",
        }
    }
}

#[derive(Clone, Debug)]
struct ProxyConfig {
    mode: ProxyMode,
    manual_url: String,
}

static CONFIG: OnceLock<Mutex<ProxyConfig>> = OnceLock::new();

fn config() -> &'static Mutex<ProxyConfig> {
    CONFIG.get_or_init(|| {
        Mutex::new(ProxyConfig {
            mode: ProxyMode::System,
            manual_url: String::new(),
        })
    })
}

/// Syncs active proxy settings from `Settings` (`proxyMode`, `proxyUrl`).
pub fn sync_from_settings(store: &Settings) {
    let mode = ProxyMode::parse(&store.get_str("proxyMode", "System"));
    let manual_url = store.get_str("proxyUrl", "").trim().to_owned();
    let mut g = config().lock().unwrap_or_else(|p| p.into_inner());
    g.mode = mode;
    g.manual_url = manual_url;
}

/// Resolves the effective proxy URL for `target_url` given the active mode.
pub fn effective_proxy_for(target_url: &str) -> Option<String> {
    let cfg = config().lock().unwrap_or_else(|p| p.into_inner()).clone();
    match cfg.mode {
        ProxyMode::Direct => None,
        ProxyMode::Manual => {
            let trimmed = cfg.manual_url.trim();
            if trimmed.is_empty() {
                None
            } else if trimmed.contains("://") {
                Some(trimmed.to_owned())
            } else {
                Some(format!("http://{trimmed}"))
            }
        }
        ProxyMode::System => {
            if let Some(win_proxy) = win::proxy::resolve_system_proxy_for_url(target_url) {
                return Some(win_proxy);
            }
            for var in ["HTTPS_PROXY", "https_proxy", "HTTP_PROXY", "http_proxy"] {
                if let Ok(val) = std::env::var(var) {
                    let t = val.trim();
                    if !t.is_empty() {
                        return Some(t.to_owned());
                    }
                }
            }
            None
        }
    }
}

/// Builds a `ureq::Agent` configured with Windows 11 system proxy / manual proxy / direct mode.
pub fn build_agent(
    target_url_hint: &str,
    user_agent: &str,
    connect_timeout: Duration,
    read_timeout: Duration,
) -> ureq::Agent {
    let mut builder = ureq::AgentBuilder::new()
        .user_agent(user_agent)
        .timeout_connect(connect_timeout)
        .timeout_read(read_timeout);

    if let Some(proxy_url) = effective_proxy_for(target_url_hint) {
        if let Ok(proxy) = ureq::Proxy::new(&proxy_url) {
            builder = builder.proxy(proxy);
        }
    }
    builder.build()
}

/// Builds a direct (no-proxy) `ureq::Agent` for fallback chains.
pub fn build_direct_agent(user_agent: &str, connect_timeout: Duration, read_timeout: Duration) -> ureq::Agent {
    ureq::AgentBuilder::new()
        .user_agent(user_agent)
        .timeout_connect(connect_timeout)
        .timeout_read(read_timeout)
        .build()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proxy_mode_parses_and_manual_formats() {
        assert_eq!(ProxyMode::parse("System"), ProxyMode::System);
        assert_eq!(ProxyMode::parse("direct"), ProxyMode::Direct);
        assert_eq!(ProxyMode::parse("MANUAL"), ProxyMode::Manual);
        assert_eq!(ProxyMode::parse("bogus"), ProxyMode::System);

        {
            let mut g = config().lock().unwrap();
            g.mode = ProxyMode::Manual;
            g.manual_url = "127.0.0.1:8080".into();
        }
        assert_eq!(
            effective_proxy_for("https://clientsettings.roblox.com"),
            Some("http://127.0.0.1:8080".into())
        );
        {
            let mut g = config().lock().unwrap();
            g.mode = ProxyMode::Direct;
            g.manual_url.clear();
        }
        assert_eq!(effective_proxy_for("https://clientsettings.roblox.com"), None);
        {
            let mut g = config().lock().unwrap();
            g.mode = ProxyMode::System;
        }
    }
}
