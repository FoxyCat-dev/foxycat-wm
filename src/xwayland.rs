//! XWayland integration (`SPEC-WM-001` FR-WM-013).
//!
//! Starts XWayland during normal session startup when available, runs the
//! Smithay X11 window manager (`X11Wm`), maps X11 toplevels as first-class
//! managed windows (server-side decorations, focus, workspaces, IPC, task
//! switching), bridges X11 selections with the Wayland data device/primary
//! selection, and exports `DISPLAY` to child processes.

use std::os::unix::io::OwnedFd;
use std::process::{Command as ProcessCommand, Stdio};

use smithay::{
    desktop::Window,
    input::pointer::GrabStartData as PointerGrabStartData,
    utils::{Logical, Point, Rectangle, SERIAL_COUNTER, Size},
    wayland::selection::{
        SelectionTarget,
        data_device::{
            clear_data_device_selection, current_data_device_selection_userdata,
            request_data_device_client_selection, set_data_device_selection,
        },
        primary_selection::{
            clear_primary_selection, current_primary_selection_userdata,
            request_primary_client_selection, set_primary_selection,
        },
    },
    xwayland::{
        X11Surface, X11Wm, XWayland, XWaylandEvent, XwmHandler,
        xwm::{Reorder, ResizeEdge as X11ResizeEdge, WmWindowProperty, XwmId},
    },
};

use crate::{
    FoxycatWm,
    focus::FocusTarget,
    grabs::{MoveSurfaceGrab, ResizeSurfaceGrab, resize_grab::ResizeEdge},
    window::ManagedWindow,
};

impl FoxycatWm {
    /// Spawns XWayland and registers its event source. Returns false when
    /// XWayland is unavailable or failed to start; the compositor continues
    /// without X11 support in that case (FR-WM-013).
    pub fn start_xwayland(&mut self) -> bool {
        let (xwayland, client) = match XWayland::spawn(
            &self.display_handle,
            None,
            std::iter::empty::<(String, String)>(),
            true,
            Stdio::null(),
            Stdio::null(),
            |_| (),
        ) {
            Ok(result) => result,
            Err(error) => {
                tracing::warn!(
                    %error,
                    "XWayland is unavailable; continuing without X11 application support"
                );
                return false;
            }
        };

        let ret =
            self.loop_handle
                .insert_source(
                    xwayland,
                    move |event, _, data: &mut FoxycatWm| match event {
                        XWaylandEvent::Ready {
                            x11_socket,
                            display_number,
                        } => {
                            let handle = data.loop_handle.clone();
                            match X11Wm::start_wm(handle, x11_socket, client.clone()) {
                                Ok(wm) => {
                                    data.xwm = Some(wm);
                                    data.xdisplay = Some(display_number);
                                    unsafe {
                                        std::env::set_var("DISPLAY", format!(":{display_number}"));
                                    }
                                    tracing::info!(
                                        display = display_number,
                                        "XWayland ready (DISPLAY=:{})",
                                        display_number
                                    );
                                    data.spawn_pending_command();
                                }
                                Err(error) => {
                                    tracing::warn!(
                                        ?error,
                                        "failed to attach X11 window manager; X11 support disabled"
                                    );
                                    data.spawn_pending_command();
                                }
                            }
                        }
                        XWaylandEvent::Error => {
                            tracing::warn!(
                                "XWayland failed to start; continuing without X11 support"
                            );
                            data.spawn_pending_command();
                        }
                    },
                );
        if let Err(error) = ret {
            tracing::error!(?error, "failed to insert XWayland event source");
            return false;
        }
        true
    }

    /// Spawns the pending `-c/--command` client once XWayland has finished
    /// starting (or immediately if XWayland is unavailable) so X11 clients
    /// receive `DISPLAY`.
    pub(crate) fn spawn_pending_command(&mut self) {
        let Some((program, args)) = self.pending_command.take() else {
            return;
        };
        let mut child = ProcessCommand::new(&program);
        child.args(&args);
        unsafe {
            std::os::unix::process::CommandExt::pre_exec(
                &mut child,
                crate::unblock_sighup_in_child,
            );
        }
        match child.spawn() {
            Ok(child) => {
                eprintln!("foxycat-wm: spawned {:?} (pid {})", program, child.id());
            }
            Err(error) => {
                eprintln!("foxycat-wm: failed to spawn {program:?}: {error}");
            }
        }
    }

