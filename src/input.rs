use smithay::{
    backend::input::{
        AbsolutePositionEvent, Axis, AxisSource, ButtonState, Event, InputBackend, InputEvent,
        KeyState, KeyboardKeyEvent, PointerAxisEvent, PointerButtonEvent, PointerMotionEvent,
    },
    input::{
        keyboard::{FilterResult, xkb},
        pointer::{AxisFrame, ButtonEvent, MotionEvent, RelativeMotionEvent},
    },
    utils::SERIAL_COUNTER,
};

use crate::config::Modifiers;
use crate::state::FoxycatWm;

impl FoxycatWm {
    pub fn process_input_event<I: InputBackend>(&mut self, event: InputEvent<I>) {
        match event {
            InputEvent::Keyboard { event, .. } => {
                let serial = SERIAL_COUNTER.next_serial();
                let time = Event::time(&event) as u32;
                let keyboard = self.seat.get_keyboard().unwrap();
                let key_state = event.state();
                let pressed = key_state == KeyState::Pressed;

                let _ = keyboard.input::<bool, _>(
                    self,
                    event.key_code(),
                    key_state,
                    serial,
                    time,
                    |state, mods, key_handle| {
                        if !state.session_locked() {
                            let modifiers = Modifiers {
                                super_key: mods.logo,
                                ctrl: mods.ctrl,
                                alt: mods.alt,
                                shift: mods.shift,
                            };
                            let key_names: Vec<String> = key_handle
                                .raw_syms()
                                .iter()
                                .map(|sym| xkb::keysym_get_name(*sym))
                                .collect();
                            let handled = state.handle_keyboard_key(modifiers, &key_names, pressed);
                            if pressed && handled {
                                return FilterResult::Intercept(true);
                            }
                        }
                        FilterResult::Forward
                    },
                );
            }
            InputEvent::PointerMotion { event, .. } => {
                let pointer = self.seat.get_pointer().unwrap();
                let current = pointer.current_location();
                let mut pos = current + event.delta();
                if let Some(bounds) = self.output_bounds() {
                    let min_x = f64::from(bounds.loc.x);
                    let min_y = f64::from(bounds.loc.y);
                    let max_x = f64::from(bounds.loc.x + bounds.size.w - 1);
                    let max_y = f64::from(bounds.loc.y + bounds.size.h - 1);
                    pos.x = pos.x.clamp(min_x, max_x.max(min_x));
                    pos.y = pos.y.clamp(min_y, max_y.max(min_y));
                }
                let serial = SERIAL_COUNTER.next_serial();
                let under = self.surface_under(pos);
                let relative_focus = under.clone();
                let utime = event.time();
                pointer.motion(
                    self,
                    under,
                    &MotionEvent {
                        location: pos,
                        serial,
                        time: event.time() as u32,
                    },
                );
                pointer.relative_motion(
                    self,
                    relative_focus,
                    &RelativeMotionEvent {
                        delta: event.delta(),
                        delta_unaccel: event.delta_unaccel(),
                        utime,
                    },
                );
                pointer.frame(self);
                self.refresh_pointer_cursor();
                if !pointer.is_grabbed() && !self.session_locked() {
                    self.update_decoration_hover(pos);
                }
            }
            InputEvent::PointerMotionAbsolute { event, .. } => {
                let pointer = self.seat.get_pointer().unwrap();
                let current = pointer.current_location();
                let output = self.space.outputs().next().unwrap();

                let output_geo = self.space.output_geometry(output).unwrap();

                let pos = event.position_transformed(output_geo.size) + output_geo.loc.to_f64();
                let delta = pos - current;
                let utime = event.time();

                let serial = SERIAL_COUNTER.next_serial();

                let under = self.surface_under(pos);
                let relative_focus = under.clone();

                pointer.motion(
                    self,
                    under,
                    &MotionEvent {
                        location: pos,
                        serial,
                        time: event.time() as u32,
                    },
                );
                pointer.relative_motion(
                    self,
                    relative_focus,
                    &RelativeMotionEvent {
                        delta,
                        delta_unaccel: delta,
                        utime,
                    },
                );
                pointer.frame(self);
                self.refresh_pointer_cursor();
                if !pointer.is_grabbed() && !self.session_locked() {
                    self.update_decoration_hover(pos);
                }
            }
            InputEvent::PointerButton { event, .. } => {
                let pointer = self.seat.get_pointer().unwrap();
                let serial = SERIAL_COUNTER.next_serial();

                let button = event.button_code();
                let button_state = event.state();
                let time = event.time() as u32;
                let mut consumed = false;

                if ButtonState::Pressed == button_state && !pointer.is_grabbed() {
                    let position = pointer.current_location();
                    if self.session_locked() {
                        // Input goes only to lock surfaces; clicking a lock
                        // surface gives it keyboard focus.
                        self.focus_lock_surface_at(position);
                    } else {
                        // Ensure the button is delivered to the surface that is
                        // actually under the pointer if layers mapped/unmapped
                        // since the last motion event.
                        let pointer_target = self.surface_under(position);
                        if pointer.current_focus().as_ref()
                            != pointer_target.as_ref().map(|(target, _)| target)
                        {
                            self.refresh_pointer_focus();
                        }
                        if let Some(target) = self.top_layer_target_at(position) {
                            self.handle_layer_pointer_press(&target, serial);
                        } else if let Some((window, origin, hit)) =
                            self.decoration_target_at(position)
                        {
                            self.focus_window(&window, serial);
                            if hit != crate::decorations::FrameHit::Content {
                                consumed = self.handle_decoration_pointer_press(
                                    &window, origin, hit, &pointer, button, serial, time,
                                );
                            }
                        } else if let Some(target) = self.bottom_layer_target_at(position) {
                            self.handle_layer_pointer_press(&target, serial);
                        } else {
                            self.set_focus_by_id(None, serial);
                        }
                    }
                }

                if !consumed {
                    pointer.button(
                        self,
                        &ButtonEvent {
                            button,
                            state: button_state,
                            serial,
                            time,
                        },
                    );
                }
                pointer.frame(self);
                self.refresh_pointer_cursor();
            }
            InputEvent::PointerAxis { event, .. } => {
                let source = event.source();

                let horizontal_amount = event.amount(Axis::Horizontal).unwrap_or_else(|| {
                    event.amount_v120(Axis::Horizontal).unwrap_or(0.0) * 15.0 / 120.
                });
                let vertical_amount = event.amount(Axis::Vertical).unwrap_or_else(|| {
                    event.amount_v120(Axis::Vertical).unwrap_or(0.0) * 15.0 / 120.
                });
                let horizontal_amount_discrete = event.amount_v120(Axis::Horizontal);
                let vertical_amount_discrete = event.amount_v120(Axis::Vertical);

                let mut frame = AxisFrame::new(event.time() as u32).source(source);
                if horizontal_amount != 0.0 {
                    frame = frame.value(Axis::Horizontal, horizontal_amount);
                    if let Some(discrete) = horizontal_amount_discrete {
                        frame = frame.v120(Axis::Horizontal, discrete as i32);
                    }
                }
                if vertical_amount != 0.0 {
                    frame = frame.value(Axis::Vertical, vertical_amount);
                    if let Some(discrete) = vertical_amount_discrete {
                        frame = frame.v120(Axis::Vertical, discrete as i32);
                    }
                }

                if source == AxisSource::Finger {
                    if event.amount(Axis::Horizontal) == Some(0.0) {
                        frame = frame.stop(Axis::Horizontal);
                    }
                    if event.amount(Axis::Vertical) == Some(0.0) {
                        frame = frame.stop(Axis::Vertical);
                    }
                }

                let pointer = self.seat.get_pointer().unwrap();
                pointer.axis(self, frame);
                pointer.frame(self);
            }
            _ => {}
        }
    }
}
