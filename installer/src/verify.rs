use ed25519_dalek::{Signature, VerifyingKey};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::fs;
use std::io::{self, Read};
use std::path::Path;

pub const DEFAULT_RELEASE_API_URL: &str = match option_env!("MUTTSTRAP_RELEASE_API_URL") {
    Some(url) if !url.is_empty() => url,
    _ => "https://api.github.com/repos/4anti/Muttstrap/releases/latest",
};

/// Public Ed25519 key matching `src/updater.rs` and `.github/workflows/release.yml`.
pub const UPDATE_VERIFY_KEY: [u8; 32] = [
    221, 248, 185, 145, 9, 8, 140, 169, 170, 247, 4, 225, 240, 39, 218, 204,
    9, 206, 163, 106, 144, 47, 143, 81, 179, 50, 189, 95, 67, 121, 198, 174,
];

#[derive(Debug, Clone, Deserialize)]
pub struct ReleaseAsset {
    pub name: String,
    pub browser_download_url: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ReleasePayload {
    pub tag_name: String,
    #[serde(default)]
    pub assets: Vec<ReleaseAsset>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseBundleUrls {
    pub tag_name: String,
    pub exe_url: String,
    pub sha256_url: String,
    pub sig_url: String,
}

pub fn active_verify_key() -> [u8; 32] {
    option_env!("MUTTSTRAP_ED25519_PUBKEY_HEX")
        .and_then(parse_hex_pubkey)
        .unwrap_or(UPDATE_VERIFY_KEY)
}

pub fn parse_hex_pubkey(hex: &str) -> Option<[u8; 32]> {
    let trimmed = hex.trim();
    if trimmed.len() != 64 || !trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let mut out = [0u8; 32];
    for i in 0..32 {
        out[i] = u8::from_str_radix(&trimmed[i * 2..i * 2 + 2], 16).ok()?;
    }
    VerifyingKey::from_bytes(&out).ok().filter(|vk| !vk.is_weak()).map(|_| out)
}

pub fn canonical_sign_message(tag_name: &str, sha256_lower_hex: &str) -> String {
    format!("muttstrap-update-v1:{tag_name}:{sha256_lower_hex}")
}

/// Resolves the release API URL for either `/releases/latest` or an explicit `--tag vX.Y.Z`.
pub fn build_api_url(base_api_url: &str, tag: Option<&str>) -> String {
    let Some(tag) = tag.map(str::trim).filter(|t| !t.is_empty()) else {
        return base_api_url.to_owned();
    };
    let normalized_tag = if tag.starts_with(['v', 'V']) {
        tag.to_owned()
    } else {
        format!("v{tag}")
    };
    if let Some(prefix) = base_api_url.strip_suffix("/latest") {
        format!("{prefix}/tags/{normalized_tag}")
    } else {
        base_api_url.to_owned()
    }
}

/// `https://api.github.com/repos/O/R/releases/latest` -> `https://github.com/O/R`.
pub fn web_repo_url(api_url: &str) -> Option<String> {
    let rest = api_url.strip_prefix("https://api.github.com/repos/")?;
    let mut parts = rest.split('/');
    let (owner, repo) = (parts.next()?, parts.next()?);
    if owner.is_empty() || repo.is_empty() {
        return None;
    }
    Some(format!("https://github.com/{owner}/{repo}"))
}

/// Tag from a `.../releases/tag/<tag>` URL (where github.com's `/releases/latest` redirects).
pub fn tag_from_release_url(url: &str) -> Option<String> {
    let tag = url.split("/releases/tag/").nth(1)?.split(['?', '#', '/']).next()?.trim();
    (!tag.is_empty()).then(|| tag.to_owned())
}

/// Release payload for `tag` from github.com's fixed download URLs (no REST API). Only the tag is
/// taken on trust; the exe is still verified against its SHA-256 and Ed25519 signature.
pub fn release_from_tag(repo: &str, tag: &str) -> ReleasePayload {
    let asset = |name: &str| ReleaseAsset {
        name: name.to_owned(),
        browser_download_url: format!("{repo}/releases/download/{tag}/{name}"),
    };
    ReleasePayload {
        tag_name: tag.to_owned(),
        assets: vec![asset("Muttstrap.exe"), asset("Muttstrap.exe.sha256"), asset("Muttstrap.exe.sig")],
    }
}

/// Selects `Muttstrap.exe` (never `MuttstrapSetup.exe`) and its exact `.sha256` and `.sig` sidecars.
pub fn select_release_assets(release: &ReleasePayload) -> Result<ReleaseBundleUrls, String> {
    let tag = release.tag_name.trim();
    if tag.is_empty() {
        return Err("Release metadata is missing tag_name.".into());
    }

    let is_exe = |name: &str| name.to_ascii_lowercase().ends_with(".exe");
    let exe = release
        .assets
        .iter()
        .find(|a| a.name.eq_ignore_ascii_case("Muttstrap.exe"))
        .or_else(|| {
            release
                .assets
                .iter()
                .find(|a| is_exe(&a.name) && !a.name.to_ascii_lowercase().contains("setup"))
        })
        .ok_or_else(|| "Release does not contain Muttstrap.exe.".to_owned())?;

    let expected_sha = format!("{}.sha256", exe.name);
    let expected_sig = format!("{}.sig", exe.name);

    let sha256 = release
        .assets
        .iter()
        .find(|a| a.name.eq_ignore_ascii_case(&expected_sha))
        .ok_or_else(|| format!("Refusing unsigned release: missing {expected_sha}."))?;

    let sig = release
        .assets
        .iter()
        .find(|a| a.name.eq_ignore_ascii_case(&expected_sig))
        .ok_or_else(|| format!("Refusing unsigned release: missing {expected_sig}."))?;

    for (label, url) in [
        (&exe.name, &exe.browser_download_url),
        (&sha256.name, &sha256.browser_download_url),
        (&sig.name, &sig.browser_download_url),
    ] {
        if !url.trim().starts_with("https://") {
            return Err(format!("Refusing non-HTTPS download URL for {label}."));
        }
    }

    Ok(ReleaseBundleUrls {
        tag_name: tag.to_owned(),
        exe_url: exe.browser_download_url.trim().to_owned(),
        sha256_url: sha256.browser_download_url.trim().to_owned(),
        sig_url: sig.browser_download_url.trim().to_owned(),
    })
}

pub fn parse_sha256_text(text: &str) -> Result<String, String> {
    let token = text
        .trim()
        .trim_start_matches('\u{feff}')
        .split_whitespace()
        .next()
        .unwrap_or_default();
    if token.len() != 64 || !token.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("Invalid .sha256 checksum format.".into());
    }
    Ok(token.to_ascii_lowercase())
}

fn decode_base64_64(trimmed: &str) -> Option<[u8; 64]> {
    let mut vals = Vec::with_capacity(64);
    let mut buf: u32 = 0;
    let mut bits: u8 = 0;
    for b in trimmed.bytes() {
        if b == b'=' {
            break;
        }
        let v = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ if b.is_ascii_whitespace() => continue,
            _ => return None,
        };
        buf = (buf << 6) | u32::from(v);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            vals.push(((buf >> bits) & 0xff) as u8);
        }
    }
    vals.try_into().ok()
}

