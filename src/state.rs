use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::process::Command as ProcessCommand;
use std::rc::Rc;
use std::sync::Arc;

use foxycat_config::{LoadOptions, load_and_log};
use foxycat_ipc::{
    Command, IpcServer, OutputInfo as IpcOutputInfo, RequestHandler, Response, ServerHandle,
    ToplevelInfo as IpcToplevelInfo, error_codes,
};
use smithay::{
    backend::{
        allocator::{Format, dmabuf::Dmabuf},
        drm::DrmNode,
    },
    desktop::{LayerSurface, PopupManager, Space, Window, layer_map_for_output},
    input::{Seat, SeatState, keyboard::XkbConfig, pointer::CursorIcon},
    output::Output,
    reexports::{
        calloop::{
            EventLoop, Interest, LoopHandle, LoopSignal, Mode, PostAction,
            channel::{Event as ChannelEvent, channel},
            generic::Generic,
        },
        wayland_protocols::xdg::{
            decoration::zv1::server::zxdg_toplevel_decoration_v1, shell::server::xdg_toplevel,
        },
        wayland_protocols_wlr::screencopy::v1::server::zwlr_screencopy_manager_v1::ZwlrScreencopyManagerV1,
        wayland_server::{
            Display, DisplayHandle,
            backend::{ClientData, ClientId, DisconnectReason},
            protocol::{
                wl_output::WlOutput,
                wl_surface::{self, WlSurface},
            },
        },
    },
    utils::{IsAlive, Logical, Point, Rectangle, SERIAL_COUNTER, Serial, Size},
    wayland::{
        compositor::{CompositorClientState, CompositorState, with_states},
        cursor_shape::CursorShapeManagerState,
        dmabuf::{DmabufFeedback, DmabufFeedbackBuilder, DmabufState},
        idle_inhibit::IdleInhibitManagerState,
        input_method::InputMethodManagerState,
        output::OutputManagerState,
        pointer_constraints::PointerConstraintsState,
        relative_pointer::RelativePointerManagerState,
        selection::{data_device::DataDeviceState, primary_selection::PrimarySelectionState},
        session_lock::SessionLockManagerState,
        shell::{
            wlr_layer::{
                Layer, LayerSurface as WlrLayerSurface, LayerSurfaceConfigure,
                WlrLayerShellHandler, WlrLayerShellState,
            },
            xdg::{
                ToplevelSurface as XdgToplevelSurface, XdgShellState, XdgToplevelSurfaceData,
                decoration::XdgDecorationState,
            },
        },
        shm::ShmState,
        single_pixel_buffer::SinglePixelBufferState,
        socket::ListeningSocketSource,
        text_input::TextInputManagerState,
        viewporter::ViewporterState,
        virtual_keyboard::VirtualKeyboardManagerState,
        xdg_activation::XdgActivationState,
        xwayland_keyboard_grab::XWaylandKeyboardGrabState,
        xwayland_shell::XWaylandShellState,
    },
    xwayland::X11Wm,
};

use crate::config::{CompiledKeybinding, KeyAction, Modifiers, WmConfig};
use crate::cursor;
use crate::decorations::{DecorationButton, Decorations, FrameHit};
use crate::focus::FocusTarget;
use crate::grabs::{MoveSurfaceGrab, ResizeSurfaceGrab};
use crate::ipc_bridge::{IpcCommandRequest, WmIpcHandler};
use crate::window::ManagedWindow;
use crate::workspaces::{WorkspaceDiff, WorkspaceError, Workspaces};

/// Layout state applied to a managed toplevel by window-management actions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum WindowLayout {
    #[default]
    Floating,
    Maximized,
    SnappedLeft,
    SnappedRight,
}

/// A managed xdg-shell toplevel tracked by the WM and published over IPC.
#[derive(Debug, Clone)]
pub struct ToplevelEntry {
    pub id: u64,
    pub window: ManagedWindow,
    pub workspace_id: u64,
    /// Top-left of the window frame (including server-side titlebar) in space
    /// coordinates. For CSD-only windows this equals the content origin.
    pub location: Point<i32, Logical>,
    pub restore_location: Option<Point<i32, Logical>>,
    pub restore_size: Option<Size<i32, Logical>>,
    pub layout: WindowLayout,
}

#[derive(Debug, Clone)]
pub(crate) struct FocusSwitcher {
    order: Vec<u64>,
    selected_index: usize,
    original_focus: Option<u64>,
    initial_history: Vec<u64>,
}

/// Type-erased renderer dmabuf import used by the Wayland dmabuf handler
/// (`FR-WM-028`). Backends hold their renderer behind `Rc<RefCell<_>>`, so
/// the importer borrows it fallibly instead of requiring `&mut FoxycatWm`
/// renderer access.
pub(crate) trait DmabufImporter {
    fn import_dmabuf(&self, dmabuf: &Dmabuf) -> bool;
}

fn advance_switcher_index(index: usize, len: usize, reverse: bool) -> usize {
    if len == 0 {
        return 0;
    }
    if reverse {
        if index == 0 { len - 1 } else { index - 1 }
    } else {
        (index + 1) % len
    }
}

pub struct FoxycatWm {
    pub start_time: std::time::Instant,
    pub socket_name: OsString,
    pub display_handle: DisplayHandle,

    pub space: Space<ManagedWindow>,
    pub loop_signal: LoopSignal,
    pub(crate) loop_handle: LoopHandle<'static, FoxycatWm>,

    // Window-management state
    pub config: WmConfig,
    pub workspaces: Workspaces,
    pub toplevels: Vec<ToplevelEntry>,
    pub focused_toplevel: Option<u64>,
    keybindings: Vec<CompiledKeybinding>,
    focus_history: Vec<u64>,
    pub(crate) focus_switcher: Option<FocusSwitcher>,
    minimized: HashSet<u64>,
    next_toplevel_id: u64,
    decorations: Arc<Decorations>,
    last_titlebar_click: Option<(u64, u32, Point<f64, Logical>)>,
    pub(crate) client_cursor_icon: CursorIcon,
    pub(crate) client_cursor_visible: bool,
    pub(crate) cursor_icon: CursorIcon,
    pub(crate) cursor_visible: bool,
    pub(crate) grab_cursor: Option<CursorIcon>,
    pub(crate) override_windows: HashMap<u32, ManagedWindow>,

    // XWayland state
    pub(crate) xwm: Option<X11Wm>,
    pub xdisplay: Option<u32>,
    pub(crate) pending_command: Option<(OsString, Vec<OsString>)>,

    // Session lock state (FR-WM-014)
    pub(crate) active_session_lock: Option<crate::session_lock::ActiveSessionLock>,

    // Layer-shell keyboard focus (FR-WM-012)
    pub(crate) layer_keyboard_focus: Option<crate::layer_focus::LayerKeyboardFocus>,

    // Client drag-and-drop drag icon (FR-WM-009)
    pub(crate) dnd_icon: Option<crate::dnd::DndIcon>,

    // Session process lifecycle (FR-WM-006/007)
    pub(crate) lifecycle: crate::lifecycle::LifecycleState,

    // Screencopy (FR-WM-025)
    pub(crate) screencopy_backend: Option<Rc<RefCell<dyn crate::screencopy::ScreencopyBackend>>>,

    // IPC integration
    pub(crate) ipc_handle: Option<ServerHandle>,
    _ipc_server: Option<IpcServer>,

    // Keep the active backend runtime (for example the udev renderer state)
    // alive for the lifetime of the compositor.
    pub(crate) backend_runtime: Option<Box<dyn std::any::Any>>,
    /// Wayland dmabuf / XWayland DRI3 state (FR-WM-028).
    pub dmabuf_state: DmabufState,
    pub(crate) dmabuf_importer: Option<Rc<dyn DmabufImporter>>,
    pub(crate) dmabuf_node: Option<DrmNode>,
    /// True for the nested winit development backend; lock confirmation uses a
    /// short redraw fallback because the host compositor may withhold frame
    /// callbacks for occluded nested windows.
    pub(crate) nested_winit: bool,

    // Smithay protocol state
    pub compositor_state: CompositorState,
    pub xdg_shell_state: XdgShellState,
    pub xdg_decoration_state: XdgDecorationState,
    pub xdg_activation_state: XdgActivationState,
    pub cursor_shape_state: CursorShapeManagerState,
    pub layer_shell_state: WlrLayerShellState,
    pub shm_state: ShmState,
    pub viewporter_state: ViewporterState,
    pub output_manager_state: OutputManagerState,
    pub seat_state: SeatState<FoxycatWm>,
    pub data_device_state: DataDeviceState,
    pub primary_selection_state: PrimarySelectionState,
    pub pointer_constraints_state: PointerConstraintsState,
    pub single_pixel_buffer_state: SinglePixelBufferState,
    pub idle_inhibit_manager_state: IdleInhibitManagerState,
    pub(crate) idle_inhibitors: HashMap<WlSurface, usize>,
    pub relative_pointer_state: RelativePointerManagerState,
    pub session_lock_state: SessionLockManagerState,
    pub text_input_manager_state: TextInputManagerState,
    pub input_method_manager_state: InputMethodManagerState,
    pub virtual_keyboard_manager_state: VirtualKeyboardManagerState,
    pub xwayland_shell_state: XWaylandShellState,
    pub xwayland_keyboard_grab_state: XWaylandKeyboardGrabState,
    pub popups: PopupManager,

    pub seat: Seat<Self>,
}

