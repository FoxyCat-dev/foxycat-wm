//! Cursor shape mapping and compositor-owned cursor bitmaps
//! (`SPEC-WM-001` FR-WM-011/012).
//!
//! Clients request pointer shapes through `wp_cursor_shape_manager_v1`
//! (`SeatHandler::cursor_image` receives `CursorIcon` values); server-side
//! decoration resize borders override the client shape with edge/corner
//! resize cursors. The winit backend forwards `CursorIcon` to the host window
//! and the udev backend renders built-in symbolic cursor bitmaps, so nested
//! and seat-level sessions behave consistently.

use smithay::{
    backend::{allocator::Fourcc, renderer::element::memory::MemoryRenderBuffer},
    input::pointer::CursorIcon,
    utils::{Logical, Point, Transform},
};

use crate::grabs::resize_grab::ResizeEdge;

/// Internal software-cursor bitmap shapes. Variants map cursor icons and
/// resize edges to a compact set of built-in white-with-dark-outline glyphs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum CursorShape {
    Default,
    Crosshair,
    EwResize,
    NsResize,
    NwseResize,
    NeswResize,
    Text,
}

impl CursorShape {
    /// Maps Wayland/client cursor icons to a software-rendered shape.
    pub(crate) fn from_icon(icon: CursorIcon) -> Self {
        match icon {
            CursorIcon::Crosshair => Self::Crosshair,
            CursorIcon::EResize
            | CursorIcon::WResize
            | CursorIcon::EwResize
            | CursorIcon::ColResize => Self::EwResize,
            CursorIcon::NResize
            | CursorIcon::SResize
            | CursorIcon::NsResize
            | CursorIcon::RowResize => Self::NsResize,
            CursorIcon::NwResize | CursorIcon::SeResize | CursorIcon::NwseResize => {
                Self::NwseResize
            }
            CursorIcon::NeResize | CursorIcon::SwResize | CursorIcon::NeswResize => {
                Self::NeswResize
            }
            CursorIcon::Text | CursorIcon::VerticalText => Self::Text,
            _ => Self::Default,
        }
    }
}

/// Maps server-side decoration resize edges to standard cursor icons.
pub(crate) fn resize_cursor(edges: ResizeEdge) -> CursorIcon {
    let left = edges.contains(ResizeEdge::LEFT);
    let right = edges.contains(ResizeEdge::RIGHT);
    let top = edges.contains(ResizeEdge::TOP);
    let bottom = edges.contains(ResizeEdge::BOTTOM);
    match (left, right, top, bottom) {
        (true, _, true, _) | (_, true, _, true) => CursorIcon::NwseResize,
        (_, true, true, _) | (true, _, _, true) => CursorIcon::NeswResize,
        (true, _, _, _) => CursorIcon::WResize,
        (_, true, _, _) => CursorIcon::EResize,
        (_, _, true, _) => CursorIcon::NResize,
        (_, _, _, true) => CursorIcon::SResize,
        _ => CursorIcon::Default,
    }
}

pub(crate) struct CursorBitmap {
    pub buffer: MemoryRenderBuffer,
    pub hotspot: Point<i32, Logical>,
}

pub(crate) struct CursorImages {
    default: CursorBitmap,
    crosshair: CursorBitmap,
    ew_resize: CursorBitmap,
    ns_resize: CursorBitmap,
    nwse_resize: CursorBitmap,
    nesw_resize: CursorBitmap,
    text: CursorBitmap,
}

impl CursorImages {
    pub(crate) fn new() -> Self {
        Self {
            default: build_bitmap(CursorShape::Default),
            crosshair: build_bitmap(CursorShape::Crosshair),
            ew_resize: build_bitmap(CursorShape::EwResize),
            ns_resize: build_bitmap(CursorShape::NsResize),
            nwse_resize: build_bitmap(CursorShape::NwseResize),
            nesw_resize: build_bitmap(CursorShape::NeswResize),
            text: build_bitmap(CursorShape::Text),
        }
    }

    pub(crate) fn get(&self, shape: CursorShape) -> &CursorBitmap {
        match shape {
            CursorShape::Default => &self.default,
            CursorShape::Crosshair => &self.crosshair,
            CursorShape::EwResize => &self.ew_resize,
            CursorShape::NsResize => &self.ns_resize,
            CursorShape::NwseResize => &self.nwse_resize,
            CursorShape::NeswResize => &self.nesw_resize,
            CursorShape::Text => &self.text,
        }
    }
}

struct Raster {
    width: i32,
    height: i32,
    hotspot: (i32, i32),
    glyph: Vec<bool>,
}

impl Raster {
    fn new(width: i32, height: i32, hotspot: (i32, i32)) -> Self {
        Self {
            width,
            height,
            hotspot,
            glyph: vec![false; (width * height) as usize],
        }
    }

