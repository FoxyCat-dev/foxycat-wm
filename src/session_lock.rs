//! Secure session locking (`ext_session_lock_v1`, `SPEC-WM-001` FR-WM-014).
//!
//! While a lock is active the compositor renders only the lock client's
//! per-output lock surfaces (falling back to an opaque black frame when an
//! output has no live lock surface), routes keyboard/pointer input only to
//! those surfaces, and never unlocks except on the lock client's
//! `unlock_and_destroy` request. If the lock client disconnects, the session
//! stays locked and falls back to solid black frames.

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use smithay::{
    backend::renderer::{
        ImportAll, Renderer, Texture,
        element::{
            Kind,
            surface::{WaylandSurfaceRenderElement, render_elements_from_surface_tree},
        },
    },
    desktop::utils::send_frames_surface_tree,
    input::pointer::MotionEvent,
    output::Output,
    reexports::{
        calloop::timer::{TimeoutAction, Timer},
        wayland_server::{
            Resource, backend::ClientId, protocol::wl_output::WlOutput,
            protocol::wl_surface::WlSurface,
        },
    },
    utils::{Logical, Physical, Point, SERIAL_COUNTER, Size},
    wayland::session_lock::{
        LockSurface, SessionLockHandler, SessionLockManagerState, SessionLocker,
    },
};

use crate::{FoxycatWm, focus::FocusTarget};

/// Returns true when every current output has presented a locked frame.
#[allow(clippy::mutable_key_type)]
fn lock_outputs_presented<'a>(
    outputs: impl IntoIterator<Item = &'a Output>,
    presented: &HashSet<Output>,
) -> bool {
    outputs.into_iter().all(|output| presented.contains(output))
}

/// Computes the logical lock-surface configure size for an output; zero or
/// negative output dimensions are clamped to one.
fn lock_surface_size(
    geometry: Option<smithay::utils::Rectangle<i32, Logical>>,
) -> Option<Size<u32, Logical>> {
    geometry
        .map(|geometry| Size::from((geometry.size.w.max(1) as u32, geometry.size.h.max(1) as u32)))
}

/// Runtime state of the active (pending or confirmed) session lock.
pub(crate) struct ActiveSessionLock {
    /// Present until the first locked frame was presented on every output;
    /// consuming it confirms the lock to the client.
    locker: Option<SessionLocker>,
    client_id: ClientId,
    presented_outputs: HashSet<Output>,
    surfaces: HashMap<Output, LockSurface>,
    restore_focus: Option<u64>,
}

impl FoxycatWm {
    /// Returns true while a session lock request is active (including the
    /// short locking transition before `locked` is confirmed).
    pub fn session_locked(&self) -> bool {
        self.active_session_lock.is_some()
    }

    /// Clears normal client focus (keyboard and pointer grabs/focus) so input
    /// can only reach lock surfaces while locked.
    fn clear_normal_focus_for_lock(&mut self) {
        if let Some(pointer) = self.seat.get_pointer()
            && pointer.is_grabbed()
        {
            pointer.unset_grab(self, SERIAL_COUNTER.next_serial(), 0);
        }
        let serial = SERIAL_COUNTER.next_serial();
        self.layer_keyboard_focus = None;
        self.dnd_icon = None;
        self.set_focus_by_id(None, serial);
    }

    /// Recomputes pointer focus at the current pointer position.
    pub(crate) fn refresh_pointer_focus(&mut self) {
        let Some(pointer) = self.seat.get_pointer() else {
            return;
        };
        let location = pointer.current_location();
        let under = self.surface_under(location);
        let serial = SERIAL_COUNTER.next_serial();
        pointer.motion(
            self,
            under,
            &MotionEvent {
                location,
                serial,
                time: 0,
            },
        );
        pointer.frame(self);
        self.refresh_pointer_cursor();
    }

    fn focus_lock_surface(&mut self, surface: &LockSurface) {
        if !surface.alive() {
            return;
        }
        let Some(keyboard) = self.seat.get_keyboard() else {
            return;
        };
        let target = FocusTarget::WlSurface(surface.wl_surface().clone());
        if keyboard.current_focus().as_ref() == Some(&target) {
            return;
        }
        let serial = SERIAL_COUNTER.next_serial();
        keyboard.set_focus(self, Some(target), serial);
        tracing::debug!("focused lock surface");
    }

