//! Hardware udev/DRM/libinput/libseat backend (`SPEC-WM-001` FR-WM-001..005).
//!
//! Uses Smithay's DRM compositor (`DrmOutputManager`/`DrmOutput`) with a
//! LibSeat session, udev device monitoring, libinput input handling, and either
//! the GL/EGL renderer or the pixman CPU renderer selected by `wm.toml`.
//! Rendering state is shared behind an `Rc<RefCell<...>>` so the same event
//! loop (`EventLoop<FoxycatWm>`) can drive either concrete renderer type.

use std::{
    cell::RefCell,
    collections::{HashMap, HashSet},
    marker::PhantomData,
    rc::{Rc, Weak},
    time::Duration,
};

use foxycat_ipc::OutputInfo as IpcOutputInfo;
use smithay::{
    backend::{
        allocator::{
            Format, Fourcc,
            dmabuf::Dmabuf,
            gbm::{GbmAllocator, GbmBufferFlags, GbmDevice},
        },
        drm::{
            DrmDevice, DrmDeviceFd, DrmDeviceNotifier, DrmEvent, DrmNode,
            compositor::FrameFlags,
            exporter::gbm::GbmFramebufferExporter,
            output::{DrmOutput, DrmOutputManager, DrmOutputRenderElements},
        },
        egl::{EGLContext, EGLDisplay},
        input::InputEvent,
        libinput::{LibinputInputBackend, LibinputSessionInterface},
        renderer::{
            Bind, ExportMem, ImportAll, ImportDma, ImportDmaWl, ImportMem, ImportMemWl, Offscreen,
            Renderer, Texture,
            element::{
                Element, Id, Kind, RenderElement, UnderlyingStorage,
                memory::{MemoryRenderBuffer, MemoryRenderBufferRenderElement},
            },
            gles::{GlesRenderer, GlesTexture},
            pixman::PixmanRenderer,
            utils::{CommitCounter, DamageSet, OpaqueRegions},
        },
        session::{
            Event as SessionEvent, Session,
            libseat::{LibSeatSession, LibSeatSessionNotifier},
        },
        udev::{UdevBackend, UdevEvent, primary_gpu},
    },
    desktop::{
        layer_map_for_output,
        space::{SpaceRenderElements, space_render_elements},
    },
    output::{Mode as WlMode, Output, PhysicalProperties, Scale as OutputScale},
    reexports::{
        calloop::{
            EventLoop, LoopHandle, RegistrationToken,
            timer::{TimeoutAction, Timer},
        },
        drm::control::{ModeTypeFlags, connector, crtc},
        input::{DeviceCapability, Libinput},
        rustix::fs::OFlags,
        wayland_server::{backend::GlobalId, protocol::wl_buffer},
    },
    utils::{Buffer as BufferCoords, DeviceFd, Physical, Point, Rectangle, Scale, Size, Transform},
};

use crate::{
    FoxycatWm,
    config::RendererChoice,
    output_config::{
        ConnectorDescriptor, ModeDescriptor, ResolvedOutput, resolve_outputs,
        transform_for_rotation,
    },
    screencopy::{ScreencopyBackend, ScreencopyRequest, capture_output_to_shm},
    window::WmRenderElement,
};

type UdevAllocator = GbmAllocator<DrmDeviceFd>;
type UdevExporter = GbmFramebufferExporter<DrmDeviceFd>;
type UdevDrmOutput = DrmOutput<UdevAllocator, UdevExporter, (), DrmDeviceFd>;
type UdevDrmOutputManager = DrmOutputManager<UdevAllocator, UdevExporter, (), DrmDeviceFd>;

/// Render elements used by the udev/DRM backend: space elements (windows and
/// layer-shell surfaces) plus the software cursor.
enum UdevRenderElement<R>
where
    R: Renderer + ImportAll + ImportMemWl + ImportDmaWl + ImportMem,
    R::TextureId: Clone + Texture + Send + 'static,
    R::Error: std::error::Error + Send + Sync + 'static,
{
    Space(SpaceRenderElements<R, WmRenderElement<R>>),
    Cursor(MemoryRenderBufferRenderElement<R>),
}

