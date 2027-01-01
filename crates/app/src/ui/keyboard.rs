//! On-screen piano: click/drag to audition on the selected channel (IO-02).

use super::App;
use super::held::HeldKey;
use crate::theme;
use rawdawg_types::events::EventSource;

#[derive(Default)]
pub(crate) struct KeyboardState {
    /// The key currently held by the mouse.
    held: Option<HeldKey>,
    pub low_pitch: u8,
    pub octaves: u8,
}

fn is_black(p: u8) -> bool {
    matches!(p % 12, 1 | 3 | 6 | 8 | 10)
}

/// The highest MIDI pitch (G9), and the piano's last key when it is scrolled all the way up.
const TOP_PITCH: u8 = 127;

/// The keys drawn: `octaves` of them up from `low`, as far as MIDI goes.
fn keys(low: u8, octaves: u8) -> std::ops::RangeInclusive<u8> {
    low..=(u16::from(low) + u16::from(octaves) * 12 - 1).min(u16::from(TOP_PITCH)) as u8
}

/// The highest first key: the lowest C from which `octaves` reach the top pitch.
fn highest_low(octaves: u8) -> u8 {
    (u16::from(TOP_PITCH) + 1).saturating_sub(u16::from(octaves) * 12).next_multiple_of(12) as u8
}

pub(crate) fn show(app: &mut App, ui: &mut egui::Ui) {
    if app.keyboard.octaves == 0 {
        app.keyboard.low_pitch = 36;
        app.keyboard.octaves = 4;
    }
    let drawn = keys(app.keyboard.low_pitch, app.keyboard.octaves);
    let whites: Vec<u8> = drawn.clone().filter(|p| !is_black(*p)).collect();
    let height = 72.0;
    let width = ui.available_width().max(200.0);
    let (rect, response) = ui.allocate_exact_size(egui::vec2(width, height), egui::Sense::click_and_drag());
    let painter = ui.painter_at(rect);
    let white_w = rect.width() / whites.len() as f32;
    let pitch_at = |pos: egui::Pos2| -> Option<u8> {
        if !rect.contains(pos) {
            return None;
        }
        let x = pos.x - rect.min.x;
        // black keys occupy the top 60% between whites
        if pos.y < rect.min.y + height * 0.6 {
            for (i, w) in whites.iter().enumerate() {
                let next = w + 1;
                if next <= 127 && is_black(next) && whites.get(i + 1).is_some() {
                    let bx = rect.min.x + (i as f32 + 1.0) * white_w;
                    if (x + rect.min.x - bx).abs() < white_w * 0.3 {
                        return Some(next);
                    }
                }
            }
        }
        let idx = ((x / white_w) as usize).min(whites.len() - 1);
        Some(whites[idx])
    };
    // every key being played lights up (typing keys, MIDI, the mouse here or in the piano roll)
    let lit = |p: u8| app.keyboard.held.is_some_and(|h| h.pitch == p) || app.held_notes.contains(p);
    for (i, w) in whites.iter().enumerate() {
        let x = rect.min.x + i as f32 * white_w;
        let r = egui::Rect::from_min_max(egui::pos2(x, rect.min.y), egui::pos2(x + white_w - 1.0, rect.max.y));
        let fill = if lit(*w) { theme::KEY_HELD } else { theme::TEXT };
        painter.rect_filled(r, 2.0, fill);
        if w % 12 == 0 {
            painter.text(
                egui::pos2(x + 3.0, rect.max.y - 3.0),
                egui::Align2::LEFT_BOTTOM,
                rawdawg_types::units::Pitch(*w).name(),
                egui::FontId::proportional(10.0),
                theme::BACKGROUND,
            );
        }
    }
    for (i, w) in whites.iter().enumerate() {
        let next = w + 1;
        if next <= 127 && is_black(next) && whites.get(i + 1).is_some() {
            let bx = rect.min.x + (i as f32 + 1.0) * white_w;
            let r = egui::Rect::from_center_size(egui::pos2(bx, rect.min.y + height * 0.3), egui::vec2(white_w * 0.6, height * 0.6));
            let fill = if lit(next) { theme::KEY_HELD } else { theme::BACKGROUND };
            painter.rect_filled(r, 2.0, fill);
        }
    }
    // interaction: press starts a note, dragging across keys glides by re-triggering, release stops
    let pointer = response.interact_pointer_pos();
    let wanted = if response.dragged() || response.is_pointer_button_down_on() { pointer.and_then(pitch_at) } else { None };
    if app.keyboard.held.map(|h| h.pitch) != wanted {
        finish_abandoned(app);
        app.keyboard.held = wanted.map(|p| app.press_key(EventSource::Mouse, p));
    }
    ui.horizontal(|ui| {
        if ui.small_button("<").clicked() {
            app.keyboard.low_pitch = app.keyboard.low_pitch.saturating_sub(12);
        }
        ui.label(
            egui::RichText::new(format!("{} … {}", rawdawg_types::units::Pitch(*drawn.start()).name(), rawdawg_types::units::Pitch(*drawn.end()).name()))
                .color(theme::TEXT_SECONDARY),
        );
        if ui.small_button(">").clicked() {
            app.keyboard.low_pitch = (app.keyboard.low_pitch + 12).min(highest_low(app.keyboard.octaves));
        }
        ui.label(egui::RichText::new("Click or drag to play").color(theme::TEXT_SECONDARY));
    });
}

/// Lets go of the key the mouse holds, if any: also at the end of a frame with no button down in
/// which the piano was not drawn (another view was shown mid-press), so it did not see the release.
pub(crate) fn finish_abandoned(app: &mut App) {
    if let Some(key) = app.keyboard.held.take() {
        app.release_key(key);
    }
}
