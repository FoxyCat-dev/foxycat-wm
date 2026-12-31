//! FoxyCat server-side window decorations (SPEC-WM-001 FR-WM-011).
//!
//! Decorations are drawn by the compositor from `foxycat-theme` tokens and the
//! bundled FoxyCat symbolic icon set (close/minimize/maximize). This module
//! owns the pure rendering and hit-testing logic so it can be unit tested
//! without a Wayland display; [`crate::window::ManagedWindow`] wires it into
//! Smithay's space and render elements.

use ab_glyph::{Font, FontVec, PxScale, ScaleFont, point};
use foxycat_theme::{Color, Theme, decode_bundled_icon};
use smithay::utils::{Logical, Point, Rectangle, Size};

use crate::grabs::resize_grab::ResizeEdge;

/// Window control buttons drawn in the titlebar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecorationButton {
    Minimize,
    Maximize,
    Close,
}

/// Result of hit-testing a point relative to the top-left of a window frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameHit {
    /// Inside the client content area (below the titlebar).
    Content,
    /// On the titlebar background (drag/double-click area).
    Titlebar,
    /// On one of the titlebar control buttons.
    Button(DecorationButton),
    /// On a resize border.
    Resize(ResizeEdge),
}

struct DecodedIcon {
    width: i32,
    height: i32,
    rgba: Vec<u8>,
}

struct DecorationIcons {
    minimize: DecodedIcon,
    maximize: DecodedIcon,
    close: DecodedIcon,
}

impl DecorationIcons {
    fn load(theme: &Theme) -> Self {
        let load = |icon_ref: &foxycat_theme::IconRef| -> DecodedIcon {
            let decoded = foxycat_theme::bundled_icon_for(icon_ref)
                .and_then(|asset| decode_bundled_icon(asset).ok())
                .unwrap_or(foxycat_theme::DecodedIcon {
                    token: "fallback",
                    width: 0,
                    height: 0,
                    rgba: Vec::new(),
                });
            DecodedIcon {
                width: decoded.width as i32,
                height: decoded.height as i32,
                rgba: decoded.rgba,
            }
        };
        Self {
            minimize: load(&theme.icons.minimize),
            maximize: load(&theme.icons.maximize),
            close: load(&theme.icons.close),
        }
    }
}

/// Shared decoration renderer and metrics, built once from the active theme.
pub struct Decorations {
    theme: Theme,
    fonts: FontStack,
    titlebar_height: i32,
    hit_margin: i32,
    icons: DecorationIcons,
}

impl Decorations {
    /// Builds decoration resources from the theme tokens and bundled icons.
    pub fn new(theme: Theme) -> Self {
        let fonts = FontStack::load(&theme);
        let titlebar_height =
            (theme.typography.line_height_body + 2.0 * theme.spacing.medium).ceil() as i32;
        let titlebar_height = titlebar_height.max(24);
        let hit_margin = (theme.spacing.small.max(4.0)).ceil() as i32;
        Self {
            icons: DecorationIcons::load(&theme),
            theme,
            fonts,
            titlebar_height,
            hit_margin,
        }
    }

    pub fn theme(&self) -> &Theme {
        &self.theme
    }

    /// Height of the server-side titlebar in logical pixels.
    pub fn titlebar_height(&self) -> i32 {
        self.titlebar_height
    }

    /// Width of the invisible resize-border hit band in logical pixels.
    pub fn hit_margin(&self) -> i32 {
        self.hit_margin
    }

    #[cfg(test)]
    fn has_font(&self) -> bool {
        !self.fonts.is_empty()
    }

    fn button_size(&self) -> i32 {
        (self.titlebar_height - 2 * self.theme.spacing.small as i32).max(20)
    }

    fn button_gap(&self) -> i32 {
        // macOS-style traffic-light controls sit together as a compact leading
        // group; hit targets remain 28px square without overlapping.
        0
    }

    fn button_margin(&self) -> i32 {
        self.theme.spacing.medium.ceil() as i32
    }