impl<R> Element for UdevRenderElement<R>
where
    R: Renderer + ImportAll + ImportMemWl + ImportDmaWl + ImportMem,
    R::TextureId: Clone + Texture + Send + 'static,
    R::Error: std::error::Error + Send + Sync + 'static,
{
    fn id(&self) -> &Id {
        match self {
            Self::Space(element) => element.id(),
            Self::Cursor(element) => element.id(),
        }
    }

    fn current_commit(&self) -> CommitCounter {
        match self {
            Self::Space(element) => element.current_commit(),
            Self::Cursor(element) => element.current_commit(),
        }
    }

    fn location(&self, scale: Scale<f64>) -> Point<i32, Physical> {
        match self {
            Self::Space(element) => element.location(scale),
            Self::Cursor(element) => element.location(scale),
        }
    }

    fn src(&self) -> Rectangle<f64, BufferCoords> {
        match self {
            Self::Space(element) => element.src(),
            Self::Cursor(element) => element.src(),
        }
    }

    fn transform(&self) -> Transform {
        match self {
            Self::Space(element) => element.transform(),
            Self::Cursor(element) => element.transform(),
        }
    }

    fn geometry(&self, scale: Scale<f64>) -> Rectangle<i32, Physical> {
        match self {
            Self::Space(element) => element.geometry(scale),
            Self::Cursor(element) => element.geometry(scale),
        }
    }

    fn damage_since(
        &self,
        scale: Scale<f64>,
        commit: Option<CommitCounter>,
    ) -> DamageSet<i32, Physical> {
        match self {
            Self::Space(element) => element.damage_since(scale, commit),
            Self::Cursor(element) => element.damage_since(scale, commit),
        }
    }

    fn opaque_regions(&self, scale: Scale<f64>) -> OpaqueRegions<i32, Physical> {
        match self {
            Self::Space(element) => element.opaque_regions(scale),
            Self::Cursor(element) => element.opaque_regions(scale),
        }
    }

    fn alpha(&self) -> f32 {
        match self {
            Self::Space(element) => element.alpha(),
            Self::Cursor(element) => element.alpha(),
        }
    }

    fn kind(&self) -> Kind {
        match self {
            Self::Space(element) => element.kind(),
            Self::Cursor(element) => element.kind(),
        }
    }
}

impl<R> RenderElement<R> for UdevRenderElement<R>
where
    R: Renderer + ImportAll + ImportMemWl + ImportDmaWl + ImportMem,
    R::TextureId: Clone + Texture + Send + 'static,
    R::Error: std::error::Error + Send + Sync + 'static,
{
    fn draw(
        &self,
        frame: &mut R::Frame<'_, '_>,
        src: Rectangle<f64, BufferCoords>,
        dst: Rectangle<i32, Physical>,
        damage: &[Rectangle<i32, Physical>],
        opaque_regions: &[Rectangle<i32, Physical>],
    ) -> Result<(), R::Error> {
        match self {
            Self::Space(element) => {
                RenderElement::draw(element, frame, src, dst, damage, opaque_regions)
            }
            Self::Cursor(element) => {
                RenderElement::draw(element, frame, src, dst, damage, opaque_regions)
            }
        }
    }

    fn underlying_storage(&self, renderer: &mut R) -> Option<UnderlyingStorage<'_>> {
        match self {
            Self::Space(element) => element.underlying_storage(renderer),
            Self::Cursor(element) => element.underlying_storage(renderer),
        }
    }
}

struct UdevScreencopyBackend<R, T>
where
    T: 'static,
    R: Renderer
        + ImportAll
        + ImportMem
        + ImportMemWl
        + ImportDmaWl
        + ExportMem
        + Offscreen<T>
        + Bind<T>
        + 'static,
    R::TextureId: Clone + Texture + Send + 'static,
    R::Error: std::error::Error + Send + Sync + 'static,
{
    state: Rc<RefCell<UdevState<R>>>,
    _marker: PhantomData<T>,
}

impl<R, T> ScreencopyBackend for UdevScreencopyBackend<R, T>
where
    T: 'static,
    R: Renderer
        + ImportAll
        + ImportMem
        + ImportMemWl
        + ImportDmaWl
        + ExportMem
        + Offscreen<T>
        + Bind<T>
        + 'static,
    R::TextureId: Clone + Texture + Send + 'static,
    R::Error: std::error::Error + Send + Sync + 'static,
{
    fn capture_shm(
        &mut self,
        wm: &mut FoxycatWm,
        request: &ScreencopyRequest,
        buffer: &wl_buffer::WlBuffer,
    ) -> Result<(), String> {
        let mut state = self
            .state
            .try_borrow_mut()
            .map_err(|_| "udev renderer is busy".to_owned())?;
        capture_output_to_shm(wm, &mut state.renderer, request, buffer)
    }
}

struct SurfaceData {
    output_id: u64,
    output: Output,
    global: GlobalId,
    connector_name: String,
    crtc: crtc::Handle,
    drm_output: UdevDrmOutput,
    primary: bool,
    render_timer: Option<RegistrationToken>,
    /// True when the queued DRM frame was rendered in session-lock mode, so
    /// its vblank may count toward lock confirmation.
    queued_locked_frame: bool,
}

struct UdevState<R> {
    weak: Weak<RefCell<UdevState<R>>>,
    node: DrmNode,
    _session: LibSeatSession,
    libinput_context: Libinput,
    renderer: R,
    output_manager: UdevDrmOutputManager,
    scanner: smithay_drm_extras::drm_scanner::DrmScanner,
    surfaces: HashMap<connector::Handle, SurfaceData>,
    next_output_id: u64,
    cursor_buffer: MemoryRenderBuffer,
    keyboards: Vec<smithay::reexports::input::Device>,
    loop_handle: LoopHandle<'static, FoxycatWm>,
    warned_outputs: HashSet<String>,
}

