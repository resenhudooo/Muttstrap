use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

fn main() {
    slint_build::compile("ui/app.slint").unwrap();
    println!("cargo:rerun-if-changed=assets/muttstrap.ico");
    println!("cargo:rerun-if-changed=build.rs");

    if env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        embed_windows_resources();
    }
}

fn find_rc_exe() -> Option<PathBuf> {
    if let Ok(path) = env::var("RC") {
        let p = PathBuf::from(path);
        if p.is_file() {
            return Some(p);
        }
    }
    if Command::new("rc.exe").arg("/?").output().is_ok() {
        return Some(PathBuf::from("rc.exe"));
    }
    let kits_bin = Path::new(r"C:\Program Files (x86)\Windows Kits\10\bin");
    if kits_bin.is_dir() {
        let mut versions: Vec<PathBuf> = fs::read_dir(kits_bin)
            .ok()?
            .flatten()
            .map(|e| e.path().join("x64").join("rc.exe"))
            .filter(|p| p.is_file())
            .collect();
        versions.sort();
        if let Some(newest) = versions.pop() {
            return Some(newest);
        }
    }
    None
}

fn parse_ver(v: &str) -> (u16, u16, u16, u16) {
    let mut parts = v.split(['.', '-', '+']);
    let major = parts.next().and_then(|s| s.parse().ok()).unwrap_or(0);
    let minor = parts.next().and_then(|s| s.parse().ok()).unwrap_or(1);
    let patch = parts.next().and_then(|s| s.parse().ok()).unwrap_or(0);
    (major, minor, patch, 0)
}

fn embed_windows_resources() {
    let Ok(manifest_dir) = env::var("CARGO_MANIFEST_DIR") else { return };
    let Ok(out_dir) = env::var("OUT_DIR") else { return };
    let ico_path = PathBuf::from(&manifest_dir).join("assets").join("muttstrap.ico");
    let Some(rc_exe) = find_rc_exe() else {
        println!("cargo:warning=rc.exe not found; building without embedded Windows icon/version/manifest metadata");
        return;
    };

    let out = PathBuf::from(out_dir);
    let manifest_path = out.join("muttstrap.manifest");
    let manifest_xml = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<assembly xmlns="urn:schemas-microsoft-com:asm.v1" manifestVersion="1.0">
  <dependency>
    <dependentAssembly>
      <assemblyIdentity type="win32" name="Microsoft.Windows.Common-Controls" version="6.0.0.0" processorArchitecture="*" publicKeyToken="6595b64144ccf1df" language="*"/>
    </dependentAssembly>
  </dependency>
  <compatibility xmlns="urn:schemas-microsoft-com:compatibility.v1">
    <application>
      <supportedOS Id="{8e0f7a12-bfb3-4fe8-b9a5-48fd50a15a9a}"/>
      <supportedOS Id="{1f676c76-80e1-4239-95bb-83d0f6d0da78}"/>
      <supportedOS Id="{4a2f28e3-53b9-4441-ba9c-d69d4a4a6e38}"/>
      <supportedOS Id="{35138b9a-5d96-4fbd-8e2d-a2440225f93a}"/>
    </application>
  </compatibility>
  <application xmlns="urn:schemas-microsoft-com:asm.v3">
    <windowsSettings>
      <dpiAware xmlns="http://schemas.microsoft.com/SMI/2005/WindowsSettings">true/pm</dpiAware>
      <dpiAwareness xmlns="http://schemas.microsoft.com/SMI/2016/WindowsSettings">PerMonitorV2</dpiAwareness>
    </windowsSettings>
  </application>
</assembly>
"#;
    if fs::write(&manifest_path, manifest_xml).is_err() {
        return;
    }

    let pkg_ver = env::var("CARGO_PKG_VERSION").unwrap_or_else(|_| "0.1.0".into());
    let (maj, min, pat, rev) = parse_ver(&pkg_ver);
    let icon_line = if ico_path.is_file() {
        let ico_escaped = ico_path.to_string_lossy().replace('\\', "\\\\");
        format!("1 ICON \"{ico_escaped}\"")
    } else {
        String::new()
    };
    let manifest_escaped = manifest_path.to_string_lossy().replace('\\', "\\\\");

    let rc_content = format!(
        r#"{icon_line}
1 24 "{manifest_escaped}"
1 VERSIONINFO
FILEVERSION {maj},{min},{pat},{rev}
PRODUCTVERSION {maj},{min},{pat},{rev}
FILEOS 0x40004
FILETYPE 0x1
BEGIN
  BLOCK "StringFileInfo"
  BEGIN
    BLOCK "040904B0"
    BEGIN
      VALUE "CompanyName", "Muttstrap"
      VALUE "FileDescription", "Muttstrap - Roblox Bootstrapper & FastFlag Manager"
      VALUE "FileVersion", "{pkg_ver}"
      VALUE "InternalName", "Muttstrap"
      VALUE "OriginalFilename", "Muttstrap.exe"
      VALUE "ProductName", "Muttstrap"
      VALUE "ProductVersion", "{pkg_ver}"
    END
  END
  BLOCK "VarFileInfo"
  BEGIN
    VALUE "Translation", 0x0409, 1200
  END
END
"#
    );

    let rc_file = out.join("muttstrap.rc");
    let res_file = out.join("muttstrap.res");
    if fs::write(&rc_file, rc_content).is_err() {
        return;
    }

    let status = Command::new(rc_exe)
        .args(["/nologo", "/fo"])
        .arg(&res_file)
        .arg(&rc_file)
        .status();

    if status.is_ok_and(|s| s.success()) && res_file.is_file() {
        println!("cargo:rustc-link-arg-bin=muttstrap={}", res_file.display());
    }
}
