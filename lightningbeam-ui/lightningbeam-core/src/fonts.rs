//! Font registry + text layout for text layers.
//!
//! Wraps a thread-local parley [`FontContext`]/[`LayoutContext`]. Three fonts are
//! bundled (serif, sans-serif, monospaced) so text renders deterministically even
//! offline; system fonts are also enumerated (parley's fontique source) and
//! document-embedded fonts can be registered at load time (see `file_io`).
//!
//! The same `linebender_resource_handle` crate (0.1.1) backs both vello's
//! `peniko::FontData` and parley's `FontData`, so a glyph run's `run.font()` can be
//! handed straight to `vello::Scene::draw_glyphs` with no conversion.

use std::borrow::Cow;
use std::cell::RefCell;
use std::sync::Arc;

use parley::{
    Alignment, AlignmentOptions, FontContext, FontFamily, FontFamilyName, Layout, LayoutContext,
    PositionedLayoutItem, StyleProperty,
};
use vello::peniko::Blob;

use crate::text_layer::{TextAlign, TextContent};

// ── Bundled fonts (SIL OFL; vendored under assets/fonts) ─────────────────────
static BUNDLED_SANS: &[u8] = include_bytes!("../assets/fonts/LiberationSans-Regular.ttf");
static BUNDLED_SERIF: &[u8] = include_bytes!("../assets/fonts/LiberationSerif-Regular.ttf");
static BUNDLED_MONO: &[u8] = include_bytes!("../assets/fonts/LiberationMono-Regular.ttf");

/// Parley requires a brush type, but glyph color is applied by vello at draw time,
/// so we use a zero-sized placeholder.
#[derive(Clone, Copy, PartialEq, Default, Debug)]
pub struct NoBrush;

struct FontStore {
    fcx: FontContext,
    lcx: LayoutContext<NoBrush>,
    /// Registered family names of the three bundled fonts (sans, serif, mono).
    bundled: Vec<String>,
    /// The default family (bundled sans-serif), used when `font_family` is empty.
    default_family: String,
}

impl FontStore {
    fn new() -> Self {
        let mut fcx = FontContext::new();
        let mut bundled = Vec::new();
        for bytes in [BUNDLED_SANS, BUNDLED_SERIF, BUNDLED_MONO] {
            let blob = Blob::new(Arc::new(bytes) as Arc<dyn AsRef<[u8]> + Send + Sync>);
            for (family_id, _) in fcx.collection.register_fonts(blob, None) {
                if let Some(name) = fcx.collection.family_name(family_id) {
                    let name = name.to_string();
                    if !bundled.contains(&name) {
                        bundled.push(name);
                    }
                }
            }
        }
        let default_family = bundled.first().cloned().unwrap_or_else(|| "sans-serif".to_string());
        Self { fcx, lcx: LayoutContext::new(), bundled, default_family }
    }
}

thread_local! {
    static STORE: RefCell<FontStore> = RefCell::new(FontStore::new());
}

/// The default family name (bundled sans-serif), used when a text layer's
/// `font_family` is empty.
pub fn default_family() -> String {
    STORE.with(|s| s.borrow().default_family.clone())
}

/// Whether `family` is one of the three bundled families (which therefore must
/// never be embedded into a `.beam`).
pub fn is_bundled(family: &str) -> bool {
    STORE.with(|s| s.borrow().bundled.iter().any(|f| f == family))
}

/// True if a shorter word-prefix of `name` is itself a family in `set` — i.e. `name`
/// is a variant of a base family (e.g. "Noto Sans Arabic" when "Noto Sans" exists).
/// Used to collapse the many script/region-specific fonts (mostly Noto) into their
/// base family in the picker; parley's fallback still resolves the right script font
/// automatically when rendering non-Latin text.
fn is_variant_of_listed_base(name: &str, set: &std::collections::HashSet<&str>) -> bool {
    let words: Vec<&str> = name.split(' ').collect();
    for k in 1..words.len() {
        if set.contains(words[..k].join(" ").as_str()) {
            return true;
        }
    }
    false
}

/// Available family names for the info-panel picker: the three bundled families first,
/// then a consolidated, alphabetical list of system families — script/region variants
/// whose base family is present are dropped (monospace variants are kept).
pub fn families() -> Vec<String> {
    STORE.with(|s| {
        let s = &mut *s.borrow_mut();

        let mut system: Vec<String> =
            // Apple's names starting with a dot are for the system's own use
            s.fcx.collection.family_names().filter(|n| !n.starts_with('.')).map(|n| n.to_string()).collect();
        system.sort();
        system.dedup();
        let set: std::collections::HashSet<&str> = system.iter().map(|x| x.as_str()).collect();

        let mut out = s.bundled.clone();
        for name in &system {
            if out.iter().any(|b| b == name) {
                continue;
            }
            // Keep base families and monospace variants; drop script/region variants
            // whose base family is already in the list.
            if name.contains("Mono") || !is_variant_of_listed_base(name, &set) {
                out.push(name.clone());
            }
        }
        out
    })
}

