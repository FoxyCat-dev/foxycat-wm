//! Input focus targets (`SeatHandler::KeyboardFocus` / `PointerFocus`).
//!
//! Wayland surfaces and XWayland X11 surfaces need different input handling:
//! X11 surfaces must update the X11 input focus and forward key events through
//! the associated XWayland `wl_surface`, while Wayland surfaces are focused
//! directly. A single enum keeps the seat and pointer code independent of the
//! window type (FR-WM-013/015).

use smithay::{
    input::{
        Seat,
        keyboard::{KeyboardTarget, KeysymHandle, ModifiersState},
        pointer::{
            AxisFrame, ButtonEvent, GestureHoldBeginEvent, GestureHoldEndEvent,
            GesturePinchBeginEvent, GesturePinchEndEvent, GesturePinchUpdateEvent,
            GestureSwipeBeginEvent, GestureSwipeEndEvent, GestureSwipeUpdateEvent, MotionEvent,
            PointerTarget, RelativeMotionEvent,
        },
    },
    reexports::wayland_server::protocol::wl_surface::WlSurface,
    utils::{IsAlive, Serial},
    wayland::seat::WaylandFocus,
    xwayland::X11Surface,
};

use crate::FoxycatWm;

/// Keyboard/pointer focus target used by the compositor seat.
#[derive(Debug, Clone, PartialEq)]
pub enum FocusTarget {
    WlSurface(WlSurface),
    X11Surface(X11Surface),
}

impl FocusTarget {
    /// Associated Wayland surface, used for data-device/primary selection
    /// focus and cursor/frame callbacks.
    pub fn wl_surface(&self) -> Option<WlSurface> {
        match self {
            Self::WlSurface(surface) => Some(surface.clone()),
            Self::X11Surface(surface) => surface.wl_surface(),
        }
    }

    /// Returns true when this target corresponds to `surface` (the Wayland
    /// surface or the Wayland surface associated with an X11 window).
    pub fn matches_surface(&self, surface: &WlSurface) -> bool {
        match self {
            Self::WlSurface(existing) => existing == surface,
            Self::X11Surface(x11) => x11.wl_surface().as_ref() == Some(surface),
        }
    }
}

impl IsAlive for FocusTarget {
    fn alive(&self) -> bool {
        match self {
            Self::WlSurface(surface) => surface.alive(),
            Self::X11Surface(surface) => surface.alive(),
        }
    }
}

impl WaylandFocus for FocusTarget {
    fn wl_surface(&self) -> Option<std::borrow::Cow<'_, WlSurface>> {
        FocusTarget::wl_surface(self).map(std::borrow::Cow::Owned)
    }
}

impl KeyboardTarget<FoxycatWm> for FocusTarget {
    fn enter(
        &self,
        seat: &Seat<FoxycatWm>,
        data: &mut FoxycatWm,
        keys: Vec<KeysymHandle<'_>>,
        serial: Serial,
    ) {
        match self {
            Self::WlSurface(surface) => KeyboardTarget::enter(surface, seat, data, keys, serial),
            Self::X11Surface(surface) => KeyboardTarget::enter(surface, seat, data, keys, serial),
        }
    }

    fn leave(&self, seat: &Seat<FoxycatWm>, data: &mut FoxycatWm, serial: Serial) {
        match self {
            Self::WlSurface(surface) => KeyboardTarget::leave(surface, seat, data, serial),
            Self::X11Surface(surface) => KeyboardTarget::leave(surface, seat, data, serial),
        }
    }

    fn key(
        &self,
        seat: &Seat<FoxycatWm>,
        data: &mut FoxycatWm,
        key: KeysymHandle<'_>,
        state: smithay::backend::input::KeyState,
        serial: Serial,
        time: u32,
    ) {
        match self {
            Self::WlSurface(surface) => {
                KeyboardTarget::key(surface, seat, data, key, state, serial, time)
            }
            Self::X11Surface(surface) => {
                KeyboardTarget::key(surface, seat, data, key, state, serial, time)
            }
        }
    }

    fn modifiers(
        &self,
        seat: &Seat<FoxycatWm>,
        data: &mut FoxycatWm,
        modifiers: ModifiersState,
        serial: Serial,
    ) {
        match self {
            Self::WlSurface(surface) => {
                KeyboardTarget::modifiers(surface, seat, data, modifiers, serial)
            }
            Self::X11Surface(surface) => {
                KeyboardTarget::modifiers(surface, seat, data, modifiers, serial)
            }
        }
    }
}

impl PointerTarget<FoxycatWm> for FocusTarget {
    fn enter(&self, seat: &Seat<FoxycatWm>, data: &mut FoxycatWm, event: &MotionEvent) {
        match self {
            Self::WlSurface(surface) => PointerTarget::enter(surface, seat, data, event),
            Self::X11Surface(surface) => PointerTarget::enter(surface, seat, data, event),
        }
    }

    fn motion(&self, seat: &Seat<FoxycatWm>, data: &mut FoxycatWm, event: &MotionEvent) {
        match self {
            Self::WlSurface(surface) => PointerTarget::motion(surface, seat, data, event),
            Self::X11Surface(surface) => PointerTarget::motion(surface, seat, data, event),
        }
    }