    pub(crate) fn x11_toplevel_id(&self, surface: &X11Surface) -> Option<u64> {
        self.toplevels
            .iter()
            .find(|entry| entry.window.x11_surface() == Some(surface))
            .map(|entry| entry.id)
    }

    pub(crate) fn on_x11_surface_associated(&mut self, surface: &X11Surface) {
        tracing::debug!(
            window = surface.window_id(),
            "X11 window associated with a Wayland surface"
        );
        let mut refreshed_focus = false;
        if let Some(position) = self
            .toplevels
            .iter()
            .position(|entry| entry.window.x11_surface() == Some(surface))
        {
            let window = self.toplevels[position].window.clone();
            window.set_title(surface.title());
            window.sync_content_size();
            let info = Self::toplevel_info(&self.toplevels[position]);
            if let Some(handle) = &self.ipc_handle {
                handle.upsert_toplevel(info);
            }
            refreshed_focus = true;
        }
        // XWayland associates the wl_surface shortly after the initial
        // MapRequest. If the window was focused before that association,
        // re-enter keyboard focus so the associated wl_surface receives
        // wl_keyboard.enter (and the XWayland client becomes the data-device
        // focus client).
        let target = FocusTarget::X11Surface(surface.clone());
        if refreshed_focus
            && let Some(keyboard) = self.seat.get_keyboard()
            && keyboard.current_focus().as_ref() == Some(&target)
        {
            let serial = SERIAL_COUNTER.next_serial();
            keyboard.set_focus(self, None, serial);
            keyboard.set_focus(self, Some(target), serial);
        }
    }

    fn cleanup_x11_window(&mut self, window: &X11Surface) {
        if window.is_override_redirect() {
            if let Some(managed) = self.override_windows.remove(&window.window_id()) {
                self.space.unmap_elem(&managed);
            }
            return;
        }
        if let Some(managed) = self
            .toplevels
            .iter()
            .find(|entry| entry.window.x11_surface() == Some(window))
            .map(|entry| entry.window.clone())
        {
            self.remove_managed_window(&managed);
        } else if let Some(managed) = self.override_windows.remove(&window.window_id()) {
            self.space.unmap_elem(&managed);
        }
    }

    fn start_x11_move_grab(&mut self, window: &X11Surface, button: u32) {
        let Some(pointer) = self.seat.get_pointer() else {
            return;
        };
        let Some(window) = self
            .toplevels
            .iter()
            .find(|entry| entry.window.x11_surface() == Some(window))
            .map(|entry| entry.window.clone())
        else {
            return;
        };
        let initial_window_location = self
            .space
            .element_location(&window)
            .unwrap_or(Point::from((0, 0)));
        let grab = MoveSurfaceGrab {
            start_data: PointerGrabStartData {
                focus: None,
                button,
                location: pointer.current_location(),
            },
            window,
            initial_window_location,
        };
        pointer.set_grab(
            self,
            grab,
            SERIAL_COUNTER.next_serial(),
            smithay::input::pointer::Focus::Clear,
        );
    }

    fn start_x11_resize_grab(&mut self, surface: &X11Surface, button: u32, edges: ResizeEdge) {
        let Some(pointer) = self.seat.get_pointer() else {
            return;
        };
        let Some(window) = self
            .toplevels
            .iter()
            .find(|entry| entry.window.x11_surface() == Some(surface))
            .map(|entry| entry.window.clone())
        else {
            return;
        };
        let location = self
            .space
            .element_location(&window)
            .unwrap_or(Point::from((0, 0)));
        let initial_rect = Rectangle::new(location, window.frame_size());
        let titlebar_height = window.titlebar_height();
        let grab = ResizeSurfaceGrab::start(
            PointerGrabStartData {
                focus: None,
                button,
                location: pointer.current_location(),
            },
            window,
            edges,
            initial_rect,
            titlebar_height,
        );
        pointer.set_grab(
            self,
            grab,
            SERIAL_COUNTER.next_serial(),
            smithay::input::pointer::Focus::Clear,
        );
    }
}

