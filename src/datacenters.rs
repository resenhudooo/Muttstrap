//! Roblox server datacenter resolution:
//! 1. Offline `128.116.x.0/24` map (zero network traffic).
//! 2. Strictly opt-in `ipinfo.io` lookup (`integrations.json -> showServerDetails == true`)
//!    only for public routable IPv4 addresses, backed by a persistent atomic cache capped at 500 entries.
use crate::{integrations, settings};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::fs;
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::time::Duration;

const MAX_CACHE_ENTRIES: usize = 500;

/// Offline mapping for Roblox's `128.116.x.0/24` datacenter blocks.
/// Returns `None` for non-Roblox IPs, unmapped third octets, or malformed strings.
pub fn lookup_datacenter(ip: &str) -> Option<&'static str> {
    let addr: Ipv4Addr = ip.trim().parse().ok()?;
    let [a, b, c, _] = addr.octets();
    if a != 128 || b != 116 {
        return None;
    }
    match c {
        1 | 63 | 116 => Some("Los Angeles, US"),
        22 | 99 => Some("Atlanta, US"),
        33 | 119 => Some("London, UK"),
        45 => Some("Miami, US"),
        48 | 101 => Some("Chicago, US"),
        50 => Some("Amsterdam, NL"),
        51 => Some("Sydney, AU"),
        54 => Some("Singapore, SG"),
        55 | 120 => Some("Tokyo, JP"),
        74 => Some("Frankfurt, DE"),
        84 => Some("Paris, FR"),
        95 => Some("Dallas, US"),
        97 => Some("San Jose, US"),
        104 => Some("Mumbai, IN"),
        115 => Some("Seattle, US"),
        123 => Some("Ashburn, US"),
        _ => None,
    }
}

/// True only for globally routable public IPv4 addresses.
/// Rejects RFC1918 (`10.*`, `172.16..=31.*`, `192.168.*`), loopback (`127.*`),
/// link-local (`169.254.*`), CGNAT (`100.64..=127.*`), `0.*`, multicast, and reserved ranges.
pub fn is_public_ipv4(ip: &str) -> bool {
    let Ok(addr) = ip.trim().parse::<Ipv4Addr>() else {
        return false;
    };
    let [a, b, _, _] = addr.octets();
    !(a == 0
        || a == 10
        || a == 127
        || (a == 100 && (64..=127).contains(&b))
        || (a == 169 && b == 254)
        || (a == 172 && (16..=31).contains(&b))
        || (a == 192 && b == 168)
        || a >= 224)
}

/// Persistent `ipinfo.io` cache file (`%APPDATA%\Muttstrap\ipinfo-cache.json`).
pub fn cache_path() -> PathBuf {
    settings::app_dir().join("ipinfo-cache.json")
}

/// Reads the user's opt-in preference from `integrations.json -> showServerDetails`.
pub fn ipinfo_opted_in() -> bool {
    integrations::load(&integrations::path()).show_server_details
}

/// Formats `ipinfo.io` location fields as `"City, Region, Country"`, deduplicating when `city == region`.
pub fn format_ipinfo_location(city: &str, region: &str, country: &str) -> Option<String> {
    let (city, region, country) = (city.trim(), region.trim(), country.trim());
    let mut parts: Vec<&str> = Vec::with_capacity(3);
    if !city.is_empty() {
        parts.push(city);
    }
    if !region.is_empty() && !city.eq_ignore_ascii_case(region) {
        parts.push(region);
    }
    if !country.is_empty() {
        parts.push(country);
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join(", "))
    }
}

fn load_cache(path: &Path) -> BTreeMap<String, String> {
    let Ok(bytes) = fs::read(path) else {
        return BTreeMap::new();
    };
    let body = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&bytes);
    serde_json::from_slice::<BTreeMap<String, String>>(body).unwrap_or_default()
}

fn save_cache(path: &Path, cache: &BTreeMap<String, String>) {
    if let Ok(bytes) = serde_json::to_vec_pretty(cache) {
        let _ = settings::write_atomic(path, &bytes);
    }
}

