//! TONE3000 brand assets, fetched at build time by `build.rs` (they are not in the repo).
//!
//! Either may be empty if the build couldn't obtain the logo pack (offline build, hash
//! mismatch, `TONE3000_SKIP_LOGOS`). Always handle that with [`CREDIT_TEXT`].
//!
//! Per the API terms: show the full logo before the T3K mark, don't alter the logos, and
//! link to [`HOME_URL`].

/// Full "TONE3000" wordmark, SVG source. Empty if unavailable.
pub const LOGO_FULL_SVG: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/logo_full.svg"));

/// The "T3K" mark, SVG source. Empty if unavailable.
pub const LOGO_MARK_SVG: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/logo_mark.svg"));

/// Text to show where the logo would go, and whenever the logo is unavailable.
pub const CREDIT_TEXT: &str = "Powered by TONE3000";

pub const HOME_URL: &str = "https://www.tone3000.com";

pub fn has_logos() -> bool {
    !LOGO_FULL_SVG.is_empty() && !LOGO_MARK_SVG.is_empty()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn logos_are_all_or_nothing_and_valid_svg() {
        assert_eq!(LOGO_FULL_SVG.is_empty(), LOGO_MARK_SVG.is_empty());
        for svg in [LOGO_FULL_SVG, LOGO_MARK_SVG] {
            if !svg.is_empty() {
                assert!(String::from_utf8_lossy(svg).contains("<svg"));
            }
        }
    }
}
