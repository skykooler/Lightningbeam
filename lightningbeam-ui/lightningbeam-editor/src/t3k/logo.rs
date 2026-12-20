//! TONE3000 brand marks, rasterized lazily the first time they are drawn, so users who never
//! open an amp node never pay for them. The SVGs come from `tone3000::branding` (fetched at
//! build time, not stored in this repo) and may be absent; everything falls back to text.

use eframe::egui;
use tone3000::branding;

fn cached(ctx: &egui::Context, key: &'static str, svg: &[u8], width_px: u32) -> Option<egui::TextureHandle> {
    if svg.is_empty() {
        return None;
    }
    let id = egui::Id::new(key);
    if let Some(tex) = ctx.data(|d| d.get_temp::<egui::TextureHandle>(id)) {
        return Some(tex);
    }
    let tex = crate::rasterize_svg(svg, key, width_px, ctx)?;
    ctx.data_mut(|d| d.insert_temp(id, tex.clone()));
    Some(tex)
}

/// Full "TONE3000" wordmark (2x the native 210 px width for sharpness).
pub fn full_texture(ctx: &egui::Context) -> Option<egui::TextureHandle> {
    cached(ctx, "tone3000-logo-full", branding::LOGO_FULL_SVG, 420)
}

/// The "T3K" mark (2x the native 94 px width).
pub fn mark_texture(ctx: &egui::Context) -> Option<egui::TextureHandle> {
    cached(ctx, "tone3000-logo-mark", branding::LOGO_MARK_SVG, 188)
}

/// "Powered by TONE3000": the full logo if available, else text. Clicking opens tone3000.com.
pub fn credit_link(ui: &mut egui::Ui, height: f32) {
    let resp = match full_texture(ui.ctx()) {
        Some(tex) => {
            ui.label(egui::RichText::new("Powered by").small().weak());
            let aspect = tex.size_vec2().x / tex.size_vec2().y;
            ui.add(
                egui::Image::new(&tex)
                    .fit_to_exact_size(egui::vec2(height * aspect, height))
                    .sense(egui::Sense::click()),
            )
        }
        None => ui.add(egui::Label::new(egui::RichText::new(branding::CREDIT_TEXT).underline()).sense(egui::Sense::click())),
    };
    let resp = resp.on_hover_text(branding::HOME_URL).on_hover_cursor(egui::CursorIcon::PointingHand);
    if resp.clicked() {
        ui.ctx().open_url(egui::OpenUrl::new_tab(branding::HOME_URL));
    }
}
