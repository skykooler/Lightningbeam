//! Messages along the top of the screen, for what desktops show as notifications: errors, finished
//! exports, and what to do when the microphone isn't allowed. A tap dismisses one.

use super::palette::Palette;
use crate::theme::Theme;
use eframe::egui;

/// How long a message stays, in seconds
const SHOWN_FOR: f64 = 6.0;
const MAX_SHOWN: usize = 3;

#[derive(Clone)]
struct Shown {
    title: String,
    body: String,
    until: f64,
}

/// `elsewhere` are the transfers whose progress shows somewhere else
pub fn show(ctx: &egui::Context, theme: &Theme, elsewhere: &[u64]) {
    let id = egui::Id::new("mobile_banners");
    let now = ctx.input(|i| i.time);
    let mut shown: Vec<Shown> = ctx.data(|d| d.get_temp(id)).unwrap_or_default();
    shown.extend(crate::notifications::take_in_app().into_iter().map(|m| Shown {
        title: m.title,
        body: m.body,
        until: now + SHOWN_FOR,
    }));
    shown.retain(|s| s.until > now);
    if shown.len() > MAX_SHOWN {
        shown.drain(..shown.len() - MAX_SHOWN);
    }
    let all_transfers = crate::file_dialog::transfers();
    let transfers: Vec<_> = all_transfers.iter().filter(|(id, _)| !elsewhere.contains(id)).collect();
    if shown.is_empty() && transfers.is_empty() {
        ctx.data_mut(|d| d.remove::<Vec<Shown>>(id));
        if !all_transfers.is_empty() {
            ctx.request_repaint_after(std::time::Duration::from_millis(200));
        }
        return;
    }

    let pal = Palette::from_theme(theme, ctx);
    let content = ctx.content_rect();
    let width = (content.width() - 24.0).min(480.0);
    let mut dismissed = None;
    egui::Area::new(id)
        .order(egui::Order::Tooltip)
        .fixed_pos(egui::pos2(content.center().x - width / 2.0, content.top() + 8.0))
        .show(ctx, |ui| {
            ui.set_width(width);
            for (id, done) in &transfers {
                show_transfer(ui, *id, *done, width, &pal);
                ui.add_space(6.0);
            }
            for (i, message) in shown.iter().enumerate() {
                let frame = egui::Frame::new()
                    .fill(pal.surface_alt)
                    .stroke(egui::Stroke::new(1.0_f32, pal.line))
                    .corner_radius(12.0)
                    .inner_margin(egui::Margin::symmetric(14, 10))
                    .shadow(ui.style().visuals.popup_shadow);
                let response = frame
                    .show(ui, |ui| {
                        ui.set_width(width - 28.0);
                        ui.label(egui::RichText::new(&message.title).strong().color(pal.text));
                        if !message.body.is_empty() {
                            ui.label(egui::RichText::new(&message.body).color(pal.text_dim));
                        }
                    })
                    .response
                    .interact(egui::Sense::click());
                if response.clicked() {
                    dismissed = Some(i);
                }
                ui.add_space(6.0);
            }
        });
    if let Some(i) = dismissed {
        shown.remove(i);
    }
    if !all_transfers.is_empty() {
        ctx.request_repaint_after(std::time::Duration::from_millis(200));
    }
    // Come back when the first one is due to go
    if let Some(next) = shown.iter().map(|s| s.until).reduce(f64::min) {
        ctx.request_repaint_after(std::time::Duration::from_secs_f64((next - now).max(0.0)));
    }
    ctx.data_mut(|d| d.insert_temp(id, shown));
}

/// A picked file that's still arriving, which can take minutes for a long video
fn show_transfer(ui: &mut egui::Ui, id: u64, done: f32, width: f32, pal: &Palette) {
    egui::Frame::new()
        .fill(pal.surface_alt)
        .stroke(egui::Stroke::new(1.0_f32, pal.line))
        .corner_radius(12.0)
        .inner_margin(egui::Margin::symmetric(14, 10))
        .shadow(ui.style().visuals.popup_shadow)
        .show(ui, |ui| {
            ui.set_width(width - 28.0);
            ui.horizontal(|ui| {
                // Nothing is known at first
                let percent = if done > 0.0 { format!(" {:.0}%", done * 100.0) } else { "…".to_string() };
                ui.label(egui::RichText::new(format!("{}{percent}", crate::file_dialog::TRANSFER)).strong().color(pal.text));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.add(egui::Button::new("Cancel").min_size(egui::vec2(64.0, 32.0))).clicked() {
                        crate::file_dialog::cancel_transfer(id);
                    }
                });
            });
            ui.add(egui::ProgressBar::new(done).desired_height(6.0).fill(pal.accent));
        });
}