impl FoxycatWm {
    pub fn new(event_loop: &mut EventLoop<'static, Self>, display: Display<Self>) -> Self {
        let start_time = std::time::Instant::now();
        let loaded = load_and_log::<WmConfig>(&LoadOptions::for_schema::<WmConfig>());
        let config = loaded.config;
        let keybindings = config.compiled_keybindings();
        let resolved_keyboard = config.resolved_keyboard();
        tracing::info!(
            renderer = ?config.renderer,
            outputs = config.outputs.len(),
            keybindings = config.keybindings.len(),
            keyboard_layout = %resolved_keyboard.layout,
            "loaded WM configuration"
        );

        let dh = display.handle();

        let compositor_state = CompositorState::new::<Self>(&dh);
        let xdg_shell_state = XdgShellState::new::<Self>(&dh);
        let xdg_decoration_state = XdgDecorationState::new::<Self>(&dh);
        let xdg_activation_state = XdgActivationState::new::<Self>(&dh);
        let cursor_shape_state = CursorShapeManagerState::new::<Self>(&dh);
        let layer_shell_state = WlrLayerShellState::new::<Self>(&dh);
        let shm_state = ShmState::new::<Self>(&dh, vec![]);
        let viewporter_state = ViewporterState::new::<Self>(&dh);
        let popups = PopupManager::default();
        let output_manager_state = OutputManagerState::new_with_xdg_output::<Self>(&dh);
        let data_device_state = DataDeviceState::new::<Self>(&dh);
        let primary_selection_state = PrimarySelectionState::new::<Self>(&dh);
        let pointer_constraints_state = PointerConstraintsState::new::<Self>(&dh);
        let single_pixel_buffer_state = SinglePixelBufferState::new::<Self>(&dh);
        let idle_inhibit_manager_state = IdleInhibitManagerState::new::<Self>(&dh);
        let relative_pointer_state = RelativePointerManagerState::new::<Self>(&dh);
        let session_lock_state = SessionLockManagerState::new::<Self, _>(&dh, |_| true);
        let text_input_manager_state = TextInputManagerState::new::<Self>(&dh);
        let input_method_manager_state =
            InputMethodManagerState::new::<Self, _>(&dh, |_client| true);
        let virtual_keyboard_manager_state =
            VirtualKeyboardManagerState::new::<Self, _>(&dh, |_client| true);
        let xwayland_shell_state = XWaylandShellState::new::<Self>(&dh);
        let xwayland_keyboard_grab_state = XWaylandKeyboardGrabState::new::<Self>(&dh);
        let _screencopy_global = dh.create_global::<Self, ZwlrScreencopyManagerV1, _>(3, ());

        let mut seat_state = SeatState::new();
        let mut seat: Seat<Self> = seat_state.new_wl_seat(&dh, "winit");
        seat.add_keyboard(
            XkbConfig {
                rules: "",
                model: "",
                layout: &resolved_keyboard.layout,
                variant: &resolved_keyboard.variant,
                options: resolved_keyboard.options.clone(),
            },
            200,
            25,
        )
        .expect("failed to add keyboard");
        seat.add_pointer();

        let space = Space::default();

        // IPC command bridge: server client threads -> calloop channel -> event loop.
        let (ipc_tx, ipc_rx) = channel::<IpcCommandRequest>();
        event_loop
            .handle()
            .insert_source(ipc_rx, |event, _, state: &mut FoxycatWm| {
                if let ChannelEvent::Msg(request) = event {
                    let response = state.handle_ipc_command(request.request_id, request.command);
                    let _ = state.display_handle.flush_clients();
                    let _ = request.reply.send(response);
                }
            })
            .expect("failed to register IPC command channel");
        let handler: Arc<dyn RequestHandler> = Arc::new(WmIpcHandler::new(ipc_tx));
        let (ipc_server, ipc_handle) = match IpcServer::bind_from_env_with_handler(handler) {
            Ok(server) => {
                let handle = server.handle();
                (Some(server), Some(handle))
            }
            Err(error) => {
                tracing::warn!(%error, "foxycat-ipc server not started");
                (None, None)
            }
        };

        let workspaces = Workspaces::new();
        if let Some(handle) = &ipc_handle {
            for workspace in workspaces.snapshot() {
                handle.upsert_workspace(workspace);
            }
        }

        let socket_name = Self::init_wayland_listener(display, event_loop);
        let loop_signal = event_loop.get_signal();
        let loop_handle = event_loop.handle();
        let decorations = Arc::new(Decorations::new(foxycat_theme::Theme::default()));

        Self {
            start_time,
            display_handle: dh,
            space,
            loop_signal,
            loop_handle,
            config,
            workspaces,
            toplevels: Vec::new(),
            focused_toplevel: None,
            keybindings,
            focus_history: Vec::new(),
            focus_switcher: None,
            minimized: HashSet::new(),
            next_toplevel_id: 1,
            decorations,
            last_titlebar_click: None,
            client_cursor_icon: CursorIcon::Default,
            client_cursor_visible: true,
            cursor_icon: CursorIcon::Default,
            cursor_visible: true,
            grab_cursor: None,
            override_windows: HashMap::new(),
            xwm: None,
            xdisplay: None,
            pending_command: None,
            active_session_lock: None,
            layer_keyboard_focus: None,
            dnd_icon: None,
            lifecycle: crate::lifecycle::LifecycleState::default(),
            screencopy_backend: None,
            ipc_handle,
            _ipc_server: ipc_server,
            socket_name,
            backend_runtime: None,
            dmabuf_state: DmabufState::new(),
            dmabuf_importer: None,
            dmabuf_node: None,
            nested_winit: false,
            compositor_state,
            xdg_shell_state,
            xdg_decoration_state,
            xdg_activation_state,
            cursor_shape_state,
            layer_shell_state,
            shm_state,
            viewporter_state,
            output_manager_state,
            seat_state,
            data_device_state,
            primary_selection_state,
            pointer_constraints_state,
            single_pixel_buffer_state,
            idle_inhibit_manager_state,
            idle_inhibitors: HashMap::new(),
            relative_pointer_state,
            session_lock_state,
            text_input_manager_state,
            input_method_manager_state,
            virtual_keyboard_manager_state,
            xwayland_shell_state,
            xwayland_keyboard_grab_state,
            popups,
            seat,
        }
    }

    /// Advertises `zwp_linux_dmabuf_v1` and registers the backend renderer's
    /// dmabuf importer (FR-WM-028). When a DRM render node is available this
    /// creates a v4+ global with default feedback carrying the main device and
    /// supported formats/modifiers so XWayland Glamor can enable DRI3; without
    /// a render node (software-only nested setups) it falls back to v3.
    pub(crate) fn install_dmabuf_support(
        &mut self,
        formats: Vec<Format>,
        node: Option<DrmNode>,
        importer: Rc<dyn DmabufImporter>,
    ) {
        if formats.is_empty() {
            tracing::warn!("renderer advertises no dmabuf formats; zwp_linux_dmabuf_v1 disabled");
            return;
        }
        let feedback = node.and_then(|node| match dmabuf_feedback(node.dev_id(), &formats) {
            Ok(feedback) => Some((node, feedback)),
            Err(error) => {
                tracing::warn!(
                    %error,
                    "failed to build dmabuf feedback; falling back to dmabuf v3"
                );
                None
            }
        });
        match feedback {
            Some((node, feedback)) => {
                self.dmabuf_node = Some(node);
                let _ = self
                    .dmabuf_state
                    .create_global_with_default_feedback::<Self>(&self.display_handle, &feedback);
                tracing::info!(
                    main_device = node.dev_id(),
                    formats = formats.len(),
                    "advertised zwp_linux_dmabuf_v1 with default feedback (XWayland DRI3 enabled)"
                );
            }
            None => {
                let _ = self
                    .dmabuf_state
                    .create_global::<Self>(&self.display_handle, formats.clone());
                tracing::info!(
                    formats = formats.len(),
                    "advertised zwp_linux_dmabuf_v1 v3 (no DRM render node feedback)"
                );
            }
        }
        self.dmabuf_importer = Some(importer);
    }

    fn init_wayland_listener(
        display: Display<FoxycatWm>,
        event_loop: &mut EventLoop<Self>,
    ) -> OsString {
        let listening_socket =
            ListeningSocketSource::new_auto().expect("failed to create Wayland listening socket");
        let socket_name = listening_socket.socket_name().to_os_string();

        let loop_handle = event_loop.handle();
        loop_handle
            .insert_source(listening_socket, move |client_stream, _, state| {
                if let Err(error) = state
                    .display_handle
                    .insert_client(client_stream, Arc::new(ClientState::default()))
                {
                    tracing::warn!(?error, "failed to insert Wayland client");
                }
            })
            .expect("failed to init Wayland socket source");

        loop_handle
            .insert_source(
                Generic::new(display, Interest::READ, Mode::Level),
                |_, display, state| {
                    // Safety: the display is owned by the compositor state and not dropped here.
                    unsafe {
                        display
                            .get_mut()
                            .dispatch_clients(state)
                            .expect("failed to dispatch Wayland clients");
                    }
                    let _ = state.display_handle.flush_clients();
                    Ok(PostAction::Continue)
                },
            )
            .expect("failed to init Wayland display source");

        socket_name
    }

    /// Returns the topmost managed window under `pos` with its frame origin
    /// and decoration/content hit test.
    pub(crate) fn decoration_target_at(
        &self,
        pos: Point<f64, Logical>,
    ) -> Option<(ManagedWindow, Point<i32, Logical>, FrameHit)> {
        let (window, origin) = self.space.element_under(pos)?;
        let local = pos - origin.to_f64();
        let hit = window.hit_test(local);
        Some((window.clone(), origin, hit))
    }

    pub fn surface_under(
        &self,
        pos: Point<f64, Logical>,
    ) -> Option<(FocusTarget, Point<f64, Logical>)> {
        if self.session_locked() {
            return self.surface_under_locked(pos);
        }
        // Overlay/top layer surfaces sit above normal windows.
        if let Some(target) = self.top_layer_target_at(pos) {
            return Some((FocusTarget::WlSurface(target.surface), target.origin));
        }
        if let Some(under) = self.window_surface_under(pos) {
            return Some(under);
        }
        // Bottom/background layer surfaces sit below normal windows.
        self.bottom_layer_target_at(pos)
            .map(|target| (FocusTarget::WlSurface(target.surface), target.origin))
    }