    fn traffic_light_radius(&self) -> f32 {
        (self.theme.spacing.small * 1.75).max(5.0)
    }

    /// Geometry of the three titlebar buttons in frame-local logical
    /// coordinates, ordered close, minimize, maximize on the leading edge.
    pub fn button_rects(
        &self,
        _frame_width: i32,
    ) -> [(DecorationButton, Rectangle<i32, Logical>); 3] {
        let size = self.button_size();
        let gap = self.button_gap();
        let margin = self.button_margin();
        let y = ((self.titlebar_height - size) / 2).max(0);
        let close_x = margin;
        let minimize_x = close_x + size + gap;
        let maximize_x = minimize_x + size + gap;
        [
            (
                DecorationButton::Close,
                Rectangle::new(Point::from((close_x, y)), Size::from((size, size))),
            ),
            (
                DecorationButton::Minimize,
                Rectangle::new(Point::from((minimize_x, y)), Size::from((size, size))),
            ),
            (
                DecorationButton::Maximize,
                Rectangle::new(Point::from((maximize_x, y)), Size::from((size, size))),
            ),
        ]
    }

    /// Hit-tests a frame-local logical point. For client-side-decorated
    /// windows (`server_side == false`) every point belongs to the client.
    pub fn hit_test(
        &self,
        frame_size: Size<i32, Logical>,
        local: Point<f64, Logical>,
        server_side: bool,
    ) -> FrameHit {
        if !server_side {
            return FrameHit::Content;
        }
        if local.x < 0.0
            || local.y < 0.0
            || local.x >= f64::from(frame_size.w)
            || local.y >= f64::from(frame_size.h)
        {
            return FrameHit::Content;
        }
        let margin = f64::from(self.hit_margin);
        let mut edges = ResizeEdge::empty();
        if local.x < margin {
            edges |= ResizeEdge::LEFT;
        }
        if local.x >= f64::from(frame_size.w) - margin {
            edges |= ResizeEdge::RIGHT;
        }
        if local.y < margin {
            edges |= ResizeEdge::TOP;
        }
        if local.y >= f64::from(frame_size.h) - margin {
            edges |= ResizeEdge::BOTTOM;
        }
        if !edges.is_empty() {
            return FrameHit::Resize(edges);
        }
        if local.y < f64::from(self.titlebar_height) {
            let point = Point::from((local.x.floor() as i32, local.y.floor() as i32));
            for (button, rect) in self.button_rects(frame_size.w) {
                if rect.contains(point) {
                    return FrameHit::Button(button);
                }
            }
            return FrameHit::Titlebar;
        }
        FrameHit::Content
    }

