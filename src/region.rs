//! Drag-a-rectangle overlay for choosing a capture region.
//!
//! The overlay only ever covers the primary display, and the rectangle it
//! returns is in that display's own pixels. That keeps the numbers directly
//! usable as crop coordinates and sidesteps virtual-desktop geometry, which the
//! capture crate exposes no monitor positions for.
//!
//! The backdrop is a frozen screenshot rather than a transparent window: the
//! glow backend cannot do per-pixel window transparency on Windows
//! (emilk/egui#4451), and the fullscreen + transparent + always-on-top viewport
//! combination hangs the app outright (emilk/egui#4091). A screenshot needs
//! neither, and it is what the Snipping Tool does too.

use eframe::egui;

use crate::capture::Screenshot;
use crate::config::Region;

/// Ignore accidental clicks: anything smaller than this is a misclick, not a
/// selection, and a 1-pixel recording helps nobody.
const MIN_SIDE: u32 = 16;

pub struct Picker {
    anchor: Option<egui::Pos2>,
    shot: Screenshot,
    texture: Option<egui::TextureHandle>,
}

impl std::fmt::Debug for Picker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Picker")
            .field("anchor", &self.anchor)
            .field("shot", &self.shot)
            .finish_non_exhaustive()
    }
}

#[derive(Debug)]
pub enum Pick {
    Picking,
    Cancelled,
    Chosen(Region),
}

impl Picker {
    pub fn new(mut shot: Screenshot) -> Self {
        // The texture upload wants RGBA. Desktop frames should be opaque, but
        // force the alpha rather than trusting the compositor about it.
        for px in shot.bgra.chunks_exact_mut(4) {
            px.swap(0, 2);
            px[3] = 255;
        }
        Self {
            anchor: None,
            shot,
            texture: None,
        }
    }

    /// Draws the overlay and reports progress. Call every frame while a pick is
    /// in flight; stop calling it once anything but `Picking` comes back.
    pub fn show(&mut self, ctx: &egui::Context) -> Pick {
        let mut outcome = Pick::Picking;

        ctx.show_viewport_immediate(
            egui::ViewportId::from_hash_of("nnsr-region"),
            egui::ViewportBuilder::default()
                .with_title("Select a region")
                .with_position([0.0, 0.0])
                .with_fullscreen(true)
                .with_decorations(false)
                .with_taskbar(false)
                .with_always_on_top(),
            |ctx, _class| {
                outcome = self.paint(ctx);
            },
        );

        outcome
    }

    fn paint(&mut self, ctx: &egui::Context) -> Pick {
        ctx.set_cursor_icon(egui::CursorIcon::Crosshair);

        let (screen, escape, pressed, released, cursor) = ctx.input(|i| {
            (
                i.viewport_rect(),
                i.key_pressed(egui::Key::Escape),
                i.pointer.primary_pressed(),
                i.pointer.primary_released(),
                i.pointer.latest_pos(),
            )
        });

        if escape {
            return Pick::Cancelled;
        }
        if pressed {
            self.anchor = cursor;
        }

        let texture = self.texture.get_or_insert_with(|| {
            let image = egui::ColorImage::from_rgba_unmultiplied(
                [self.shot.width as usize, self.shot.height as usize],
                &self.shot.bgra,
            );
            ctx.load_texture("nnsr-region-shot", image, egui::TextureOptions::LINEAR)
        });
        let full_uv = egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0));

        let painter = ctx.layer_painter(egui::LayerId::new(
            egui::Order::Background,
            egui::Id::new("nnsr-region-paint"),
        ));
        // The frozen desktop, dimmed all over...
        painter.image(texture.id(), screen, full_uv, egui::Color32::WHITE);
        painter.rect_filled(screen, 0.0, egui::Color32::from_black_alpha(120));

        let Some((anchor, now)) = self.anchor.zip(cursor) else {
            painter.text(
                screen.center(),
                egui::Align2::CENTER_CENTER,
                "Drag to choose an area    \u{2022}    Esc to cancel",
                egui::FontId::proportional(19.0),
                egui::Color32::WHITE,
            );
            return Pick::Picking;
        };
        let selection = egui::Rect::from_two_pos(anchor, now);

        // ...except the selection, redrawn undimmed so the user sees the actual
        // pixels they are about to record, not a shaded approximation.
        painter.image(
            texture.id(),
            selection,
            uv_of(selection, screen),
            egui::Color32::WHITE,
        );
        painter.rect_stroke(
            selection,
            0.0,
            egui::Stroke::new(1.5, egui::Color32::WHITE),
            egui::StrokeKind::Outside,
        );

        let region = to_pixels(selection, screen, (self.shot.width, self.shot.height));
        painter.text(
            selection.center_bottom() + egui::vec2(0.0, 16.0),
            egui::Align2::CENTER_CENTER,
            format!("{} \u{d7} {}", region.w, region.h),
            egui::FontId::monospace(13.0),
            egui::Color32::WHITE,
        );

        if released {
            if region.w >= MIN_SIDE && region.h >= MIN_SIDE {
                return Pick::Chosen(region);
            }
            return Pick::Cancelled;
        }
        Pick::Picking
    }
}