fn connector_name(info: &connector::Info) -> String {
    format!("{}-{}", info.interface().as_str(), info.interface_id())
}

fn output_scale(scale: f64) -> OutputScale {
    if (scale - 1.0).abs() < f64::EPSILON {
        OutputScale::Integer(1)
    } else if scale.fract().abs() < f64::EPSILON {
        OutputScale::Integer(scale.round() as i32)
    } else {
        OutputScale::Custom {
            advertised_integer: scale.ceil() as i32,
            fractional: scale,
        }
    }
}

fn frame_duration(output: &Output) -> Duration {
    let refresh = output
        .current_mode()
        .map(|mode| mode.refresh)
        .filter(|refresh| *refresh > 0)
        .unwrap_or(60_000);
    Duration::from_secs_f64(1_000.0 / f64::from(refresh))
}

fn create_cursor_buffer() -> MemoryRenderBuffer {
    // Simple white arrow with dark outline (straight-alpha RGBA, 12x18).
    const ARROW: [&str; 18] = [
        "X...........",
        "XX..........",
        "X.X.........",
        "X..X........",
        "X...X.......",
        "X....X......",
        "X.....X.....",
        "X......X....",
        "X.......X...",
        "X........X..",
        "X.....XXXXX.",
        "X..X..X.....",
        "X.X.X..X....",
        "XX..X..X....",
        "X....X..X...",
        ".....X..X...",
        "......XX....",
        "............",
    ];
    let width = 12i32;
    let height = 18i32;
    let mut pixels = vec![0u8; (width * height * 4) as usize];
    let pixel = |x: i32, y: i32| -> bool {
        x >= 0
            && y >= 0
            && (x as usize) < 12
            && (y as usize) < 18
            && ARROW[y as usize].as_bytes()[x as usize] == b'X'
    };
    for y in 0..height {
        for x in 0..width {
            let index = ((y * width + x) * 4) as usize;
            if pixel(x, y) {
                pixels[index..index + 4].copy_from_slice(&[255, 255, 255, 255]);
            } else if pixel(x - 1, y) || pixel(x + 1, y) || pixel(x, y - 1) || pixel(x, y + 1) {
                pixels[index..index + 4].copy_from_slice(&[12, 14, 18, 255]);
            }
        }
    }
    MemoryRenderBuffer::from_slice(
        &pixels,
        Fourcc::Abgr8888,
        Size::from((width, height)),
        1,
        Transform::Normal,
        None,
    )
}

