mod compositor;
mod layer_shell;
mod xdg_shell;

use std::os::unix::io::OwnedFd;

use smithay::{
    desktop::{
        PopupKind, PopupManager, find_popup_root_surface, layer_map_for_output,
        utils::bbox_from_surface_tree,
    },
    input::{
        Seat, SeatHandler, SeatState,
        pointer::{CursorIcon, CursorImageStatus, PointerHandle},
    },
    reexports::wayland_server::{
        Resource,
        protocol::{wl_data_source::WlDataSource, wl_surface::WlSurface},
    },
    utils::{Logical, Point, Rectangle},
    wayland::{
        idle_inhibit::IdleInhibitHandler,
        input_method::{InputMethodHandler, PopupSurface as InputMethodPopupSurface},
        output::OutputHandler,
        pointer_constraints::PointerConstraintsHandler,
        selection::{
            SelectionHandler, SelectionSource, SelectionTarget,
            data_device::{
                ClientDndGrabHandler, DataDeviceHandler, DataDeviceState, ServerDndGrabHandler,
                set_data_device_focus,
            },
            primary_selection::{
                PrimarySelectionHandler, PrimarySelectionState, set_primary_focus,
            },
        },
        tablet_manager::TabletSeatHandler,
        xdg_activation::{
            XdgActivationHandler, XdgActivationState, XdgActivationToken, XdgActivationTokenData,
        },
        xwayland_keyboard_grab::XWaylandKeyboardGrabHandler,
        xwayland_shell::{XWaylandShellHandler, XWaylandShellState},
    },
    xwayland::{X11Surface, xwm::XwmId},
};

use crate::{FoxycatWm, focus::FocusTarget};

//
// Wl Seat
//

impl TabletSeatHandler for FoxycatWm {}

impl SeatHandler for FoxycatWm {
    type KeyboardFocus = FocusTarget;
    type PointerFocus = FocusTarget;
    type TouchFocus = WlSurface;

    fn seat_state(&mut self) -> &mut SeatState<FoxycatWm> {
        &mut self.seat_state
    }

    fn cursor_image(&mut self, _seat: &Seat<Self>, image: CursorImageStatus) {
        match image {
            CursorImageStatus::Hidden => {
                self.client_cursor_visible = false;
            }
            CursorImageStatus::Named(icon) => {
                self.client_cursor_visible = true;
                self.client_cursor_icon = icon;
            }
            CursorImageStatus::Surface(_) => {
                // Legacy wl_pointer.set_cursor surfaces are not decoded yet;
                // keep a visible default arrow instead of showing a stale
                // shape.
                self.client_cursor_visible = true;
                self.client_cursor_icon = CursorIcon::Default;
            }
        }
        tracing::debug!(?image, "pointer cursor image updated");
    }

    fn focus_changed(&mut self, seat: &Seat<Self>, focused: Option<&FocusTarget>) {
        let dh = &self.display_handle;
        let wl_surface = focused.and_then(FocusTarget::wl_surface);
        let client = wl_surface.and_then(|surface| dh.get_client(surface.id()).ok());
        set_data_device_focus(dh, seat, client.clone());
        set_primary_focus(dh, seat, client);
    }
}

//
// Pointer constraints (globals can be advertised; constraints are not yet enforced)
//

impl PointerConstraintsHandler for FoxycatWm {
    fn new_constraint(&mut self, _surface: &WlSurface, _pointer: &PointerHandle<Self>) {}

    fn cursor_position_hint(
        &mut self,
        _surface: &WlSurface,
        _pointer: &PointerHandle<Self>,
        _location: Point<f64, Logical>,
    ) {
    }
}

//
// Selections / clipboard (Wayland data_device + primary selection bridging
// with XWayland selections, FR-WM-013)
//

impl SelectionHandler for FoxycatWm {
    type SelectionUserData = ();