/// Where `selection` sits within `screen`, as 0..=1 texture coordinates.
fn uv_of(selection: egui::Rect, screen: egui::Rect) -> egui::Rect {
    let size = screen.size().max(egui::vec2(1.0, 1.0));
    egui::Rect::from_min_max(
        egui::pos2(
            (selection.left() - screen.left()) / size.x,
            (selection.top() - screen.top()) / size.y,
        ),
        egui::pos2(
            (selection.right() - screen.left()) / size.x,
            (selection.bottom() - screen.top()) / size.y,
        ),
    )
}

/// Map a rectangle in overlay points onto physical pixels of the display.
///
/// Done proportionally rather than through `pixels_per_point` so it stays
/// correct regardless of the display's scaling factor.
fn to_pixels(selection: egui::Rect, screen: egui::Rect, monitor: (u32, u32)) -> Region {
    let (mw, mh) = (monitor.0 as f32, monitor.1 as f32);
    let scale_x = mw / screen.width().max(1.0);
    let scale_y = mh / screen.height().max(1.0);

    let left = (selection.left() * scale_x).round().clamp(0.0, mw);
    let top = (selection.top() * scale_y).round().clamp(0.0, mh);
    let right = (selection.right() * scale_x).round().clamp(0.0, mw);
    let bottom = (selection.bottom() * scale_y).round().clamp(0.0, mh);

    Region {
        x: left as u32,
        y: top as u32,
        // Even, because H.264 and HEVC are 4:2:0 and cannot encode odd sides.
        w: (right - left) as u32 & !1,
        h: (bottom - top) as u32 & !1,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(x0: f32, y0: f32, x1: f32, y1: f32) -> egui::Rect {
        egui::Rect::from_min_max(egui::pos2(x0, y0), egui::pos2(x1, y1))
    }

    #[test]
    fn maps_points_onto_a_scaled_display() {
        // A 1280x720 overlay covering a 2560x1440 display: everything doubles.
        let screen = rect(0.0, 0.0, 1280.0, 720.0);
        let picked = to_pixels(rect(100.0, 50.0, 300.0, 250.0), screen, (2560, 1440));
        assert_eq!((picked.x, picked.y), (200, 100));
        assert_eq!((picked.w, picked.h), (400, 400));
    }

    #[test]
    fn keeps_sides_even() {
        let screen = rect(0.0, 0.0, 1920.0, 1080.0);
        let picked = to_pixels(rect(0.0, 0.0, 101.0, 103.0), screen, (1920, 1080));
        assert_eq!((picked.w, picked.h), (100, 102));
    }

    #[test]
    fn cannot_select_outside_the_display() {
        // Pointer dragged past the edge of the overlay.
        let screen = rect(0.0, 0.0, 1920.0, 1080.0);
        let picked = to_pixels(rect(-500.0, -500.0, 5000.0, 5000.0), screen, (1920, 1080));
        assert_eq!((picked.x, picked.y), (0, 0));
        assert_eq!((picked.w, picked.h), (1920, 1080));
    }

    #[test]
    fn selection_maps_onto_texture_coordinates() {
        // The middle half of the screen is the middle half of the texture.
        let screen = rect(0.0, 0.0, 1000.0, 500.0);
        let uv = uv_of(rect(250.0, 125.0, 750.0, 375.0), screen);
        assert_eq!(uv, rect(0.25, 0.25, 0.75, 0.75));
    }

    #[test]
    fn bgra_swizzle_forces_opaque_alpha() {
        let shot = Screenshot {
            bgra: vec![10, 20, 30, 0, 40, 50, 60, 128],
            width: 2,
            height: 1,
        };
        let picker = Picker::new(shot);
        // B and R swapped, alpha pinned to 255.
        assert_eq!(picker.shot.bgra, vec![30, 20, 10, 255, 60, 50, 40, 255]);
    }
}