/// Resolves an IP to a human-readable region using:
/// 1) Offline `128.116.x.0/24` map,
/// 2) Persistent cache at `cache_file`,
/// 3) `fetcher` ONLY when `opt_in_ipinfo == true`, offline map returned `None`, and `ip` is a public IPv4.
pub fn resolve_region_with_fetcher<F>(
    ip: &str,
    opt_in_ipinfo: bool,
    cache_file: &Path,
    fetcher: F,
) -> Option<String>
where
    F: FnOnce(&str) -> Option<String>,
{
    let ip = ip.trim();
    if ip.is_empty() {
        return None;
    }
    if let Some(dc) = lookup_datacenter(ip) {
        return Some(dc.to_owned());
    }
    if !opt_in_ipinfo || !is_public_ipv4(ip) {
        return None;
    }

    let mut cache = load_cache(cache_file);
    if let Some(hit) = cache.get(ip).filter(|s| !s.trim().is_empty()) {
        return Some(hit.clone());
    }

    let resolved = fetcher(ip).map(|s| s.trim().to_owned()).filter(|s| !s.is_empty())?;
    while cache.len() >= MAX_CACHE_ENTRIES {
        let Some(first) = cache.keys().next().cloned() else { break };
        cache.remove(&first);
    }
    cache.insert(ip.to_owned(), resolved.clone());
    save_cache(cache_file, &cache);
    Some(resolved)
}

#[derive(Deserialize)]
struct IpInfoResp {
    #[serde(default)]
    city: String,
    #[serde(default)]
    region: String,
    #[serde(default)]
    country: String,
}

/// Unauthenticated `ipinfo.io` lookup (never sends Roblox cookies).
fn fetch_ipinfo_http(ip: &str) -> Option<String> {
    // Re-check public IPv4 right before building URL so no private IP or path characters ever leave the host.
    let parsed: Ipv4Addr = ip.trim().parse().ok()?;
    let clean = parsed.to_string();
    if !is_public_ipv4(&clean) {
        return None;
    }
    let url = format!("https://ipinfo.io/{clean}/json");
    let agent = crate::http::build_agent(&url, "Muttstrap/1.0", Duration::from_secs(5), Duration::from_secs(8));
    let resp = agent.get(&url).call().ok()?;
    let dto: IpInfoResp = resp.into_json().ok()?;
    format_ipinfo_location(&dto.city, &dto.region, &dto.country)
}

