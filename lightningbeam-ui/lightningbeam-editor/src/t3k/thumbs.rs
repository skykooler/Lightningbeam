//! Bounded on-disk cache of downscaled tone thumbnails.
//!
//! Tone images are ~1000 px JPEGs (80-300 KB), served `immutable` for a year, so a given URL never
//! changes. We keep only a ~160 px copy (~10 KB) of at most [`MAX_ENTRIES`] images, evicting the
//! least recently used, so this can never grow into a mirror of the catalog.

use std::path::PathBuf;
use std::time::SystemTime;

pub const MAX_ENTRIES: usize = 200;
const THUMB_PX: u32 = 160;

pub struct Thumb {
    pub size: [usize; 2],
    pub rgba: Vec<u8>,
}

/// Disk file for a URL: the URL with every unsafe character replaced, so it is a plain file name.
fn file_for(url: &str) -> PathBuf {
    let name: String = url
        .trim_start_matches("https://")
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '.' { c } else { '_' })
        .take(120)
        .collect();
    super::thumbs_dir().join(format!("{name}.jpg"))
}

fn decode(bytes: &[u8]) -> Result<Thumb, String> {
    let img = image::load_from_memory(bytes).map_err(|e| e.to_string())?.to_rgba8();
    Ok(Thumb { size: [img.width() as usize, img.height() as usize], rgba: img.into_raw() })
}

/// Thumbnail for `url`: from disk if cached, else fetched, downscaled and stored.
pub fn load(client: &tone3000::Client, url: &str) -> Result<Thumb, String> {
    let path = file_for(url);
    if let Ok(bytes) = std::fs::read(&path) {
        if let Ok(thumb) = decode(&bytes) {
            // Touch for LRU ordering (best effort).
            if let Ok(f) = std::fs::File::options().write(true).open(&path) {
                let _ = f.set_modified(SystemTime::now());
            }
            return Ok(thumb);
        }
        let _ = std::fs::remove_file(&path); // corrupt entry
    }

    let full = client.fetch_image(url).map_err(|e| e.to_string())?;
    let small = image::load_from_memory(&full).map_err(|e| e.to_string())?.thumbnail(THUMB_PX, THUMB_PX);

    let mut jpeg = Vec::new();
    let rgb = small.to_rgb8();
    let encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 82);
    if rgb.write_with_encoder(encoder).is_ok() {
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        if std::fs::write(&path, &jpeg).is_ok() {
            prune();
        }
    }
    let rgba = small.to_rgba8();
    Ok(Thumb { size: [rgba.width() as usize, rgba.height() as usize], rgba: rgba.into_raw() })
}

/// Evict the least recently used entries beyond [`MAX_ENTRIES`].
fn prune() {
    let Ok(rd) = std::fs::read_dir(super::thumbs_dir()) else { return };
    let mut files: Vec<(SystemTime, PathBuf)> = rd
        .flatten()
        .filter(|e| e.path().extension().and_then(|x| x.to_str()) == Some("jpg"))
        .filter_map(|e| Some((e.metadata().ok()?.modified().ok()?, e.path())))
        .collect();
    if files.len() <= MAX_ENTRIES {
        return;
    }
    files.sort_by_key(|(t, _)| *t);
    let excess = files.len() - MAX_ENTRIES;
    for (_, p) in files.into_iter().take(excess) {
        let _ = std::fs::remove_file(p);
    }
}

/// Delete all cached thumbnails.
pub fn clear() {
    if let Ok(rd) = std::fs::read_dir(super::thumbs_dir()) {
        for e in rd.flatten() {
            if e.path().extension().and_then(|x| x.to_str()) == Some("jpg") {
                let _ = std::fs::remove_file(e.path());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_names_are_flat_and_safe() {
        for url in [
            "https://assets.tone3000.com/ff4e839d-68fd-4a3e-a8ff-9e8a9a6297c8.jpg",
            "https://assets.tone3000.com/../../etc/passwd",
            "https://assets.tone3000.com/a/b?c=d&e=f",
        ] {
            let p = file_for(url);
            assert_eq!(p.parent().unwrap(), super::super::thumbs_dir());
            let name = p.file_name().unwrap().to_str().unwrap();
            // One flat file name: no separators, so it cannot name a parent or sub directory.
            assert!(!name.contains('/') && !name.contains('\\'), "{name}");
            assert!(name.ends_with(".jpg") && name != ".jpg");
        }
    }
}
