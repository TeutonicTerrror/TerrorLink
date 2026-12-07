use std::env;
use std::error::Error;
use std::fs;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::process::Command;

use backhand::compression::Compressor;
use backhand::{FilesystemCompressor, FilesystemWriter, NodeHeader};

const APP_ID: &str = "io.github.TeutonicTerrror.TerrorLink";
const RUNTIME_URL: &str =
    "https://github.com/AppImage/type2-runtime/releases/download/continuous/runtime-x86_64";

type Result<T = ()> = std::result::Result<T, Box<dyn Error>>;

fn main() -> Result {
    let task = env::args().nth(1).unwrap_or_else(|| "dist".into());
    if task != "dist" {
        return Err(format!("unknown task `{task}`, use `cargo dist`").into());
    }
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .ok_or("could not find the workspace root")?
        .to_path_buf();
    let release = root.join("target").join("release");
    let cargo = env::var("CARGO").unwrap_or_else(|_| "cargo".into());
    let built = Command::new(cargo)
        .current_dir(&root)
        .args(["build", "--release", "--locked", "-p", "terrorlink"])
        .status()?;
    if !built.success() {
        return Err("cargo build failed".into());
    }
    let artifact = if cfg!(windows) {
        release.join("terrorlink.exe")
    } else if cfg!(target_os = "linux") {
        appimage(&root, &release)?
    } else {
        release.join("terrorlink")
    };
    println!("Built {}", artifact.display());
    Ok(())
}

fn appimage(root: &Path, release: &Path) -> Result<PathBuf> {
    let runtime = runtime(&root.join("target").join("appimage-runtime-x86_64"))?;
    let binary = fs::read(release.join("terrorlink"))?;
    let icon = fs::read(release.join("terrorlink.png"))?;
    let desktop = fs::read(
        root.join("packaging")
            .join("linux")
            .join(format!("{APP_ID}.desktop")),
    )?;

    let executable = NodeHeader {
        permissions: 0o755,
        uid: 0,
        gid: 0,
        mtime: 0,
    };
    let regular = NodeHeader {
        permissions: 0o644,
        ..executable
    };

    let mut image = FilesystemWriter::default();
    image.set_compressor(FilesystemCompressor::new(Compressor::Zstd, None)?);
    image.set_root_mode(0o755);
    image.set_time(0);
    image.push_dir_all("usr/bin", executable)?;
    image.push_dir_all("usr/share/applications", executable)?;
    image.push_dir_all("usr/share/icons/hicolor/256x256/apps", executable)?;
    image.push_file(Cursor::new(binary), "usr/bin/terrorlink", executable)?;
    image.push_file(
        Cursor::new(desktop.clone()),
        format!("usr/share/applications/{APP_ID}.desktop"),
        regular,
    )?;
    image.push_file(
        Cursor::new(icon.clone()),
        "usr/share/icons/hicolor/256x256/apps/terrorlink.png",
        regular,
    )?;
    image.push_file(Cursor::new(desktop), format!("{APP_ID}.desktop"), regular)?;
    image.push_file(Cursor::new(icon), "terrorlink.png", regular)?;
    image.push_symlink("terrorlink.png", ".DirIcon", executable)?;
    image.push_symlink("usr/bin/terrorlink", "AppRun", executable)?;

    let mut squashfs = Cursor::new(Vec::new());
    image.write(&mut squashfs)?;

    let output = release.join("TerrorLink-x86_64.AppImage");
    let staged = release.join("TerrorLink-x86_64.AppImage.new");
    let mut bytes = runtime;
    bytes.extend_from_slice(squashfs.get_ref());
    fs::write(&staged, bytes)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&staged, fs::Permissions::from_mode(0o755))?;
    }
    fs::rename(&staged, &output)?;
    Ok(output)
}

fn is_runtime(bytes: &[u8]) -> bool {
    bytes.starts_with(b"\x7fELF") && bytes.get(8..11) == Some(b"AI\x02")
}

fn runtime(cache: &Path) -> Result<Vec<u8>> {
    if let Ok(bytes) = fs::read(cache) {
        if is_runtime(&bytes) {
            return Ok(bytes);
        }
    }
    let downloaded = Command::new("curl")
        .args(["--proto", "=https", "-sSfL", "-o"])
        .arg(cache)
        .arg(RUNTIME_URL)
        .status()?;
    let bytes = fs::read(cache).unwrap_or_default();
    if !downloaded.success() || !is_runtime(&bytes) {
        let _ = fs::remove_file(cache);
        return Err("could not download the AppImage runtime".into());
    }
    Ok(bytes)
}