/// Register a document-embedded font (raw TTF/OTF bytes) into the runtime font
/// collection so text layers referencing its family resolve to it. Returns the
/// registered family names.
pub fn register_embedded(bytes: Vec<u8>) -> Vec<String> {
    STORE.with(|s| {
        let s = &mut *s.borrow_mut();
        let blob = Blob::new(Arc::new(bytes) as Arc<dyn AsRef<[u8]> + Send + Sync>);
        let mut names = Vec::new();
        for (family_id, _) in s.fcx.collection.register_fonts(blob, None) {
            if let Some(name) = s.fcx.collection.family_name(family_id) {
                names.push(name.to_string());
            }
        }
        names
    })
}

/// Whether `family` currently resolves to a registered family (bundled, system,
/// or embedded). Used to flag "missing font" on load.
pub fn family_available(family: &str) -> bool {
    if family.is_empty() {
        return true;
    }
    STORE.with(|s| {
        let s = &mut *s.borrow_mut();
        s.fcx.collection.family_id(family).is_some()
    })
}

/// The raw bytes of the font file that `family` resolves to (for embedding into a
/// `.beam`). Returns `None` if the family resolves to no glyphs. Lays out a single
/// glyph and reads the resolved run's font blob (the same `linebender_resource_handle`
/// blob vello uses).
pub fn family_font_bytes(family: &str) -> Option<Vec<u8>> {
    let content = TextContent {
        text: "A".to_string(),
        font_family: family.to_string(),
        ..TextContent::default()
    };
    with_layout(&content, 10_000.0, |layout| {
        for line in layout.lines() {
            for item in line.items() {
                if let PositionedLayoutItem::GlyphRun(run) = item {
                    return Some(run.run().font().data.data().to_vec());
                }
            }
        }
        None
    })
}

/// Draw the outline of each of the text's glyphs. `place` is called before each with where it goes, and how much
/// to slant it (x per y).
pub(crate) fn draw_glyphs<P: skrifa::outline::OutlinePen>(
    content: &TextContent,
    max_width: f32,
    pen: &mut P,
    place: impl Fn(&mut P, f64, f64, f64),
) {
    use skrifa::MetadataProvider;

    with_layout(content, max_width, |layout| {
        for line in layout.lines() {
            for item in line.items() {
                let PositionedLayoutItem::GlyphRun(glyph_run) = item else { continue };
                let run = glyph_run.run();
                let font = run.font();
                let skew = run.synthesis().skew().map(|angle| (angle as f64).to_radians().tan()).unwrap_or(0.0);
                let Ok(font_ref) = skrifa::FontRef::from_index(font.data.data(), font.index) else { continue };
                let outlines = font_ref.outline_glyphs();

                // Variable-font axis position for this run (empty for static fonts).
                let coords: Vec<skrifa::instance::NormalizedCoord> = run
                    .normalized_coords()
                    .iter()
                    .map(|&c| skrifa::instance::NormalizedCoord::from_bits(c))
                    .collect();
                let location = skrifa::instance::LocationRef::new(&coords);
                let size = skrifa::instance::Size::new(run.font_size());

                for g in glyph_run.positioned_glyphs() {
                    let Some(glyph) = outlines.get(skrifa::GlyphId::new(g.id as u32)) else { continue };
                    place(pen, g.x as f64, g.y as f64, skew);
                    let _ = glyph.draw(skrifa::outline::DrawSettings::unhinted(size, location), pen);
                }
            }
        }
    });
}

// ── Font previews ────────────────────────────────────────────────────────────

/// A family's name in its own font, for the font menu. Its color is up to whoever draws it.
#[derive(Debug, Clone, PartialEq)]
pub struct FontPreview {
    pub width: u32,
    pub height: u32,
    /// How much of each pixel is covered
    pub coverage: Vec<u8>,
}