    fn window_surface_under(
        &self,
        pos: Point<f64, Logical>,
    ) -> Option<(FocusTarget, Point<f64, Logical>)> {
        let (window, origin) = self.space.element_under(pos)?;
        let local = pos - origin.to_f64();
        let hit = window.hit_test(local);
        if hit != FrameHit::Content {
            return None;
        }
        if let Some(x11) = window.x11_surface() {
            x11.wl_surface()?;
            let content_origin =
                Point::from((origin.x, origin.y + window.titlebar_height())).to_f64();
            return Some((FocusTarget::X11Surface(x11.clone()), content_origin));
        }
        window
            .surface_under_content(local)
            .map(|(surface, point)| (FocusTarget::WlSurface(surface), (point + origin).to_f64()))
    }

    pub(crate) fn cursor_icon(&self) -> CursorIcon {
        self.cursor_icon
    }

    pub(crate) fn cursor_visible(&self) -> bool {
        self.cursor_visible
    }

    /// Recomputes the effective pointer cursor from compositor grabs,
    /// server-side decoration hit tests, and the focused client's requested
    /// cursor shape.
    pub(crate) fn refresh_pointer_cursor(&mut self) {
        let Some(pointer) = self.seat.get_pointer() else {
            return;
        };
        let position = pointer.current_location();
        let grabbed = pointer.is_grabbed();
        if !grabbed {
            self.grab_cursor = None;
        }
        let (icon, visible) = if self.session_locked() {
            (CursorIcon::Default, true)
        } else if let Some(icon) = self.grab_cursor {
            (icon, true)
        } else if self.top_layer_target_at(position).is_some() {
            (self.client_cursor_icon, self.client_cursor_visible)
        } else if let Some((_window, _origin, hit)) = self.decoration_target_at(position) {
            match hit {
                FrameHit::Resize(edges) => (cursor::resize_cursor(edges), true),
                FrameHit::Button(_) | FrameHit::Titlebar => (CursorIcon::Default, true),
                FrameHit::Content => (self.client_cursor_icon, self.client_cursor_visible),
            }
        } else if self.bottom_layer_target_at(position).is_some() {
            (self.client_cursor_icon, self.client_cursor_visible)
        } else {
            (CursorIcon::Default, true)
        };
        self.cursor_icon = icon;
        self.cursor_visible = visible;
    }

    /// Updates hovered decoration buttons for pointer motion.
    pub(crate) fn update_decoration_hover(&self, pos: Point<f64, Logical>) {
        let target = self.decoration_target_at(pos);
        for entry in &self.toplevels {
            let hovered = match &target {
                Some((window, _, FrameHit::Button(button))) if window == &entry.window => {
                    Some(*button)
                }
                _ => None,
            };
            entry.window.set_hovered(hovered);
        }
    }

    /// Re-syncs registry locations from the space after compositor-initiated
    /// moves/resizes.
    pub(crate) fn sync_toplevel_locations(&mut self) {
        for entry in &mut self.toplevels {
            if let Some(location) = self.space.element_location(&entry.window) {
                entry.location = location;
            }
        }
    }

    pub(crate) fn update_toplevel_location(
        &mut self,
        window: &ManagedWindow,
        location: Point<i32, Logical>,
    ) {
        if let Some(entry) = self
            .toplevels
            .iter_mut()
            .find(|entry| entry.window == *window)
        {
            entry.location = location;
        }
        if let Some(x11) = window.x11_surface() {
            let titlebar = window.titlebar_height();
            let content_location = Point::from((location.x, location.y + titlebar));
            let content_size = window.content_size();
            if let Err(error) = x11.configure(Some(Rectangle::new(content_location, content_size)))
            {
                tracing::warn!(
                    ?error,
                    window = x11.window_id(),
                    "failed to configure X11 move"
                );
            }
            window.sync_content_size();
        }
    }

    // ---------------------------------------------------------------------
    // IPC / output sync
    // ---------------------------------------------------------------------

    pub fn ipc_upsert_output(&self, width: i32, height: i32) {
        self.ipc_upsert_output_info(IpcOutputInfo {
            id: 1,
            name: "winit".to_owned(),
            primary: true,
            logical_width: width.max(0) as u32,
            logical_height: height.max(0) as u32,
            scale: 1.0,
        });
    }

    pub fn ipc_upsert_output_info(&self, info: IpcOutputInfo) {
        if let Some(handle) = &self.ipc_handle {
            handle.upsert_output(info);
        }
    }

    pub fn ipc_remove_output_id(&self, id: u64) {
        if let Some(handle) = &self.ipc_handle {
            handle.remove_output(id);
        }
    }

    fn output_work_area(&self, output: &Output) -> Option<Rectangle<i32, Logical>> {
        let geometry = self.space.output_geometry(output)?;
        let zone = layer_map_for_output(output).non_exclusive_zone();
        Some(Rectangle::new(geometry.loc + zone.loc, zone.size))
    }

    fn work_area(&self) -> Option<Rectangle<i32, Logical>> {
        let output = self.space.outputs().next()?.clone();
        self.output_work_area(&output)
    }

    pub(crate) fn work_area_for_window(
        &self,
        window: &ManagedWindow,
    ) -> Option<Rectangle<i32, Logical>> {
        let frame = self.space.element_geometry(window)?;
        let output = self
            .space
            .outputs()
            .find(|output| {
                self.space
                    .output_geometry(output)
                    .is_some_and(|geometry| geometry.overlaps(frame))
            })
            .cloned();
        match output {
            Some(output) => self.output_work_area(&output),
            None => self.work_area(),
        }
    }

    /// Clamps a floating window's frame origin to the work area so its
    /// titlebar/controls cannot be dragged behind the panel or off-screen.
    pub(crate) fn clamp_window_location(
        &self,
        window: &ManagedWindow,
        desired: Point<i32, Logical>,
    ) -> Point<i32, Logical> {
        let Some(area) = self
            .work_area_for_window(window)
            .or_else(|| self.work_area())
        else {
            return desired;
        };
        clamp_location_to_area(area, window.frame_size(), desired)
    }

    pub(crate) fn toplevel_id_for_surface(&self, surface: &WlSurface) -> Option<u64> {
        self.toplevels
            .iter()
            .find(|entry| {
                entry
                    .window
                    .toplevel()
                    .is_some_and(|toplevel| toplevel.wl_surface() == surface)
            })
            .map(|entry| entry.id)
    }

    pub(crate) fn output_under_pointer(&self) -> Option<Output> {
        if let Some(pointer) = self.seat.get_pointer() {
            let position = pointer.current_location();
            if let Some(output) = self.space.outputs().find(|output| {
                self.space
                    .output_geometry(output)
                    .is_some_and(|geometry| geometry.to_f64().contains(position))
            }) {
                return Some(output.clone());
            }
        }
        self.space.outputs().next().cloned()
    }

    pub(crate) fn output_bounds(&self) -> Option<Rectangle<i32, Logical>> {
        self.space
            .outputs()
            .filter_map(|output| self.space.output_geometry(output))
            .reduce(|a, b| a.merge(b))
    }

    /// Moves windows located on `removed` output onto a remaining output.
    /// Must be called before `Space::unmap_output` removes the output.
    pub(crate) fn relocate_windows_from_output(&mut self, removed: &Output) {
        let Some(removed_geometry) = removed.current_mode().map(|mode| {
            let transform = removed.current_transform();
            let scale = removed.current_scale().fractional_scale();
            let location = removed.current_location();
            Rectangle::new(
                location,
                transform
                    .transform_size(mode.size)
                    .to_f64()
                    .to_logical(scale)
                    .to_i32_ceil(),
            )
        }) else {
            return;
        };
        let Some(target) = self
            .space
            .outputs()
            .find(|output| *output != removed)
            .cloned()
        else {
            return;
        };
        let Some(target_area) = self
            .output_work_area(&target)
            .or_else(|| self.space.output_geometry(&target))
        else {
            return;
        };

        let mut moved = Vec::new();
        for entry in &self.toplevels {
            let frame = Rectangle::new(entry.location, entry.window.frame_size());
            let center = Point::from((
                frame.loc.x + frame.size.w / 2,
                frame.loc.y + frame.size.h / 2,
            ));
            if !removed_geometry.contains(center) && !removed_geometry.overlaps(frame) {
                continue;
            }
            moved.push((entry.id, entry.window.clone(), entry.layout));
        }
        if moved.is_empty() {
            return;
        }
        for (index, (id, window, layout)) in moved.into_iter().enumerate() {
            let offset_x = (index as i32 % 6) * 32;
            let offset_y = (index as i32 % 4) * 32;
            let frame_size = window.frame_size();
            let max_x =
                (target_area.loc.x + target_area.size.w - frame_size.w).max(target_area.loc.x);
            let max_y =
                (target_area.loc.y + target_area.size.h - frame_size.h).max(target_area.loc.y);
            let new_location = Point::from((
                (target_area.loc.x + 40 + offset_x).clamp(target_area.loc.x, max_x),
                (target_area.loc.y + 40 + offset_y).clamp(target_area.loc.y, max_y),
            ));
            if let Some(entry) = self.toplevels.iter_mut().find(|entry| entry.id == id) {
                entry.location = new_location;
            }
            let mapped = self.space.element_location(&window).is_some();
            if mapped {
                self.space.map_element(window.clone(), new_location, false);
            }
            match layout {
                WindowLayout::Floating => {}
                WindowLayout::Maximized => {
                    if let Some(entry) = self.toplevels.iter_mut().find(|entry| entry.id == id) {
                        entry.layout = WindowLayout::Maximized;
                    }
                    self.configure_layout(
                        id,
                        WindowLayout::Maximized,
                        Some(target_area.loc),
                        Some(target_area.size),
                    );
                }
                WindowLayout::SnappedLeft | WindowLayout::SnappedRight => {
                    let half = (target_area.size.w / 2).max(1);
                    let left = matches!(layout, WindowLayout::SnappedLeft);
                    let location = if left {
                        target_area.loc
                    } else {
                        Point::from((target_area.loc.x + half, target_area.loc.y))
                    };
                    let size = Size::from((half, target_area.size.h));
                    if let Some(entry) = self.toplevels.iter_mut().find(|entry| entry.id == id) {
                        entry.layout = layout;
                    }
                    self.configure_layout(id, layout, Some(location), Some(size));
                }
            }
        }
        self.sync_toplevel_locations();
    }

