//! Client-initiated drag-and-drop transport helpers (`SPEC-WM-001`
//! FR-WM-009, `SPEC-FILES-001` FR-FILES-020).
//!
//! Smithay implements the `wl_data_device` drag grab, data offers, MIME
//! negotiation, pipe transfer, and finish/cancel signalling. This module
//! tracks the optional drag icon surface, applies `wl_surface.offset`
//! deltas, renders the icon above the scene following the pointer, and sends
//! frame callbacks to the icon surface.

use std::time::Duration;

use smithay::{
    backend::renderer::{
        ImportAll, Renderer,
        element::{
            Kind,
            surface::{WaylandSurfaceRenderElement, render_elements_from_surface_tree},
        },
    },
    desktop::utils::send_frames_surface_tree,
    output::Output,
    reexports::wayland_server::protocol::wl_surface::WlSurface,
    utils::{IsAlive, Logical, Physical, Point, Rectangle, Scale},
    wayland::compositor::{SurfaceAttributes, with_states},
};

use crate::FoxycatWm;

impl FoxycatWm {
    /// Applies a `wl_surface.offset` buffer delta committed on the drag icon
    /// surface to its pointer-relative offset.
    pub(crate) fn on_dnd_icon_commit(&mut self, surface: &WlSurface) {
        if self
            .dnd_icon
            .as_ref()
            .is_none_or(|icon| icon.surface != *surface)
        {
            return;
        }
        let delta = with_states(surface, |states| {
            states
                .cached_state
                .get::<SurfaceAttributes>()
                .current()
                .buffer_delta
                .take()
        });
        if let Some(delta) = delta
            && let Some(icon) = self.dnd_icon.as_mut()
        {
            tracing::trace!(?delta, "applying drag icon surface offset");
            icon.apply_buffer_delta(delta);
        }
    }
}

/// Drag icon surface and its offset from the pointer hotspot in logical
/// compositor coordinates (initially top-left at the hotspot; adjusted by
/// `wl_surface.offset` buffer deltas).
#[derive(Debug, Clone)]
pub(crate) struct DndIcon {
    pub surface: WlSurface,
    pub offset: Point<i32, Logical>,
}

impl DndIcon {
    pub(crate) fn new(surface: WlSurface) -> Self {
        Self {
            surface,
            offset: Point::from((0, 0)),
        }
    }

    pub(crate) fn apply_buffer_delta(&mut self, delta: Point<i32, Logical>) {
        self.offset = next_icon_offset(self.offset, delta);
    }
}

/// Accumulates a `wl_surface.offset` buffer delta into the drag icon offset.
fn next_icon_offset(
    current: Point<i32, Logical>,
    delta: Point<i32, Logical>,
) -> Point<i32, Logical> {
    current + delta
}

/// Computes the physical output-local position for a drag icon whose top-left
/// starts at the pointer hotspot plus `offset`. Returns `None` when the
/// pointer is not over the output.
pub(crate) fn dnd_icon_position(
    pointer: Point<f64, Logical>,
    output_geo: Rectangle<i32, Logical>,
    offset: Point<i32, Logical>,
    scale: Scale<f64>,
) -> Option<Point<i32, Physical>> {
    if !output_geo.to_f64().contains(pointer) {
        return None;
    }
    let local = (pointer - output_geo.loc.to_f64()) + offset.to_f64();
    let physical = local.to_physical(scale);
    Some(Point::from((
        physical.x.round() as i32,
        physical.y.round() as i32,
    )))
}

/// Builds render elements for the active drag icon on `output`.
pub(crate) fn dnd_icon_render_elements<R>(
    wm: &FoxycatWm,
    renderer: &mut R,
    output: &Output,
) -> Vec<WaylandSurfaceRenderElement<R>>
where
    R: Renderer + ImportAll,
    R::TextureId: Clone + 'static,
{
    if wm.session_locked() {
        return Vec::new();
    }
    let Some(icon) = wm.dnd_icon.as_ref().filter(|icon| icon.surface.alive()) else {
        return Vec::new();
    };
    let Some(pointer) = wm.seat.get_pointer() else {
        return Vec::new();
    };
    let Some(output_geo) = wm.space.output_geometry(output) else {
        return Vec::new();
    };
    let scale = Scale::from(output.current_scale().fractional_scale());
    let Some(location) =
        dnd_icon_position(pointer.current_location(), output_geo, icon.offset, scale)
    else {
        return Vec::new();
    };
    render_elements_from_surface_tree(renderer, &icon.surface, location, scale, 1.0, Kind::Cursor)
}

/// Sends frame callbacks to the drag icon surface when it is shown on
/// `output`.
pub(crate) fn send_dnd_icon_frame_callbacks(
    wm: &FoxycatWm,
    output: &Output,
    time: Duration,
    throttle: Option<Duration>,
) {
    if wm.session_locked() {
        return;
    }
    let Some(icon) = wm.dnd_icon.as_ref().filter(|icon| icon.surface.alive()) else {
        return;
    };
    let Some(pointer) = wm.seat.get_pointer() else {
        return;
    };
    let Some(output_geo) = wm.space.output_geometry(output) else {
        return;
    };
    if !output_geo.to_f64().contains(pointer.current_location()) {
        return;
    }
    send_frames_surface_tree(&icon.surface, output, time, throttle, |_, _| {
        Some(output.clone())
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    /// REQ: FR-WM-009, FR-FILES-020 — the drag icon starts at the pointer
    /// hotspot, follows `wl_surface.offset` deltas, honors output scale, and
    /// is excluded when the pointer is outside the output.
    #[test]
    fn dnd_icon_position_applies_offset_and_scale() {
        let output = Rectangle::new((100, 50).into(), (1280, 700).into());
        let pointer = Point::from((300.0, 200.0));
        let offset = Point::from((20, -10));
        assert_eq!(
            dnd_icon_position(pointer, output, offset, Scale::from(2.0)),
            Some(Point::from((440, 280)))
        );
        assert_eq!(
            dnd_icon_position(pointer, output, Point::from((0, 0)), Scale::from(1.0)),
            Some(Point::from((200, 150)))
        );
        assert_eq!(
            dnd_icon_position(
                Point::from((50.0, 200.0)),
                output,
                Point::from((0, 0)),
                Scale::from(1.0)
            ),
            None
        );
        assert_eq!(
            next_icon_offset(Point::from((10, -6)), Point::from((-4, 12))),
            Point::from((6, 6))
        );
    }
}
