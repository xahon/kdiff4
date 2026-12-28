use std::time::Duration;

use egui::{Color32, Context, CornerRadius, Id, LayerId, Order, Rect, Shape, Stroke, StrokeKind, TextStyle, Vec2, pos2, vec2};

use crate::animation;


pub const DISPLAY_SECONDS: f64 = 2.0;
pub const FADE_IN_SECONDS: f64 = 0.14;
pub const FADE_OUT_SECONDS: f64 = 0.22;
pub const NO_MORE_CONFLICTS_TEXT: &str = "No more conflicts. Press F7 again to start over.";
pub const NO_PREVIOUS_CONFLICTS_TEXT: &str = "No previous conflicts. Press Shift+F7 again to start from the end.";
pub const NO_CONFLICTS_TEXT: &str = "No conflicts.";

const INITIAL_OPACITY: f32 = 0.15;
const SLIDE_PIXELS: f32 = 5.0;
const CURSOR_GAP: f32 = 8.0;
const EDGE_MARGIN: f32 = 8.0;
const PADDING: Vec2 = vec2(12.0, 7.0);
const BEAK_HALF_WIDTH: f32 = 6.0;
const BEAK_HEIGHT: f32 = 5.0;
const MIN_CORNER_RADIUS: u8 = 4;


/// JetBrains-style floating contrast hint near the I-beam cursor that fades in, stays for two seconds, and fades out.
#[derive(Debug, Clone, PartialEq)]
pub struct ConflictPopup {
    pub text: String,
    pub started_at: f64,
    pub anchor: Option<Rect>,
}


#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PopupColors {
    pub fill: Color32,
    pub border: Color32,
    pub text: Color32,
    pub shadow: Color32,
}


#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PopupPlacement {
    pub rect: Rect,
    pub above: bool,
    pub beak_x: f32,
}


impl ConflictPopup {
    pub fn new(text: impl Into<String>, started_at: f64, anchor: Option<Rect>) -> Self {
        Self {
            text: text.into(),
            started_at,
            anchor,
        }
    }

    /// Paints the animated popup on the tooltip layer and returns `false` once its 2-second lifetime has elapsed.
    pub fn paint(&self, ctx: &Context, live_anchor: Option<Rect>, fallback_rect: Option<Rect>, corner_radius: u8) -> bool {
        let now = ctx.input(|input| input.time);
        let elapsed = now - self.started_at;
        let Some((opacity, slide)) = animation(elapsed) else {
            return false;
        };

        let viewport = ctx.viewport_rect();
        let style = ctx.style_of(ctx.theme());
        let dark = style.visuals.dark_mode;
        let palette = colors(dark);
        let font = TextStyle::Body.resolve(&style);
        let text_color = palette.text.gamma_multiply(opacity);
        let fill = palette.fill.gamma_multiply(opacity);
        let border = palette.border.gamma_multiply(opacity);
        let shadow = palette.shadow.gamma_multiply(opacity);

        let painter = ctx.layer_painter(LayerId::new(Order::Tooltip, Id::unique("conflict_wrap_popup")));
        let galley = painter.layout_no_wrap(self.text.clone(), font, text_color);
        let size = galley.size() + PADDING * 2.0;
        let anchor = live_anchor
            .or(self.anchor)
            .unwrap_or_else(|| fallback_anchor(fallback_rect, viewport));
        let placement = place(anchor, size, viewport, slide);
        let radius = CornerRadius::same(corner_radius.max(MIN_CORNER_RADIUS));

        let shadow_rect = placement.rect.translate(vec2(0.0, 2.5)).expand(1.0);
        painter.rect_filled(shadow_rect, radius, shadow);
        painter.rect(placement.rect, radius, fill, Stroke::new(1.0, border), StrokeKind::Outside);
        paint_beak(&painter, placement, fill, border);
        painter.galley(placement.rect.min + PADDING, galley, text_color);

        let fade_out_start = DISPLAY_SECONDS - FADE_OUT_SECONDS;
        if elapsed < FADE_IN_SECONDS || elapsed >= fade_out_start {
            animation::request_frame(ctx);
        } else {
            ctx.request_repaint_after(Duration::from_secs_f64((fade_out_start - elapsed).max(0.01)));
        }
        true
    }
}