    fn apply_workspace_diff(&self, diff: &WorkspaceDiff) {
        if let Some(handle) = &self.ipc_handle {
            for id in &diff.removed {
                handle.remove_workspace(*id);
            }
            for workspace in &diff.updated {
                handle.upsert_workspace(workspace.clone());
            }
        }
    }

    fn window_identity(window: &Window) -> (String, String) {
        if let Some(x11) = window.x11_surface() {
            let app_id = {
                let class = x11.class();
                if class.is_empty() {
                    x11.instance()
                } else {
                    class
                }
            };
            return (app_id, x11.title());
        }
        let Some(toplevel) = window.toplevel() else {
            return (String::new(), String::new());
        };
        let surface = toplevel.wl_surface();
        with_states(surface, |states| {
            match states.data_map.get::<XdgToplevelSurfaceData>() {
                Some(data) => {
                    let guard = data.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                    (
                        guard.app_id.clone().unwrap_or_default(),
                        guard.title.clone().unwrap_or_default(),
                    )
                }
                None => (String::new(), String::new()),
            }
        })
    }

    pub(crate) fn toplevel_info(entry: &ToplevelEntry) -> IpcToplevelInfo {
        let (app_id, title) = Self::window_identity(&entry.window);
        IpcToplevelInfo {
            id: entry.id,
            app_id,
            title,
            workspace_id: Some(entry.workspace_id),
        }
    }

    // ---------------------------------------------------------------------
    // Window lifecycle and focus
    // ---------------------------------------------------------------------

    fn next_window_location(&self) -> Point<i32, Logical> {
        self.next_window_location_for_size(Size::from((200, 150)))
    }

    pub(crate) fn next_window_location_for_size(
        &self,
        window_size: Size<i32, Logical>,
    ) -> Point<i32, Logical> {
        let index = self.next_toplevel_id.saturating_sub(1) as i32;
        let base = self
            .output_under_pointer()
            .and_then(|output| self.output_work_area(&output))
            .unwrap_or_else(|| Rectangle::new((0, 0).into(), (1280, 700).into()));
        let max_x = base.loc.x + (base.size.w - window_size.w).max(0);
        let max_y = base.loc.y + (base.size.h - window_size.h).max(0);
        Point::from((
            (base.loc.x + 80 + (index % 6) * 32).clamp(base.loc.x, max_x),
            (base.loc.y + 60 + (index % 4) * 32).clamp(base.loc.y, max_y),
        ))
    }

    pub(crate) fn decorations_arc(&self) -> Arc<Decorations> {
        self.decorations.clone()
    }

    pub(crate) fn register_toplevel(&mut self, surface: XdgToplevelSurface) {
        let window = ManagedWindow::new(
            Window::new_wayland_window(surface),
            self.decorations.clone(),
        );
        let location = self.next_window_location();
        self.insert_managed_window(window, location);
    }

    pub(crate) fn insert_managed_window(
        &mut self,
        window: ManagedWindow,
        location: Point<i32, Logical>,
    ) -> u64 {
        let id = self.next_toplevel_id;
        self.next_toplevel_id += 1;

        let (workspace_id, workspace_diff) = self.workspaces.window_added_to_active();
        self.apply_workspace_diff(&workspace_diff);

        self.space.map_element(window.clone(), location, false);
        let entry = ToplevelEntry {
            id,
            window,
            workspace_id,
            location,
            restore_location: None,
            restore_size: None,
            layout: WindowLayout::Floating,
        };
        let (_, title) = Self::window_identity(&entry.window);
        entry.window.set_title(title);
        let info = Self::toplevel_info(&entry);
        self.toplevels.push(entry);
        if let Some(handle) = &self.ipc_handle {
            handle.upsert_toplevel(info);
        }

        let serial = SERIAL_COUNTER.next_serial();
        self.set_focus_by_id(Some(id), serial);
        id
    }

    pub(crate) fn on_toplevel_identity_changed(&mut self, surface: &WlSurface) {
        let Some(position) = self.toplevels.iter().position(|entry| {
            entry
                .window
                .toplevel()
                .is_some_and(|t| t.wl_surface() == surface)
        }) else {
            return;
        };
        let (_, title) = Self::window_identity(&self.toplevels[position].window);
        self.toplevels[position].window.set_title(title);
        let info = Self::toplevel_info(&self.toplevels[position]);
        if let Some(handle) = &self.ipc_handle {
            handle.upsert_toplevel(info);
        }
    }

    /// Called when a client requests `zxdg_toplevel_decoration_v1` or asks for
    /// a mode. FoxyCat prefers server-side decorations when the client requests
    /// server-side or leaves the preference unset, and honors client-side
    /// requests so clients that draw their own decorations (for example Chrome)
    /// do not render a double titlebar (`SPEC-WM-001` FR-WM-011).
    pub(crate) fn apply_decoration_mode(
        &mut self,
        toplevel: &XdgToplevelSurface,
        requested_mode: Option<zxdg_toplevel_decoration_v1::Mode>,
    ) {
        let surface = toplevel.wl_surface();
        let chosen_mode = chosen_decoration_mode(requested_mode);
        let server_side = chosen_mode == zxdg_toplevel_decoration_v1::Mode::ServerSide;
        if let Some(entry) = self.toplevels.iter().find(|entry| {
            entry
                .window
                .toplevel()
                .is_some_and(|t| t.wl_surface() == surface)
        }) {
            let was_server_side = entry.window.server_side();
            entry.window.set_server_side(server_side);
            entry.window.sync_content_size();
            if was_server_side != server_side {
                tracing::info!(
                    toplevel_id = entry.id,
                    requested_mode = ?requested_mode,
                    chosen_mode = ?chosen_mode,
                    "xdg-decoration negotiated"
                );
            }
        }
        if let Some(mode) = requested_mode {
            tracing::debug!(
                ?mode,
                chosen_mode = ?chosen_mode,
                "client requested decoration mode"
            );
        }
        toplevel.with_pending_state(|state| {
            state.decoration_mode = Some(chosen_mode);
        });
        let initial_configure_sent = with_states(surface, |states| {
            states
                .data_map
                .get::<XdgToplevelSurfaceData>()
                .map(|data| data.lock().unwrap().initial_configure_sent)
                .unwrap_or(false)
        });
        // Defer the initial decoration configure until the client states its
        // preference or commits the surface (which sends the initial xdg
        // configure containing the pending decoration mode). This avoids a
        // transient server-side configure before a client-side request.
        if requested_mode.is_some() || initial_configure_sent {
            toplevel.send_pending_configure();
        }
    }

    pub(crate) fn on_toplevel_destroyed(&mut self, surface: &WlSurface) {
        let Some(position) = self.toplevels.iter().position(|entry| {
            entry
                .window
                .toplevel()
                .is_some_and(|t| t.wl_surface() == surface)
        }) else {
            return;
        };
        self.remove_toplevel_at(position);
    }

    pub(crate) fn remove_managed_window(&mut self, window: &ManagedWindow) {
        let Some(position) = self
            .toplevels
            .iter()
            .position(|entry| entry.window == *window)
        else {
            return;
        };
        self.remove_toplevel_at(position);
    }

    fn remove_toplevel_at(&mut self, position: usize) {
        if self.focus_switcher.is_some() {
            self.focus_switcher = None;
            self.broadcast_focus_switcher();
        }
        let entry = self.toplevels.remove(position);
        self.space.unmap_elem(&entry.window);
        self.focus_history.retain(|id| *id != entry.id);
        self.minimized.remove(&entry.id);

        if self.focused_toplevel == Some(entry.id) {
            let serial = SERIAL_COUNTER.next_serial();
            self.set_focus_by_id(None, serial);
        }
        if let Some(handle) = &self.ipc_handle {
            handle.remove_toplevel(entry.id);
        }

        let old_active = self.workspaces.active_id();
        let workspace_diff = self.workspaces.on_window_removed(entry.workspace_id);
        self.apply_workspace_diff(&workspace_diff);
        if self.workspaces.active_id() != old_active {
            self.sync_space_visibility();
            if self.focused_toplevel.is_some() {
                let serial = SERIAL_COUNTER.next_serial();
                self.set_focus_by_id(None, serial);
            }
        }
    }

    /// Focuses and raises the managed window owning `surface`, switching to
    /// its workspace if needed (used by xdg_activation).
    pub(crate) fn activate_surface(&mut self, surface: &WlSurface) {
        if self.focus_switcher.is_some() {
            self.finish_focus_switcher(false);
        }
        if let Some(entry) = self.toplevels.iter().find(|entry| {
            entry
                .window
                .target_wl_surface()
                .as_ref()
                .is_some_and(|s| s == surface)
        }) {
            let id = entry.id;
            let workspace_id = entry.workspace_id;
            let window = entry.window.clone();
            if workspace_id != self.workspaces.active_id() {
                let _ = self.activate_workspace(workspace_id);
            }
            let serial = SERIAL_COUNTER.next_serial();
            self.set_focus_by_id(Some(id), serial);
            if self.space.element_location(&window).is_some() {
                self.space.raise_element(&window, true);
            }
        } else if let Some(window) = self
            .override_windows
            .values()
            .find(|window| window.target_wl_surface().as_ref() == Some(surface))
            .cloned()
        {
            self.space.raise_element(&window, true);
        }
    }