    fn relative_motion(
        &self,
        seat: &Seat<FoxycatWm>,
        data: &mut FoxycatWm,
        event: &RelativeMotionEvent,
    ) {
        match self {
            Self::WlSurface(surface) => PointerTarget::relative_motion(surface, seat, data, event),
            Self::X11Surface(surface) => PointerTarget::relative_motion(surface, seat, data, event),
        }
    }

    fn button(&self, seat: &Seat<FoxycatWm>, data: &mut FoxycatWm, event: &ButtonEvent) {
        match self {
            Self::WlSurface(surface) => PointerTarget::button(surface, seat, data, event),
            Self::X11Surface(surface) => PointerTarget::button(surface, seat, data, event),
        }
    }

    fn axis(&self, seat: &Seat<FoxycatWm>, data: &mut FoxycatWm, frame: AxisFrame) {
        match self {
            Self::WlSurface(surface) => PointerTarget::axis(surface, seat, data, frame),
            Self::X11Surface(surface) => PointerTarget::axis(surface, seat, data, frame),
        }
    }

    fn frame(&self, seat: &Seat<FoxycatWm>, data: &mut FoxycatWm) {
        match self {
            Self::WlSurface(surface) => PointerTarget::frame(surface, seat, data),
            Self::X11Surface(surface) => PointerTarget::frame(surface, seat, data),
        }
    }

    fn leave(&self, seat: &Seat<FoxycatWm>, data: &mut FoxycatWm, serial: Serial, time: u32) {
        match self {
            Self::WlSurface(surface) => PointerTarget::leave(surface, seat, data, serial, time),
            Self::X11Surface(surface) => PointerTarget::leave(surface, seat, data, serial, time),
        }
    }

    fn gesture_swipe_begin(
        &self,
        seat: &Seat<FoxycatWm>,
        data: &mut FoxycatWm,
        event: &GestureSwipeBeginEvent,
    ) {
        match self {
            Self::WlSurface(surface) => {
                PointerTarget::gesture_swipe_begin(surface, seat, data, event)
            }
            Self::X11Surface(surface) => {
                PointerTarget::gesture_swipe_begin(surface, seat, data, event)
            }
        }
    }

    fn gesture_swipe_update(
        &self,
        seat: &Seat<FoxycatWm>,
        data: &mut FoxycatWm,
        event: &GestureSwipeUpdateEvent,
    ) {
        match self {
            Self::WlSurface(surface) => {
                PointerTarget::gesture_swipe_update(surface, seat, data, event)
            }
            Self::X11Surface(surface) => {
                PointerTarget::gesture_swipe_update(surface, seat, data, event)
            }
        }
    }

    fn gesture_swipe_end(
        &self,
        seat: &Seat<FoxycatWm>,
        data: &mut FoxycatWm,
        event: &GestureSwipeEndEvent,
    ) {
        match self {
            Self::WlSurface(surface) => {
                PointerTarget::gesture_swipe_end(surface, seat, data, event)
            }
            Self::X11Surface(surface) => {
                PointerTarget::gesture_swipe_end(surface, seat, data, event)
            }
        }
    }

    fn gesture_pinch_begin(
        &self,
        seat: &Seat<FoxycatWm>,
        data: &mut FoxycatWm,
        event: &GesturePinchBeginEvent,
    ) {
        match self {
            Self::WlSurface(surface) => {
                PointerTarget::gesture_pinch_begin(surface, seat, data, event)
            }
            Self::X11Surface(surface) => {
                PointerTarget::gesture_pinch_begin(surface, seat, data, event)
            }
        }
    }

    fn gesture_pinch_update(
        &self,
        seat: &Seat<FoxycatWm>,
        data: &mut FoxycatWm,
        event: &GesturePinchUpdateEvent,
    ) {
        match self {
            Self::WlSurface(surface) => {
                PointerTarget::gesture_pinch_update(surface, seat, data, event)
            }
            Self::X11Surface(surface) => {
                PointerTarget::gesture_pinch_update(surface, seat, data, event)
            }
        }
    }

    fn gesture_pinch_end(
        &self,
        seat: &Seat<FoxycatWm>,
        data: &mut FoxycatWm,
        event: &GesturePinchEndEvent,
    ) {
        match self {
            Self::WlSurface(surface) => {
                PointerTarget::gesture_pinch_end(surface, seat, data, event)
            }
            Self::X11Surface(surface) => {
                PointerTarget::gesture_pinch_end(surface, seat, data, event)
            }
        }
    }

    fn gesture_hold_begin(
        &self,
        seat: &Seat<FoxycatWm>,
        data: &mut FoxycatWm,
        event: &GestureHoldBeginEvent,
    ) {
        match self {
            Self::WlSurface(surface) => {
                PointerTarget::gesture_hold_begin(surface, seat, data, event)
            }
            Self::X11Surface(surface) => {
                PointerTarget::gesture_hold_begin(surface, seat, data, event)
            }
        }
    }

    fn gesture_hold_end(
        &self,
        seat: &Seat<FoxycatWm>,
        data: &mut FoxycatWm,
        event: &GestureHoldEndEvent,
    ) {
        match self {
            Self::WlSurface(surface) => PointerTarget::gesture_hold_end(surface, seat, data, event),
            Self::X11Surface(surface) => {
                PointerTarget::gesture_hold_end(surface, seat, data, event)
            }
        }
    }
}