    fn lock_keyboard_focus_alive(&self) -> bool {
        let Some(keyboard) = self.seat.get_keyboard() else {
            return false;
        };
        let Some(FocusTarget::WlSurface(surface)) = keyboard.current_focus() else {
            return false;
        };
        self.active_session_lock.as_ref().is_some_and(|lock| {
            lock.surfaces.values().any(|lock_surface| {
                self.live_lock_surface(lock_surface) && lock_surface.wl_surface() == &surface
            })
        })
    }

    fn live_lock_surface(&self, surface: &LockSurface) -> bool {
        surface.alive() && surface.wl_surface().client().is_some()
    }

    fn lock_surface_at_pos(
        &self,
        pos: Point<f64, Logical>,
    ) -> Option<(LockSurface, Point<f64, Logical>)> {
        let lock = self.active_session_lock.as_ref()?;
        for (output, surface) in &lock.surfaces {
            if !self.live_lock_surface(surface) {
                continue;
            }
            let Some(geometry) = self.space.output_geometry(output) else {
                continue;
            };
            if geometry.to_f64().contains(pos) {
                return Some((surface.clone(), geometry.loc.to_f64()));
            }
        }
        None
    }

    /// Input focus while locked: only live lock surfaces are hit-testable,
    /// with the focus origin at the owning output's origin.
    pub(crate) fn surface_under_locked(
        &self,
        pos: Point<f64, Logical>,
    ) -> Option<(FocusTarget, Point<f64, Logical>)> {
        let (surface, origin) = self.lock_surface_at_pos(pos)?;
        Some((FocusTarget::WlSurface(surface.wl_surface().clone()), origin))
    }

    /// Focuses the lock surface under `pos` when a pointer button is pressed.
    pub(crate) fn focus_lock_surface_at(&mut self, pos: Point<f64, Logical>) -> bool {
        let Some((surface, _)) = self.lock_surface_at_pos(pos) else {
            return false;
        };
        self.focus_lock_surface(&surface);
        true
    }

    fn try_confirm_session_lock(&mut self) {
        let ready = self.active_session_lock.as_ref().is_some_and(|lock| {
            lock.locker.is_some()
                && lock_outputs_presented(self.space.outputs(), &lock.presented_outputs)
        });
        if !ready {
            return;
        }
        let Some(lock) = self.active_session_lock.as_mut() else {
            return;
        };
        let Some(locker) = lock.locker.take() else {
            return;
        };
        if locker.ext_session_lock().is_alive() {
            locker.lock();
            tracing::info!("session locked");
        } else {
            tracing::warn!(
                "lock client disconnected before lock confirmation; keeping session locked"
            );
        }
    }

    /// Called after a locked frame has been presented on `output`; confirms
    /// the lock to the client once every output has presented a locked frame.
    pub(crate) fn session_lock_frame_presented(&mut self, output: &Output) {
        if let Some(lock) = self.active_session_lock.as_mut()
            && lock.locker.is_some()
        {
            lock.presented_outputs.insert(output.clone());
        }
        self.try_confirm_session_lock();
    }

    fn configure_lock_surface(&self, surface: &LockSurface, size: Size<u32, Logical>) {
        surface.with_pending_state(|state| {
            state.size = Some(size);
        });
        surface.send_configure();
    }

    fn lock_surface_size_for_output(&self, output: &Output) -> Option<Size<u32, Logical>> {
        lock_surface_size(self.space.output_geometry(output))
    }

    /// Reconfigures a lock surface when an output's mode/scale/transform
    /// changes and requires a fresh locked frame before confirmation.
    pub(crate) fn on_output_changed_for_lock(&mut self, output: &Output) {
        let size = self.lock_surface_size_for_output(output);
        let Some(lock) = self.active_session_lock.as_mut() else {
            return;
        };
        lock.presented_outputs.remove(output);
        if let (Some(size), Some(surface)) = (size, lock.surfaces.get(output)) {
            surface.with_pending_state(|state| {
                state.size = Some(size);
            });
            surface.send_configure();
        }
    }