/// Returns `(opacity, vertical_slide_px)` for `elapsed` seconds, or `None` once the 2-second lifetime ends.
pub fn animation(elapsed: f64) -> Option<(f32, f32)> {
    if elapsed < 0.0 || elapsed >= DISPLAY_SECONDS {
        return None;
    }
    let fade_out_start = DISPLAY_SECONDS - FADE_OUT_SECONDS;
    if elapsed < FADE_IN_SECONDS {
        let t = (elapsed / FADE_IN_SECONDS).clamp(0.0, 1.0) as f32;
        let eased = 1.0 - (1.0 - t).powi(3);
        let opacity = INITIAL_OPACITY + (1.0 - INITIAL_OPACITY) * eased;
        return Some((opacity, (1.0 - eased) * SLIDE_PIXELS));
    }
    if elapsed >= fade_out_start {
        let t = ((DISPLAY_SECONDS - elapsed) / FADE_OUT_SECONDS).clamp(0.0, 1.0) as f32;
        let eased = t * t * (3.0 - 2.0 * t);
        return Some((eased, (1.0 - eased) * (SLIDE_PIXELS * 0.5)));
    }
    Some((1.0, 0.0))
}


/// High-contrast inverted colors for light and dark themes so the popup stands out clearly over the panes.
pub fn colors(dark_mode: bool) -> PopupColors {
    if dark_mode {
        PopupColors {
            fill: Color32::from_rgb(0xEC, 0xEF, 0xF4),
            border: Color32::from_rgb(0x88, 0x92, 0xA2),
            text: Color32::from_rgb(0x16, 0x18, 0x1D),
            shadow: Color32::from_black_alpha(110),
        }
    } else {
        PopupColors {
            fill: Color32::from_rgb(0x2B, 0x2D, 0x30),
            border: Color32::from_rgb(0x4E, 0x51, 0x57),
            text: Color32::from_rgb(0xF5, 0xF7, 0xFA),
            shadow: Color32::from_black_alpha(64),
        }
    }
}


/// Places a popup of `size` above `anchor` when room allows, or below it otherwise, clamped inside `viewport`.
pub fn place(anchor: Rect, size: Vec2, viewport: Rect, slide: f32) -> PopupPlacement {
    let min_x = viewport.left() + EDGE_MARGIN;
    let max_x = (viewport.right() - EDGE_MARGIN - size.x).max(min_x);
    let left = (anchor.left() - 16.0).clamp(min_x, max_x);

    let above_top = anchor.top() - CURSOR_GAP - size.y;
    let above = above_top >= viewport.top() + EDGE_MARGIN;
    let min_y = viewport.top() + EDGE_MARGIN;
    let max_y = (viewport.bottom() - EDGE_MARGIN - size.y).max(min_y);
    let top = if above {
        (above_top + slide).clamp(min_y, max_y)
    } else {
        (anchor.bottom() + CURSOR_GAP - slide).clamp(min_y, max_y)
    };
    let rect = Rect::from_min_size(pos2(left, top), size);
    let beak_margin = BEAK_HALF_WIDTH + f32::from(MIN_CORNER_RADIUS) + 2.0;
    let beak_x = anchor.center().x.clamp(rect.left() + beak_margin, (rect.right() - beak_margin).max(rect.left() + beak_margin));
    PopupPlacement { rect, above, beak_x }
}


fn fallback_anchor(fallback_rect: Option<Rect>, viewport: Rect) -> Rect {
    let bounds = fallback_rect.unwrap_or(viewport);
    Rect::from_min_size(pos2(bounds.center().x, bounds.top() + 36.0), vec2(2.0, 16.0))
}


fn paint_beak(painter: &egui::Painter, placement: PopupPlacement, fill: Color32, border: Color32) {
    let (base_y, tip_y) = if placement.above {
        (placement.rect.bottom() - 0.5, placement.rect.bottom() + BEAK_HEIGHT)
    } else {
        (placement.rect.top() + 0.5, placement.rect.top() - BEAK_HEIGHT)
    };
    let left = pos2(placement.beak_x - BEAK_HALF_WIDTH, base_y);
    let right = pos2(placement.beak_x + BEAK_HALF_WIDTH, base_y);
    let tip = pos2(placement.beak_x, tip_y);
    painter.add(Shape::convex_polygon(vec![left, right, tip], fill, Stroke::NONE));
    painter.line_segment([left, tip], Stroke::new(1.0, border));
    painter.line_segment([tip, right], Stroke::new(1.0, border));
}


