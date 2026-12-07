use std::path::PathBuf;
use std::time::Duration;

use sha2::{Digest, Sha256};

const RELEASE_BASE: &str = "https://github.com/TeutonicTerrror/TerrorLink/releases/latest/download";

#[cfg(windows)]
const ASSET: &str = "terrorlink.exe";
#[cfg(windows)]
const MANIFEST: &str = "version.yml";

#[cfg(not(windows))]
const ASSET: &str = "TerrorLink-x86_64.AppImage";
#[cfg(not(windows))]
const MANIFEST: &str = "version-linux.yml";

fn is_program(bytes: &[u8]) -> bool {
    if cfg!(windows) {
        bytes.starts_with(b"MZ")
    } else {
        bytes.starts_with(b"\x7fELF") && bytes.get(8..11) == Some(b"AI\x02")
    }
}

fn installed_path() -> Option<PathBuf> {
    if cfg!(windows) {
        std::env::current_exe().ok()
    } else {
        std::env::var_os("APPIMAGE").map(PathBuf::from)
    }
}

#[derive(Debug, PartialEq)]
pub struct Manifest {
    pub version: String,
    pub url: String,
    pub sha256: String,
}

pub fn parse_manifest(raw: &str) -> Option<Manifest> {
    let field = |key: &str| {
        raw.lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                (name.trim() == key).then(|| value.trim().trim_matches(['"', '\'']).to_string())
            })
            .filter(|value| !value.is_empty())
    };
    Some(Manifest {
        version: field("version")?,
        url: field("url").unwrap_or_else(|| format!("{RELEASE_BASE}/{ASSET}")),
        sha256: field("sha256").unwrap_or_default(),
    })
}

pub fn is_newer(candidate: &str, current: &str) -> bool {
    let parse = |version: &str| {
        let mut parts: Vec<u64> = version
            .trim()
            .trim_start_matches('v')
            .split(['.', '-', '+'])
            .take(3)
            .map(|part| part.parse().unwrap_or(0))
            .collect();
        parts.resize(3, 0);
        parts
    };
    parse(candidate) > parse(current)
}

fn exe_sibling(extension: &str) -> Option<PathBuf> {
    installed_path().map(|exe| exe.with_extension(extension))
}

pub fn remove_leftovers() {
    for extension in ["old", "new"] {
        if let Some(path) = exe_sibling(extension) {
            let _ = std::fs::remove_file(path);
        }
    }
}

pub const RESTART_ARG: &str = "--after-update";

pub fn restart() -> bool {
    installed_path()
        .and_then(|exe| {
            std::process::Command::new(exe)
                .arg(RESTART_ARG)
                .spawn()
                .ok()
        })
        .is_some()
}

pub async fn check_and_install() -> Result<Option<String>, String> {
    let current = env!("CARGO_PKG_VERSION");
    let Some(exe) = installed_path() else {
        return Ok(None);
    };
    let client = reqwest::Client::builder()
        .user_agent(format!("TerrorLink/{current}"))
        .build()
        .map_err(|error| error.to_string())?;
    let raw = client
        .get(format!("{RELEASE_BASE}/{MANIFEST}"))
        .timeout(Duration::from_secs(15))
        .send()
        .await
        .and_then(|response| response.error_for_status())
        .map_err(|error| format!("could not fetch {MANIFEST}: {error}"))?
        .text()
        .await
        .map_err(|error| format!("could not read {MANIFEST}: {error}"))?;
    let manifest = parse_manifest(&raw).ok_or(format!("{MANIFEST} needs a version"))?;
    if !is_newer(&manifest.version, current) {
        return Ok(None);
    }
    let bytes = client
        .get(&manifest.url)
        .timeout(Duration::from_secs(600))
        .send()
        .await
        .and_then(|response| response.error_for_status())
        .map_err(|error| format!("download failed: {error}"))?
        .bytes()
        .await
        .map_err(|error| format!("download failed: {error}"))?;
    if !is_program(&bytes) {
        return Err("the download is not a program for this platform".into());
    }
    if !hex::encode(Sha256::digest(&bytes)).eq_ignore_ascii_case(&manifest.sha256) {
        return Err("the download failed its SHA-256 check".into());
    }
    let staged = exe.with_extension("new");
    let old = exe.with_extension("old");
    tokio::fs::write(&staged, &bytes)
        .await
        .map_err(|error| format!("could not save the update: {error}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&staged, std::fs::Permissions::from_mode(0o755))
            .map_err(|error| format!("could not save the update: {error}"))?;
    }
    let _ = std::fs::remove_file(&old);
    std::fs::rename(&exe, &old)
        .map_err(|error| format!("could not replace the program: {error}"))?;
    if let Err(error) = std::fs::rename(&staged, &exe) {
        let _ = std::fs::rename(&old, &exe);
        return Err(format!("could not install the update: {error}"));
    }
    Ok(Some(manifest.version))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_manifest() {
        let raw = "version: \"2.1.0\"\nurl: https://example.com/a.exe\nsha256:\n";
        assert_eq!(
            parse_manifest(raw),
            Some(Manifest {
                version: "2.1.0".into(),
                url: "https://example.com/a.exe".into(),
                sha256: String::new(),
            })
        );
        assert_eq!(parse_manifest("url: x"), None);
        assert_eq!(
            parse_manifest("version: 2.1.0").map(|m| m.url),
            Some(format!("{RELEASE_BASE}/{ASSET}"))
        );
    }

    #[test]
    fn recognises_programs() {
        let mut appimage = b"\x7fELF\x02\x01\x01\x00AI\x02".to_vec();
        appimage.extend_from_slice(&[0; 8]);
        assert_eq!(is_program(&appimage), !cfg!(windows));
        assert_eq!(is_program(b"MZ\x90\x00"), cfg!(windows));
        assert!(!is_program(b"\x7fELF\x02\x01\x01\x00\x00\x00\x00"));
    }

    #[test]
    fn compares_versions() {
        assert!(is_newer("2.0.1", "2.0.0"));
        assert!(is_newer("v2.10.0", "2.9.9"));
        assert!(!is_newer("2.0.0", "2.0.0"));
        assert!(!is_newer("1.9", "2.0.0"));
    }
}