/// Get a family's preview from `cache`, or render it and put it there. Opening every font takes a while, and
/// together they can be more than a gigabyte. `None` if the font can't show it, as with emoji.
pub fn family_preview(family: &str, font_size: f32, height: u32, cache: &std::path::Path) -> Option<FontPreview> {
    use std::hash::{Hash, Hasher};

    // Finding the file doesn't open it. If it changes, so does this.
    let file = STORE.with(|s| {
        let info = s.borrow_mut().fcx.collection.family_by_name(family)?;
        match info.default_font()?.source().kind() {
            parley::fontique::SourceKind::Path(path) => {
                let metadata = std::fs::metadata(path).ok()?;
                Some((path.to_path_buf(), metadata.len(), metadata.modified().ok()))
            }
            _ => None,
        }
    });
    let mut hasher = std::hash::DefaultHasher::new();
    (family, font_size.to_bits(), height, file).hash(&mut hasher);
    let cached = cache.join(format!("{:016x}.png", hasher.finish()));

    if let Ok(bytes) = std::fs::read(&cached) {
        if bytes.is_empty() {
            return None; // there's nothing to show
        }
        if let Ok(image) = image::load_from_memory(&bytes) {
            let image = image.to_luma8();
            return Some(FontPreview { width: image.width(), height: image.height(), coverage: image.into_raw() });
        }
    }

    let preview = render_preview(family, font_size, height);
    let mut bytes = std::io::Cursor::new(Vec::new());
    if let Some(p) = &preview {
        let image = image::GrayImage::from_raw(p.width, p.height, p.coverage.clone())?;
        image.write_to(&mut bytes, image::ImageFormat::Png).ok()?;
    }
    // Put it there whole, as another window may be reading it
    let temporary = cached.with_extension(format!("{}.tmp", uuid::Uuid::new_v4()));
    let _ = std::fs::create_dir_all(cache);
    if std::fs::write(&temporary, bytes.into_inner()).is_ok() {
        let _ = std::fs::rename(&temporary, &cached);
    }
    preview
}

fn render_preview(family: &str, font_size: f32, height: u32) -> Option<FontPreview> {
    struct Pen {
        path: tiny_skia::PathBuilder,
        x: f32,
        y: f32,
        skew: f32,
    }
    impl Pen {
        fn at(&self, x: f32, y: f32) -> (f32, f32) {
            (self.x + x + self.skew * y, self.y - y)
        }
    }
    impl skrifa::outline::OutlinePen for Pen {
        fn move_to(&mut self, x: f32, y: f32) {
            let (x, y) = self.at(x, y);
            self.path.move_to(x, y);
        }
        fn line_to(&mut self, x: f32, y: f32) {
            let (x, y) = self.at(x, y);
            self.path.line_to(x, y);
        }
        fn quad_to(&mut self, cx: f32, cy: f32, x: f32, y: f32) {
            let ((cx, cy), (x, y)) = (self.at(cx, cy), self.at(x, y));
            self.path.quad_to(cx, cy, x, y);
        }
        fn curve_to(&mut self, ax: f32, ay: f32, bx: f32, by: f32, x: f32, y: f32) {
            let ((ax, ay), (bx, by), (x, y)) = (self.at(ax, ay), self.at(bx, by), self.at(x, y));
            self.path.cubic_to(ax, ay, bx, by, x, y);
        }
        fn close(&mut self) {
            self.path.close();
        }
    }

    let content = TextContent {
        text: family.to_string(),
        font_family: family.to_string(),
        font_size: font_size as f64,
        ..TextContent::default()
    };
    let mut pen = Pen { path: tiny_skia::PathBuilder::new(), x: 0.0, y: 0.0, skew: 0.0 };
    draw_glyphs(&content, 1e6, &mut pen, |pen, x, y, skew| {
        (pen.x, pen.y, pen.skew) = (x as f32, y as f32, skew as f32);
    });
    let path = pen.path.finish()?;

    // Centered by what's drawn, as fonts differ in how much room they leave above and below. Some are far
    // bigger than their size says, so shrink those.
    let bounds = path.bounds();
    let scale = (height as f32 / bounds.height().max(1e-3)).min(1.0);
    let width = (bounds.width() * scale).ceil() as u32 + 2;
    let mut mask = tiny_skia::Mask::new(width.min(4096), height)?;
    let transform = tiny_skia::Transform::from_translate(-bounds.left(), -(bounds.top() + bounds.bottom()) / 2.0)
        .post_scale(scale, scale)
        .post_translate(1.0, height as f32 / 2.0);
    mask.fill_path(&path, tiny_skia::FillRule::Winding, true, transform);
    Some(FontPreview { width: mask.width(), height, coverage: mask.data().to_vec() })
}

/// Caret rectangle (x0, y0, x1, y1, in layout space relative to the box origin) for
/// `byte_index` into `content.text`, wrapped to `max_width`.
pub fn caret_geometry(content: &TextContent, max_width: f32, byte_index: usize) -> Option<(f64, f64, f64, f64)> {
    let caret_w = (content.font_size as f32 * 0.06).max(1.0);
    with_layout(content, max_width, |layout| {
        let cur = parley::Cursor::from_byte_index(layout, byte_index, parley::Affinity::Downstream);
        let bb = cur.geometry(layout, caret_w);
        Some((bb.x0, bb.y0, bb.x1, bb.y1))
    })
}

