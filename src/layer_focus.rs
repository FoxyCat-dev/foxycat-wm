//! Layer-shell pointer hit testing and keyboard focus priority (`SPEC-WM-001`
//! FR-WM-012).
//!
//! Layer-shell surfaces with `keyboard_interactivity = exclusive` on the
//! overlay/top layers always receive keyboard focus (the top-most such layer
//! wins). Surfaces with `on_demand` use click-to-focus normal focus semantics,
//! while `none` surfaces never receive keyboard focus. Pointer hit testing
//! honors layer priority: overlay/top above windows, bottom/background below
//! windows, with input regions respected.

use smithay::{
    backend::renderer::utils::RendererSurfaceStateUserData,
    desktop::{LayerSurface, WindowSurfaceType, layer_map_for_output},
    output::Output,
    reexports::wayland_server::protocol::wl_surface::WlSurface,
    utils::{IsAlive, Logical, Point, Serial},
    wayland::{
        compositor::with_states,
        shell::wlr_layer::{KeyboardInteractivity, Layer as WlrLayer},
    },
};

use crate::{FoxycatWm, focus::FocusTarget};

/// Whether a keyboard interactivity mode may receive keyboard focus at all.
fn keyboard_interactivity_can_focus(mode: KeyboardInteractivity) -> bool {
    matches!(
        mode,
        KeyboardInteractivity::OnDemand | KeyboardInteractivity::Exclusive
    )
}