pub fn parse_signature_bytes(text: &str) -> Result<[u8; 64], String> {
    let trimmed = text.trim().trim_start_matches('\u{feff}');
    if trimmed.len() == 128 && trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
        let mut out = [0u8; 64];
        for i in 0..64 {
            out[i] = u8::from_str_radix(&trimmed[i * 2..i * 2 + 2], 16)
                .map_err(|_| "Invalid hex signature.".to_owned())?;
        }
        return Ok(out);
    }
    decode_base64_64(trimmed)
        .ok_or_else(|| "Signature must be 128-char hex or base64-encoded 64-byte Ed25519 signature.".to_owned())
}

pub fn sha256_file_hex(path: &Path) -> io::Result<String> {
    let mut file = fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher.finalize().iter().map(|b| format!("{b:02x}")).collect())
}

pub fn verify_release_bundle(
    part_path: &Path,
    tag_name: &str,
    expected_sha256_text: &str,
    sig_text: &str,
    pubkey: &[u8; 32],
) -> Result<String, String> {
    let result = (|| -> Result<String, String> {
        let expected_hex = parse_sha256_text(expected_sha256_text)?;
        let sig_bytes = parse_signature_bytes(sig_text)?;
        let actual_hex =
            sha256_file_hex(part_path).map_err(|e| format!("Failed hashing downloaded binary: {e}"))?;

        if actual_hex != expected_hex {
            return Err("SHA-256 checksum mismatch for downloaded Muttstrap.exe.".into());
        }

        let vk = VerifyingKey::from_bytes(pubkey)
            .map_err(|_| "Invalid embedded Ed25519 verifying key.".to_owned())?;
        let sig = Signature::from_bytes(&sig_bytes);
        let msg = canonical_sign_message(tag_name, &actual_hex);

        vk.verify_strict(msg.as_bytes(), &sig)
            .map_err(|_| "Ed25519 release signature verification failed.".to_owned())?;

        Ok(actual_hex)
    })();

    if result.is_err() {
        let _ = fs::remove_file(part_path);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::{Signer, SigningKey};

    fn asset(name: &str, url: &str) -> ReleaseAsset {
        ReleaseAsset { name: name.into(), browser_download_url: url.into() }
    }

    #[test]
    fn prefers_main_exe_over_setup_stub_and_requires_exact_sidecars() {
        let payload = ReleasePayload {
            tag_name: "v0.1.0".into(),
            assets: vec![
                asset("MuttstrapSetup.exe", "https://example.com/MuttstrapSetup.exe"),
                asset("MuttstrapSetup.exe.sha256", "https://example.com/MuttstrapSetup.exe.sha256"),
                asset("MuttstrapSetup.exe.sig", "https://example.com/MuttstrapSetup.exe.sig"),
                asset("Muttstrap.exe", "https://example.com/Muttstrap.exe"),
                asset("Muttstrap.exe.sha256", "https://example.com/Muttstrap.exe.sha256"),
                asset("Muttstrap.exe.sig", "https://example.com/Muttstrap.exe.sig"),
            ],
        };
        let bundle = select_release_assets(&payload).unwrap();
        assert_eq!(bundle.exe_url, "https://example.com/Muttstrap.exe");
        assert_eq!(bundle.sha256_url, "https://example.com/Muttstrap.exe.sha256");
        assert_eq!(bundle.sig_url, "https://example.com/Muttstrap.exe.sig");

        // Must fail when Muttstrap.exe.sig is absent even if MuttstrapSetup.exe.sig exists.
        let missing_main_sig = ReleasePayload {
            tag_name: "v0.1.0".into(),
            assets: vec![
                asset("MuttstrapSetup.exe.sig", "https://example.com/MuttstrapSetup.exe.sig"),
                asset("Muttstrap.exe", "https://example.com/Muttstrap.exe"),
                asset("Muttstrap.exe.sha256", "https://example.com/Muttstrap.exe.sha256"),
            ],
        };
        assert!(select_release_assets(&missing_main_sig).is_err());
    }

    #[test]
    fn github_com_fallback_builds_a_valid_bundle() {
        let repo = web_repo_url(DEFAULT_RELEASE_API_URL).unwrap();
        assert_eq!(repo, "https://github.com/4anti/Muttstrap");
        assert_eq!(tag_from_release_url(&format!("{repo}/releases/tag/v2.0.0")).as_deref(), Some("v2.0.0"));
        assert_eq!(tag_from_release_url(&format!("{repo}/releases")), None);
        let b = select_release_assets(&release_from_tag(&repo, "v2.0.0")).unwrap();
        assert_eq!(b.exe_url, "https://github.com/4anti/Muttstrap/releases/download/v2.0.0/Muttstrap.exe");
    }

    #[test]
    fn refuses_non_https_urls_and_builds_tag_urls() {
        let bad = ReleasePayload {
            tag_name: "v0.1.0".into(),
            assets: vec![
                asset("Muttstrap.exe", "http://example.com/Muttstrap.exe"),
                asset("Muttstrap.exe.sha256", "https://example.com/Muttstrap.exe.sha256"),
                asset("Muttstrap.exe.sig", "https://example.com/Muttstrap.exe.sig"),
            ],
        };
        assert!(select_release_assets(&bad).unwrap_err().contains("HTTPS"));
        assert_eq!(
            build_api_url("https://api.github.com/repos/4anti/Muttstrap/releases/latest", Some("0.2.0")),
            "https://api.github.com/repos/4anti/Muttstrap/releases/tags/v0.2.0"
        );
    }

    #[test]
    fn verifies_sha256_and_ed25519_signature_and_deletes_tampered_file() {
        let dir = std::env::temp_dir().join(format!("muttstrap-setup-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let part = dir.join("Muttstrap.exe.part");
        fs::write(&part, b"signed-installer-payload").unwrap();

        let digest = sha256_file_hex(&part).unwrap();
        let sk = SigningKey::from_bytes(&[7u8; 32]);
        let vk_bytes = sk.verifying_key().to_bytes();
        let msg = canonical_sign_message("v0.1.0", &digest);
        let sig = sk.sign(msg.as_bytes());
        let sig_hex: String = sig.to_bytes().iter().map(|b| format!("{b:02x}")).collect();

        assert_eq!(
            verify_release_bundle(&part, "v0.1.0", &format!("{digest}  Muttstrap.exe"), &sig_hex, &vk_bytes).unwrap(),
            digest
        );
        assert!(part.exists());

        // Tamper payload: verification must fail and delete the part file.
        fs::write(&part, b"tampered").unwrap();
        assert!(verify_release_bundle(&part, "v0.1.0", &digest, &sig_hex, &vk_bytes).is_err());
        assert!(!part.exists());

        let _ = fs::remove_dir_all(&dir);
    }
}