    /// Updates activated window states, MRU focus history, and IPC focus
    /// state for `toplevel_id` without assigning keyboard focus. Returns
    /// `None` for an unknown toplevel id, otherwise the window focus target
    /// (if any) for `toplevel_id`.
    pub(crate) fn apply_toplevel_focus_state(
        &mut self,
        toplevel_id: Option<u64>,
    ) -> Option<Option<FocusTarget>> {
        if let Some(id) = toplevel_id {
            let index = self.toplevels.iter().position(|entry| entry.id == id)?;
            if self.minimized.remove(&id) {
                let window = self.toplevels[index].window.clone();
                let location = self.toplevels[index].location;
                if let Some(x11) = window.x11_surface()
                    && let Err(error) = x11.set_suspended(false)
                {
                    tracing::warn!(
                        ?error,
                        window = x11.window_id(),
                        "failed to unminimize X11 window"
                    );
                }
                if self.toplevels[index].workspace_id == self.workspaces.active_id()
                    && self.space.element_location(&window).is_none()
                {
                    self.space.map_element(window, location, false);
                }
            }
        }
        let focus_target = toplevel_id.and_then(|id| {
            self.toplevels
                .iter()
                .find(|entry| entry.id == id)
                .and_then(|entry| entry.window.focus_target())
        });

        let mut changed_windows = Vec::new();
        for entry in &self.toplevels {
            let active = Some(entry.id) == toplevel_id;
            if entry.window.set_activated(active) {
                changed_windows.push(entry.window.clone());
            }
        }
        for window in changed_windows {
            if let Some(toplevel) = window.toplevel() {
                toplevel.send_pending_configure();
            }
        }
        if let Some(id) = toplevel_id {
            self.focus_history.retain(|existing| *existing != id);
            self.focus_history.insert(0, id);
        }
        if self.focused_toplevel != toplevel_id {
            self.focused_toplevel = toplevel_id;
            if let Some(handle) = &self.ipc_handle {
                handle.set_focus(toplevel_id);
            }
        }
        Some(focus_target)
    }

    /// Updates keyboard focus, activated window states, and IPC focus state.
    /// Focusing a minimized toplevel restores (remaps) it when its workspace
    /// is active. Updates the MRU focus history. Layer-shell focus priority
    /// (FR-WM-012) keeps exclusive layer surfaces focused while mapped; an
    /// on-demand layer surface loses focus when a window/empty area is
    /// explicitly focused.
    pub(crate) fn set_focus_by_id(&mut self, toplevel_id: Option<u64>, serial: Serial) -> bool {
        if self.session_locked() {
            return false;
        }
        let Some(window_target) = self.apply_toplevel_focus_state(toplevel_id) else {
            return false;
        };
        if self
            .layer_keyboard_focus
            .as_ref()
            .is_some_and(|focus| !focus.forced)
        {
            self.layer_keyboard_focus = None;
        }
        if let Some(focus) = self.layer_keyboard_focus.as_mut()
            && let Some(id) = toplevel_id
        {
            focus.restore_toplevel = Some(id);
        }
        let keyboard_target = match &self.layer_keyboard_focus {
            Some(focus) if focus.forced => Some(FocusTarget::WlSurface(focus.surface.clone())),
            _ => window_target,
        };
        if let Some(keyboard) = self.seat.get_keyboard()
            && keyboard.current_focus().as_ref() != keyboard_target.as_ref()
        {
            keyboard.set_focus(self, keyboard_target, serial);
        }
        true
    }

    pub(crate) fn focus_window(&mut self, window: &ManagedWindow, serial: Serial) {
        if self.focus_switcher.is_some() {
            self.finish_focus_switcher(false);
        }
        let Some(id) = self
            .toplevels
            .iter()
            .find(|entry| entry.window == *window)
            .map(|entry| entry.id)
        else {
            return;
        };
        self.space.raise_element(window, true);
        self.set_focus_by_id(Some(id), serial);
    }

    pub(crate) fn freeze_titlebar_hover(&self, window: &ManagedWindow) {
        window.set_hovered(None);
    }

    // ---------------------------------------------------------------------
    // Workspaces and IPC command handling
    // ---------------------------------------------------------------------

    fn sync_space_visibility(&mut self) {
        let active = self.workspaces.active_id();
        let updates: Vec<(u64, ManagedWindow, Point<i32, Logical>, bool)> = self
            .toplevels
            .iter()
            .map(|entry| {
                (
                    entry.id,
                    entry.window.clone(),
                    entry.location,
                    entry.workspace_id == active,
                )
            })
            .collect();
        for (id, window, location, visible) in updates {
            let mapped = self.space.element_location(&window).is_some();
            let should_map = visible && !self.minimized.contains(&id);
            if should_map && !mapped {
                self.space.map_element(window, location, false);
            } else if !should_map && mapped {
                self.space.unmap_elem(&window);
            }
        }
    }

    fn activate_workspace(&mut self, workspace_id: u64) -> Result<(), WorkspaceError> {
        if self.focus_switcher.is_some() && workspace_id != self.workspaces.active_id() {
            self.finish_focus_switcher(false);
        }
        let diff = self.workspaces.activate_workspace(workspace_id)?;
        if diff.is_empty() {
            return Ok(());
        }
        self.apply_workspace_diff(&diff);
        self.sync_space_visibility();
        let focused_visible = match self.focused_toplevel {
            Some(id) => self
                .toplevels
                .iter()
                .any(|entry| entry.id == id && entry.workspace_id == workspace_id),
            None => true,
        };
        if !focused_visible {
            let serial = SERIAL_COUNTER.next_serial();
            self.set_focus_by_id(None, serial);
        }
        Ok(())
    }

    fn focus_toplevel_command(&mut self, toplevel_id: u64, request_id: u64) -> Response {
        if self.focus_switcher.is_some() {
            self.finish_focus_switcher(false);
        }
        let Some((workspace_id, window)) = self
            .toplevels
            .iter()
            .find(|entry| entry.id == toplevel_id)
            .map(|entry| (entry.workspace_id, entry.window.clone()))
        else {
            return Response::error(
                request_id,
                error_codes::INVALID_ID,
                format!("unknown toplevel id {toplevel_id}"),
            );
        };
        if workspace_id != self.workspaces.active_id()
            && let Err(error) = self.activate_workspace(workspace_id)
        {
            return Response::error(request_id, error_codes::INVALID_ID, error.to_string());
        }
        let serial = SERIAL_COUNTER.next_serial();
        self.set_focus_by_id(Some(toplevel_id), serial);
        if self.space.element_location(&window).is_some() {
            self.space.raise_element(&window, true);
        }
        Response::ok(request_id)
    }

    fn close_toplevel_id(&self, toplevel_id: u64) -> bool {
        let Some(entry) = self.toplevels.iter().find(|entry| entry.id == toplevel_id) else {
            return false;
        };
        entry.window.request_close();
        true
    }

    // ---------------------------------------------------------------------
    // Live configuration reload (FR-WM-024)
    // ---------------------------------------------------------------------

    fn try_apply_keyboard_config(&mut self, settings: &crate::config::ResolvedKeyboard) -> bool {
        let Some(keyboard) = self.seat.get_keyboard() else {
            return false;
        };
        let xkb_config = XkbConfig {
            rules: "",
            model: "",
            layout: &settings.layout,
            variant: &settings.variant,
            options: settings.options.clone(),
        };
        match keyboard.set_xkb_config(self, xkb_config) {
            Ok(()) => true,
            Err(error) => {
                tracing::warn!(
                    ?error,
                    layout = %settings.layout,
                    variant = %settings.variant,
                    "failed to apply keyboard configuration"
                );
                false
            }
        }
    }

    /// Handles `SIGHUP`: reloads `wm.toml` through `foxycat-config`, applies
    /// `[input.keyboard]` and `[keybindings]` live, keeps runtime-only
    /// `renderer`/`outputs` values with informational diagnostics when they
    /// differ, and never terminates the compositor (FR-WM-024).
    pub fn reload_config(&mut self) {
        let loaded = load_and_log::<WmConfig>(&LoadOptions::for_schema::<WmConfig>());
        let mut plan = WmConfig::plan_reload(&self.config, &loaded.config);

        if loaded.used_defaults {
            tracing::warn!(
                "reloaded WM configuration contains errors; built-in defaults applied to live settings"
            );
        }
        if plan.renderer_changed {
            tracing::info!(
                current = ?self.config.renderer,
                reloaded = ?loaded.config.renderer,
                "renderer changes cannot be applied live; keeping current runtime renderer"
            );
        }
        if plan.outputs_changed {
            tracing::info!(
                current = self.config.outputs.len(),
                reloaded = loaded.config.outputs.len(),
                "output configuration changes cannot be applied live; keeping current runtime outputs"
            );
        }

        if plan.keyboard_changed {
            if self.try_apply_keyboard_config(&plan.keyboard) {
                tracing::info!(
                    layout = %plan.keyboard.layout,
                    variant = %plan.keyboard.variant,
                    "applied reloaded keyboard configuration"
                );
            } else {
                let fallback = WmConfig::default().resolved_keyboard();
                if self.try_apply_keyboard_config(&fallback) {
                    tracing::warn!(
                        layout = %fallback.layout,
                        variant = %fallback.variant,
                        "reloaded keyboard configuration rejected; fell back to built-in defaults"
                    );
                    plan.effective.input.keyboard = WmConfig::default().input.keyboard;
                } else {
                    tracing::warn!(
                        "reloaded keyboard configuration rejected and built-in defaults failed; keeping previous keyboard configuration"
                    );
                    plan.effective.input.keyboard = self.config.input.keyboard.clone();
                }
            }
        }

        let applied_keybindings = plan.applied_keybindings;
        let used_defaults = loaded.used_defaults;
        self.keybindings = plan.effective.compiled_keybindings();
        self.config = plan.effective;
        let effective_keyboard = self.config.resolved_keyboard();
        tracing::info!(
            used_defaults,
            keybindings = applied_keybindings,
            keyboard_layout = %effective_keyboard.layout,
            keyboard_variant = %effective_keyboard.variant,
            "reloaded WM configuration"
        );
    }