#[cfg(test)]
mod tests {
    use super::*;


    fn relative_luminance(color: Color32) -> f32 {
        let channel = |byte: u8| {
            let s = f32::from(byte) / 255.0;
            if s <= 0.04045 { s / 12.92 } else { ((s + 0.055) / 1.055).powf(2.4) }
        };
        0.2126 * channel(color.r()) + 0.7152 * channel(color.g()) + 0.0722 * channel(color.b())
    }


    fn contrast_ratio(a: Color32, b: Color32) -> f32 {
        let la = relative_luminance(a);
        let lb = relative_luminance(b);
        (la.max(lb) + 0.05) / (la.min(lb) + 0.05)
    }


    #[test]
    fn animation_fades_in_holds_and_expires_after_two_seconds() {
        let (start_opacity, start_slide) = animation(0.0).unwrap();
        assert!(start_opacity > 0.0 && start_opacity < 1.0);
        assert!(start_slide > 0.0);

        let (mid_in, _) = animation(FADE_IN_SECONDS / 2.0).unwrap();
        assert!(mid_in > start_opacity && mid_in < 1.0);

        assert_eq!(animation(FADE_IN_SECONDS), Some((1.0, 0.0)));
        assert_eq!(animation(1.0), Some((1.0, 0.0)));

        let (mid_out, _) = animation(DISPLAY_SECONDS - FADE_OUT_SECONDS / 2.0).unwrap();
        assert!(mid_out > 0.0 && mid_out < 1.0);

        assert_eq!(animation(DISPLAY_SECONDS), None);
        assert_eq!(animation(DISPLAY_SECONDS + 0.5), None);
        assert_eq!(animation(-0.1), None);
    }


    #[test]
    fn popup_colors_have_high_contrast_in_both_themes() {
        for dark in [false, true] {
            let palette = colors(dark);
            let ratio = contrast_ratio(palette.fill, palette.text);
            assert!(ratio >= 10.0, "dark={dark}: contrast {ratio:.2}");
        }
    }


    #[test]
    fn placement_prefers_above_cursor_flips_near_top_and_clamps_to_viewport() {
        let viewport = Rect::from_min_size(egui::Pos2::ZERO, vec2(800.0, 600.0));
        let size = vec2(260.0, 32.0);

        let middle = Rect::from_min_size(pos2(300.0, 200.0), vec2(2.0, 18.0));
        let placed = place(middle, size, viewport, 0.0);
        assert!(placed.above);
        assert!(placed.rect.bottom() < middle.top());
        assert!(viewport.contains_rect(placed.rect));

        let near_top = Rect::from_min_size(pos2(300.0, 12.0), vec2(2.0, 18.0));
        let flipped = place(near_top, size, viewport, 0.0);
        assert!(!flipped.above);
        assert!(flipped.rect.top() > near_top.bottom());
        assert!(viewport.contains_rect(flipped.rect));

        let near_right = Rect::from_min_size(pos2(790.0, 200.0), vec2(2.0, 18.0));
        let clamped = place(near_right, size, viewport, 0.0);
        assert!(clamped.rect.right() <= viewport.right() - EDGE_MARGIN + 0.01);
    }


    #[test]
    fn paint_draws_text_and_stops_after_two_seconds() {
        let popup = ConflictPopup::new(NO_MORE_CONFLICTS_TEXT, 1.0, Some(Rect::from_min_size(pos2(200.0, 180.0), vec2(2.0, 18.0))));
        let mut harness = egui_kittest::Harness::builder()
            .with_size(vec2(800.0, 600.0))
            .with_accessibility_check(false)
            .build_ui_state(
                |ui, state: &mut (ConflictPopup, bool)| {
                    state.1 = state.0.paint(ui.ctx(), None, None, 4);
                },
                (popup, true),
            );
        harness.input_mut().time = Some(1.5);
        harness.step();
        assert!(harness.state().1);
        assert!(harness.output().shapes.iter().any(|shape| matches!(&shape.shape, Shape::Text(text) if text.galley.job.text == NO_MORE_CONFLICTS_TEXT)));

        harness.input_mut().time = Some(3.0);
        harness.step();
        assert!(!harness.state().1);
        assert!(!harness.output().shapes.iter().any(|shape| matches!(&shape.shape, Shape::Text(text) if text.galley.job.text == NO_MORE_CONFLICTS_TEXT)));
    }
}
