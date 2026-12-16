//! Fetches the official TONE3000 logo pack at build time so the (third-party, non-free) brand
//! assets never live in this repository.
//!
//! The build never fails because of this: if the logos can't be obtained or don't match the
//! pinned hash, empty placeholders are written and the UI falls back to a text credit.
//!
//! Environment:
//!   TONE3000_LOGOS_ZIP=/path/to/zip   use a local copy instead of downloading (offline builds)
//!   TONE3000_SKIP_LOGOS=1              don't fetch anything; build with the text fallback
//!
//! To accept an updated logo pack, download it, check it, and update `LOGOS_SHA256`.

use sha2::{Digest, Sha256};
use std::io::Read;
use std::path::{Path, PathBuf};

const LOGOS_URL: &str = "https://www.tone3000.com/TONE3000%20Logos.zip";
/// SHA-256 of the reviewed logo pack. A different download is not embedded.
const LOGOS_SHA256: &str = "4152a3bda06117c9fff0341bc5118f0a890772e9c7eab3f3cb702ce9609ba658";
const MAX_ZIP_BYTES: u64 = 4 * 1024 * 1024;

/// (path inside the zip, file written to OUT_DIR)
const WANTED: &[(&str, &str)] = &[
    ("TONE3000 Logos/TONE3000 logo.svg", "logo_full.svg"),
    ("TONE3000 Logos/T3K logo.svg", "logo_mark.svg"),
];

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-env-changed=TONE3000_LOGOS_ZIP");
    println!("cargo:rerun-if-env-changed=TONE3000_SKIP_LOGOS");

    let out = PathBuf::from(std::env::var_os("OUT_DIR").expect("OUT_DIR"));
    match fetch_logos(&out) {
        Ok(()) => {}
        Err(why) => {
            println!("cargo:warning=TONE3000 logos not embedded ({why}); using the text credit instead");
            for (_, name) in WANTED {
                let _ = std::fs::write(out.join(name), b"");
            }
        }
    }
}

fn fetch_logos(out: &Path) -> Result<(), String> {
    if std::env::var_os("TONE3000_SKIP_LOGOS").is_some_and(|v| v != "0" && !v.is_empty()) {
        return Err("TONE3000_SKIP_LOGOS is set".into());
    }

    let bytes = match std::env::var_os("TONE3000_LOGOS_ZIP") {
        Some(p) => std::fs::read(&p).map_err(|e| format!("reading {}: {e}", Path::new(&p).display()))?,
        None => download()?,
    };

    let digest: String = Sha256::digest(&bytes).iter().map(|b| format!("{b:02x}")).collect();
    if digest != LOGOS_SHA256 {
        return Err(format!(
            "logo pack hash {digest} does not match the pinned {LOGOS_SHA256}; \
             review the new pack and update LOGOS_SHA256 in tone3000/build.rs"
        ));
    }

    let mut zip = zip::ZipArchive::new(std::io::Cursor::new(bytes)).map_err(|e| format!("bad zip: {e}"))?;
    let mut extracted = Vec::new();
    for (inner, name) in WANTED {
        let mut file = zip.by_name(inner).map_err(|e| format!("{inner}: {e}"))?;
        let mut data = Vec::new();
        file.by_ref().take(MAX_ZIP_BYTES).read_to_end(&mut data).map_err(|e| format!("{inner}: {e}"))?;
        if !String::from_utf8_lossy(&data[..data.len().min(512)]).contains("<svg") {
            return Err(format!("{inner} is not an SVG"));
        }
        extracted.push((name, data));
    }
    // Write only once everything checked out, so we never embed half a pack.
    for (name, data) in extracted {
        std::fs::write(out.join(name), data).map_err(|e| e.to_string())?;
    }
    Ok(())
}

fn download() -> Result<Vec<u8>, String> {
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(std::time::Duration::from_secs(20)))
        .build()
        .into();
    let mut resp = agent.get(LOGOS_URL).call().map_err(|e| format!("download failed: {e}"))?;
    resp.body_mut()
        .with_config()
        .limit(MAX_ZIP_BYTES)
        .read_to_vec()
        .map_err(|e| format!("download failed: {e}"))
}