fn resize_edge_from_x11(edge: X11ResizeEdge) -> ResizeEdge {
    match edge {
        X11ResizeEdge::Top => ResizeEdge::TOP,
        X11ResizeEdge::Bottom => ResizeEdge::BOTTOM,
        X11ResizeEdge::Left => ResizeEdge::LEFT,
        X11ResizeEdge::Right => ResizeEdge::RIGHT,
        X11ResizeEdge::TopLeft => ResizeEdge::TOP_LEFT,
        X11ResizeEdge::BottomLeft => ResizeEdge::BOTTOM_LEFT,
        X11ResizeEdge::TopRight => ResizeEdge::TOP_RIGHT,
        X11ResizeEdge::BottomRight => ResizeEdge::BOTTOM_RIGHT,
    }
}

impl XwmHandler for FoxycatWm {
    fn xwm_state(&mut self, _xwm: XwmId) -> &mut X11Wm {
        self.xwm.as_mut().expect("X11 WM not initialized")
    }

    fn new_window(&mut self, _xwm: XwmId, _window: X11Surface) {}
    fn new_override_redirect_window(&mut self, _xwm: XwmId, _window: X11Surface) {}

    fn map_window_request(&mut self, _xwm: XwmId, surface: X11Surface) {
        if self.x11_toplevel_id(&surface).is_some() {
            let _ = surface.set_mapped(true);
            return;
        }
        let managed = ManagedWindow::new_x11(surface.clone(), self.decorations_arc());
        managed.set_title(surface.title());
        managed.sync_content_size();
        let mut content_size = managed.content_size();
        if content_size.w <= 1 || content_size.h <= 1 {
            content_size = Size::from((640, 480));
        }
        let titlebar = managed.titlebar_height();
        let frame_size = Size::from((content_size.w, content_size.h + titlebar));
        let frame_location = self.next_window_location_for_size(frame_size);
        let content_location = Point::from((frame_location.x, frame_location.y + titlebar));
        if let Err(error) = surface.configure(Some(Rectangle::new(content_location, content_size)))
        {
            tracing::warn!(
                ?error,
                window = surface.window_id(),
                "failed to configure X11 window on map"
            );
        }
        managed.sync_content_size();
        if let Err(error) = surface.set_mapped(true) {
            tracing::warn!(
                ?error,
                window = surface.window_id(),
                "failed to map X11 window"
            );
            return;
        }
        self.insert_managed_window(managed, frame_location);
    }

    fn mapped_override_redirect_window(&mut self, _xwm: XwmId, surface: X11Surface) {
        let managed = ManagedWindow::new(
            Window::new_x11_window(surface.clone()),
            self.decorations_arc(),
        );
        let location = surface.geometry().loc;
        self.space.map_element(managed.clone(), location, true);
        self.override_windows.insert(surface.window_id(), managed);
    }

    fn unmapped_window(&mut self, _xwm: XwmId, window: X11Surface) {
        self.cleanup_x11_window(&window);
    }

    fn destroyed_window(&mut self, _xwm: XwmId, window: X11Surface) {
        self.cleanup_x11_window(&window);
    }

    fn configure_request(
        &mut self,
        _xwm: XwmId,
        window: X11Surface,
        x: Option<i32>,
        y: Option<i32>,
        w: Option<u32>,
        h: Option<u32>,
        _reorder: Option<Reorder>,
    ) {
        let mut geometry = window.geometry();
        if window.is_override_redirect() {
            if let Some(x) = x {
                geometry.loc.x = x;
            }
            if let Some(y) = y {
                geometry.loc.y = y;
            }
        }
        if let Some(width) = w {
            geometry.size.w = width as i32;
        }
        if let Some(height) = h {
            geometry.size.h = height as i32;
        }
        if let Err(error) = window.configure(Some(geometry)) {
            tracing::debug!(
                ?error,
                window = window.window_id(),
                "X11 configure request failed"
            );
        }
    }

    fn configure_notify(
        &mut self,
        _xwm: XwmId,
        window: X11Surface,
        geometry: Rectangle<i32, Logical>,
        _above: Option<u32>,
    ) {
        if window.is_override_redirect() {
            if let Some(managed) = self.override_windows.get(&window.window_id()).cloned() {
                self.space.map_element(managed, geometry.loc, false);
            }
            return;
        }
        let Some(position) = self
            .toplevels
            .iter()
            .position(|entry| entry.window.x11_surface() == Some(&window))
        else {
            return;
        };
        let managed = self.toplevels[position].window.clone();
        let titlebar = managed.titlebar_height();
        let frame_location = Point::from((geometry.loc.x, geometry.loc.y - titlebar));
        let mapped = self.space.element_location(&managed).is_some();
        managed.sync_content_size();
        if self.toplevels[position].location != frame_location {
            self.toplevels[position].location = frame_location;
            if mapped {
                self.space.map_element(managed, frame_location, false);
            }
        }
        self.sync_toplevel_locations();
    }