    fn new_selection(
        &mut self,
        ty: SelectionTarget,
        source: Option<SelectionSource>,
        _seat: Seat<Self>,
    ) {
        let Some(xwm) = self.xwm.as_mut() else {
            return;
        };
        if let Err(error) = xwm.new_selection(ty, source.map(|source| source.mime_types())) {
            tracing::warn!(
                ?error,
                ?ty,
                "failed to publish Wayland selection to XWayland"
            );
        }
    }

    fn send_selection(
        &mut self,
        ty: SelectionTarget,
        mime_type: String,
        fd: OwnedFd,
        _seat: Seat<Self>,
        _user_data: &(),
    ) {
        let handle = self.loop_handle.clone();
        let Some(xwm) = self.xwm.as_mut() else {
            return;
        };
        if let Err(error) = xwm.send_selection(ty, mime_type, fd, handle) {
            tracing::warn!(?error, ?ty, "failed to read Wayland selection for XWayland");
        }
    }
}

impl PrimarySelectionHandler for FoxycatWm {
    fn primary_selection_state(&self) -> &PrimarySelectionState {
        &self.primary_selection_state
    }
}

impl ClientDndGrabHandler for FoxycatWm {
    fn started(
        &mut self,
        _source: Option<WlDataSource>,
        icon: Option<WlSurface>,
        _seat: Seat<Self>,
    ) {
        self.dnd_icon = icon.map(crate::dnd::DndIcon::new);
        tracing::debug!(
            has_icon = self.dnd_icon.is_some(),
            "client drag-and-drop started"
        );
    }

    fn dropped(&mut self, _target: Option<WlSurface>, validated: bool, _seat: Seat<Self>) {
        self.dnd_icon = None;
        tracing::debug!(validated, "client drag-and-drop finished");
    }
}

impl ServerDndGrabHandler for FoxycatWm {}

impl DataDeviceHandler for FoxycatWm {
    fn data_device_state(&self) -> &DataDeviceState {
        &self.data_device_state
    }
}

//
// XDG activation (FR-WM-015)
//

impl XdgActivationHandler for FoxycatWm {
    fn activation_state(&mut self) -> &mut XdgActivationState {
        &mut self.xdg_activation_state
    }

    fn token_created(&mut self, _token: XdgActivationToken, data: XdgActivationTokenData) -> bool {
        if data.timestamp.elapsed().as_secs() >= 10 {
            return false;
        }
        if let Some((serial, seat)) = data.serial {
            let Some(keyboard) = self.seat.get_keyboard() else {
                return false;
            };
            Seat::from_resource(&seat) == Some(self.seat.clone())
                && keyboard
                    .last_enter()
                    .map(|last_enter| serial.is_no_older_than(&last_enter))
                    .unwrap_or(false)
        } else {
            true
        }
    }

    fn request_activation(
        &mut self,
        _token: XdgActivationToken,
        token_data: XdgActivationTokenData,
        surface: WlSurface,
    ) {
        if token_data.timestamp.elapsed().as_secs() < 10 {
            self.activate_surface(&surface);
        }
    }
}

//
// Idle inhibit (FR-WM-009)
//

impl IdleInhibitHandler for FoxycatWm {
    fn inhibit(&mut self, surface: WlSurface) {
        *self.idle_inhibitors.entry(surface.clone()).or_insert(0) += 1;
        let count = self.idle_inhibitors.get(&surface).copied().unwrap_or(0);
        tracing::debug!(?surface, count, "idle inhibitor added");
    }

    fn uninhibit(&mut self, surface: WlSurface) {
        if let Some(count) = self.idle_inhibitors.get_mut(&surface) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                self.idle_inhibitors.remove(&surface);
            }
        }
        tracing::debug!(?surface, "idle inhibitor removed");
    }
}

//
// XWayland shell / keyboard grab integration, and X11 selection bridging
//

impl XWaylandShellHandler for FoxycatWm {
    fn xwayland_shell_state(&mut self) -> &mut XWaylandShellState {
        &mut self.xwayland_shell_state
    }