    /// Drops lock surface tracking for a removed output (and refreshes the
    /// lock keyboard focus if it was on that output).
    pub(crate) fn on_output_removed_for_lock(&mut self, output: &Output) {
        if let Some(lock) = self.active_session_lock.as_mut() {
            lock.surfaces.remove(output);
            lock.presented_outputs.remove(output);
        }
        if !self.session_locked() {
            return;
        }
        if !self.lock_keyboard_focus_alive() {
            let next = self.active_session_lock.as_ref().and_then(|lock| {
                lock.surfaces
                    .values()
                    .find(|surface| self.live_lock_surface(surface))
                    .cloned()
            });
            if let Some(surface) = next {
                self.focus_lock_surface(&surface);
            } else if let Some(keyboard) = self.seat.get_keyboard() {
                let serial = SERIAL_COUNTER.next_serial();
                keyboard.set_focus(self, None, serial);
            }
        }
    }

    /// The live lock surface wl_surface associated with `output`, if any.
    pub(crate) fn lock_surface_wl(&self, output: &Output) -> Option<WlSurface> {
        let lock = self.active_session_lock.as_ref()?;
        let surface = lock.surfaces.get(output)?;
        if !self.live_lock_surface(surface) {
            return None;
        }
        Some(surface.wl_surface().clone())
    }

    /// Render elements for the lock surface covering `output` (empty when the
    /// output has no live lock surface, so the caller renders solid black).
    pub(crate) fn lock_render_elements<R>(
        &self,
        renderer: &mut R,
        output: &Output,
    ) -> Vec<WaylandSurfaceRenderElement<R>>
    where
        R: Renderer + ImportAll,
        R::TextureId: Clone + Texture + Send + 'static,
    {
        let Some(surface) = self.lock_surface_wl(output) else {
            return Vec::new();
        };
        let scale = output.current_scale().fractional_scale();
        let location = Point::<i32, Physical>::from((0, 0));
        render_elements_from_surface_tree(
            renderer,
            &surface,
            location,
            scale,
            1.0,
            Kind::Unspecified,
        )
    }

    /// Nested winit fallback: if the host withholds Redraw events for an
    /// occluded window, confirm after the fallback timer.
    fn nested_lock_confirmation_fallback(&mut self) {
        if !self.nested_winit {
            return;
        }
        if let Some(lock) = self.active_session_lock.as_mut()
            && lock.locker.is_some()
        {
            let outputs: Vec<Output> = self.space.outputs().cloned().collect();
            lock.presented_outputs.extend(outputs);
            tracing::debug!("nested backend lock confirmation fallback fired");
        }
        self.try_confirm_session_lock();
    }

    /// Sends frame callbacks to the lock surface for `output` only.
    pub(crate) fn send_lock_frame_callbacks(
        &self,
        output: &Output,
        time: Duration,
        throttle: Option<Duration>,
    ) {
        if let Some(surface) = self.lock_surface_wl(output) {
            send_frames_surface_tree(&surface, output, time, throttle, |_, _| {
                Some(output.clone())
            });
        }
    }
}

impl SessionLockHandler for FoxycatWm {
    fn lock_state(&mut self) -> &mut SessionLockManagerState {
        &mut self.session_lock_state
    }

    fn lock(&mut self, confirmation: SessionLocker) {
        if self.session_locked() {
            tracing::warn!("session lock request denied: a session lock is already active");
            return;
        }
        let Some(client_id) = self
            .display_handle
            .get_client(confirmation.ext_session_lock().id())
            .ok()
            .map(|client| client.id())
        else {
            tracing::warn!("session lock request denied: unknown client");
            return;
        };

        let restore_focus = self.focused_toplevel;
        if self.focus_switcher.is_some() {
            self.finish_focus_switcher(false);
        }
        self.clear_normal_focus_for_lock();
        self.active_session_lock = Some(ActiveSessionLock {
            locker: Some(confirmation),
            client_id,
            presented_outputs: HashSet::new(),
            surfaces: HashMap::new(),
            restore_focus,
        });
        // Clear pointer focus from normal clients now that lock mode is active.
        self.refresh_pointer_focus();
        if self.nested_winit {
            // The host compositor may withhold frame callbacks for an
            // occluded nested window; confirm after a short fallback delay if
            // no Redraw event was delivered.
            let timer = Timer::from_duration(Duration::from_millis(150));
            if let Err(error) = self.loop_handle.insert_source(timer, |_, _, state| {
                state.nested_lock_confirmation_fallback();
                TimeoutAction::Drop
            }) {
                tracing::warn!(
                    ?error,
                    "failed to schedule nested lock confirmation fallback"
                );
            }
        }
        tracing::info!("session lock requested");
        self.try_confirm_session_lock();
    }