    /// Renders the titlebar into `out` as straight-alpha RGBA pixels.
    pub fn render_titlebar(
        &self,
        title: &str,
        width: i32,
        active: bool,
        hovered: Option<DecorationButton>,
        out: &mut [u8],
    ) {
        let width = width.max(1);
        let height = self.titlebar_height;
        out.fill(0);
        if out.len() < (width * height * 4) as usize {
            return;
        }
        let colors = &self.theme.colors;
        let surface = if active {
            colors.surface
        } else {
            mix(colors.surface, colors.background, 0.35)
        };
        let corner_radius = (self.theme.radii.medium.round() as i32)
            .min(height / 2)
            .min(width / 2);

        // Background with rounded top corners (bottom stays square so it
        // meets the client content cleanly).
        for y in 0..height {
            for x in 0..width {
                let coverage = top_corner_coverage(x, y, width, height, corner_radius);
                if coverage > 0.0 {
                    blend(out, width, x, y, surface, coverage);
                }
            }
        }

        // Bottom separator line.
        let separator_y = height - 1;
        let separator = if active {
            colors.border
        } else {
            mix(colors.border, surface, 0.45)
        };
        for x in 0..width {
            blend(out, width, x, separator_y, separator, 1.0);
        }

        let buttons = self.button_rects(width);
        let buttons_right = buttons
            .iter()
            .map(|(_, rect)| rect.loc.x + rect.size.w)
            .max()
            .unwrap_or(0);
        let text_left = buttons_right + self.theme.spacing.medium.ceil() as i32;
        let text_right = (width - self.theme.spacing.large.ceil() as i32).max(text_left);
        let max_text_width = (text_right - text_left).max(0);
        let text_color = if active {
            colors.text
        } else {
            colors.text_muted
        };
        if !self.fonts.is_empty() && !title.is_empty() && max_text_width > 0 {
            let font_size = self.theme.typography.font_size_body;
            let text = self.fonts.elide_text(title, font_size, max_text_width);
            if !text.is_empty() {
                let text_width = self.fonts.text_width(&text, font_size);
                let centered = ((width as f32 - text_width) / 2.0).round() as i32;
                let max_left = (text_right - text_width.ceil() as i32).max(text_left);
                let start = centered.clamp(text_left, max_left);
                self.draw_title(
                    out, width, height, &text, start, text_left, text_right, text_color,
                );
            }
        }

        for (button, rect) in buttons {
            let is_hovered = hovered == Some(button);
            let base = match button {
                DecorationButton::Close => colors.error,
                DecorationButton::Minimize => colors.warning,
                DecorationButton::Maximize => colors.success,
            };
            let dot_color = if !active {
                mix(colors.text_muted, surface, 0.45)
            } else if is_hovered {
                mix(base, colors.text, 0.12)
            } else {
                base
            };
            let radius = self.traffic_light_radius();
            let dot_size = (radius * 2.0).round().max(2.0) as i32;
            let dot = Rectangle::new(
                Point::from((
                    rect.loc.x + (rect.size.w - dot_size) / 2,
                    rect.loc.y + (rect.size.h - dot_size) / 2,
                )),
                Size::from((dot_size, dot_size)),
            );
            fill_rounded_rect(out, width, height, dot, radius, dot_color);
            let icon = match button {
                DecorationButton::Minimize => &self.icons.minimize,
                DecorationButton::Maximize => &self.icons.maximize,
                DecorationButton::Close => &self.icons.close,
            };
            let icon_color = colors.background;
            draw_icon_centered(
                out,
                width,
                height,
                dot,
                icon,
                icon_color,
                if active { 0.42 } else { 0.36 },
            );
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_title(
        &self,
        out: &mut [u8],
        width: i32,
        height: i32,
        text: &str,
        left: i32,
        clip_left: i32,
        clip_right: i32,
        color: Color,
    ) {
        let Some(primary) = self.fonts.primary() else {
            return;
        };
        let font_size = self.theme.typography.font_size_body;
        let scaled = primary.as_scaled(font_px_scale(primary, font_size));
        let baseline = ((height as f32 - (scaled.ascent() - scaled.descent())) / 2.0
            + scaled.ascent())
        .round() as i32;
        let mut pen_x = left as f32;
        for ch in text.chars() {
            let Some(font) = self.fonts.font_for(ch) else {
                continue;
            };
            let glyph_id = font.glyph_id(ch);
            let scale = font_px_scale(font, font_size);
            let glyph = glyph_id.with_scale_and_position(scale, point(pen_x, baseline as f32));
            if let Some(outlined) = font.outline_glyph(glyph) {
                let bounds = outlined.px_bounds();
                let origin_x = bounds.min.x.round() as i32;
                let origin_y = bounds.min.y.round() as i32;
                outlined.draw(|gx, gy, coverage| {
                    let x = origin_x + gx as i32;
                    let y = origin_y + gy as i32;
                    if y < 0 || y >= height || y <= 1 || y >= height - 1 {
                        return;
                    }
                    if x < clip_left || x >= clip_right || x < 0 || x >= width {
                        return;
                    }
                    blend(out, width, x, y, color, coverage);
                });
            }
            pen_x += font.as_scaled(scale).h_advance(glyph_id);
        }
    }
}

/// Ordered fallback font families covering Japanese/CJK titles when the UI
/// theme font (typically Latin `Noto Sans`) lacks the glyphs.
const CJK_FALLBACK_FAMILIES: &[&str] = &[
    "Noto Sans CJK JP",
    "Noto Sans CJK SC",
    "Noto Sans CJK TC",
    "Noto Sans JP",
    "Source Han Sans JP",
    "Source Han Sans SC",
    "IPAGothic",
    "IPAPGothic",
    "TakaoGothic",
    "VL Gothic",
    "WenQuanYi Zen Hei",
    "WenQuanYi Micro Hei",
    "Droid Sans Fallback",
    "DejaVu Sans",
];

struct FontStack {
    fonts: Vec<FontVec>,
}

impl FontStack {
    fn load(theme: &Theme) -> Self {
        let mut db = fontdb::Database::new();
        db.load_system_fonts();
        let weight = fontdb::Weight(theme.typography.font_weight_regular);
        let query_name = |name: &str| {
            db.query(&fontdb::Query {
                families: &[fontdb::Family::Name(name)],
                weight,
                ..Default::default()
            })
        };
        let query_sans = || {
            db.query(&fontdb::Query {
                families: &[fontdb::Family::SansSerif],
                weight,
                ..Default::default()
            })
        };

        let mut fonts = Vec::new();
        let primary_id = query_name(&theme.typography.font_family_ui).or_else(query_sans);
        if let Some(id) = primary_id
            && let Some(font) = load_face(&db, id)
        {
            fonts.push(font);
        }

        let covers_cjk = |font: &FontVec| font.glyph_id('あ').0 != 0 && font.glyph_id('日').0 != 0;
        let primary_covers_cjk = fonts.first().is_some_and(covers_cjk);
        if !primary_covers_cjk {
            for name in CJK_FALLBACK_FAMILIES {
                let Some(id) = query_name(name) else {
                    continue;
                };
                if Some(id) == primary_id {
                    continue;
                }
                let Some(font) = load_face(&db, id) else {
                    continue;
                };
                if covers_cjk(&font) {
                    fonts.push(font);
                    break;
                }
            }
        }

        // If neither the theme font nor a CJK font loaded (minimal systems),
        // try the generic sans family as a last resort.
        if fonts.is_empty()
            && let Some(id) = query_sans()
            && let Some(font) = load_face(&db, id)
        {
            fonts.push(font);
        }

        Self { fonts }
    }

    fn is_empty(&self) -> bool {
        self.fonts.is_empty()
    }

    fn primary(&self) -> Option<&FontVec> {
        self.fonts.first()
    }

    fn font_for(&self, ch: char) -> Option<&FontVec> {
        let primary = self.fonts.first()?;
        if primary.glyph_id(ch).0 != 0 {
            return Some(primary);
        }
        self.fonts
            .iter()
            .skip(1)
            .find(|font| font.glyph_id(ch).0 != 0)
            .or(Some(primary))
    }

    #[cfg(test)]
    fn covers_char(&self, ch: char) -> bool {
        self.fonts.iter().any(|font| font.glyph_id(ch).0 != 0)
    }

    fn advance(&self, ch: char, font_size: f32) -> f32 {
        let Some(font) = self.font_for(ch) else {
            return 0.0;
        };
        let glyph_id = font.glyph_id(ch);
        font.as_scaled(font_px_scale(font, font_size))
            .h_advance(glyph_id)
    }

    fn text_width(&self, text: &str, font_size: f32) -> f32 {
        text.chars().map(|ch| self.advance(ch, font_size)).sum()
    }

    fn elide_text(&self, text: &str, font_size: f32, max_width: i32) -> String {
        if max_width <= 0 {
            return String::new();
        }
        let max_width = max_width as f32;
        let full_width: f32 = text.chars().map(|ch| self.advance(ch, font_size)).sum();
        if full_width <= max_width {
            return text.to_owned();
        }
        let ellipsis = '…';
        let ellipsis_width = self.advance(ellipsis, font_size);
        if ellipsis_width > max_width {
            return String::new();
        }
        let mut result = String::new();
        let mut width = ellipsis_width;
        for ch in text.chars() {
            let advance = self.advance(ch, font_size);
            if width + advance > max_width {
                break;
            }
            result.push(ch);
            width += advance;
        }
        result.push(ellipsis);
        result
    }
}

fn load_face(db: &fontdb::Database, id: fontdb::ID) -> Option<FontVec> {
    db.with_face_data(id, |data, face_index| {
        FontVec::try_from_vec_and_index(data.to_vec(), face_index).ok()
    })?
}

/// Convert an em-size in pixels to `ab_glyph`'s pixel-height scale for a face.
fn font_px_scale(font: &FontVec, em_size: f32) -> PxScale {
    let units_per_em = font.units_per_em().unwrap_or(1000.0);
    let height = font.height_unscaled().max(1.0);
    PxScale::from(em_size * height / units_per_em)
}

fn mix(a: Color, b: Color, t: f32) -> Color {
    let mix_channel = |x: u8, y: u8| -> u8 {
        (f32::from(x) + (f32::from(y) - f32::from(x)) * t)
            .round()
            .clamp(0.0, 255.0) as u8
    };
    Color {
        r: mix_channel(a.r, b.r),
        g: mix_channel(a.g, b.g),
        b: mix_channel(a.b, b.b),
        a: mix_channel(a.a, b.a),
    }
}

fn top_corner_coverage(x: i32, y: i32, width: i32, _height: i32, radius: i32) -> f32 {
    if radius <= 0 || y >= radius {
        return 1.0;
    }
    let px = x as f32 + 0.5;
    let py = y as f32 + 0.5;
    let r = radius as f32;
    let center_x = if px < r {
        r
    } else if px > width as f32 - r {
        width as f32 - r
    } else {
        return 1.0;
    };
    let center_y = r;
    let distance = ((px - center_x).powi(2) + (py - center_y).powi(2)).sqrt();
    (r + 0.5 - distance).clamp(0.0, 1.0)
}

fn blend(out: &mut [u8], width: i32, x: i32, y: i32, color: Color, coverage: f32) {
    if coverage <= 0.0 {
        return;
    }
    let index = ((y * width + x) * 4) as usize;
    if index + 3 >= out.len() {
        return;
    }
    let src_a = (f32::from(color.a) / 255.0) * coverage.clamp(0.0, 1.0);
    if src_a <= 0.0 {
        return;
    }
    let dst_r = f32::from(out[index]);
    let dst_g = f32::from(out[index + 1]);
    let dst_b = f32::from(out[index + 2]);
    let dst_a = f32::from(out[index + 3]) / 255.0;
    let out_a = src_a + dst_a * (1.0 - src_a);
    if out_a <= 0.0 {
        return;
    }
    let hs = |src: u8, dst: f32| -> u8 {
        ((f32::from(src) * src_a + dst * dst_a * (1.0 - src_a)) / out_a)
            .round()
            .clamp(0.0, 255.0) as u8
    };
    out[index] = hs(color.r, dst_r);
    out[index + 1] = hs(color.g, dst_g);
    out[index + 2] = hs(color.b, dst_b);
    out[index + 3] = (out_a * 255.0).round().clamp(0.0, 255.0) as u8;
}

fn fill_rounded_rect(
    out: &mut [u8],
    width: i32,
    height: i32,
    rect: Rectangle<i32, Logical>,
    radius: f32,
    color: Color,
) {
    for y in rect.loc.y.max(0)..(rect.loc.y + rect.size.h).min(height) {
        for x in rect.loc.x.max(0)..(rect.loc.x + rect.size.w).min(width) {
            let coverage = rounded_rect_coverage(x, y, rect, radius);
            if coverage > 0.0 {
                blend(out, width, x, y, color, coverage);
            }
        }
    }
}

fn rounded_rect_coverage(x: i32, y: i32, rect: Rectangle<i32, Logical>, radius: f32) -> f32 {
    let cx = x as f32 + 0.5;
    let cy = y as f32 + 0.5;
    let half_w = rect.size.w as f32 / 2.0;
    let half_h = rect.size.h as f32 / 2.0;
    let center_x = rect.loc.x as f32 + half_w;
    let center_y = rect.loc.y as f32 + half_h;
    let r = radius.min(half_w).min(half_h).max(0.0);
    let qx = (cx - center_x).abs() - (half_w - r);
    let qy = (cy - center_y).abs() - (half_h - r);
    let distance = qx.max(0.0).powi(2) + qy.max(0.0).powi(2);
    let distance = distance.sqrt() + qx.max(qy).min(0.0) - r;
    (0.5 - distance).clamp(0.0, 1.0)
}

fn draw_icon_centered(
    out: &mut [u8],
    width: i32,
    height: i32,
    rect: Rectangle<i32, Logical>,
    icon: &DecodedIcon,
    color: Color,
    icon_scale: f32,
) {
    if icon.width <= 0 || icon.height <= 0 {
        return;
    }
    // Bilinear alpha sampling keeps scaled titlebar glyphs smooth inside the
    // compact traffic-light circles.
    let target_width = ((icon.width as f32 * icon_scale).round() as i32).max(1);
    let target_height = ((icon.height as f32 * icon_scale).round() as i32).max(1);
    let x0 = rect.loc.x + (rect.size.w - target_width) / 2;
    let y0 = rect.loc.y + (rect.size.h - target_height) / 2;
    let scale_x = icon.width as f32 / target_width as f32;
    let scale_y = icon.height as f32 / target_height as f32;
    let sample_alpha = |x: i32, y: i32| -> f32 {
        let x = x.clamp(0, icon.width - 1);
        let y = y.clamp(0, icon.height - 1);
        let index = ((y * icon.width + x) * 4 + 3) as usize;
        f32::from(icon.rgba[index]) / 255.0
    };
    for ty in 0..target_height {
        let y = y0 + ty;
        if y < 0 || y >= height {
            continue;
        }
        let sy = ((ty as f32 + 0.5) * scale_y - 0.5).clamp(0.0, (icon.height - 1) as f32);
        let y1 = sy.floor() as i32;
        let y2 = (y1 + 1).min(icon.height - 1);
        let fy = sy - y1 as f32;
        for tx in 0..target_width {
            let x = x0 + tx;
            if x < 0 || x >= width {
                continue;
            }
            let sx = ((tx as f32 + 0.5) * scale_x - 0.5).clamp(0.0, (icon.width - 1) as f32);
            let x1 = sx.floor() as i32;
            let x2 = (x1 + 1).min(icon.width - 1);
            let fx = sx - x1 as f32;
            let top = sample_alpha(x1, y1) * (1.0 - fx) + sample_alpha(x2, y1) * fx;
            let bottom = sample_alpha(x1, y2) * (1.0 - fx) + sample_alpha(x2, y2) * fx;
            let alpha = top * (1.0 - fy) + bottom * fy;
            if alpha > 0.01 {
                blend(out, width, x, y, color, alpha);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decorations() -> Decorations {
        Decorations::new(Theme::default())
    }

    #[test]
    fn titlebar_height_and_buttons_follow_theme_tokens() {
        let deco = decorations();
        let theme = Theme::default();
        let expected_height =
            (theme.typography.line_height_body + 2.0 * theme.spacing.medium).ceil() as i32;
        assert_eq!(deco.titlebar_height(), expected_height);

        let rects = deco.button_rects(320);
        assert_eq!(
            rects.map(|(button, _)| button),
            [
                DecorationButton::Close,
                DecorationButton::Minimize,
                DecorationButton::Maximize,
            ]
        );
        // macOS-style leading traffic lights: close, minimize, maximize.
        assert!(rects[0].1.loc.x < rects[1].1.loc.x);
        assert!(rects[1].1.loc.x < rects[2].1.loc.x);
        assert!(
            rects[2].1.loc.x + rects[2].1.size.w <= 320,
            "leading buttons stay inside frame"
        );
        for (_, rect) in rects {
            assert!(rect.loc.y >= 0);
            assert!(rect.loc.y + rect.size.h <= deco.titlebar_height());
        }
        assert!(
            rects[0].1.loc.x + rects[0].1.size.w <= rects[1].1.loc.x,
            "close/minimize do not overlap"
        );
        assert!(
            rects[1].1.loc.x + rects[1].1.size.w <= rects[2].1.loc.x,
            "minimize/maximize do not overlap"
        );
    }

    #[test]
    fn hit_testing_distinguishes_buttons_titlebar_borders_and_content() {
        let deco = decorations();
        let frame = Size::from((320, 240));
        for (button, rect) in deco.button_rects(frame.w) {
            let center = Point::from((
                f64::from(rect.loc.x) + f64::from(rect.size.w) / 2.0,
                f64::from(rect.loc.y) + f64::from(rect.size.h) / 2.0,
            ));
            assert_eq!(deco.hit_test(frame, center, true), FrameHit::Button(button));
        }
        // Middle of the titlebar away from the leading controls is a drag region.
        assert_eq!(
            deco.hit_test(frame, Point::from((160.0, 12.0)), true),
            FrameHit::Titlebar
        );
        // Edges/corners resize.
        assert_eq!(
            deco.hit_test(frame, Point::from((1.0, 100.0)), true),
            FrameHit::Resize(ResizeEdge::LEFT)
        );
        assert_eq!(
            deco.hit_test(frame, Point::from((319.0, 100.0)), true),
            FrameHit::Resize(ResizeEdge::RIGHT)
        );
        assert_eq!(
            deco.hit_test(frame, Point::from((100.0, 1.0)), true),
            FrameHit::Resize(ResizeEdge::TOP)
        );
        assert_eq!(
            deco.hit_test(frame, Point::from((100.0, 239.0)), true),
            FrameHit::Resize(ResizeEdge::BOTTOM)
        );
        assert_eq!(
            deco.hit_test(frame, Point::from((1.0, 1.0)), true),
            FrameHit::Resize(ResizeEdge::TOP | ResizeEdge::LEFT)
        );
        assert_eq!(
            deco.hit_test(frame, Point::from((100.0, 100.0)), true),
            FrameHit::Content
        );
        // Client-side decorations never hit compositor decorations.
        assert_eq!(
            deco.hit_test(frame, Point::from((160.0, 12.0)), false),
            FrameHit::Content
        );
    }

    #[test]
    fn titlebar_rendering_uses_theme_colors_and_rounded_corners() {
        let theme = Theme::default();
        let deco = Decorations::new(theme.clone());
        let width = 360;
        let height = deco.titlebar_height();
        let mut pixels = vec![0u8; (width * height * 4) as usize];
        deco.render_titlebar("FoxyCat", width, true, None, &mut pixels);
        let at = |x: i32, y: i32| -> [u8; 4] {
            let i = ((y * width + x) * 4) as usize;
            [pixels[i], pixels[i + 1], pixels[i + 2], pixels[i + 3]]
        };
        // Top-left corner is rounded (transparent), inner titlebar uses surface.
        assert_eq!(at(0, 0)[3], 0, "rounded corner is clipped");
        let bg = at(80, height - 10);
        assert_eq!(bg[3], 255);
        let c = theme.colors.surface;
        assert_eq!(&bg[..3], &[c.r, c.g, c.b], "titlebar uses surface token");
        // No top accent/border line: the top interior stays the surface color.
        let top = at(80, 1);
        assert_eq!(&top[..3], &[c.r, c.g, c.b], "no white line at titlebar top");
        // Bottom separator uses border.
        let sep = at(80, height - 1);
        let border = theme.colors.border;
        assert_eq!(&sep[..3], &[border.r, border.g, border.b]);
        // Hovered close control circle uses the error token (slightly brightened)
        // at an interior point between the traffic-light center and its rim.
        let (_, close_rect) = deco.button_rects(width)[0];
        let (_, maximize_rect) = deco.button_rects(width)[2];
        let mut hovered = vec![0u8; (width * height * 4) as usize];
        deco.render_titlebar(
            "FoxyCat",
            width,
            true,
            Some(DecorationButton::Close),
            &mut hovered,
        );
        let sample_x = close_rect.loc.x + close_rect.size.w / 2;
        let sample_y = close_rect.loc.y + close_rect.size.h / 2 - 5;
        let index = ((sample_y * width + sample_x) * 4) as usize;
        let hover_color = mix(theme.colors.error, theme.colors.text, 0.12);
        assert_eq!(
            &hovered[index..index + 3],
            &[hover_color.r, hover_color.g, hover_color.b],
            "hovered close control uses error token"
        );
        // The three colored controls are distinct and live at the leading edge.
        assert!(close_rect.loc.x < maximize_rect.loc.x);
        // Inactive titlebar is darker than active (uses background token mix).
        let mut inactive = vec![0u8; (width * height * 4) as usize];
        deco.render_titlebar("FoxyCat", width, false, None, &mut inactive);
        let index = (((height - 10) * width + 80) * 4) as usize;
        assert!(inactive[index..index + 3] < pixels[index..index + 3]);
    }

    #[test]
    fn titlebar_renders_title_text_and_changeable_theme() {
        let theme = Theme::default();
        let deco = Decorations::new(theme.clone());
        let width = 360;
        let height = deco.titlebar_height();
        let mut with_title = vec![0u8; (width * height * 4) as usize];
        let mut without_title = vec![0u8; (width * height * 4) as usize];
        deco.render_titlebar("FoxyCat Window Title", width, true, None, &mut with_title);
        deco.render_titlebar("", width, true, None, &mut without_title);
        if deco.has_font() {
            assert_ne!(
                with_title, without_title,
                "title text changes rendered titlebar pixels"
            );
        }

        // Changing theme tokens changes rendered pixels without code changes.
        let mut custom_theme = theme.clone();
        custom_theme.colors.surface = Color::opaque(0x22, 0x33, 0x44);
        custom_theme.colors.primary = Color::opaque(0xAA, 0xBB, 0xCC);
        let custom = Decorations::new(custom_theme);
        let mut pixels = vec![0u8; (width * height * 4) as usize];
        custom.render_titlebar("", width, true, None, &mut pixels);
        let bg_index = (((height - 10) * width + 80) * 4) as usize;
        assert_eq!(&pixels[bg_index..bg_index + 3], &[0x22, 0x33, 0x44]);
        let top_index = ((width + 80) * 4) as usize;
        assert_eq!(&pixels[top_index..top_index + 3], &[0x22, 0x33, 0x44]);
    }

    // REQ: FR-WM-011 — titlebar renders localized (Japanese/CJK) titles with
    // per-glyph fallback instead of tofu when CJK fonts are installed.
    #[test]
    fn titlebar_uses_cjk_fallback_for_japanese_titles() {
        let deco = decorations();
        if !deco.has_font() {
            return;
        }
        let mut db = fontdb::Database::new();
        db.load_system_fonts();
        let has_cjk_font = CJK_FALLBACK_FAMILIES.iter().any(|name| {
            db.query(&fontdb::Query {
                families: &[fontdb::Family::Name(name)],
                ..Default::default()
            })
            .is_some()
        });
        if !has_cjk_font {
            return;
        }
        assert!(deco.fonts.covers_char('の'));
        assert!(deco.fonts.covers_char('設'));
        assert!(deco.fonts.covers_char('定'));

        let width = 360;
        let height = deco.titlebar_height();
        let mut japanese = vec![0u8; (width * height * 4) as usize];
        let mut blank = vec![0u8; (width * height * 4) as usize];
        deco.render_titlebar("FoxyCat の設定", width, true, None, &mut japanese);
        deco.render_titlebar("", width, true, None, &mut blank);
        assert_ne!(
            japanese, blank,
            "Japanese title text renders visible pixels"
        );
    }
}