    fn property_notify(&mut self, _xwm: XwmId, window: X11Surface, _property: WmWindowProperty) {
        if let Some(position) = self
            .toplevels
            .iter()
            .position(|entry| entry.window.x11_surface() == Some(&window))
        {
            self.toplevels[position].window.set_title(window.title());
            let info = Self::toplevel_info(&self.toplevels[position]);
            if let Some(handle) = &self.ipc_handle {
                handle.upsert_toplevel(info);
            }
        }
    }

    fn maximize_request(&mut self, _xwm: XwmId, window: X11Surface) {
        if let Some(id) = self.x11_toplevel_id(&window)
            && self
                .toplevels
                .iter()
                .find(|entry| entry.id == id)
                .is_some_and(|entry| entry.layout != crate::state::WindowLayout::Maximized)
        {
            self.toggle_maximize_toplevel(id);
        }
    }

    fn unmaximize_request(&mut self, _xwm: XwmId, window: X11Surface) {
        if let Some(id) = self.x11_toplevel_id(&window)
            && self
                .toplevels
                .iter()
                .find(|entry| entry.id == id)
                .is_some_and(|entry| entry.layout == crate::state::WindowLayout::Maximized)
        {
            self.restore_floating(id);
        }
    }

    fn minimize_request(&mut self, _xwm: XwmId, window: X11Surface) {
        if let Some(id) = self.x11_toplevel_id(&window) {
            self.minimize_toplevel(id);
        }
    }

    fn unminimize_request(&mut self, _xwm: XwmId, window: X11Surface) {
        if let Some(id) = self.x11_toplevel_id(&window) {
            let serial = SERIAL_COUNTER.next_serial();
            self.set_focus_by_id(Some(id), serial);
        }
    }

    fn fullscreen_request(&mut self, _xwm: XwmId, window: X11Surface) {
        if let Some(id) = self.x11_toplevel_id(&window)
            && let Some(entry) = self.toplevels.iter().find(|entry| entry.id == id)
        {
            let managed = entry.window.clone();
            let Some(output) = self.space.outputs().next() else {
                return;
            };
            let geometry = self
                .space
                .output_geometry(output)
                .unwrap_or(Rectangle::new((0, 0).into(), (1280, 720).into()));
            let position = self
                .toplevels
                .iter()
                .position(|entry| entry.id == id)
                .unwrap();
            if self.toplevels[position].restore_location.is_none() {
                let loc = self.toplevels[position].location;
                let size = managed.frame_size();
                self.toplevels[position].restore_location = Some(loc);
                self.toplevels[position].restore_size = Some(size);
            }
            if let Err(error) = window.set_fullscreen(true) {
                tracing::warn!(
                    ?error,
                    window = window.window_id(),
                    "failed to fullscreen X11 window"
                );
            }
            managed.set_server_side(false);
            self.toplevels[position].layout = crate::state::WindowLayout::Maximized;
            self.configure_layout(
                id,
                crate::state::WindowLayout::Maximized,
                Some(geometry.loc),
                Some(geometry.size),
            );
        }
    }

    fn unfullscreen_request(&mut self, _xwm: XwmId, window: X11Surface) {
        if let Some(id) = self.x11_toplevel_id(&window) {
            if let Err(error) = window.set_fullscreen(false) {
                tracing::warn!(
                    ?error,
                    window = window.window_id(),
                    "failed to unfullscreen X11 window"
                );
            }
            let managed = self
                .toplevels
                .iter()
                .find(|entry| entry.id == id)
                .map(|entry| entry.window.clone());
            if let Some(managed) = managed {
                managed.set_server_side(true);
            }
            self.restore_floating(id);
        }
    }

    fn resize_request(
        &mut self,
        _xwm: XwmId,
        window: X11Surface,
        button: u32,
        edge: X11ResizeEdge,
    ) {
        if self.session_locked() {
            return;
        }
        self.start_x11_resize_grab(&window, button, resize_edge_from_x11(edge));
    }