    fn unlock(&mut self) {
        let Some(lock) = self.active_session_lock.take() else {
            tracing::warn!("unlock requested while no session lock is active");
            return;
        };
        let restore_focus = lock.restore_focus.and_then(|id| {
            self.toplevels
                .iter()
                .find(|entry| entry.id == id && entry.workspace_id == self.workspaces.active_id())
                .map(|entry| entry.id)
        });
        // Dropping lock surfaces and any pending locker restores normal
        // rendering immediately.
        drop(lock);
        let serial = SERIAL_COUNTER.next_serial();
        if let Some(id) = restore_focus {
            if !self.set_focus_by_id(Some(id), serial) {
                let serial = SERIAL_COUNTER.next_serial();
                self.set_focus_by_id(None, serial);
            }
        } else {
            self.set_focus_by_id(None, serial);
        }
        let serial = SERIAL_COUNTER.next_serial();
        self.sync_layer_keyboard_focus(serial);
        self.refresh_pointer_focus();
        tracing::info!("session unlocked");
    }

    fn new_surface(&mut self, surface: LockSurface, output: WlOutput) {
        let Some(output) = Output::from_resource(&output) else {
            tracing::warn!("ignoring lock surface for an unknown output");
            return;
        };
        let Some(expected_client) = self
            .active_session_lock
            .as_ref()
            .map(|lock| lock.client_id.clone())
        else {
            tracing::warn!("ignoring lock surface without an active session lock");
            return;
        };
        let actual_client = self
            .display_handle
            .get_client(surface.wl_surface().id())
            .ok()
            .map(|client| client.id());
        if actual_client != Some(expected_client) {
            tracing::warn!("ignoring lock surface from a non-lock client");
            return;
        }
        let Some(size) = self.lock_surface_size_for_output(&output) else {
            tracing::warn!(output = %output.name(), "ignoring lock surface for an unmapped output");
            return;
        };

        self.configure_lock_surface(&surface, size);
        if let Some(lock) = self.active_session_lock.as_mut() {
            lock.surfaces.insert(output.clone(), surface.clone());
        }
        if !self.lock_keyboard_focus_alive() {
            self.focus_lock_surface(&surface);
        }
        self.refresh_pointer_focus();
        tracing::debug!(output = %output.name(), "lock surface configured");
    }
}

#[cfg(test)]
mod tests {
    use smithay::output::{PhysicalProperties, Subpixel};

    use super::*;

    fn output(name: &str) -> Output {
        Output::new(
            name.to_owned(),
            PhysicalProperties {
                size: (0, 0).into(),
                subpixel: Subpixel::Unknown,
                make: "test".into(),
                model: "test".into(),
            },
        )
    }

    /// REQ: FR-WM-014 — lock confirmation waits until every current output
    /// has presented a locked frame, including outputs added later.
    #[test]
    #[allow(clippy::mutable_key_type)]
    fn lock_confirmation_requires_every_output() {
        let a = output("A");
        let b = output("B");
        let mut presented = HashSet::new();
        assert!(!lock_outputs_presented([&a, &b], &presented));
        presented.insert(a.clone());
        assert!(!lock_outputs_presented([&a, &b], &presented));
        presented.insert(b.clone());
        assert!(lock_outputs_presented([&a, &b], &presented));

        let c = output("C");
        assert!(!lock_outputs_presented([&a, &b, &c], &presented));
    }

    /// REQ: FR-WM-014 — lock surfaces are configured to the logical size of
    /// their output (clamped to at least 1x1), and re-configured on changes.
    #[test]
    fn lock_surface_size_clamps_and_tracks_output_geometry() {
        assert_eq!(lock_surface_size(None), None);
        let geometry = smithay::utils::Rectangle::new((0, 0).into(), (1280, 700).into());
        assert_eq!(
            lock_surface_size(Some(geometry)),
            Some(Size::from((1280u32, 700u32)))
        );
        let degenerate = smithay::utils::Rectangle::new((0, 0).into(), (0, 0).into());
        assert_eq!(
            lock_surface_size(Some(degenerate)),
            Some(Size::from((1u32, 1u32)))
        );
    }
}