    fn surface_associated(&mut self, _xwm: XwmId, _wl_surface: WlSurface, surface: X11Surface) {
        self.on_x11_surface_associated(&surface);
    }
}

impl XWaylandKeyboardGrabHandler for FoxycatWm {
    fn keyboard_focus_for_xsurface(&self, surface: &WlSurface) -> Option<Self::KeyboardFocus> {
        if let Some(entry) = self
            .toplevels
            .iter()
            .find(|entry| entry.window.target_wl_surface().as_ref() == Some(surface))
        {
            return entry.window.focus_target();
        }
        self.override_windows
            .values()
            .find(|window| window.target_wl_surface().as_ref() == Some(surface))
            .and_then(|window| window.focus_target())
    }
}

//
// Wl Output & Xdg Output
//

impl OutputHandler for FoxycatWm {}

//
// Text input and input methods (FR-WM-026)
//

fn place_input_popup(
    cursor: Rectangle<i32, Logical>,
    popup_width: i32,
    popup_height: i32,
    bounds_width: i32,
    bounds_height: i32,
) -> (Point<i32, Logical>, (i32, i32)) {
    const GAP: i32 = 4;
    let cursor_x = cursor.loc.x.max(0);
    let cursor_y = cursor.loc.y.max(0);
    let cursor_height = cursor.size.h.max(0);
    let popup_width = popup_width.max(1);
    let popup_height = popup_height.max(1);
    let x = if cursor_x + popup_width > bounds_width {
        (bounds_width - popup_width).max(0)
    } else {
        cursor_x
    };
    let below = cursor_y + cursor_height + GAP;
    let y = if below + popup_height <= bounds_height {
        below
    } else {
        (cursor_y - popup_height - GAP).max(0)
    };
    ((x, y).into(), (cursor_x - x, cursor_y - y))
}

impl FoxycatWm {
    /// Positions an input-method popup adjacent to the focused client's text
    /// input cursor rectangle without covering it, clamped to the focused
    /// surface/output bounds (FR-WM-026). The `text_input_rectangle` event
    /// sent to the input method is expressed relative to the popup surface so
    /// it can align its candidate UI around the cursor.
    pub(crate) fn reposition_input_method_popup(&mut self, surface: &InputMethodPopupSurface) {
        let Some(parent) = surface.get_parent().map(|parent| parent.surface.clone()) else {
            return;
        };
        let cursor = surface.text_input_rectangle();
        let popup_bbox = bbox_from_surface_tree(surface.wl_surface(), (0, 0));
        let popup_width = popup_bbox.size.w.max(1);
        let popup_height = popup_bbox.size.h.max(1);
        let (bounds_width, bounds_height) = if let Some(entry) = self
            .toplevels
            .iter()
            .find(|entry| entry.window.target_wl_surface().as_ref() == Some(&parent))
        {
            let size = entry.window.content_size();
            (size.w.max(1), size.h.max(1))
        } else if let Some(size) = self.space.outputs().find_map(|output| {
            let map = layer_map_for_output(output);
            map.layers()
                .find(|layer| layer.wl_surface() == &parent)
                .map(|layer| layer.bbox().size)
        }) {
            (size.w.max(1), size.h.max(1))
        } else if let Some(bounds) = self.output_bounds() {
            (bounds.size.w.max(1), bounds.size.h.max(1))
        } else {
            return;
        };

        let (location, relative) = place_input_popup(
            cursor,
            popup_width,
            popup_height,
            bounds_width,
            bounds_height,
        );
        surface.set_location(location);
        surface.surface_role.text_input_rectangle(
            relative.0,
            relative.1,
            cursor.size.w,
            cursor.size.h,
        );
        tracing::debug!(
            x = location.x,
            y = location.y,
            popup_width,
            popup_height,
            cursor = ?cursor,
            "positioned input method popup"
        );
    }
}