    fn move_request(&mut self, _xwm: XwmId, window: X11Surface, button: u32) {
        if self.session_locked() {
            return;
        }
        self.start_x11_move_grab(&window, button);
    }

    fn allow_selection_access(&mut self, xwm: XwmId, _selection: SelectionTarget) -> bool {
        if let Some(keyboard) = self.seat.get_keyboard()
            && let Some(FocusTarget::X11Surface(surface)) = keyboard.current_focus()
        {
            return surface.xwm_id() == Some(xwm);
        }
        false
    }

    fn send_selection(
        &mut self,
        _xwm: XwmId,
        selection: SelectionTarget,
        mime_type: String,
        fd: OwnedFd,
    ) {
        match selection {
            SelectionTarget::Clipboard => {
                if let Err(error) = request_data_device_client_selection(&self.seat, mime_type, fd)
                {
                    tracing::warn!(?error, "failed to read Wayland clipboard for X11 client");
                }
            }
            SelectionTarget::Primary => {
                if let Err(error) = request_primary_client_selection(&self.seat, mime_type, fd) {
                    tracing::warn!(
                        ?error,
                        "failed to read Wayland primary selection for X11 client"
                    );
                }
            }
        }
    }

    fn new_selection(&mut self, _xwm: XwmId, selection: SelectionTarget, mime_types: Vec<String>) {
        match selection {
            SelectionTarget::Clipboard => {
                set_data_device_selection(&self.display_handle, &self.seat, mime_types, ());
            }
            SelectionTarget::Primary => {
                set_primary_selection(&self.display_handle, &self.seat, mime_types, ());
            }
        }
    }

    fn cleared_selection(&mut self, _xwm: XwmId, selection: SelectionTarget) {
        match selection {
            SelectionTarget::Clipboard => {
                if current_data_device_selection_userdata(&self.seat).is_some() {
                    clear_data_device_selection(&self.display_handle, &self.seat);
                }
            }
            SelectionTarget::Primary => {
                if current_primary_selection_userdata(&self.seat).is_some() {
                    clear_primary_selection(&self.display_handle, &self.seat);
                }
            }
        }
    }

    fn disconnected(&mut self, _xwm: XwmId) {
        tracing::warn!("XWayland disconnected; removing X11 windows");
        let managed: Vec<_> = self
            .toplevels
            .iter()
            .filter(|entry| entry.window.is_x11())
            .map(|entry| entry.window.clone())
            .collect();
        for window in managed {
            self.remove_managed_window(&window);
        }
        for (_, window) in self.override_windows.drain() {
            self.space.unmap_elem(&window);
        }
        self.xwm = None;
        self.xdisplay = None;
        unsafe {
            std::env::remove_var("DISPLAY");
        }
    }
}

#[cfg(test)]
mod tests {
    use smithay::xwayland::xwm::ResizeEdge as X11ResizeEdge;

    use super::*;

    /// REQ: FR-WM-013, FR-WM-016 — XWM resize requests enter the same
    /// compositor resize grab with the matching edge set.
    #[test]
    fn x11_resize_edges_map_to_grab_edges() {
        assert_eq!(resize_edge_from_x11(X11ResizeEdge::Top), ResizeEdge::TOP);
        assert_eq!(
            resize_edge_from_x11(X11ResizeEdge::Bottom),
            ResizeEdge::BOTTOM
        );
        assert_eq!(resize_edge_from_x11(X11ResizeEdge::Left), ResizeEdge::LEFT);
        assert_eq!(
            resize_edge_from_x11(X11ResizeEdge::Right),
            ResizeEdge::RIGHT
        );
        assert_eq!(
            resize_edge_from_x11(X11ResizeEdge::TopLeft),
            ResizeEdge::TOP_LEFT
        );
        assert_eq!(
            resize_edge_from_x11(X11ResizeEdge::BottomLeft),
            ResizeEdge::BOTTOM_LEFT
        );
        assert_eq!(
            resize_edge_from_x11(X11ResizeEdge::TopRight),
            ResizeEdge::TOP_RIGHT
        );
        assert_eq!(
            resize_edge_from_x11(X11ResizeEdge::BottomRight),
            ResizeEdge::BOTTOM_RIGHT
        );
    }
}