    /// Returns true while any live surface currently holds an idle inhibitor
    /// (`zwp_idle_inhibit_manager_v1`, FR-WM-009). Dead surfaces are pruned.
    pub fn idle_inhibited(&mut self) -> bool {
        self.idle_inhibitors
            .retain(|surface, count| *count > 0 && surface.alive());
        !self.idle_inhibitors.is_empty()
    }

    // ---------------------------------------------------------------------
    // Keybindings and window-management actions
    // ---------------------------------------------------------------------

    /// Handles a pressed key against configured keybindings. Returns true when
    /// the key was consumed by a compositor action.
    pub(crate) fn handle_keyboard_key(
        &mut self,
        modifiers: Modifiers,
        key_names: &[String],
        pressed: bool,
    ) -> bool {
        if !pressed {
            if self.focus_switcher.is_some() && !modifiers.alt {
                self.finish_focus_switcher(false);
            }
            return false;
        }
        if self.focus_switcher.is_some()
            && key_names
                .iter()
                .any(|name| name.eq_ignore_ascii_case("Escape"))
        {
            self.finish_focus_switcher(true);
            return true;
        }
        let Some(action) = self
            .keybindings
            .iter()
            .find(|binding| binding.chord.matches(modifiers, key_names))
            .map(|binding| binding.action)
        else {
            return false;
        };
        if self.focus_switcher.is_some()
            && !matches!(
                action,
                KeyAction::CycleNextWindow | KeyAction::CyclePrevWindow
            )
        {
            self.finish_focus_switcher(false);
        }
        self.perform_key_action(action);
        true
    }

    fn perform_key_action(&mut self, action: KeyAction) {
        match action {
            KeyAction::SpawnTerminal => self.spawn_app("foxycat-terminal", &[]),
            KeyAction::SpawnFiles => self.spawn_app("foxycat-files", &[]),
            KeyAction::ToggleLauncher => self.spawn_app("foxycat-shell", &["--toggle-launcher"]),
            KeyAction::LockSession => self.spawn_app("foxycat-shell", &["--lock"]),
            KeyAction::CycleNextWindow => self.cycle_focus(false),
            KeyAction::CyclePrevWindow => self.cycle_focus(true),
            KeyAction::CloseWindow => {
                if let Some(id) = self.focused_toplevel {
                    self.close_toplevel_id(id);
                }
            }
            KeyAction::WorkspaceNext => self.activate_workspace_relative(true),
            KeyAction::WorkspacePrev => self.activate_workspace_relative(false),
            KeyAction::MoveWindowToNextWorkspace => self.move_focused_to_adjacent_workspace(true),
            KeyAction::MoveWindowToPrevWorkspace => self.move_focused_to_adjacent_workspace(false),
            KeyAction::SnapLeft => self.snap_focused(true),
            KeyAction::SnapRight => self.snap_focused(false),
            KeyAction::ToggleMaximize => self.toggle_maximize_focused(),
            KeyAction::RestoreOrMinimize => self.restore_or_minimize_focused(),
            KeyAction::VolumeDown => self.spawn_app("foxycat-shell", &["--volume-down"]),
            KeyAction::VolumeUp => self.spawn_app("foxycat-shell", &["--volume-up"]),
            KeyAction::VolumeMute => self.spawn_app("foxycat-shell", &["--volume-mute"]),
            KeyAction::BrightnessDown => self.spawn_app("foxycat-shell", &["--brightness-down"]),
            KeyAction::BrightnessUp => self.spawn_app("foxycat-shell", &["--brightness-up"]),
        }
    }

    fn spawn_app(&mut self, program: &str, args: &[&str]) {
        let mut command = ProcessCommand::new(program);
        command.args(args);
        // SIGHUP/SIGTERM/SIGINT/SIGCHLD are blocked in the compositor for
        // signalfd-based handling; restore the default mask in spawned
        // children.
        crate::lifecycle::configure_child_command(&mut command);
        match command.spawn() {
            Ok(child) => {
                tracing::info!(program, pid = child.id(), "spawned app for keybinding");
                self.lifecycle.aux_children.push(child);
            }
            Err(error) => {
                tracing::warn!(program, %error, "failed to spawn app for keybinding")
            }
        }
    }

    fn active_workspace_candidates(&self) -> Vec<u64> {
        let active = self.workspaces.active_id();
        let ids: Vec<u64> = self
            .toplevels
            .iter()
            .filter(|entry| entry.workspace_id == active)
            .map(|entry| entry.id)
            .collect();
        let mut order: Vec<u64> = self
            .focus_history
            .iter()
            .copied()
            .filter(|id| ids.contains(id))
            .collect();
        let mut remaining: Vec<u64> = ids.into_iter().filter(|id| !order.contains(id)).collect();
        remaining.sort_unstable();
        order.extend(remaining);
        order
    }

    fn cycle_focus(&mut self, reverse: bool) {
        let mut candidates = self.active_workspace_candidates();
        if candidates.is_empty() {
            self.finish_focus_switcher(false);
            return;
        }
        if self.focus_switcher.is_none() {
            if let Some(current) = self.focused_toplevel
                && let Some(position) = candidates.iter().position(|id| *id == current)
            {
                let current = candidates.remove(position);
                candidates.insert(0, current);
            }
            let len = candidates.len();
            let selected_index = if self.focused_toplevel.is_none() {
                if reverse { 0 } else { len - 1 }
            } else {
                0
            };
            self.focus_switcher = Some(FocusSwitcher {
                order: candidates,
                selected_index,
                original_focus: self.focused_toplevel,
                initial_history: self.focus_history.clone(),
            });
        }
        let Some(switcher) = self.focus_switcher.as_mut() else {
            return;
        };
        // Drop candidates that vanished since the session started.
        let alive_ids: HashSet<u64> = self.toplevels.iter().map(|entry| entry.id).collect();
        let selected_id = switcher
            .order
            .get(switcher.selected_index)
            .copied()
            .filter(|id| alive_ids.contains(id));
        if switcher.order.iter().any(|id| !alive_ids.contains(id)) {
            let current_id = selected_id;
            switcher.order.retain(|id| alive_ids.contains(id));
            if switcher.order.is_empty() {
                self.finish_focus_switcher(false);
                return;
            }
            switcher.selected_index = current_id
                .and_then(|id| switcher.order.iter().position(|candidate| *candidate == id))
                .unwrap_or_else(|| switcher.selected_index.min(switcher.order.len() - 1));
        }
        let len = switcher.order.len();
        if len == 0 {
            self.finish_focus_switcher(false);
            return;
        }
        switcher.selected_index = advance_switcher_index(switcher.selected_index, len, reverse);
        let target = switcher.order[switcher.selected_index];
        let Some(entry) = self.toplevels.iter().find(|entry| entry.id == target) else {
            self.finish_focus_switcher(false);
            return;
        };
        let window = entry.window.clone();
        let serial = SERIAL_COUNTER.next_serial();
        self.set_focus_by_id(Some(target), serial);
        if self.space.element_location(&window).is_some() {
            self.space.raise_element(&window, true);
        }
        self.broadcast_focus_switcher();
    }

    fn broadcast_focus_switcher(&self) {
        let Some(handle) = &self.ipc_handle else {
            return;
        };
        let Some(switcher) = &self.focus_switcher else {
            handle.broadcast_window_switcher(false, None, Vec::new());
            return;
        };
        let toplevels: Vec<IpcToplevelInfo> = switcher
            .order
            .iter()
            .filter_map(|id| self.toplevels.iter().find(|entry| entry.id == *id))
            .map(Self::toplevel_info)
            .collect();
        let selected = switcher.order.get(switcher.selected_index).copied();
        handle.broadcast_window_switcher(true, selected, toplevels);
    }

    pub(crate) fn finish_focus_switcher(&mut self, cancel: bool) {
        let Some(switcher) = self.focus_switcher.take() else {
            return;
        };
        let alive: HashSet<u64> = self.toplevels.iter().map(|entry| entry.id).collect();
        if cancel {
            let serial = SERIAL_COUNTER.next_serial();
            if let Some(original) = switcher.original_focus.filter(|id| alive.contains(id)) {
                self.set_focus_by_id(Some(original), serial);
            } else {
                self.set_focus_by_id(None, serial);
            }
            self.focus_history = switcher
                .initial_history
                .into_iter()
                .filter(|id| alive.contains(id))
                .collect();
        } else if let Some(selected) = switcher
            .order
            .get(switcher.selected_index)
            .copied()
            .filter(|id| alive.contains(id))
        {
            if self.focused_toplevel != Some(selected) {
                let serial = SERIAL_COUNTER.next_serial();
                self.set_focus_by_id(Some(selected), serial);
            }
            let mut history = vec![selected];
            for id in switcher
                .order
                .iter()
                .copied()
                .chain(switcher.initial_history)
            {
                if id != selected && alive.contains(&id) && !history.contains(&id) {
                    history.push(id);
                }
            }
            self.focus_history = history;
        }
        self.broadcast_focus_switcher();
    }

    fn activate_workspace_relative(&mut self, forward: bool) {
        if let Some(target) = self.workspaces.adjacent_active(forward)
            && let Err(error) = self.activate_workspace(target)
        {
            tracing::warn!(%error, "workspace switch failed");
        }
    }