/// Selection highlight rectangles (each x0, y0, x1, y1 in layout space) for the byte
/// range `[start, end)` into `content.text`, wrapped to `max_width`.
pub fn selection_geometry(content: &TextContent, max_width: f32, start: usize, end: usize) -> Vec<(f64, f64, f64, f64)> {
    if start == end {
        return Vec::new();
    }
    with_layout(content, max_width, |layout| {
        let anchor = parley::Cursor::from_byte_index(layout, start, parley::Affinity::Downstream);
        let focus = parley::Cursor::from_byte_index(layout, end, parley::Affinity::Downstream);
        let sel = parley::Selection::new(anchor, focus);
        sel.geometry(layout)
            .into_iter()
            .map(|(bb, _)| (bb.x0, bb.y0, bb.x1, bb.y1))
            .collect()
    })
}

fn alignment_of(a: TextAlign) -> Alignment {
    match a {
        TextAlign::Left => Alignment::Left,
        TextAlign::Center => Alignment::Center,
        TextAlign::Right => Alignment::Right,
        TextAlign::Justify => Alignment::Justify,
    }
}

/// Build a parley layout for `content` wrapped to `max_width` (document units),
/// then invoke `f` with it. The layout is rebuilt on each call (v1: no cache).
pub fn with_layout<R>(
    content: &TextContent,
    max_width: f32,
    f: impl FnOnce(&Layout<NoBrush>) -> R,
) -> R {
    STORE.with(|s| {
        let s = &mut *s.borrow_mut();
        let default_family = s.default_family.clone();
        let FontStore { fcx, lcx, .. } = s;

        let mut builder = lcx.ranged_builder(fcx, &content.text, 1.0, true);
        builder.push_default(StyleProperty::FontSize(content.font_size as f32));

        let family_name = if content.font_family.is_empty() {
            default_family
        } else {
            content.font_family.clone()
        };
        let family = FontFamily::Single(FontFamilyName::Named(Cow::Owned(family_name)));
        builder.push_default(StyleProperty::FontFamily(family));

        let mut layout = builder.build(&content.text);
        layout.break_all_lines(Some(max_width));
        layout.align(alignment_of(content.align), AlignmentOptions::default());
        f(&layout)
    })
}

#[cfg(test)]
mod preview_tests {
    use super::*;

    #[test]
    fn previews_are_rendered_once() {
        let cache = std::env::temp_dir().join(format!("font_previews_{}", uuid::Uuid::new_v4()));
        let family = default_family();
        let first = family_preview(&family, 28.0, 36, &cache).unwrap();
        assert_eq!((first.height, first.coverage.len()), (36, (first.width * 36) as usize));
        assert!(first.width > 60 && first.coverage.contains(&255) && first.coverage.contains(&0));

        // Only the cached file can have this
        let files: Vec<_> = std::fs::read_dir(&cache).unwrap().map(|f| f.unwrap().path()).collect();
        assert_eq!(files.len(), 1);
        assert_eq!(family_preview(&family, 28.0, 36, &cache).unwrap(), first);
        image::GrayImage::from_pixel(3, 36, image::Luma([9])).save(&files[0]).unwrap();
        assert_eq!(family_preview(&family, 28.0, 36, &cache).unwrap().width, 3);

        // Another size is another preview, and damaged files are replaced
        assert_ne!(family_preview(&family, 14.0, 18, &cache).unwrap().width, 3);
        std::fs::write(&files[0], "damaged").unwrap();
        assert_eq!(family_preview(&family, 28.0, 36, &cache).unwrap(), first);
        std::fs::remove_dir_all(cache).unwrap();
    }

    /// Compare with `cargo test -- --ignored --nocapture time_font_previews`
    #[test]
    #[ignore]
    fn time_font_previews() {
        let cache = std::env::temp_dir().join(format!("font_previews_{}", uuid::Uuid::new_v4()));
        let start = std::time::Instant::now();
        let families = families();
        eprintln!("{} families found in {:?}", families.len(), start.elapsed());
        for from in ["the fonts", "the cache"] {
            let start = std::time::Instant::now();
            let shown = families.iter().filter(|f| family_preview(f, 45.0, 54, &cache).is_some()).count();
            eprintln!("{shown} previews from {from} in {:?}", start.elapsed());
        }
        std::fs::remove_dir_all(cache).unwrap();
    }
}
