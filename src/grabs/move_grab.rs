//! Move grab is the state of a composer during which the client window is being dragged around.
//!
//! eg. Usually whenever a user clicks on the app's titlebar and starts dragging, the compositors
//! enters a MoveSurfaceGrab state.

use crate::FoxycatWm;
use crate::focus::FocusTarget;
use crate::window::ManagedWindow;
use smithay::{
    input::pointer::{
        AxisFrame, ButtonEvent, GestureHoldBeginEvent, GestureHoldEndEvent, GesturePinchBeginEvent,
        GesturePinchEndEvent, GesturePinchUpdateEvent, GestureSwipeBeginEvent,
        GestureSwipeEndEvent, GestureSwipeUpdateEvent, GrabStartData as PointerGrabStartData,
        MotionEvent, PointerGrab, PointerInnerHandle, RelativeMotionEvent,
    },
    utils::{Logical, Point},
};

pub struct MoveSurfaceGrab {
    pub start_data: PointerGrabStartData<FoxycatWm>,
    pub window: ManagedWindow,
    pub initial_window_location: Point<i32, Logical>,
}

impl PointerGrab<FoxycatWm> for MoveSurfaceGrab {
    fn motion(
        &mut self,
        data: &mut FoxycatWm,
        handle: &mut PointerInnerHandle<'_, FoxycatWm>,
        _focus: Option<(FocusTarget, Point<f64, Logical>)>,
        event: &MotionEvent,
    ) {
        // While the grab is active, no client has pointer focus
        handle.motion(data, None, event);

        let delta = event.location - self.start_data.location;
        let desired = (self.initial_window_location.to_f64() + delta).to_i32_round();
        let new_location = data.clamp_window_location(&self.window, desired);
        data.space
            .map_element(self.window.clone(), new_location, true);
        data.update_toplevel_location(&self.window, new_location);
    }

    fn relative_motion(
        &mut self,
        data: &mut FoxycatWm,
        handle: &mut PointerInnerHandle<'_, FoxycatWm>,
        focus: Option<(FocusTarget, Point<f64, Logical>)>,
        event: &RelativeMotionEvent,
    ) {
        handle.relative_motion(data, focus, event);
    }

    fn button(
        &mut self,
        data: &mut FoxycatWm,
        handle: &mut PointerInnerHandle<'_, FoxycatWm>,
        event: &ButtonEvent,
    ) {
        handle.button(data, event);

        // The button is a button code as defined in the
        // Linux kernel's linux/input-event-codes.h header file, e.g. BTN_LEFT.
        const BTN_LEFT: u32 = 0x110;

        if !handle.current_pressed().contains(&BTN_LEFT) {
            // No more buttons are pressed, release the grab.
            handle.unset_grab(self, data, event.serial, event.time, true);
        }
    }

    fn axis(
        &mut self,
        data: &mut FoxycatWm,
        handle: &mut PointerInnerHandle<'_, FoxycatWm>,
        details: AxisFrame,
    ) {
        handle.axis(data, details)
    }

    fn frame(&mut self, data: &mut FoxycatWm, handle: &mut PointerInnerHandle<'_, FoxycatWm>) {
        handle.frame(data);
    }

    fn gesture_swipe_begin(
        &mut self,
        data: &mut FoxycatWm,
        handle: &mut PointerInnerHandle<'_, FoxycatWm>,
        event: &GestureSwipeBeginEvent,
    ) {
        handle.gesture_swipe_begin(data, event)
    }

    fn gesture_swipe_update(
        &mut self,
        data: &mut FoxycatWm,
        handle: &mut PointerInnerHandle<'_, FoxycatWm>,
        event: &GestureSwipeUpdateEvent,
    ) {
        handle.gesture_swipe_update(data, event)
    }

    fn gesture_swipe_end(
        &mut self,
        data: &mut FoxycatWm,
        handle: &mut PointerInnerHandle<'_, FoxycatWm>,
        event: &GestureSwipeEndEvent,
    ) {
        handle.gesture_swipe_end(data, event)
    }

    fn gesture_pinch_begin(
        &mut self,
        data: &mut FoxycatWm,
        handle: &mut PointerInnerHandle<'_, FoxycatWm>,
        event: &GesturePinchBeginEvent,
    ) {
        handle.gesture_pinch_begin(data, event)
    }

    fn gesture_pinch_update(
        &mut self,
        data: &mut FoxycatWm,
        handle: &mut PointerInnerHandle<'_, FoxycatWm>,
        event: &GesturePinchUpdateEvent,
    ) {
        handle.gesture_pinch_update(data, event)
    }

    fn gesture_pinch_end(
        &mut self,
        data: &mut FoxycatWm,
        handle: &mut PointerInnerHandle<'_, FoxycatWm>,
        event: &GesturePinchEndEvent,
    ) {
        handle.gesture_pinch_end(data, event)
    }

    fn gesture_hold_begin(
        &mut self,
        data: &mut FoxycatWm,
        handle: &mut PointerInnerHandle<'_, FoxycatWm>,
        event: &GestureHoldBeginEvent,
    ) {
        handle.gesture_hold_begin(data, event)
    }

    fn gesture_hold_end(
        &mut self,
        data: &mut FoxycatWm,
        handle: &mut PointerInnerHandle<'_, FoxycatWm>,
        event: &GestureHoldEndEvent,
    ) {
        handle.gesture_hold_end(data, event)
    }

    fn start_data(&self) -> &PointerGrabStartData<FoxycatWm> {
        &self.start_data
    }

    fn unset(&mut self, _data: &mut FoxycatWm) {}
}
