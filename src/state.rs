use std::ffi::OsString;
use std::sync::Arc;

use foxycat_config::{LoadOptions, load_and_log};
use foxycat_ipc::{
    Command, IpcServer, OutputInfo as IpcOutputInfo, RequestHandler, Response, ServerHandle,
    ToplevelInfo as IpcToplevelInfo, error_codes,
};
use smithay::{
    desktop::{LayerSurface, PopupManager, Space, Window, WindowSurfaceType, layer_map_for_output},
    input::{Seat, SeatState, keyboard::XkbConfig},
    output::Output,
    reexports::{
        calloop::{
            EventLoop, Interest, LoopSignal, Mode, PostAction,
            channel::{Event as ChannelEvent, channel},
            generic::Generic,
        },
        wayland_server::{
            Display, DisplayHandle,
            backend::{ClientData, ClientId, DisconnectReason},
            protocol::{
                wl_output::WlOutput,
                wl_surface::{self, WlSurface},
            },
        },
    },
    utils::{Logical, Point, SERIAL_COUNTER, Serial},
    wayland::{
        compositor::{CompositorClientState, CompositorState, with_states},
        output::OutputManagerState,
        pointer_constraints::PointerConstraintsState,
        selection::data_device::DataDeviceState,
        shell::{
            wlr_layer::{
                Layer, LayerSurface as WlrLayerSurface, LayerSurfaceConfigure,
                WlrLayerShellHandler, WlrLayerShellState,
            },
            xdg::{ToplevelSurface as XdgToplevelSurface, XdgShellState, XdgToplevelSurfaceData},
        },
        shm::ShmState,
        socket::ListeningSocketSource,
        viewporter::ViewporterState,
    },
};

use crate::config::WmConfig;
use crate::ipc_bridge::{IpcCommandRequest, WmIpcHandler};
use crate::workspaces::{WorkspaceDiff, WorkspaceError, Workspaces};

/// A managed xdg-shell toplevel tracked by the WM and published over IPC.
#[derive(Debug, Clone)]
pub struct ToplevelEntry {
    pub id: u64,
    pub window: Window,
    pub workspace_id: u64,
    pub location: Point<i32, Logical>,
}

pub struct FoxycatWm {
    pub start_time: std::time::Instant,
    pub socket_name: OsString,
    pub display_handle: DisplayHandle,

    pub space: Space<Window>,
    pub loop_signal: LoopSignal,

    // Window-management state
    pub config: WmConfig,
    pub workspaces: Workspaces,
    pub toplevels: Vec<ToplevelEntry>,
    pub focused_toplevel: Option<u64>,
    next_toplevel_id: u64,

    // IPC integration
    ipc_handle: Option<ServerHandle>,
    _ipc_server: Option<IpcServer>,

    // Smithay protocol state
    pub compositor_state: CompositorState,
    pub xdg_shell_state: XdgShellState,
    pub layer_shell_state: WlrLayerShellState,
    pub shm_state: ShmState,
    pub viewporter_state: ViewporterState,
    pub output_manager_state: OutputManagerState,
    pub seat_state: SeatState<FoxycatWm>,
    pub data_device_state: DataDeviceState,
    pub pointer_constraints_state: PointerConstraintsState,
    pub popups: PopupManager,

    pub seat: Seat<Self>,
}