impl InputMethodHandler for FoxycatWm {
    fn new_popup(&mut self, surface: InputMethodPopupSurface) {
        self.reposition_input_method_popup(&surface);
        let popup = PopupKind::InputMethod(surface);
        tracing::debug!(
            surface = ?popup.wl_surface(),
            "input method popup created"
        );
        if let Err(error) = self.popups.track_popup(popup) {
            tracing::warn!(?error, "failed to track input method popup");
        }
    }

    fn dismiss_popup(&mut self, surface: InputMethodPopupSurface) {
        let popup = PopupKind::InputMethod(surface);
        match find_popup_root_surface(&popup) {
            Ok(root) => {
                if let Err(error) = PopupManager::dismiss_popup(&root, &popup) {
                    tracing::debug!(?error, "input method popup root is gone");
                }
            }
            Err(error) => {
                tracing::debug!(?error, "input method popup has no live parent");
            }
        }
    }

    fn popup_repositioned(&mut self, surface: InputMethodPopupSurface) {
        self.reposition_input_method_popup(&surface);
    }

    fn parent_geometry(&self, _parent: &WlSurface) -> Rectangle<i32, Logical> {
        // Popups are positioned relative to each focused surface's local
        // origin; smithay's window/layer rendering adds the surface offsets.
        Rectangle::default()
    }
}

//
// Protocol dispatch delegation (Smithay 0.7.1 per-protocol macros)
//

smithay::delegate_input_method_manager!(FoxycatWm);
smithay::delegate_text_input_manager!(FoxycatWm);
smithay::delegate_virtual_keyboard_manager!(FoxycatWm);

smithay::delegate_compositor!(FoxycatWm);
smithay::delegate_output!(FoxycatWm);
smithay::delegate_seat!(FoxycatWm);
smithay::delegate_data_device!(FoxycatWm);
smithay::delegate_primary_selection!(FoxycatWm);
smithay::delegate_shm!(FoxycatWm);
smithay::delegate_xdg_shell!(FoxycatWm);
smithay::delegate_xdg_decoration!(FoxycatWm);
smithay::delegate_xdg_activation!(FoxycatWm);
smithay::delegate_layer_shell!(FoxycatWm);
smithay::delegate_pointer_constraints!(FoxycatWm);
smithay::delegate_viewporter!(FoxycatWm);
smithay::delegate_single_pixel_buffer!(FoxycatWm);
smithay::delegate_idle_inhibit!(FoxycatWm);
smithay::delegate_relative_pointer!(FoxycatWm);
smithay::delegate_session_lock!(FoxycatWm);
smithay::delegate_xwayland_shell!(FoxycatWm);
smithay::delegate_xwayland_keyboard_grab!(FoxycatWm);
smithay::delegate_cursor_shape!(FoxycatWm);
smithay::delegate_dmabuf!(FoxycatWm);

#[cfg(test)]
mod input_popup_tests {
    use super::place_input_popup;
    use smithay::utils::{Point, Rectangle, Size};

    // REQ: FR-WM-026 — the IME popup is placed below the cursor when it fits,
    // above when near the bottom edge, clamped horizontally, and the event
    // rectangle is relative to the popup surface (negative y when below).
    #[test]
    fn input_popup_placement_avoids_cursor_rectangle() {
        let cursor = Rectangle::new(Point::from((300, 120)), Size::from((2, 20)));
        let (location, relative) = place_input_popup(cursor, 180, 80, 1000, 800);
        assert_eq!(location, Point::from((300, 144)));
        assert_eq!(relative, (0, -24));

        // Near the bottom: flip above the cursor.
        let cursor = Rectangle::new(Point::from((900, 720)), Size::from((2, 20)));
        let (location, relative) = place_input_popup(cursor, 180, 80, 1000, 800);
        assert_eq!(location, Point::from((820, 636)));
        assert_eq!(relative, (80, 84));

        // Near the right edge: clamp to bounds width.
        let cursor = Rectangle::new(Point::from((200, 100)), Size::from((2, 20)));
        let (location, _) = place_input_popup(cursor, 900, 80, 1000, 800);
        assert_eq!(location.x, 100);
    }
}