    fn move_focused_to_adjacent_workspace(&mut self, forward: bool) {
        let Some(id) = self.focused_toplevel else {
            return;
        };
        let Some(position) = self.toplevels.iter().position(|entry| entry.id == id) else {
            return;
        };
        let from = self.toplevels[position].workspace_id;
        if from != self.workspaces.active_id() {
            return;
        }
        let Some(target) = self.workspaces.adjacent_active(forward) else {
            return;
        };
        let diff = match self.workspaces.move_window(from, target) {
            Ok(diff) => diff,
            Err(error) => {
                tracing::warn!(%error, "moving window to workspace failed");
                return;
            }
        };
        self.toplevels[position].workspace_id = target;
        self.apply_workspace_diff(&diff);
        let info = Self::toplevel_info(&self.toplevels[position]);
        if let Some(handle) = &self.ipc_handle {
            handle.upsert_toplevel(info);
        }
        self.sync_space_visibility();
        let serial = SERIAL_COUNTER.next_serial();
        self.set_focus_by_id(Some(id), serial);
    }

    pub(crate) fn configure_layout(
        &mut self,
        id: u64,
        layout: WindowLayout,
        location: Option<Point<i32, Logical>>,
        size: Option<Size<i32, Logical>>,
    ) {
        let Some(index) = self.toplevels.iter().position(|entry| entry.id == id) else {
            return;
        };
        let window = self.toplevels[index].window.clone();
        // Frame target rect -> configure content size by subtracting the
        // server-side titlebar height (0 for CSD-only clients).
        let titlebar = window.titlebar_height();
        let content_size =
            size.map(|frame| Size::from((frame.w.max(1), (frame.h - titlebar).max(1))));
        if let Some(x11) = window.x11_surface() {
            match layout {
                WindowLayout::Floating | WindowLayout::SnappedLeft | WindowLayout::SnappedRight => {
                    if let Err(error) = x11.set_maximized(false) {
                        tracing::warn!(?error, "failed to unmaximize X11 window");
                    }
                }
                WindowLayout::Maximized => {
                    if let Err(error) = x11.set_maximized(true) {
                        tracing::warn!(?error, "failed to maximize X11 window");
                    }
                }
            }
            let frame_location = location.unwrap_or(self.toplevels[index].location);
            if location.is_some() || content_size.is_some() {
                let content_location = Point::from((frame_location.x, frame_location.y + titlebar));
                let target_content_size = content_size.unwrap_or_else(|| {
                    let frame_size = window.frame_size();
                    Size::from((frame_size.w.max(1), (frame_size.h - titlebar).max(1)))
                });
                if let Err(error) =
                    x11.configure(Some(Rectangle::new(content_location, target_content_size)))
                {
                    tracing::warn!(?error, "failed to configure X11 window layout");
                }
                window.sync_content_size();
            }
            if location.is_some() && self.space.element_location(&window).is_some() {
                self.space.map_element(window, frame_location, false);
            }
            self.toplevels[index].location = frame_location;
            return;
        }
        if let Some(toplevel) = window.toplevel() {
            toplevel.with_pending_state(|state| {
                state.states.unset(xdg_toplevel::State::Maximized);
                state.states.unset(xdg_toplevel::State::TiledLeft);
                state.states.unset(xdg_toplevel::State::TiledRight);
                state.states.unset(xdg_toplevel::State::TiledTop);
                state.states.unset(xdg_toplevel::State::TiledBottom);
                match layout {
                    WindowLayout::Floating => {
                        state.size = content_size;
                    }
                    WindowLayout::Maximized => {
                        state.states.set(xdg_toplevel::State::Maximized);
                        state.size = content_size;
                    }
                    WindowLayout::SnappedLeft => {
                        state.states.set(xdg_toplevel::State::TiledLeft);
                        state.size = content_size;
                    }
                    WindowLayout::SnappedRight => {
                        state.states.set(xdg_toplevel::State::TiledRight);
                        state.size = content_size;
                    }
                }
            });
            toplevel.send_pending_configure();
        }
        if let Some(location) = location {
            if self.space.element_location(&window).is_some() {
                self.space.map_element(window, location, false);
            }
            self.toplevels[index].location = location;
        }
    }

    pub(crate) fn restore_floating(&mut self, id: u64) {
        let Some(index) = self.toplevels.iter().position(|entry| entry.id == id) else {
            return;
        };
        let location = self.toplevels[index].restore_location.take();
        let size = self.toplevels[index].restore_size.take();
        self.toplevels[index].layout = WindowLayout::Floating;
        self.configure_layout(id, WindowLayout::Floating, location, size);
    }

    fn save_restore_geometry(&mut self, index: usize) {
        if self.toplevels[index].restore_location.is_none() {
            let location = self.toplevels[index].location;
            let size = self.toplevels[index].window.frame_size();
            self.toplevels[index].restore_location = Some(location);
            self.toplevels[index].restore_size = Some(size);
        }
    }

    pub(crate) fn maximize_toplevel(&mut self, id: u64) {
        let Some(index) = self.toplevels.iter().position(|entry| entry.id == id) else {
            return;
        };
        if self.toplevels[index].layout == WindowLayout::Maximized {
            return;
        }
        self.save_restore_geometry(index);
        let Some(area) = self.work_area_for_window(&self.toplevels[index].window) else {
            return;
        };
        self.toplevels[index].layout = WindowLayout::Maximized;
        self.configure_layout(id, WindowLayout::Maximized, Some(area.loc), Some(area.size));
    }

    pub(crate) fn unmaximize_toplevel(&mut self, id: u64) {
        let is_maximized = self
            .toplevels
            .iter()
            .find(|entry| entry.id == id)
            .is_some_and(|entry| entry.layout == WindowLayout::Maximized);
        if is_maximized {
            self.restore_floating(id);
        }
    }

    pub(crate) fn toggle_maximize_toplevel(&mut self, id: u64) {
        let Some(entry) = self.toplevels.iter().find(|entry| entry.id == id) else {
            return;
        };
        if entry.layout == WindowLayout::Maximized {
            self.unmaximize_toplevel(id);
        } else {
            self.maximize_toplevel(id);
        }
    }

    fn toggle_maximize_focused(&mut self) {
        if let Some(id) = self.focused_toplevel {
            self.toggle_maximize_toplevel(id);
        }
    }

    fn snap_focused(&mut self, left: bool) {
        let Some(id) = self.focused_toplevel else {
            return;
        };
        let Some(index) = self.toplevels.iter().position(|entry| entry.id == id) else {
            return;
        };
        let target = if left {
            WindowLayout::SnappedLeft
        } else {
            WindowLayout::SnappedRight
        };
        if self.toplevels[index].layout == target {
            self.restore_floating(id);
            return;
        }
        self.save_restore_geometry(index);
        let Some(area) = self.work_area_for_window(&self.toplevels[index].window) else {
            return;
        };
        let half = (area.size.w / 2).max(1);
        let size = Size::from((half, area.size.h));
        let location = if left {
            area.loc
        } else {
            Point::from((area.loc.x + half, area.loc.y))
        };
        self.toplevels[index].layout = target;
        self.configure_layout(id, target, Some(location), Some(size));
    }

    pub(crate) fn minimize_toplevel(&mut self, id: u64) {
        let Some(index) = self.toplevels.iter().position(|entry| entry.id == id) else {
            return;
        };
        let window = self.toplevels[index].window.clone();
        if let Some(x11) = window.x11_surface()
            && let Err(error) = x11.set_suspended(true)
        {
            tracing::warn!(
                ?error,
                window = x11.window_id(),
                "failed to minimize X11 window"
            );
        }
        self.space.unmap_elem(&window);
        self.minimized.insert(id);
        if self.focused_toplevel == Some(id) {
            let serial = SERIAL_COUNTER.next_serial();
            self.set_focus_by_id(None, serial);
        }
    }

    fn minimize_focused(&mut self) {
        if let Some(id) = self.focused_toplevel {
            self.minimize_toplevel(id);
        }
    }

    /// Applies a click on a server-side titlebar control button.
    pub(crate) fn activate_decoration_button(
        &mut self,
        window: &ManagedWindow,
        button: DecorationButton,
    ) {
        let Some(id) = self
            .toplevels
            .iter()
            .find(|entry| entry.window == *window)
            .map(|entry| entry.id)
        else {
            return;
        };
        match button {
            DecorationButton::Close => {
                self.close_toplevel_id(id);
            }
            DecorationButton::Minimize => self.minimize_toplevel(id),
            DecorationButton::Maximize => self.toggle_maximize_toplevel(id),
        }
    }

    /// Handles a double-click on the server-side titlebar.
    pub(crate) fn toggle_maximize_window(&mut self, window: &ManagedWindow) {
        if let Some(id) = self
            .toplevels
            .iter()
            .find(|entry| entry.window == *window)
            .map(|entry| entry.id)
        {
            self.toggle_maximize_toplevel(id);
        }
    }