/// Only exclusive surfaces on overlay/top layers force keyboard focus.
fn layer_forces_keyboard_focus(layer: WlrLayer, mode: KeyboardInteractivity) -> bool {
    matches!(layer, WlrLayer::Overlay | WlrLayer::Top) && mode == KeyboardInteractivity::Exclusive
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LayerPressAction {
    Ignore,
    Focus,
}

/// Focus action for a pointer press on a layer surface. Non-interactive or
/// unmapped surfaces never focus; forced exclusive focus is never stolen; an
/// already on-demand-focused surface needs no change.
fn layer_press_action(
    mode: KeyboardInteractivity,
    mapped: bool,
    forced_focus_active: bool,
    already_on_demand_focused: bool,
) -> LayerPressAction {
    if !mapped
        || !keyboard_interactivity_can_focus(mode)
        || forced_focus_active
        || already_on_demand_focused
    {
        LayerPressAction::Ignore
    } else {
        LayerPressAction::Focus
    }
}

/// Active layer-shell keyboard focus captured from the protocol state.
#[derive(Debug, Clone)]
pub(crate) struct LayerKeyboardFocus {
    /// Root layer surface receiving keyboard focus.
    pub surface: WlSurface,
    /// True when forced by an exclusive top/overlay layer, false when focused
    /// on demand (click-to-focus).
    pub forced: bool,
    /// Previously focused toplevel restored when this layer focus is released.
    pub restore_toplevel: Option<u64>,
}

/// Topmost layer surface (or its popup/subsurface) found under a point.
#[derive(Debug, Clone)]
pub(crate) struct LayerPointerTarget {
    pub layer: LayerSurface,
    pub surface: WlSurface,
    /// Absolute space-coordinate origin of `surface`.
    pub origin: Point<f64, Logical>,
}

impl FoxycatWm {
    /// Output ordering for layer hit testing: the output under the pointer
    /// first, then remaining outputs deterministically.
    fn outputs_for_layer_hit_test(&self) -> Vec<Output> {
        let mut outputs = Vec::new();
        if let Some(output) = self.output_under_pointer() {
            outputs.push(output);
        }
        for output in self.space.outputs() {
            if !outputs.contains(output) {
                outputs.push(output.clone());
            }
        }
        outputs
    }

    /// Finds the topmost layer surface with a matching input region at `pos`,
    /// searching the given layer priority order.
    pub(crate) fn layer_target_at(
        &self,
        pos: Point<f64, Logical>,
        layers: &[WlrLayer],
    ) -> Option<LayerPointerTarget> {
        for output in self.outputs_for_layer_hit_test() {
            let Some(output_geo) = self.space.output_geometry(&output) else {
                continue;
            };
            if !output_geo.to_f64().contains(pos) {
                continue;
            }
            let output_origin = output_geo.loc.to_f64();
            let local_pos = pos - output_origin;
            let map = layer_map_for_output(&output);
            for &layer_kind in layers {
                for layer in map.layers_on(layer_kind).rev() {
                    let Some(geometry) = map.layer_geometry(layer) else {
                        continue;
                    };
                    // `layer_geometry` includes the surface tree bounding box
                    // origin; `surface_under` expects coordinates relative to
                    // the layer surface's own (0, 0).
                    let bbox = layer.bbox();
                    let layer_origin = geometry.loc - bbox.loc;
                    let local_layer_pos = local_pos - layer_origin.to_f64();
                    if let Some((surface, offset)) =
                        layer.surface_under(local_layer_pos, WindowSurfaceType::ALL)
                    {
                        let origin = output_origin + (layer_origin + offset).to_f64();
                        return Some(LayerPointerTarget {
                            layer: layer.clone(),
                            surface,
                            origin,
                        });
                    }
                }
            }
        }
        None
    }

    pub(crate) fn top_layer_target_at(
        &self,
        pos: Point<f64, Logical>,
    ) -> Option<LayerPointerTarget> {
        self.layer_target_at(pos, &[WlrLayer::Overlay, WlrLayer::Top])
    }

    pub(crate) fn bottom_layer_target_at(
        &self,
        pos: Point<f64, Logical>,
    ) -> Option<LayerPointerTarget> {
        self.layer_target_at(pos, &[WlrLayer::Bottom, WlrLayer::Background])
    }

    /// A layer surface is mapped when its current commit has a buffer (the
    /// protocol unmaps a layer surface by attaching a null buffer).
    pub(crate) fn layer_surface_is_mapped(layer: &LayerSurface) -> bool {
        let surface = layer.wl_surface();
        if !surface.alive() {
            return false;
        }
        with_states(surface, |states| {
            states
                .data_map
                .get::<RendererSurfaceStateUserData>()
                .and_then(|data| data.lock().ok().map(|state| state.buffer().is_some()))
                .unwrap_or(false)
        })
    }

    fn layer_can_receive_keyboard_focus(layer: &LayerSurface) -> bool {
        Self::layer_surface_is_mapped(layer)
            && keyboard_interactivity_can_focus(layer.cached_state().keyboard_interactivity)
    }

    fn layer_for_wl_surface(&self, surface: &WlSurface) -> Option<LayerSurface> {
        self.space.outputs().find_map(|output| {
            let map = layer_map_for_output(output);
            map.layer_for_surface(surface, WindowSurfaceType::TOPLEVEL)
                .cloned()
        })
    }

    /// Top-most exclusive layer surface on the overlay/top layers. Per the
    /// protocol it always holds keyboard focus while mapped.
    pub(crate) fn forced_layer_keyboard_focus(&self) -> Option<LayerSurface> {
        if self.session_locked() {
            return None;
        }
        for layer_kind in [WlrLayer::Overlay, WlrLayer::Top] {
            for output in self.outputs_for_layer_hit_test() {
                let map = layer_map_for_output(&output);
                for layer in map.layers_on(layer_kind).rev() {
                    if !layer_forces_keyboard_focus(
                        layer_kind,
                        layer.cached_state().keyboard_interactivity,
                    ) {
                        continue;
                    }
                    if Self::layer_surface_is_mapped(layer) {
                        return Some(layer.clone());
                    }
                }
            }
        }
        None
    }

    fn focus_keyboard_target(&mut self, target: Option<FocusTarget>, serial: Serial) {
        let Some(keyboard) = self.seat.get_keyboard() else {
            return;
        };
        if keyboard.current_focus().as_ref() == target.as_ref() {
            return;
        }
        keyboard.set_focus(self, target, serial);
    }

    fn acquire_layer_keyboard_focus(&mut self, surface: WlSurface, forced: bool, serial: Serial) {
        let restore = self.focused_toplevel.or_else(|| {
            self.layer_keyboard_focus
                .as_ref()
                .and_then(|focus| focus.restore_toplevel)
        });
        // Clear normal window focus state (activation, MRU/IPC focus) while
        // the layer owns the keyboard.
        self.layer_keyboard_focus = None;
        let _ = self.apply_toplevel_focus_state(None);
        self.layer_keyboard_focus = Some(LayerKeyboardFocus {
            surface: surface.clone(),
            forced,
            restore_toplevel: restore,
        });
        self.focus_keyboard_target(Some(FocusTarget::WlSurface(surface)), serial);
    }

    fn release_layer_keyboard_focus(&mut self, restore: Option<u64>, serial: Serial) {
        self.layer_keyboard_focus = None;
        let restore_id = restore.and_then(|id| {
            self.toplevels
                .iter()
                .find(|entry| entry.id == id && entry.workspace_id == self.workspaces.active_id())
                .map(|entry| entry.id)
        });
        self.set_focus_by_id(restore_id, serial);
    }

    /// Re-evaluates layer-shell keyboard focus after layer commits, mapping
    /// changes, or destruction. Exclusive overlay/top surfaces take priority;
    /// on-demand focus persists until explicitly unfocused or invalidated.
    pub(crate) fn sync_layer_keyboard_focus(&mut self, serial: Serial) {
        if self.session_locked() {
            return;
        }
        let forced_surface = self
            .forced_layer_keyboard_focus()
            .map(|layer| layer.wl_surface().clone());
        if let Some(forced_surface) = forced_surface {
            if self
                .layer_keyboard_focus
                .as_ref()
                .is_some_and(|focus| focus.forced && focus.surface == forced_surface)
            {
                self.focus_keyboard_target(Some(FocusTarget::WlSurface(forced_surface)), serial);
                return;
            }
            self.acquire_layer_keyboard_focus(forced_surface, true, serial);
            return;
        }
        let Some(focus) = self.layer_keyboard_focus.clone() else {
            return;
        };
        let still_valid = self
            .layer_for_wl_surface(&focus.surface)
            .is_some_and(|layer| Self::layer_can_receive_keyboard_focus(&layer));
        if focus.forced || !still_valid {
            self.release_layer_keyboard_focus(focus.restore_toplevel, serial);
        } else {
            self.focus_keyboard_target(Some(FocusTarget::WlSurface(focus.surface)), serial);
        }
    }

    /// Handles a pointer button press on a layer-shell surface (FR-WM-012).
    /// Non-interactive surfaces never steal keyboard focus; on-demand surfaces
    /// receive click-to-focus; exclusive surfaces on the lower layers use
    /// normal focus semantics.
    pub(crate) fn handle_layer_pointer_press(
        &mut self,
        target: &LayerPointerTarget,
        serial: Serial,
    ) {
        if self.session_locked() {
            return;
        }
        let mode = target.layer.cached_state().keyboard_interactivity;
        let mapped = Self::layer_surface_is_mapped(&target.layer);
        let forced_focus_active = self.forced_layer_keyboard_focus().is_some();
        let surface = target.layer.wl_surface().clone();
        let already_on_demand_focused = self
            .layer_keyboard_focus
            .as_ref()
            .is_some_and(|focus| focus.surface == surface && !focus.forced);
        if layer_press_action(mode, mapped, forced_focus_active, already_on_demand_focused)
            == LayerPressAction::Ignore
        {
            return;
        }
        self.acquire_layer_keyboard_focus(surface, false, serial);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// REQ: FR-WM-012 — protocol rules: `none` never receives keyboard focus,
    /// `on_demand` and `exclusive` can, and only exclusive overlay/top layers
    /// force focus.
    #[test]
    fn keyboard_interactivity_focus_rules() {
        assert!(!keyboard_interactivity_can_focus(
            KeyboardInteractivity::None
        ));
        assert!(keyboard_interactivity_can_focus(
            KeyboardInteractivity::OnDemand
        ));
        assert!(keyboard_interactivity_can_focus(
            KeyboardInteractivity::Exclusive
        ));

        assert!(layer_forces_keyboard_focus(
            WlrLayer::Overlay,
            KeyboardInteractivity::Exclusive
        ));
        assert!(layer_forces_keyboard_focus(
            WlrLayer::Top,
            KeyboardInteractivity::Exclusive
        ));
        assert!(!layer_forces_keyboard_focus(
            WlrLayer::Top,
            KeyboardInteractivity::OnDemand
        ));
        assert!(!layer_forces_keyboard_focus(
            WlrLayer::Overlay,
            KeyboardInteractivity::None
        ));
        assert!(!layer_forces_keyboard_focus(
            WlrLayer::Bottom,
            KeyboardInteractivity::Exclusive
        ));
        assert!(!layer_forces_keyboard_focus(
            WlrLayer::Background,
            KeyboardInteractivity::Exclusive
        ));

        // Click-to-focus semantics for on-demand/exclusive lower layers.
        assert_eq!(
            layer_press_action(KeyboardInteractivity::None, true, false, false),
            LayerPressAction::Ignore
        );
        assert_eq!(
            layer_press_action(KeyboardInteractivity::OnDemand, false, false, false),
            LayerPressAction::Ignore
        );
        assert_eq!(
            layer_press_action(KeyboardInteractivity::OnDemand, true, true, false),
            LayerPressAction::Ignore
        );
        assert_eq!(
            layer_press_action(KeyboardInteractivity::OnDemand, true, false, true),
            LayerPressAction::Ignore
        );
        assert_eq!(
            layer_press_action(KeyboardInteractivity::OnDemand, true, false, false),
            LayerPressAction::Focus
        );
        assert_eq!(
            layer_press_action(KeyboardInteractivity::Exclusive, true, false, false),
            LayerPressAction::Focus
        );
    }
}