/// Initializes the production udev/DRM/libseat backend and registers all
/// device/input/timer event sources on `event_loop`.
pub fn init_udev(
    event_loop: &mut EventLoop<'static, FoxycatWm>,
    wm: &mut FoxycatWm,
) -> Result<(), Box<dyn std::error::Error>> {
    let (mut session, session_notifier) = LibSeatSession::new()
        .map_err(|error| format!("failed to initialize libseat session: {error}"))?;
    let seat_name = session.seat();
    let udev_backend = UdevBackend::new(&seat_name)
        .map_err(|error| format!("failed to initialize udev backend: {error}"))?;

    let primary_path = primary_gpu(&seat_name).ok().flatten();
    let device_list: Vec<_> = udev_backend
        .device_list()
        .map(|(dev_id, path)| (dev_id, path.to_path_buf()))
        .collect();
    let chosen = primary_path
        .as_ref()
        .and_then(|wanted| device_list.iter().find(|(_, path)| path == wanted).cloned())
        .or_else(|| device_list.first().cloned())
        .ok_or("no DRM device found on this seat")?;
    let (device_id, device_path) = chosen;
    let node = DrmNode::from_path(&device_path)
        .map_err(|error| format!("failed to stat DRM node {}: {error}", device_path.display()))?;
    tracing::info!(?device_path, "opening primary DRM device");

    let fd = session
        .open(
            &device_path,
            OFlags::RDWR | OFlags::CLOEXEC | OFlags::NOCTTY | OFlags::NONBLOCK,
        )
        .map_err(|error| format!("failed to open DRM device with libseat: {error}"))?;
    let drm_fd = DrmDeviceFd::new(DeviceFd::from(fd));
    let (drm_device, drm_notifier) = DrmDevice::new(drm_fd.clone(), true)
        .map_err(|error| format!("failed to initialize DRM device: {error}"))?;
    let gbm = GbmDevice::new(drm_fd.clone())
        .map_err(|error| format!("failed to initialize GBM device: {error}"))?;

    let selected = select_renderer(
        wm.config.renderer,
        || create_gles_renderer(&gbm, wm).map_err(|error| error.to_string()),
        || PixmanRenderer::new().map_err(|error| format!("{error:?}")),
    )?;
    match selected {
        SelectedRenderer::Gl(renderer) => {
            tracing::info!(renderer = "gl", "selected GL/EGL hardware renderer");
            init_udev_with_renderer::<GlesRenderer, GlesTexture>(
                event_loop,
                wm,
                session,
                session_notifier,
                udev_backend,
                node,
                device_id,
                drm_device,
                drm_notifier,
                gbm,
                renderer,
            )
        }
        SelectedRenderer::Pixman(renderer) => {
            tracing::info!(renderer = "pixman", "selected pixman software renderer");
            init_udev_with_renderer::<
                PixmanRenderer,
                smithay::reexports::pixman::Image<'static, 'static>,
            >(
                event_loop,
                wm,
                session,
                session_notifier,
                udev_backend,
                node,
                device_id,
                drm_device,
                drm_notifier,
                gbm,
                renderer,
            )
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SelectedRenderer<G, P> {
    Gl(G),
    Pixman(P),
}

fn select_renderer<G, P>(
    choice: RendererChoice,
    mut init_gl: impl FnMut() -> Result<G, String>,
    mut init_pixman: impl FnMut() -> Result<P, String>,
) -> Result<SelectedRenderer<G, P>, String> {
    match choice {
        RendererChoice::Gl => init_gl().map(SelectedRenderer::Gl),
        RendererChoice::Pixman => init_pixman().map(SelectedRenderer::Pixman),
        RendererChoice::Auto => match init_gl() {
            Ok(renderer) => Ok(SelectedRenderer::Gl(renderer)),
            Err(error) => {
                tracing::warn!(
                    %error,
                    "GL/EGL renderer initialization failed, falling back to pixman software renderer"
                );
                init_pixman().map(SelectedRenderer::Pixman)
            }
        },
    }
}

fn create_gles_renderer(
    gbm: &GbmDevice<DrmDeviceFd>,
    _wm: &FoxycatWm,
) -> Result<GlesRenderer, Box<dyn std::error::Error>> {
    let display = unsafe { EGLDisplay::new(gbm.clone()) }
        .map_err(|error| format!("EGL display initialization failed: {error}"))?;
    let context = EGLContext::new(&display)
        .map_err(|error| format!("EGL context initialization failed: {error}"))?;
    let renderer = unsafe { GlesRenderer::new(context) }
        .map_err(|error| format!("OpenGL ES renderer initialization failed: {error}"))?;
    Ok(renderer)
}

#[allow(clippy::too_many_arguments)]
fn init_udev_with_renderer<R, T>(
    event_loop: &mut EventLoop<'static, FoxycatWm>,
    wm: &mut FoxycatWm,
    session: LibSeatSession,
    session_notifier: LibSeatSessionNotifier,
    udev_backend: UdevBackend,
    node: DrmNode,
    _device_id: u64,
    drm_device: DrmDevice,
    drm_notifier: DrmDeviceNotifier,
    gbm: GbmDevice<DrmDeviceFd>,
    renderer: R,
) -> Result<(), Box<dyn std::error::Error>>
where
    T: 'static,
    R: Renderer
        + ImportAll
        + ImportMem
        + ImportMemWl
        + ImportDma
        + ImportDmaWl
        + Bind<Dmabuf>
        + ExportMem
        + Offscreen<T>
        + Bind<T>
        + 'static,
    R::TextureId: Clone + Texture + Send + 'static,
    R::Error: std::error::Error + Send + Sync + 'static,
{
    wm.shm_state.update_formats(renderer.shm_formats());

    let renderer_formats: Vec<Format> = renderer.dmabuf_formats().iter().copied().collect();
    let allocator = GbmAllocator::new(
        gbm.clone(),
        GbmBufferFlags::RENDERING | GbmBufferFlags::SCANOUT,
    );
    let exporter = GbmFramebufferExporter::new(gbm.clone(), None);
    let output_manager = UdevDrmOutputManager::new(
        drm_device,
        allocator,
        exporter,
        None,
        [Fourcc::Abgr8888, Fourcc::Argb8888],
        renderer_formats,
    );

    let mut libinput_context =
        Libinput::new_with_udev::<LibinputSessionInterface<LibSeatSession>>(session.clone().into());
    libinput_context
        .udev_assign_seat(&session.seat())
        .map_err(|_| "failed to assign libinput seat")?;
    let libinput_backend = LibinputInputBackend::new(libinput_context.clone());

    let loop_handle = event_loop.handle();
    let state = Rc::new_cyclic(|weak| {
        RefCell::new(UdevState {
            weak: weak.clone(),
            node,
            _session: session,
            libinput_context: libinput_context.clone(),
            renderer,
            output_manager,
            scanner: smithay_drm_extras::drm_scanner::DrmScanner::new(),
            surfaces: HashMap::new(),
            next_output_id: 1,
            cursor_buffer: create_cursor_buffer(),
            keyboards: Vec::new(),
            loop_handle: loop_handle.clone(),
            warned_outputs: HashSet::new(),
        })
    });

    wm.screencopy_backend = Some(Rc::new(RefCell::new(UdevScreencopyBackend::<R, T> {
        state: state.clone(),
        _marker: PhantomData,
    })));
    wm.backend_runtime = Some(Box::new(state.clone()));
    state.borrow_mut().reconcile_outputs(wm);

    // libinput input source: keyboard/pointer/touchpad events including
    // hotplug of input devices.
    let weak = Rc::downgrade(&state);
    loop_handle
        .insert_source(libinput_backend, move |mut event, _, wm: &mut FoxycatWm| {
            match &mut event {
                InputEvent::DeviceAdded { device } => {
                    if device.has_capability(DeviceCapability::Keyboard) {
                        if let Some(led_state) =
                            wm.seat.get_keyboard().map(|keyboard| keyboard.led_state())
                        {
                            device.led_update(led_state.into());
                        }
                        if let Some(state) = weak.upgrade() {
                            state.borrow_mut().keyboards.push(device.clone());
                        }
                    }
                }
                InputEvent::DeviceRemoved { device } => {
                    if device.has_capability(DeviceCapability::Keyboard)
                        && let Some(state) = weak.upgrade()
                    {
                        state
                            .borrow_mut()
                            .keyboards
                            .retain(|existing| existing != device);
                    }
                }
                _ => {}
            }
            wm.process_input_event(event);
        })
        .map_err(|error| format!("failed to register libinput event source: {error}"))?;

    // Session pause/resume (VT switching, logind suspend).
    let weak = Rc::downgrade(&state);
    loop_handle
        .insert_source(
            session_notifier,
            move |event, &mut (), wm: &mut FoxycatWm| {
                let Some(state) = weak.upgrade() else {
                    return;
                };
                let mut guard = state.borrow_mut();
                match event {
                    SessionEvent::PauseSession => {
                        tracing::info!("session paused; suspending libinput and DRM");
                        guard.libinput_context.suspend();
                        guard.output_manager.pause();
                    }
                    SessionEvent::ActivateSession => {
                        tracing::info!("session resumed; reactivating input and DRM");
                        if let Err(error) = guard.libinput_context.resume() {
                            tracing::warn!(?error, "failed to resume libinput");
                        }
                        if let Err(error) = guard.output_manager.activate(false) {
                            tracing::warn!(?error, "failed to activate DRM backend");
                        }
                        let crtcs: Vec<_> = guard
                            .surfaces
                            .values()
                            .map(|surface| surface.crtc)
                            .collect();
                        for crtc in crtcs {
                            guard.schedule_surface_render(crtc, Duration::from_millis(1));
                        }
                    }
                }
                let _ = wm;
            },
        )
        .map_err(|error| format!("failed to register session event source: {error}"))?;

    // DRM page-flip events.
    let weak = Rc::downgrade(&state);
    loop_handle
        .insert_source(
            drm_notifier,
            move |event, _metadata, wm: &mut FoxycatWm| match event {
                DrmEvent::VBlank(crtc) => {
                    if let Some(state) = weak.upgrade() {
                        let mut guard = state.borrow_mut();
                        guard.handle_vblank(wm, crtc);
                    }
                }
                DrmEvent::Error(error) => {
                    tracing::warn!(?error, "DRM event error");
                }
            },
        )
        .map_err(|error| format!("failed to register DRM event source: {error}"))?;

    // Udev GPU/connector hotplug events.
    let weak = Rc::downgrade(&state);
    loop_handle
        .insert_source(udev_backend, move |event, _, wm: &mut FoxycatWm| {
            let Some(state) = weak.upgrade() else {
                return;
            };
            let mut guard = state.borrow_mut();
            match event {
                UdevEvent::Added { device_id, .. } | UdevEvent::Changed { device_id } => {
                    if device_id == guard.node.dev_id() {
                        guard.reconcile_outputs(wm);
                    }
                }
                UdevEvent::Removed { device_id } => {
                    if device_id == guard.node.dev_id() {
                        tracing::warn!("primary DRM device removed; removing its outputs");
                        guard.handle_device_removed(wm);
                    }
                }
            }
        })
        .map_err(|error| format!("failed to register udev event source: {error}"))?;

    Ok(())
}

impl<R> UdevState<R>
where
    R: Renderer
        + ImportAll
        + ImportMem
        + ImportMemWl
        + ImportDma
        + ImportDmaWl
        + Bind<Dmabuf>
        + 'static,
    R::TextureId: Clone + Texture + Send + 'static,
    R::Error: std::error::Error + Send + Sync + 'static,
{
    fn reconcile_outputs(&mut self, wm: &mut FoxycatWm) {
        let scan_result = match self.scanner.scan_connectors(self.output_manager.device()) {
            Ok(result) => result,
            Err(error) => {
                tracing::warn!(?error, "failed to scan DRM connectors");
                return;
            }
        };
        for event in scan_result.iter() {
            match event {
                smithay_drm_extras::drm_scanner::DrmScanEvent::Connected { connector, .. } => {
                    tracing::info!(output = %connector_name(&connector), "output connected");
                }
                smithay_drm_extras::drm_scanner::DrmScanEvent::Disconnected {
                    connector, ..
                } => {
                    tracing::info!(output = %connector_name(&connector), "output disconnected");
                }
            }
        }

        let mut descriptors = Vec::new();
        for info in self.scanner.connectors().values() {
            if info.state() != connector::State::Connected {
                continue;
            }
            let modes = info
                .modes()
                .iter()
                .map(|mode| {
                    let wl_mode = WlMode::from(*mode);
                    ModeDescriptor {
                        width: wl_mode.size.w.max(0) as u32,
                        height: wl_mode.size.h.max(0) as u32,
                        refresh_mhz: wl_mode.refresh,
                        preferred: mode.mode_type().contains(ModeTypeFlags::PREFERRED),
                    }
                })
                .collect();
            descriptors.push(ConnectorDescriptor {
                name: connector_name(info),
                modes,
            });
        }
        let plan = resolve_outputs(&descriptors, &wm.config.outputs);
        for warning in plan.warnings {
            if self.warned_outputs.insert(warning.clone()) {
                tracing::warn!("{warning}");
            }
        }

        // Remove outputs that are disconnected or disabled.
        let handles_to_remove: Vec<connector::Handle> = self
            .surfaces
            .iter()
            .filter(|(_, surface)| {
                !plan
                    .outputs
                    .iter()
                    .any(|output| output.connector == surface.connector_name)
            })
            .map(|(handle, _)| *handle)
            .collect();
        for handle in handles_to_remove {
            self.remove_output(wm, handle);
        }

        // Update existing outputs and create new ones.
        let mut new_crtcs = Vec::new();
        for resolved in &plan.outputs {
            let info = self
                .scanner
                .connectors()
                .values()
                .find(|info| connector_name(info) == resolved.connector)
                .cloned();
            let Some(info) = info else {
                continue;
            };
            let handle = info.handle();
            if let Some(surface) = self.surfaces.get_mut(&handle) {
                let transform = transform_for_rotation(resolved.rotation);
                let scale = output_scale(resolved.scale);
                let position = Point::from(resolved.position);
                let changed = surface.output.current_transform() != transform
                    || (surface.output.current_scale().fractional_scale() - resolved.scale).abs()
                        > f64::EPSILON
                    || surface.output.current_location() != position;
                if changed {
                    surface.output.change_current_state(
                        None,
                        Some(transform),
                        Some(scale),
                        Some(position),
                    );
                    wm.space.map_output(&surface.output, position);
                    layer_map_for_output(&surface.output).arrange();
                    surface.queued_locked_frame = false;
                    wm.on_output_changed_for_lock(&surface.output);
                }
                surface.primary = resolved.primary;
            } else {
                match self.create_output(wm, &info, resolved) {
                    Ok(crtc) => new_crtcs.push(crtc),
                    Err(error) => {
                        tracing::warn!(output = %resolved.connector, %error, "failed to create DRM output");
                    }
                }
            }
        }
        for crtc in new_crtcs {
            self.schedule_surface_render(crtc, Duration::from_millis(1));
        }
        self.publish_outputs(wm);
    }

    fn publish_outputs(&self, wm: &FoxycatWm) {
        for surface in self.surfaces.values() {
            let (width, height) = wm
                .space
                .output_geometry(&surface.output)
                .map(|geometry| (geometry.size.w.max(0) as u32, geometry.size.h.max(0) as u32))
                .unwrap_or((0, 0));
            wm.ipc_upsert_output_info(IpcOutputInfo {
                id: surface.output_id,
                name: surface.connector_name.clone(),
                primary: surface.primary,
                logical_width: width,
                logical_height: height,
                scale: surface.output.current_scale().fractional_scale(),
            });
        }
    }

    fn create_output(
        &mut self,
        wm: &mut FoxycatWm,
        info: &connector::Info,
        resolved: &ResolvedOutput,
    ) -> Result<crtc::Handle, String> {
        let connector_handle = info.handle();
        let crtc = self
            .scanner
            .crtc_for_connector(&connector_handle)
            .ok_or_else(|| "no CRTC assigned to connector".to_owned())?;
        let drm_mode = info
            .modes()
            .get(resolved.mode_index)
            .copied()
            .ok_or_else(|| "selected mode index out of range".to_owned())?;
        let wl_mode = WlMode::from(drm_mode);
        let name = resolved.connector.clone();
        let physical = info
            .size()
            .map(|(width, height)| (width as i32, height as i32))
            .unwrap_or((0, 0));
        let output = Output::new(
            name.clone(),
            PhysicalProperties {
                size: physical.into(),
                subpixel: info.subpixel().into(),
                make: "Unknown".to_owned(),
                model: "Unknown".to_owned(),
            },
        );
        let global = output.create_global::<FoxycatWm>(&wm.display_handle);
        let output_id = self.next_output_id;
        self.next_output_id += 1;
        let transform = transform_for_rotation(resolved.rotation);
        let position = Point::from(resolved.position);
        output.set_preferred(wl_mode);
        output.change_current_state(
            Some(wl_mode),
            Some(transform),
            Some(output_scale(resolved.scale)),
            Some(position),
        );
        wm.space.map_output(&output, position);
        layer_map_for_output(&output).arrange();

        let drm_output = {
            let UdevState {
                output_manager,
                renderer,
                ..
            } = self;
            let elements = DrmOutputRenderElements::<R, WmRenderElement<R>>::new();
            output_manager.initialize_output::<R, WmRenderElement<R>>(
                crtc,
                drm_mode,
                &[connector_handle],
                &output,
                None,
                renderer,
                &elements,
            )
        };
        let drm_output = match drm_output {
            Ok(output) => output,
            Err(error) => {
                wm.space.unmap_output(&output);
                wm.display_handle.remove_global::<FoxycatWm>(global);
                return Err(format!("failed to initialize DRM output: {error:?}"));
            }
        };

        self.surfaces.insert(
            connector_handle,
            SurfaceData {
                output_id,
                output,
                global,
                connector_name: name,
                crtc,
                drm_output,
                primary: resolved.primary,
                render_timer: None,
                queued_locked_frame: false,
            },
        );
        Ok(crtc)
    }

    fn remove_output(&mut self, wm: &mut FoxycatWm, connector_handle: connector::Handle) {
        let Some(surface) = self.surfaces.remove(&connector_handle) else {
            return;
        };
        if let Some(token) = surface.render_timer {
            self.loop_handle.remove(token);
        }
        wm.relocate_windows_from_output(&surface.output);
        wm.on_output_removed_for_lock(&surface.output);
        wm.space.unmap_output(&surface.output);
        let global = surface.global.clone();
        wm.display_handle.remove_global::<FoxycatWm>(global);
        wm.ipc_remove_output_id(surface.output_id);
        tracing::info!(output = %surface.connector_name, "output removed");
        drop(surface);
    }

    fn handle_device_removed(&mut self, wm: &mut FoxycatWm) {
        let handles: Vec<_> = self.surfaces.keys().copied().collect();
        for handle in handles {
            self.remove_output(wm, handle);
        }
    }

    fn schedule_surface_render(&mut self, crtc: crtc::Handle, delay: Duration) {
        if let Some(existing) = self
            .surfaces
            .values_mut()
            .find(|surface| surface.crtc == crtc)
        {
            if let Some(token) = existing.render_timer.take() {
                self.loop_handle.remove(token);
            }
        } else {
            return;
        }
        let weak = self.weak.clone();
        let token = self
            .loop_handle
            .insert_source(
                Timer::from_duration(delay),
                move |_, _, wm: &mut FoxycatWm| {
                    if let Some(state) = weak.upgrade() {
                        let mut guard = state.borrow_mut();
                        if let Some(surface) = guard
                            .surfaces
                            .values_mut()
                            .find(|surface| surface.crtc == crtc)
                        {
                            surface.render_timer = None;
                        }
                        render_surface(wm, &mut guard, crtc);
                    }
                    TimeoutAction::Drop
                },
            )
            .ok();
        if let Some(surface) = self
            .surfaces
            .values_mut()
            .find(|surface| surface.crtc == crtc)
        {
            surface.render_timer = token;
        }
    }

    fn handle_vblank(&mut self, wm: &mut FoxycatWm, crtc: crtc::Handle) {
        let Some(surface) = self
            .surfaces
            .values_mut()
            .find(|surface| surface.crtc == crtc)
        else {
            return;
        };
        let result = surface.drm_output.frame_submitted();
        let queued_locked_frame = std::mem::take(&mut surface.queued_locked_frame);
        let output = surface.output.clone();
        let duration = frame_duration(&output);
        match result {
            Ok(_) => {
                if queued_locked_frame {
                    wm.session_lock_frame_presented(&output);
                }
                self.schedule_surface_render(crtc, duration.mul_f64(0.4));
            }
            Err(error) => {
                tracing::warn!(?error, "failed to finish DRM frame");
                self.schedule_surface_render(crtc, Duration::from_millis(50));
            }
        }
    }
}

fn render_surface<R>(wm: &mut FoxycatWm, state: &mut UdevState<R>, crtc: crtc::Handle)
where
    R: Renderer
        + ImportAll
        + ImportMem
        + ImportMemWl
        + ImportDma
        + ImportDmaWl
        + Bind<Dmabuf>
        + 'static,
    R::TextureId: Clone + Texture + Send + 'static,
    R::Error: std::error::Error + Send + Sync + 'static,
{
    let outcome = 'render: {
        let UdevState {
            renderer,
            surfaces,
            cursor_buffer,
            ..
        } = state;
        let Some(surface) = surfaces.values_mut().find(|surface| surface.crtc == crtc) else {
            return;
        };
        let Some(output_geometry) = wm.space.output_geometry(&surface.output) else {
            return;
        };
        let scale_f64 = surface.output.current_scale().fractional_scale();
        let scale = Scale::from(scale_f64);
        let pointer_location = wm
            .seat
            .get_pointer()
            .map(|pointer| pointer.current_location())
            .unwrap_or_default();

        let locked = wm.session_locked();
        let elements = if locked {
            wm.lock_render_elements(renderer, &surface.output)
                .into_iter()
                .map(SpaceRenderElements::Surface)
                .collect::<Vec<_>>()
        } else {
            match space_render_elements(renderer, [&wm.space], &surface.output, 1.0) {
                Ok(space_elements) => space_elements,
                Err(error) => {
                    tracing::warn!(?error, "failed to collect render elements");
                    break 'render RenderOutcome {
                        queued: false,
                        retry_delay: Duration::from_millis(50),
                    };
                }
            }
        };
        let mut elements = elements
            .into_iter()
            .map(UdevRenderElement::Space)
            .collect::<Vec<_>>();
        if output_geometry.to_f64().contains(pointer_location) {
            let cursor_physical: Point<f64, Physical> =
                (pointer_location - output_geometry.loc.to_f64()).to_physical(scale);
            let cursor_location: Point<i32, Physical> = (
                cursor_physical.x.round() as i32,
                cursor_physical.y.round() as i32,
            )
                .into();
            if let Ok(cursor) = MemoryRenderBufferRenderElement::from_buffer(
                renderer,
                cursor_location.to_f64(),
                cursor_buffer,
                Some(1.0),
                None,
                None,
                Kind::Cursor,
            ) {
                elements.push(UdevRenderElement::Cursor(cursor));
            }
        }

        let clear_color = if locked {
            [0.0, 0.0, 0.0, 1.0]
        } else {
            [0.1, 0.1, 0.1, 1.0]
        };
        let rendered = match surface.drm_output.render_frame(
            renderer,
            &elements,
            clear_color,
            FrameFlags::DEFAULT,
        ) {
            Ok(result) => {
                let is_empty = result.is_empty;
                drop(result);
                !is_empty
            }
            Err(error) => {
                tracing::warn!(?error, "DRM render_frame failed");
                false
            }
        };
        if rendered {
            if let Err(error) = surface.drm_output.queue_frame(()) {
                tracing::warn!(?error, "DRM queue_frame failed");
                RenderOutcome {
                    queued: false,
                    retry_delay: frame_duration(&surface.output),
                }
            } else {
                surface.queued_locked_frame = locked;
                let now = wm.start_time.elapsed();
                let output = surface.output.clone();
                if locked {
                    wm.send_lock_frame_callbacks(&output, now, None);
                } else {
                    for window in wm.space.elements() {
                        window.send_frame(&output, now, None, |_, _| Some(output.clone()));
                    }
                    let layers: Vec<_> = layer_map_for_output(&output).layers().cloned().collect();
                    for layer in layers {
                        layer.send_frame(&output, now, None, |_, _| Some(output.clone()));
                    }
                }
                RenderOutcome {
                    queued: true,
                    retry_delay: Duration::ZERO,
                }
            }
        } else {
            RenderOutcome {
                queued: false,
                retry_delay: frame_duration(&surface.output),
            }
        }
    };
    if !outcome.queued {
        state.schedule_surface_render(crtc, outcome.retry_delay.max(Duration::from_millis(1)));
    }
}

struct RenderOutcome {
    queued: bool,
    retry_delay: Duration,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renderer_selection_honors_explicit_modes() {
        let mut gl_calls = 0;
        let mut pixman_calls = 0;
        let selected = select_renderer(
            RendererChoice::Gl,
            || {
                gl_calls += 1;
                Ok("gl")
            },
            || {
                pixman_calls += 1;
                Ok("pixman")
            },
        )
        .unwrap();
        assert_eq!(selected, SelectedRenderer::Gl("gl"));
        assert_eq!((gl_calls, pixman_calls), (1, 0));

        let gl_calls = 0;
        let mut pixman_calls = 0;
        let selected = select_renderer::<&str, &str>(
            RendererChoice::Pixman,
            || {
                let _ = gl_calls;
                Err("should not be called".to_owned())
            },
            || {
                pixman_calls += 1;
                Ok("pixman")
            },
        )
        .unwrap();
        assert_eq!(selected, SelectedRenderer::Pixman("pixman"));
        assert_eq!(pixman_calls, 1);
    }

    #[test]
    fn renderer_selection_gl_failure_falls_back_only_in_auto_mode() {
        let selected: SelectedRenderer<&str, &str> = select_renderer(
            RendererChoice::Auto,
            || Err("simulated GL/EGL initialization failure".to_owned()),
            || Ok("pixman-fallback"),
        )
        .unwrap();
        assert_eq!(selected, SelectedRenderer::Pixman("pixman-fallback"));

        let result = select_renderer::<&str, &str>(
            RendererChoice::Gl,
            || Err("simulated GL/EGL initialization failure".to_owned()),
            || panic!("pixman must not be used when renderer = gl"),
        );
        assert!(result.is_err());

        let selected: SelectedRenderer<&str, &str> = select_renderer(
            RendererChoice::Auto,
            || Ok("gl"),
            || Err("pixman unavailable".to_owned()),
        )
        .unwrap();
        assert_eq!(selected, SelectedRenderer::Gl("gl"));
    }
}
