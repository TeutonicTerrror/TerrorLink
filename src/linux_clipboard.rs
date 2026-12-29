use crate::platform::ClipboardAttachment;
use std::{io::Read, time::Duration};
use wl_clipboard_rs::paste::{self, ClipboardType::Regular, MimeType, Seat::Unspecified};

const TYPES: &[&str] = &[
    "text/uri-list",
    "x-special/gnome-copied-files",
    "image/png",
    "image/jpeg",
    "image/webp",
    "image/gif",
    "image/bmp",
    "image/tiff",
    "image/svg+xml",
];

pub fn decode(mime: &str, bytes: Vec<u8>) -> Option<ClipboardAttachment> {
    if let Some(format) = mime.strip_prefix("image/") {
        let ext = if format == "svg+xml" { "svg" } else { format };
        return (!bytes.is_empty()).then(|| ClipboardAttachment::Image(ext.into(), bytes));
    }
    let path = std::str::from_utf8(&bytes)
        .ok()?
        .lines()
        .filter(|line| line.starts_with("file://"))
        .filter_map(|line| url::Url::parse(line).ok()?.to_file_path().ok())
        .find(|path| path.is_file())?;
    Some(ClipboardAttachment::Files(vec![path]))
}

pub fn read() -> Option<ClipboardAttachment> {
    if std::env::var_os("WAYLAND_DISPLAY").is_some() {
        if let Ok(types) = paste::get_mime_types(Regular, Unspecified) {
            return TYPES
                .iter()
                .filter(|&&mime| types.contains(mime))
                .find_map(|mime| {
                    let (reader, _) =
                        paste::get_contents(Regular, Unspecified, MimeType::Specific(mime)).ok()?;
                    let mut bytes = Vec::new();
                    reader
                        .take(crate::protocol::MAX_ATTACHMENT_BYTES as u64 + 1)
                        .read_to_end(&mut bytes)
                        .ok()?;
                    decode(mime, bytes)
                });
        }
    }
    let clipboard = x11_clipboard::Clipboard::new().ok()?;
    let atoms = &clipboard.getter.atoms;
    let load = |target| {
        clipboard
            .load(
                atoms.clipboard,
                target,
                atoms.property,
                Duration::from_secs(2),
            )
            .ok()
    };
    let targets = load(atoms.targets)?;
    TYPES.iter().find_map(|mime| {
        let atom = clipboard.getter.get_atom(mime).ok()?;
        if !targets.as_chunks::<4>().0.contains(&atom.to_ne_bytes()) {
            return None;
        }
        decode(mime, load(atom)?)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copied_files() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml");
        let uri = url::Url::from_file_path(&path)
            .unwrap()
            .to_string()
            .replace("Cargo", "%43argo");
        for prefix in ["# comment\r\n", "copy\n", "cut\n"] {
            let data = format!("{prefix}https://example.org/\r\n{uri}\r\n");
            assert!(
                matches!(decode(TYPES[0], data.into_bytes()), Some(ClipboardAttachment::Files(files)) if files == [path.clone()])
            );
        }
        assert!(decode(TYPES[0], b"file://remote/etc/passwd".to_vec()).is_none());
    }

    #[test]
    fn preserves_image_format() {
        assert!(
            matches!(decode("image/jpeg", vec![1,2]), Some(ClipboardAttachment::Image(ext, data)) if ext == "jpeg" && data == [1,2])
        );
    }
}
