mod compositor;
mod layer_shell;
mod xdg_shell;

use smithay::{
    input::{
        Seat, SeatHandler, SeatState,
        pointer::{CursorImageStatus, PointerHandle},
    },
    reexports::wayland_server::{Resource, protocol::wl_surface::WlSurface},
    utils::{Logical, Point},
    wayland::{
        output::OutputHandler,
        pointer_constraints::PointerConstraintsHandler,
        selection::{
            SelectionHandler,
            data_device::{
                ClientDndGrabHandler, DataDeviceHandler, DataDeviceState, ServerDndGrabHandler,
                set_data_device_focus,
            },
        },
    },
};

use crate::FoxycatWm;

//
// Wl Seat
//

impl SeatHandler for FoxycatWm {
    type KeyboardFocus = WlSurface;
    type PointerFocus = WlSurface;
    type TouchFocus = WlSurface;

    fn seat_state(&mut self) -> &mut SeatState<FoxycatWm> {
        &mut self.seat_state
    }

    fn cursor_image(&mut self, _seat: &Seat<Self>, _image: CursorImageStatus) {}

    fn focus_changed(&mut self, seat: &Seat<Self>, focused: Option<&WlSurface>) {
        let dh = &self.display_handle;
        let client = focused.and_then(|surface| dh.get_client(surface.id()).ok());
        set_data_device_focus(dh, seat, client);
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
// Wl Data Device (clipboard; full DnD grab handling comes with the DnD milestone)
//

impl SelectionHandler for FoxycatWm {
    type SelectionUserData = ();
}

impl ClientDndGrabHandler for FoxycatWm {}
impl ServerDndGrabHandler for FoxycatWm {}

impl DataDeviceHandler for FoxycatWm {
    fn data_device_state(&self) -> &DataDeviceState {
        &self.data_device_state
    }
}

//
// Wl Output & Xdg Output
//

impl OutputHandler for FoxycatWm {}

//
// Protocol dispatch delegation (Smithay 0.7.1 per-protocol macros)
//

smithay::delegate_compositor!(FoxycatWm);
smithay::delegate_output!(FoxycatWm);
smithay::delegate_seat!(FoxycatWm);
smithay::delegate_data_device!(FoxycatWm);
smithay::delegate_shm!(FoxycatWm);
smithay::delegate_xdg_shell!(FoxycatWm);
smithay::delegate_xdg_decoration!(FoxycatWm);
smithay::delegate_layer_shell!(FoxycatWm);
smithay::delegate_pointer_constraints!(FoxycatWm);
smithay::delegate_viewporter!(FoxycatWm);