    fn plot(&mut self, x: i32, y: i32) {
        if x >= 0 && y >= 0 && x < self.width && y < self.height {
            self.glyph[(y * self.width + x) as usize] = true;
        }
    }

    fn line(&mut self, x0: i32, y0: i32, x1: i32, y1: i32, thickness: i32) {
        let dx = (x1 - x0).abs();
        let dy = (y1 - y0).abs();
        let steps = dx.max(dy).max(1);
        let radius = thickness.max(1) / 2;
        for step in 0..=steps {
            let x = x0 + (x1 - x0) * step / steps;
            let y = y0 + (y1 - y0) * step / steps;
            for ox in -radius..=radius {
                for oy in -radius..=radius {
                    self.plot(x + ox, y + oy);
                }
            }
        }
    }

    fn triangle(&mut self, a: (i32, i32), b: (i32, i32), c: (i32, i32)) {
        let min_x = a.0.min(b.0).min(c.0);
        let max_x = a.0.max(b.0).max(c.0);
        let min_y = a.1.min(b.1).min(c.1);
        let max_y = a.1.max(b.1).max(c.1);
        let edge = |p: (i32, i32), q: (i32, i32), r: (i32, i32)| {
            i64::from(q.0 - p.0) * i64::from(r.1 - p.1)
                - i64::from(q.1 - p.1) * i64::from(r.0 - p.0)
        };
        for y in min_y..=max_y {
            for x in min_x..=max_x {
                let e0 = edge(a, b, (x, y));
                let e1 = edge(b, c, (x, y));
                let e2 = edge(c, a, (x, y));
                if (e0 >= 0 && e1 >= 0 && e2 >= 0) || (e0 <= 0 && e1 <= 0 && e2 <= 0) {
                    self.plot(x, y);
                }
            }
        }
    }

    fn from_ascii(rows: &[&str], hotspot: (i32, i32)) -> Self {
        let height = rows.len() as i32;
        let width = rows.first().map(|row| row.len() as i32).unwrap_or(0);
        let mut raster = Self::new(width, height, hotspot);
        for (y, row) in rows.iter().enumerate() {
            for (x, byte) in row.bytes().enumerate() {
                if byte == b'X' {
                    raster.plot(x as i32, y as i32);
                }
            }
        }
        raster
    }

    fn into_bitmap(self) -> CursorBitmap {
        let width = self.width;
        let height = self.height;
        let mut pixels = vec![0u8; (width * height * 4) as usize];
        let filled = |x: i32, y: i32| -> bool {
            x >= 0 && y >= 0 && x < width && y < height && self.glyph[(y * width + x) as usize]
        };
        for y in 0..height {
            for x in 0..width {
                let index = ((y * width + x) * 4) as usize;
                if filled(x, y) {
                    pixels[index..index + 4].copy_from_slice(&[255, 255, 255, 255]);
                } else if filled(x - 1, y)
                    || filled(x + 1, y)
                    || filled(x, y - 1)
                    || filled(x, y + 1)
                {
                    pixels[index..index + 4].copy_from_slice(&[12, 14, 18, 255]);
                }
            }
        }
        CursorBitmap {
            buffer: MemoryRenderBuffer::from_slice(
                &pixels,
                Fourcc::Abgr8888,
                (width, height),
                1,
                Transform::Normal,
                None,
            ),
            hotspot: Point::from(self.hotspot),
        }
    }
}

fn rasterize(shape: CursorShape) -> Raster {
    match shape {
        CursorShape::Default => {
            const ARROW: [&str; 18] = [
                "X...........",
                "XX..........",
                "X.X.........",
                "X..X........",
                "X...X.......",
                "X....X......",
                "X.....X.....",
                "X......X....",
                "X.......X...",
                "X........X..",
                "X.....XXXXX.",
                "X..X..X.....",
                "X.X.X..X....",
                "XX..X..X....",
                "X....X..X...",
                ".....X..X...",
                "......XX....",
                "............",
            ];
            Raster::from_ascii(&ARROW, (0, 0))
        }
        CursorShape::Crosshair => {
            let mut raster = Raster::new(18, 18, (9, 9));
            for offset in 1..17 {
                raster.plot(8, offset);
                raster.plot(9, offset);
                raster.plot(offset, 8);
                raster.plot(offset, 9);
            }
            raster
        }
        CursorShape::EwResize => {
            let mut raster = Raster::new(20, 14, (10, 7));
            raster.line(4, 7, 15, 7, 2);
            raster.triangle((1, 7), (7, 2), (7, 12));
            raster.triangle((18, 7), (12, 2), (12, 12));
            raster
        }
        CursorShape::NsResize => {
            let mut raster = Raster::new(14, 20, (7, 10));
            raster.line(7, 4, 7, 15, 2);
            raster.triangle((7, 1), (2, 7), (12, 7));
            raster.triangle((7, 18), (2, 12), (12, 12));
            raster
        }
        CursorShape::NwseResize => {
            let mut raster = Raster::new(20, 20, (10, 10));
            raster.line(4, 4, 15, 15, 2);
            raster.triangle((1, 1), (1, 9), (9, 1));
            raster.triangle((18, 18), (18, 10), (10, 18));
            raster
        }
        CursorShape::NeswResize => {
            let mut raster = Raster::new(20, 20, (10, 10));
            raster.line(15, 4, 4, 15, 2);
            raster.triangle((18, 1), (18, 9), (10, 1));
            raster.triangle((1, 18), (1, 10), (9, 18));
            raster
        }
        CursorShape::Text => {
            let mut raster = Raster::new(12, 18, (6, 9));
            raster.line(5, 2, 5, 15, 2);
            raster.line(2, 1, 9, 1, 2);
            raster.line(2, 16, 9, 16, 2);
            raster
        }
    }
}