    /// Starts compositor-side decoration dragging/resizing/titlebar clicks.
    /// Returns true when the pointer press was consumed by a decoration.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn handle_decoration_pointer_press(
        &mut self,
        window: &ManagedWindow,
        origin: Point<i32, Logical>,
        hit: FrameHit,
        pointer: &smithay::input::pointer::PointerHandle<Self>,
        button: u32,
        serial: Serial,
        time: u32,
    ) -> bool {
        const BTN_LEFT: u32 = 0x110;
        if hit == FrameHit::Content {
            return false;
        }
        if button != BTN_LEFT {
            return true;
        }
        let position = pointer.current_location();
        match hit {
            FrameHit::Button(button) => {
                self.activate_decoration_button(window, button);
                self.last_titlebar_click = None;
                self.freeze_titlebar_hover(window);
            }
            FrameHit::Resize(edges) => {
                self.last_titlebar_click = None;
                let cursor_icon = cursor::resize_cursor(edges);
                self.grab_cursor = Some(cursor_icon);
                self.cursor_icon = cursor_icon;
                self.cursor_visible = true;
                let start_data = smithay::input::pointer::GrabStartData {
                    focus: None,
                    button,
                    location: position,
                };
                let initial_rect = Rectangle::new(origin, window.frame_size());
                let grab = ResizeSurfaceGrab::start(
                    start_data,
                    window.clone(),
                    edges,
                    initial_rect,
                    window.titlebar_height(),
                );
                pointer.set_grab(self, grab, serial, smithay::input::pointer::Focus::Clear);
                pointer.button(
                    self,
                    &smithay::input::pointer::ButtonEvent {
                        button,
                        state: smithay::backend::input::ButtonState::Pressed,
                        serial,
                        time,
                    },
                );
            }
            FrameHit::Titlebar => {
                let window_id = self
                    .toplevels
                    .iter()
                    .find(|entry| entry.window == *window)
                    .map(|entry| entry.id);
                let double_click = match (window_id, self.last_titlebar_click) {
                    (Some(id), Some((last_id, last_time, last_pos))) => {
                        last_id == id
                            && time.saturating_sub(last_time) <= 500
                            && ((position.x - last_pos.x).powi(2)
                                + (position.y - last_pos.y).powi(2))
                            .sqrt()
                                < 12.0
                    }
                    _ => false,
                };
                if double_click {
                    self.last_titlebar_click = None;
                    self.toggle_maximize_window(window);
                    self.freeze_titlebar_hover(window);
                    return true;
                }
                if let Some(id) = window_id {
                    self.last_titlebar_click = Some((id, time, position));
                }
                self.grab_cursor = Some(CursorIcon::Grabbing);
                self.cursor_icon = CursorIcon::Grabbing;
                self.cursor_visible = true;
                let start_data = smithay::input::pointer::GrabStartData {
                    focus: None,
                    button,
                    location: position,
                };
                let grab = MoveSurfaceGrab {
                    start_data,
                    window: window.clone(),
                    initial_window_location: origin,
                };
                pointer.set_grab(self, grab, serial, smithay::input::pointer::Focus::Clear);
                pointer.button(
                    self,
                    &smithay::input::pointer::ButtonEvent {
                        button,
                        state: smithay::backend::input::ButtonState::Pressed,
                        serial,
                        time,
                    },
                );
            }
            FrameHit::Content => return false,
        }
        true
    }

    fn restore_or_minimize_focused(&mut self) {
        let Some(id) = self.focused_toplevel else {
            return;
        };
        let Some(index) = self.toplevels.iter().position(|entry| entry.id == id) else {
            return;
        };
        if self.toplevels[index].layout != WindowLayout::Floating {
            self.restore_floating(id);
        } else {
            self.minimize_focused();
        }
    }

    pub(crate) fn handle_ipc_command(&mut self, request_id: u64, command: Command) -> Response {
        match command {
            Command::ActivateWorkspace { workspace_id } => {
                match self.activate_workspace(workspace_id) {
                    Ok(()) => Response::ok(request_id),
                    Err(error) => {
                        Response::error(request_id, error_codes::INVALID_ID, error.to_string())
                    }
                }
            }
            Command::FocusToplevel { toplevel_id } => {
                self.focus_toplevel_command(toplevel_id, request_id)
            }
            Command::CloseToplevel { toplevel_id } => {
                if self.close_toplevel_id(toplevel_id) {
                    Response::ok(request_id)
                } else {
                    Response::error(
                        request_id,
                        error_codes::INVALID_ID,
                        format!("unknown toplevel id {toplevel_id}"),
                    )
                }
            }
            Command::Unknown(_) => {
                Response::error(request_id, error_codes::UNKNOWN_COMMAND, "unknown command")
            }
        }
    }
}

/// Data associated with a connected Wayland client.
#[derive(Default)]
pub struct ClientState {
    pub compositor_state: CompositorClientState,
}

impl ClientData for ClientState {
    fn initialized(&self, _client_id: ClientId) {}
    fn disconnected(&self, _client_id: ClientId, _reason: DisconnectReason) {}
}

impl WlrLayerShellHandler for FoxycatWm {
    fn shell_state(&mut self) -> &mut WlrLayerShellState {
        &mut self.layer_shell_state
    }

    fn new_layer_surface(
        &mut self,
        surface: WlrLayerSurface,
        output: Option<WlOutput>,
        _layer: Layer,
        namespace: String,
    ) {
        let output = output
            .as_ref()
            .and_then(Output::from_resource)
            .or_else(|| self.space.outputs().next().cloned());
        let Some(output) = output else {
            tracing::warn!("ignoring layer surface: no output available");
            return;
        };
        let mut map = layer_map_for_output(&output);
        if let Err(error) = map.map_layer(&LayerSurface::new(surface, namespace)) {
            tracing::warn!(?error, "failed to map layer surface");
        }
    }

    fn layer_destroyed(&mut self, surface: WlrLayerSurface) {
        if let Some((mut map, layer)) = self.space.outputs().find_map(|output| {
            let map = layer_map_for_output(output);
            let layer = map
                .layers()
                .find(|layer| layer.layer_surface() == &surface)
                .cloned();
            layer.map(|layer| (map, layer))
        }) {
            map.unmap_layer(&layer);
        }
        let serial = SERIAL_COUNTER.next_serial();
        self.sync_layer_keyboard_focus(serial);
        self.refresh_pointer_focus();
    }

    fn ack_configure(
        &mut self,
        _surface: wl_surface::WlSurface,
        _configure: LayerSurfaceConfigure,
    ) {
    }
}

fn chosen_decoration_mode(
    requested_mode: Option<zxdg_toplevel_decoration_v1::Mode>,
) -> zxdg_toplevel_decoration_v1::Mode {
    match requested_mode {
        Some(zxdg_toplevel_decoration_v1::Mode::ClientSide) => {
            zxdg_toplevel_decoration_v1::Mode::ClientSide
        }
        _ => zxdg_toplevel_decoration_v1::Mode::ServerSide,
    }
}

fn dmabuf_feedback(
    main_device: libc::dev_t,
    formats: &[Format],
) -> std::io::Result<DmabufFeedback> {
    DmabufFeedbackBuilder::new(main_device, formats.iter().copied()).build()
}

/// Clamps a desired frame origin to the work area. If the frame is larger
/// than the work area in an axis, it pins to the work area's start edge so the
/// titlebar remains visible and reachable.
pub(crate) fn clamp_location_to_area(
    area: Rectangle<i32, Logical>,
    frame_size: Size<i32, Logical>,
    desired: Point<i32, Logical>,
) -> Point<i32, Logical> {
    let max_x = (area.loc.x + (area.size.w - frame_size.w.max(1)).max(0)).max(area.loc.x);
    let max_y = (area.loc.y + (area.size.h - frame_size.h.max(1)).max(0)).max(area.loc.y);
    Point::from((
        desired.x.clamp(area.loc.x, max_x),
        desired.y.clamp(area.loc.y, max_y),
    ))
}

#[cfg(test)]
mod dmabuf_tests {
    use super::*;
    use smithay::backend::allocator::{Fourcc, Modifier};

    // REQ: FR-WM-028 — the default linux-dmabuf feedback builds for the main
    // DRM device and renderer formats/modifiers without requiring a GPU.
    #[test]
    fn dmabuf_feedback_builds_for_main_device_and_formats() {
        let formats = vec![
            Format {
                code: Fourcc::Argb8888,
                modifier: Modifier::Linear,
            },
            Format {
                code: Fourcc::Xrgb8888,
                modifier: Modifier::Linear,
            },
        ];
        let feedback = dmabuf_feedback(1, &formats).expect("dmabuf feedback");
        let duplicate = dmabuf_feedback(1, &formats).expect("dmabuf feedback");
        assert_eq!(feedback, duplicate);
        let other_device = dmabuf_feedback(2, &formats).expect("dmabuf feedback");
        assert_ne!(feedback, other_device);
    }
}

#[cfg(test)]
mod decoration_tests {
    use super::*;
    use smithay::reexports::wayland_protocols::xdg::decoration::zv1::server::zxdg_toplevel_decoration_v1::Mode;

    // REQ: FR-WM-011 — server-side is preferred when requested or unset;
    // client-side requests are honored to avoid double titlebars.
    #[test]
    fn decoration_mode_prefers_server_side_unless_client_requests_client_side() {
        assert_eq!(chosen_decoration_mode(None), Mode::ServerSide);
        assert_eq!(
            chosen_decoration_mode(Some(Mode::ServerSide)),
            Mode::ServerSide
        );
        assert_eq!(
            chosen_decoration_mode(Some(Mode::ClientSide)),
            Mode::ClientSide
        );
    }

    // REQ: FR-WM-012/FR-WM-016 — drag clamping keeps a titlebar inside the
    // panel-excluded work area and pins oversized windows to its top/left.
    #[test]
    fn clamp_location_keeps_titlebar_in_work_area() {
        let area = Rectangle::new(Point::from((0, 34)), Size::from((1366, 734)));
        let frame = Size::from((800, 500));
        assert_eq!(
            clamp_location_to_area(area, frame, Point::from((100, 0))),
            Point::from((100, 34))
        );
        assert_eq!(
            clamp_location_to_area(area, frame, Point::from((-50, 900))),
            Point::from((0, 268))
        );
        assert_eq!(
            clamp_location_to_area(area, frame, Point::from((1000, 200))),
            Point::from((566, 200))
        );
        assert_eq!(
            clamp_location_to_area(area, Size::from((1600, 900)), Point::from((-20, 10))),
            Point::from((0, 34))
        );
    }

    // REQ: FR-WM-027 — repeated switcher advances wrap through every
    // candidate in both directions instead of bouncing between two windows.
    #[test]
    fn switcher_index_cycles_all_candidates() {
        assert_eq!(advance_switcher_index(0, 3, false), 1);
        assert_eq!(advance_switcher_index(1, 3, false), 2);
        assert_eq!(advance_switcher_index(2, 3, false), 0);
        assert_eq!(advance_switcher_index(0, 3, true), 2);
        assert_eq!(advance_switcher_index(2, 3, true), 1);
        assert_eq!(advance_switcher_index(1, 1, false), 0);
        assert_eq!(advance_switcher_index(1, 1, true), 0);
        assert_eq!(advance_switcher_index(0, 0, false), 0);
    }
}