/// Resolves an IP to a datacenter/city region, honoring the `opt_in_ipinfo` gate and persistent cache.
pub fn resolve_region(ip: &str, opt_in_ipinfo: bool) -> Option<String> {
    resolve_region_with_fetcher(ip, opt_in_ipinfo, &cache_path(), fetch_ipinfo_http)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn tmp_cache(name: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!("muttstrap-ipinfo-{name}-{}.json", std::process::id()));
        let _ = fs::remove_file(&p);
        p
    }

    #[test]
    fn offline_datacenter_map_covers_all_octets() {
        assert_eq!(lookup_datacenter("128.116.55.9"), Some("Tokyo, JP"));
        assert_eq!(lookup_datacenter("128.116.120.4"), Some("Tokyo, JP"));
        assert_eq!(lookup_datacenter("128.116.1.10"), Some("Los Angeles, US"));
        assert_eq!(lookup_datacenter("128.116.63.10"), Some("Los Angeles, US"));
        assert_eq!(lookup_datacenter("128.116.116.10"), Some("Los Angeles, US"));
        assert_eq!(lookup_datacenter("128.116.22.1"), Some("Atlanta, US"));
        assert_eq!(lookup_datacenter("128.116.99.1"), Some("Atlanta, US"));
        assert_eq!(lookup_datacenter("128.116.33.1"), Some("London, UK"));
        assert_eq!(lookup_datacenter("128.116.119.1"), Some("London, UK"));
        assert_eq!(lookup_datacenter("128.116.45.2"), Some("Miami, US"));
        assert_eq!(lookup_datacenter("128.116.48.2"), Some("Chicago, US"));
        assert_eq!(lookup_datacenter("128.116.101.2"), Some("Chicago, US"));
        assert_eq!(lookup_datacenter("128.116.50.3"), Some("Amsterdam, NL"));
        assert_eq!(lookup_datacenter("128.116.51.3"), Some("Sydney, AU"));
        assert_eq!(lookup_datacenter("128.116.54.3"), Some("Singapore, SG"));
        assert_eq!(lookup_datacenter("128.116.74.3"), Some("Frankfurt, DE"));
        assert_eq!(lookup_datacenter("128.116.84.3"), Some("Paris, FR"));
        assert_eq!(lookup_datacenter("128.116.95.3"), Some("Dallas, US"));
        assert_eq!(lookup_datacenter("128.116.97.3"), Some("San Jose, US"));
        assert_eq!(lookup_datacenter("128.116.104.3"), Some("Mumbai, IN"));
        assert_eq!(lookup_datacenter("128.116.115.3"), Some("Seattle, US"));
        assert_eq!(lookup_datacenter("128.116.123.3"), Some("Ashburn, US"));
        assert_eq!(lookup_datacenter("128.116.250.3"), None);
        assert_eq!(lookup_datacenter("8.8.8.8"), None);
        assert_eq!(lookup_datacenter("128.116.55.999"), None);
    }

    #[test]
    fn ipinfo_privacy_gate_blocks_private_ips_and_opt_out() {
        let p = tmp_cache("gate");
        let calls = AtomicUsize::new(0);
        let fetcher = |_: &str| {
            calls.fetch_add(1, Ordering::SeqCst);
            Some("Should Never Run".into())
        };

        // Private / loopback / link-local IPs never invoke HTTP even when opted in
        for private in ["10.0.0.1", "127.0.0.1", "192.168.1.42", "172.16.0.1", "172.31.255.254", "169.254.10.20", "0.0.0.0"] {
            assert_eq!(resolve_region_with_fetcher(private, true, &p, fetcher), None, "{private}");
        }
        // Public IP with opt_in_ipinfo = false never invokes HTTP
        assert_eq!(resolve_region_with_fetcher("1.1.1.1", false, &p, fetcher), None);
        // Offline Roblox datacenter IP never invokes HTTP even when opted in
        assert_eq!(resolve_region_with_fetcher("128.116.55.9", true, &p, fetcher), Some("Tokyo, JP".into()));
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        let _ = fs::remove_file(&p);
    }

    #[test]
    fn ipinfo_cache_hit_skips_http_and_caps_at_500() {
        let p = tmp_cache("cache");
        let calls = AtomicUsize::new(0);
        let res1 = resolve_region_with_fetcher("8.8.8.8", true, &p, |_| {
            calls.fetch_add(1, Ordering::SeqCst);
            format_ipinfo_location("Mountain View", "California", "US")
        });
        assert_eq!(res1.as_deref(), Some("Mountain View, California, US"));
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        // Second lookup hits persistent cache and skips HTTP
        let res2 = resolve_region_with_fetcher("8.8.8.8", true, &p, |_| {
            calls.fetch_add(1, Ordering::SeqCst);
            Some("Wrong".into())
        });
        assert_eq!(res2.as_deref(), Some("Mountain View, California, US"));
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        // Deduplication when city == region
        assert_eq!(format_ipinfo_location("Singapore", "Singapore", "SG").as_deref(), Some("Singapore, SG"));

        // Cap at 500 entries
        let mut full = BTreeMap::new();
        for i in 0..MAX_CACHE_ENTRIES {
            full.insert(format!("198.51.{}.{}", i / 250, (i % 250) + 1), "Cached, US".to_owned());
        }
        save_cache(&p, &full);
        let _ = resolve_region_with_fetcher("1.1.1.1", true, &p, |_| Some("Sydney, AU".into()));
        assert_eq!(load_cache(&p).len(), MAX_CACHE_ENTRIES);
        assert_eq!(load_cache(&p).get("1.1.1.1").map(String::as_str), Some("Sydney, AU"));
        let _ = fs::remove_file(&p);
    }
}