impl FoxycatWm {
    pub fn new(event_loop: &mut EventLoop<Self>, display: Display<Self>) -> Self {
        let start_time = std::time::Instant::now();
        let loaded = load_and_log::<WmConfig>(&LoadOptions::for_schema::<WmConfig>());
        let config = loaded.config;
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
        let layer_shell_state = WlrLayerShellState::new::<Self>(&dh);
        let shm_state = ShmState::new::<Self>(&dh, vec![]);
        let viewporter_state = ViewporterState::new::<Self>(&dh);
        let popups = PopupManager::default();
        let output_manager_state = OutputManagerState::new_with_xdg_output::<Self>(&dh);
        let data_device_state = DataDeviceState::new::<Self>(&dh);
        let pointer_constraints_state = PointerConstraintsState::new::<Self>(&dh);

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

        Self {
            start_time,
            display_handle: dh,
            space,
            loop_signal,
            config,
            workspaces,
            toplevels: Vec::new(),
            focused_toplevel: None,
            next_toplevel_id: 1,
            ipc_handle,
            _ipc_server: ipc_server,
            socket_name,
            compositor_state,
            xdg_shell_state,
            layer_shell_state,
            shm_state,
            viewporter_state,
            output_manager_state,
            seat_state,
            data_device_state,
            pointer_constraints_state,
            popups,
            seat,
        }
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

    pub fn surface_under(
        &self,
        pos: Point<f64, Logical>,
    ) -> Option<(WlSurface, Point<f64, Logical>)> {
        self.space
            .element_under(pos)
            .and_then(|(window, location)| {
                window
                    .surface_under(pos - location.to_f64(), WindowSurfaceType::ALL)
                    .map(|(s, p)| (s, (p + location).to_f64()))
            })
    }

    // ---------------------------------------------------------------------
    // IPC / output sync
    // ---------------------------------------------------------------------

    pub fn ipc_upsert_output(&self, width: i32, height: i32) {
        if let Some(handle) = &self.ipc_handle {
            handle.upsert_output(IpcOutputInfo {
                id: 1,
                name: "winit".to_owned(),
                primary: true,
                logical_width: width.max(0) as u32,
                logical_height: height.max(0) as u32,
                scale: 1.0,
            });
        }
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

    fn toplevel_info(entry: &ToplevelEntry) -> IpcToplevelInfo {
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
        let index = self.next_toplevel_id.saturating_sub(1) as i32;
        Point::from((80 + (index % 6) * 32, 60 + (index % 4) * 32))
    }

    pub(crate) fn register_toplevel(&mut self, surface: XdgToplevelSurface) {
        let window = Window::new_wayland_window(surface);
        let id = self.next_toplevel_id;
        self.next_toplevel_id += 1;

        let (workspace_id, workspace_diff) = self.workspaces.window_added_to_active();
        self.apply_workspace_diff(&workspace_diff);

        let location = self.next_window_location();
        self.space.map_element(window.clone(), location, false);
        let entry = ToplevelEntry {
            id,
            window,
            workspace_id,
            location,
        };
        let info = Self::toplevel_info(&entry);
        self.toplevels.push(entry);
        if let Some(handle) = &self.ipc_handle {
            handle.upsert_toplevel(info);
        }

        let serial = SERIAL_COUNTER.next_serial();
        self.set_focus_by_id(Some(id), serial);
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
        let info = Self::toplevel_info(&self.toplevels[position]);
        if let Some(handle) = &self.ipc_handle {
            handle.upsert_toplevel(info);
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
        let entry = self.toplevels.remove(position);
        self.space.unmap_elem(&entry.window);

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

    /// Updates keyboard focus, activated window states, and IPC focus state.
    pub(crate) fn set_focus_by_id(&mut self, toplevel_id: Option<u64>, serial: Serial) -> bool {
        if let Some(id) = toplevel_id
            && !self.toplevels.iter().any(|entry| entry.id == id)
        {
            return false;
        }
        let focus_surface = toplevel_id.and_then(|id| {
            self.toplevels
                .iter()
                .find(|entry| entry.id == id)
                .and_then(|entry| entry.window.toplevel().map(|t| t.wl_surface().clone()))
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
        if let Some(keyboard) = self.seat.get_keyboard() {
            keyboard.set_focus(self, focus_surface, serial);
        }
        if self.focused_toplevel != toplevel_id {
            self.focused_toplevel = toplevel_id;
            if let Some(handle) = &self.ipc_handle {
                handle.set_focus(toplevel_id);
            }
        }
        true
    }

    pub(crate) fn focus_window(&mut self, window: &Window, serial: Serial) {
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

    // ---------------------------------------------------------------------
    // Workspaces and IPC command handling
    // ---------------------------------------------------------------------

    fn sync_space_visibility(&mut self) {
        let active = self.workspaces.active_id();
        let updates: Vec<(Window, Point<i32, Logical>, bool)> = self
            .toplevels
            .iter()
            .map(|entry| {
                (
                    entry.window.clone(),
                    entry.location,
                    entry.workspace_id == active,
                )
            })
            .collect();
        for (window, location, visible) in updates {
            let mapped = self.space.element_location(&window).is_some();
            if visible && !mapped {
                self.space.map_element(window, location, false);
            } else if !visible && mapped {
                self.space.unmap_elem(&window);
            }
        }
    }

    fn activate_workspace(&mut self, workspace_id: u64) -> Result<(), WorkspaceError> {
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
        self.space.raise_element(&window, true);
        let serial = SERIAL_COUNTER.next_serial();
        self.set_focus_by_id(Some(toplevel_id), serial);
        Response::ok(request_id)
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
                let Some(window) = self
                    .toplevels
                    .iter()
                    .find(|entry| entry.id == toplevel_id)
                    .map(|entry| entry.window.clone())
                else {
                    return Response::error(
                        request_id,
                        error_codes::INVALID_ID,
                        format!("unknown toplevel id {toplevel_id}"),
                    );
                };
                if let Some(toplevel) = window.toplevel() {
                    toplevel.send_close();
                    Response::ok(request_id)
                } else {
                    Response::error(request_id, error_codes::INVALID_ID, "not an xdg toplevel")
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
    }

    fn ack_configure(
        &mut self,
        _surface: wl_surface::WlSurface,
        _configure: LayerSurfaceConfigure,
    ) {
    }
}