fn build_bitmap(shape: CursorShape) -> CursorBitmap {
    rasterize(shape).into_bitmap()
}

/// A standalone arrow bitmap for screencopy's optional cursor overlay.
pub(crate) fn default_arrow_bitmap() -> MemoryRenderBuffer {
    build_bitmap(CursorShape::Default).buffer
}

#[cfg(test)]
mod tests {
    use super::*;

    /// REQ: FR-WM-011 — resize edges map to directional resize cursor icons.
    #[test]
    fn resize_edges_map_to_cursor_icons() {
        assert_eq!(resize_cursor(ResizeEdge::LEFT), CursorIcon::WResize);
        assert_eq!(resize_cursor(ResizeEdge::RIGHT), CursorIcon::EResize);
        assert_eq!(resize_cursor(ResizeEdge::TOP), CursorIcon::NResize);
        assert_eq!(resize_cursor(ResizeEdge::BOTTOM), CursorIcon::SResize);
        assert_eq!(
            resize_cursor(ResizeEdge::TOP | ResizeEdge::LEFT),
            CursorIcon::NwseResize
        );
        assert_eq!(
            resize_cursor(ResizeEdge::TOP | ResizeEdge::RIGHT),
            CursorIcon::NeswResize
        );
        assert_eq!(
            resize_cursor(ResizeEdge::BOTTOM | ResizeEdge::LEFT),
            CursorIcon::NeswResize
        );
        assert_eq!(
            resize_cursor(ResizeEdge::BOTTOM | ResizeEdge::RIGHT),
            CursorIcon::NwseResize
        );
    }

    /// REQ: FR-WM-011/012 — client/portal cursor icons map to software cursor
    /// shapes for the udev backend.
    #[test]
    fn cursor_icons_map_to_shapes() {
        assert_eq!(
            CursorShape::from_icon(CursorIcon::Crosshair),
            CursorShape::Crosshair
        );
        assert_eq!(
            CursorShape::from_icon(CursorIcon::NwseResize),
            CursorShape::NwseResize
        );
        assert_eq!(
            CursorShape::from_icon(CursorIcon::NeswResize),
            CursorShape::NeswResize
        );
        assert_eq!(CursorShape::from_icon(CursorIcon::Text), CursorShape::Text);
        assert_eq!(
            CursorShape::from_icon(CursorIcon::ColResize),
            CursorShape::EwResize
        );
        assert_eq!(
            CursorShape::from_icon(CursorIcon::RowResize),
            CursorShape::NsResize
        );
        assert_eq!(
            CursorShape::from_icon(CursorIcon::Pointer),
            CursorShape::Default
        );
    }

    /// REQ: FR-WM-011/012 — generated cursor bitmaps are non-empty and have
    /// centered hotspots for resize/crosshair shapes.
    #[test]
    fn cursor_bitmaps_are_generated_with_hotspots() {
        for shape in [
            CursorShape::Default,
            CursorShape::Crosshair,
            CursorShape::EwResize,
            CursorShape::NsResize,
            CursorShape::NwseResize,
            CursorShape::NeswResize,
            CursorShape::Text,
        ] {
            let raster = rasterize(shape);
            assert!(raster.glyph.iter().any(|pixel| *pixel), "{shape:?}");
            if shape == CursorShape::Default {
                assert_eq!(raster.hotspot, (0, 0));
            } else {
                assert_eq!(
                    raster.hotspot,
                    (raster.width / 2, raster.height / 2),
                    "{shape:?}"
                );
            }
        }
    }
}
