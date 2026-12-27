//! `zwlr_screencopy_manager_v1` support (`SPEC-WM-001` FR-WM-025).
//!
//! Captures render the output's current composited scene (normal windows,
//! layer-shell surfaces, lock surfaces when locked, and optionally the
//! pointer cursor) through the active backend renderer into an offscreen
//! framebuffer, then copy the resulting ARGB8888 pixels into the client's
//! wl_shm buffer. Full-output captures use the output's mode geometry; region
//! captures are clipped in output logical coordinates, transformed by the
//! output's rotation/flip and scaled by the output scale.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use smithay::{
    backend::{
        allocator::Fourcc,
        renderer::{
            Bind, ExportMem, ImportAll, ImportDmaWl, ImportMem, ImportMemWl, Offscreen, Renderer,
            Texture,
            damage::OutputDamageTracker,
            element::{
                Element, Id, Kind, RenderElement, UnderlyingStorage,
                memory::{MemoryRenderBuffer, MemoryRenderBufferRenderElement},
                surface::WaylandSurfaceRenderElement,
            },
            utils::{CommitCounter, DamageSet, OpaqueRegions},
        },
    },
    desktop::space::{SpaceRenderElements, space_render_elements},
    output::Output,
    reexports::{
        wayland_protocols_wlr::screencopy::v1::server::{
            zwlr_screencopy_frame_v1::{
                Error as FrameError, Flags as FrameFlags, Request as FrameRequest,
                ZwlrScreencopyFrameV1,
            },
            zwlr_screencopy_manager_v1::{Request as ManagerRequest, ZwlrScreencopyManagerV1},
        },
        wayland_server::{
            New, Resource,
            protocol::{wl_buffer, wl_output::WlOutput, wl_shm},
        },
    },
    utils::{Buffer as BufferCoords, Logical, Physical, Point, Rectangle, Scale, Size, Transform},
    wayland::shm,
};

use crate::{FoxycatWm, window::WmRenderElement};

/// Render elements used for a screencopy capture.
enum ScreencopyRenderElement<R>
where
    R: Renderer + ImportAll + ImportMem + ImportMemWl + ImportDmaWl,
    R::TextureId: 'static,
{
    Space(SpaceRenderElements<R, WmRenderElement<R>>),
    Lock(WaylandSurfaceRenderElement<R>),
    Cursor(MemoryRenderBufferRenderElement<R>),
}

impl<R> Element for ScreencopyRenderElement<R>
where
    R: Renderer + ImportAll + ImportMem + ImportMemWl + ImportDmaWl,
    R::TextureId: 'static,
{
    fn id(&self) -> &Id {
        match self {
            Self::Space(element) => element.id(),
            Self::Lock(element) => element.id(),
            Self::Cursor(element) => element.id(),
        }
    }

    fn current_commit(&self) -> CommitCounter {
        match self {
            Self::Space(element) => element.current_commit(),
            Self::Lock(element) => element.current_commit(),
            Self::Cursor(element) => element.current_commit(),
        }
    }

    fn location(&self, scale: Scale<f64>) -> Point<i32, Physical> {
        match self {
            Self::Space(element) => element.location(scale),
            Self::Lock(element) => element.location(scale),
            Self::Cursor(element) => element.location(scale),
        }
    }

    fn src(&self) -> Rectangle<f64, BufferCoords> {
        match self {
            Self::Space(element) => element.src(),
            Self::Lock(element) => element.src(),
            Self::Cursor(element) => element.src(),
        }
    }

    fn transform(&self) -> Transform {
        match self {
            Self::Space(element) => element.transform(),
            Self::Lock(element) => element.transform(),
            Self::Cursor(element) => element.transform(),
        }
    }

    fn geometry(&self, scale: Scale<f64>) -> Rectangle<i32, Physical> {
        match self {
            Self::Space(element) => element.geometry(scale),
            Self::Lock(element) => element.geometry(scale),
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
            Self::Lock(element) => element.damage_since(scale, commit),
            Self::Cursor(element) => element.damage_since(scale, commit),
        }
    }

    fn opaque_regions(&self, scale: Scale<f64>) -> OpaqueRegions<i32, Physical> {
        match self {
            Self::Space(element) => element.opaque_regions(scale),
            Self::Lock(element) => element.opaque_regions(scale),
            Self::Cursor(element) => element.opaque_regions(scale),
        }
    }

    fn alpha(&self) -> f32 {
        match self {
            Self::Space(element) => element.alpha(),
            Self::Lock(element) => element.alpha(),
            Self::Cursor(element) => element.alpha(),
        }
    }

    fn kind(&self) -> Kind {
        match self {
            Self::Space(element) => element.kind(),
            Self::Lock(element) => element.kind(),
            Self::Cursor(element) => element.kind(),
        }
    }
}

impl<R> RenderElement<R> for ScreencopyRenderElement<R>
where
    R: Renderer + ImportAll + ImportMem + ImportMemWl + ImportDmaWl,
    R::TextureId: 'static,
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
            Self::Lock(element) => {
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
            Self::Lock(element) => element.underlying_storage(renderer),
            Self::Cursor(element) => element.underlying_storage(renderer),
        }
    }
}

/// Output region and buffer parameters for one frame copy.
#[derive(Debug, Clone)]
pub(crate) struct ScreencopyRequest {
    pub output: Output,
    pub overlay_cursor: bool,
    /// Physical rectangle in the output framebuffer selected for capture.
    pub buffer_box: Rectangle<i32, Physical>,
    pub width: u32,
    pub height: u32,
    pub stride: u32,
}

/// Trait implemented by the active backend renderer for screencopy captures.
pub(crate) trait ScreencopyBackend {
    fn capture_shm(
        &mut self,
        wm: &mut FoxycatWm,
        request: &ScreencopyRequest,
        buffer: &wl_buffer::WlBuffer,
    ) -> Result<(), String>;
}

/// Per-frame Wayland user data.
pub(crate) struct ScreencopyFrameData {
    request: Option<ScreencopyRequest>,
    used: AtomicBool,
}

/// Computes the physical output buffer rectangle for a region capture.
///
/// `region` is in output logical coordinates and is clipped to
/// `logical_size`. The clipped rectangle is converted to output-buffer
/// physical coordinates honoring `scale` and the output `transform` (using
/// the same inverse-transform mapping the renderer uses for display).
#[allow(clippy::too_many_arguments)]
fn region_buffer_box(
    logical_size: Size<i32, Logical>,
    mode_size: Size<i32, Physical>,
    transform: Transform,
    scale: f64,
    x: i32,
    y: i32,
    width: i32,
    height: i32,
) -> Option<Rectangle<i32, Physical>> {
    if width <= 0
        || height <= 0
        || logical_size.w <= 0
        || logical_size.h <= 0
        || mode_size.w <= 0
        || mode_size.h <= 0
        || !scale.is_finite()
        || scale <= 0.0
    {
        return None;
    }
    let x1 = i64::from(x).max(0);
    let y1 = i64::from(y).max(0);
    let x2 = (i64::from(x) + i64::from(width)).min(i64::from(logical_size.w));
    let y2 = (i64::from(y) + i64::from(height)).min(i64::from(logical_size.h));
    if x2 <= x1 || y2 <= y1 {
        return None;
    }

    let scaled = Rectangle::new(
        Point::from((
            (x1 as f64 * scale).round() as i32,
            (y1 as f64 * scale).round() as i32,
        )),
        Size::from((
            ((x2 - x1) as f64 * scale).round().max(1.0) as i32,
            ((y2 - y1) as f64 * scale).round().max(1.0) as i32,
        )),
    );
    // The renderer receives the inverse of the output transform; the
    // logical-orientation physical coordinate space has the transformed size.
    let dst_transform = transform.invert();
    let coordinate_size = Transform::Normal.transform_size(mode_size);
    let coordinate_size = transform.transform_size(coordinate_size);
    let physical = dst_transform.transform_rect_in(scaled, &coordinate_size);
    let bounds = Rectangle::from_size(mode_size);
    let left = physical.loc.x.max(bounds.loc.x);
    let top = physical.loc.y.max(bounds.loc.y);
    let right = (physical.loc.x + physical.size.w).min(bounds.loc.x + bounds.size.w);
    let bottom = (physical.loc.y + physical.size.h).min(bounds.loc.y + bounds.size.h);
    if right <= left || bottom <= top {
        return None;
    }
    Some(Rectangle::new(
        Point::from((left, top)),
        Size::from((right - left, bottom - top)),
    ))
}

/// Builds the capture scene for `output`.
fn build_capture_elements<R>(
    wm: &FoxycatWm,
    renderer: &mut R,
    request: &ScreencopyRequest,
) -> Result<Vec<ScreencopyRenderElement<R>>, String>
where
    R: Renderer + ImportAll + ImportMem + ImportMemWl + ImportDmaWl,
    R::TextureId: Clone + Texture + Send + 'static,
{
    let mut elements = Vec::new();
    if wm.session_locked() {
        elements.extend(
            wm.lock_render_elements(renderer, &request.output)
                .into_iter()
                .map(ScreencopyRenderElement::Lock),
        );
    } else {
        let space_elements = space_render_elements(renderer, [&wm.space], &request.output, 1.0)
            .map_err(|error| format!("failed to collect output render elements: {error}"))?;
        elements.extend(
            space_elements
                .into_iter()
                .map(ScreencopyRenderElement::Space),
        );
    }

    if request.overlay_cursor
        && let Some(pointer) = wm.seat.get_pointer()
        && let Some(geometry) = wm.space.output_geometry(&request.output)
    {
        let location = pointer.current_location();
        if geometry.to_f64().contains(location) {
            let scale = request.output.current_scale().fractional_scale();
            let cursor_physical: Point<f64, Physical> =
                (location - geometry.loc.to_f64()).to_physical(scale);
            let cursor_location = Point::<i32, Physical>::from((
                cursor_physical.x.round() as i32,
                cursor_physical.y.round() as i32,
            ));
            let cursor = create_cursor_buffer();
            if let Ok(element) = MemoryRenderBufferRenderElement::from_buffer(
                renderer,
                cursor_location.to_f64(),
                &cursor,
                Some(1.0),
                None,
                None,
                Kind::Cursor,
            ) {
                // Render elements are ordered front-to-back; the cursor is
                // topmost and must come before normal/layer content.
                elements.insert(0, ScreencopyRenderElement::Cursor(element));
            }
        }
    }
    Ok(elements)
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

/// Copies captured pixels (in the output framebuffer's full physical layout)
/// into the client's wl_shm ARGB8888 buffer.
///
/// Renderer mappings expose rows matching the framebuffer coordinate space
/// used by output transforms (top row first), so the requested physical
/// rectangle is copied directly.
#[allow(clippy::too_many_arguments)]
fn copy_pixels_to_shm(
    buffer: &wl_buffer::WlBuffer,
    pixels: &[u8],
    full_size: Size<i32, BufferCoords>,
    buffer_box: Rectangle<i32, Physical>,
    width: u32,
    height: u32,
    stride: u32,
) -> Result<(), String> {
    let full_w = full_size.w.max(0) as usize;
    let full_h = full_size.h.max(0) as usize;
    let row_bytes = width as usize * 4;
    if width == 0
        || height == 0
        || buffer_box.loc.x < 0
        || buffer_box.loc.y < 0
        || buffer_box.loc.x + width as i32 > full_size.w
        || buffer_box.loc.y + height as i32 > full_size.h
        || stride as usize != row_bytes
        || pixels.len() < full_w * full_h * 4
    {
        return Err("invalid capture rectangle or pixel buffer".to_owned());
    }

    shm::with_buffer_contents_mut(buffer, |ptr, len, data| -> Result<(), String> {
        if data.format != wl_shm::Format::Argb8888
            || data.width != width as i32
            || data.height != height as i32
            || data.stride != stride as i32
        {
            return Err("client buffer attributes changed".to_owned());
        }
        let offset = usize::try_from(data.offset)
            .map_err(|_| "invalid shared-memory buffer offset".to_owned())?;
        let dst_stride = stride as usize;
        let needed = offset
            .checked_add(
                dst_stride
                    .checked_mul(height as usize)
                    .ok_or_else(|| "shared-memory buffer too large".to_owned())?,
            )
            .ok_or_else(|| "shared-memory buffer too large".to_owned())?;
        if needed > len {
            return Err("shared-memory buffer too small".to_owned());
        }
        let src_row_bytes = full_w * 4;
        for row in 0..height as usize {
            let screen_y = buffer_box.loc.y + row as i32;
            let src_start =
                screen_y.max(0) as usize * src_row_bytes + buffer_box.loc.x.max(0) as usize * 4;
            let dst_start = offset + row * dst_stride;
            // SAFETY: bounds were validated above and the shm mapping is valid
            // for the duration of this closure.
            unsafe {
                std::ptr::copy_nonoverlapping(
                    pixels.as_ptr().add(src_start),
                    ptr.add(dst_start),
                    row_bytes,
                );
            }
        }
        Ok(())
    })
    .map_err(|error| format!("failed to access client buffer: {error:?}"))??;
    Ok(())
}

/// Renders the output scene into an offscreen framebuffer and copies the
/// requested rectangle into the client's shm buffer.
pub(crate) fn capture_output_to_shm<R, T>(
    wm: &mut FoxycatWm,
    renderer: &mut R,
    request: &ScreencopyRequest,
    buffer: &wl_buffer::WlBuffer,
) -> Result<(), String>
where
    R: Renderer
        + ImportAll
        + ImportMem
        + ImportMemWl
        + ImportDmaWl
        + Offscreen<T>
        + Bind<T>
        + ExportMem,
    R::TextureId: Clone + Texture + Send + 'static,
{
    if wm.space.output_geometry(&request.output).is_none() {
        return Err("output is no longer active".to_owned());
    }
    let mode = request
        .output
        .current_mode()
        .ok_or_else(|| "output has no current mode".to_owned())?;
    let full_size = Size::<i32, BufferCoords>::from((mode.size.w, mode.size.h));
    if full_size.w <= 0 || full_size.h <= 0 {
        return Err("output has an empty mode".to_owned());
    }

    let mut offscreen = Offscreen::<T>::create_buffer(renderer, Fourcc::Argb8888, full_size)
        .map_err(|error| format!("failed to create offscreen render target: {error}"))?;
    let elements = build_capture_elements(wm, renderer, request)?;
    let mut framebuffer = renderer
        .bind(&mut offscreen)
        .map_err(|error| format!("failed to bind offscreen render target: {error}"))?;
    let clear_color = if wm.session_locked() {
        [0.0, 0.0, 0.0, 1.0]
    } else {
        [0.1, 0.1, 0.1, 1.0]
    };
    let mut damage_tracker = OutputDamageTracker::from_output(&request.output);
    let render_result = damage_tracker
        .render_output(renderer, &mut framebuffer, 0, &elements, clear_color)
        .map_err(|error| format!("failed to render capture frame: {error}"))?;
    renderer
        .wait(&render_result.sync)
        .map_err(|error| format!("failed to synchronize capture frame: {error}"))?;

    let mapping = renderer
        .copy_framebuffer(
            &framebuffer,
            Rectangle::from_size(full_size),
            Fourcc::Argb8888,
        )
        .map_err(|error| format!("failed to read back capture frame: {error}"))?;
    let mapping_size = mapping.size();
    let pixels = renderer
        .map_texture(&mapping)
        .map_err(|error| format!("failed to map capture frame: {error}"))?;
    if mapping_size != full_size {
        return Err("renderer returned an unexpected capture size".to_owned());
    }
    copy_pixels_to_shm(
        buffer,
        pixels,
        full_size,
        request.buffer_box,
        request.width,
        request.height,
        request.stride,
    )
}

fn create_screencopy_frame(
    state: &FoxycatWm,
    frame: New<ZwlrScreencopyFrameV1>,
    data_init: &mut smithay::reexports::wayland_server::DataInit<'_, FoxycatWm>,
    manager_version: u32,
    output: WlOutput,
    overlay_cursor: i32,
    region: Option<(i32, i32, i32, i32)>,
) -> ZwlrScreencopyFrameV1 {
    let request = (|| -> Option<ScreencopyRequest> {
        let output = Output::from_resource(&output)?;
        let geometry = state.space.output_geometry(&output)?;
        let mode = output.current_mode()?;
        if mode.size.w <= 0 || mode.size.h <= 0 || geometry.size.w <= 0 || geometry.size.h <= 0 {
            return None;
        }
        let buffer_box = match region {
            Some((x, y, width, height)) => region_buffer_box(
                geometry.size,
                mode.size,
                output.current_transform(),
                output.current_scale().fractional_scale(),
                x,
                y,
                width,
                height,
            )?,
            None => Rectangle::from_size(mode.size),
        };
        let width = u32::try_from(buffer_box.size.w).ok()?;
        let height = u32::try_from(buffer_box.size.h).ok()?;
        if width == 0 || height == 0 {
            return None;
        }
        let stride = width.checked_mul(4)?;
        Some(ScreencopyRequest {
            output,
            overlay_cursor: overlay_cursor != 0,
            buffer_box,
            width,
            height,
            stride,
        })
    })();

    let frame_resource = data_init.init(
        frame,
        ScreencopyFrameData {
            request: request.clone(),
            used: AtomicBool::new(false),
        },
    );
    match request {
        Some(request) => {
            frame_resource.buffer(
                wl_shm::Format::Argb8888,
                request.width,
                request.height,
                request.stride,
            );
            if manager_version >= 3 {
                frame_resource.buffer_done();
            }
        }
        None => {
            frame_resource.failed();
        }
    }
    frame_resource
}

fn ready_timestamp() -> (u32, u32, u32) {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let secs = now.as_secs();
    ((secs >> 32) as u32, secs as u32, now.subsec_nanos())
}

fn validate_shm_buffer(
    frame: &ZwlrScreencopyFrameV1,
    request: &ScreencopyRequest,
    buffer: &wl_buffer::WlBuffer,
) -> bool {
    let result = shm::with_buffer_contents(buffer, |_ptr, len, data| {
        if data.format != wl_shm::Format::Argb8888 {
            return Err("invalid buffer format");
        }
        if data.width != request.width as i32 || data.height != request.height as i32 {
            return Err("invalid buffer dimensions");
        }
        if data.stride != request.stride as i32 {
            return Err("invalid buffer stride");
        }
        let expected_end = i64::from(data.offset) + i64::from(data.stride) * i64::from(data.height);
        if data.offset < 0 || expected_end < 0 || expected_end > len as i64 {
            return Err("invalid shared memory buffer size");
        }
        Ok(())
    });
    match result {
        Ok(Ok(())) => true,
        Ok(Err(message)) => {
            frame.post_error(FrameError::InvalidBuffer, message);
            false
        }
        Err(shm::BufferAccessError::BadMap) => false,
        Err(_) => {
            frame.post_error(FrameError::InvalidBuffer, "unsupported buffer type");
            false
        }
    }
}

fn perform_copy(
    state: &mut FoxycatWm,
    frame: &ZwlrScreencopyFrameV1,
    data: &ScreencopyFrameData,
    buffer: &wl_buffer::WlBuffer,
    with_damage: bool,
) {
    if data.used.swap(true, Ordering::AcqRel) {
        frame.post_error(FrameError::AlreadyUsed, "frame already used");
        return;
    }
    let Some(request) = data.request.as_ref() else {
        frame.failed();
        return;
    };
    if !validate_shm_buffer(frame, request, buffer) {
        return;
    }

    let backend = state.screencopy_backend.clone();
    let result = match backend {
        Some(backend) => match backend.try_borrow_mut() {
            Ok(mut backend) => backend.capture_shm(state, request, buffer),
            Err(_) => Err("renderer is busy".to_owned()),
        },
        None => Err("no screencopy renderer backend".to_owned()),
    };
    match result {
        Ok(()) => {
            frame.flags(FrameFlags::empty());
            if with_damage {
                frame.damage(0, 0, request.width, request.height);
            }
            let (sec_hi, sec_lo, nsec) = ready_timestamp();
            frame.ready(sec_hi, sec_lo, nsec);
        }
        Err(error) => {
            tracing::warn!(?error, "screencopy frame copy failed");
            frame.failed();
        }
    }
}

impl smithay::reexports::wayland_server::GlobalDispatch<ZwlrScreencopyManagerV1, ()> for FoxycatWm {
    fn bind(
        _state: &mut Self,
        _handle: &smithay::reexports::wayland_server::DisplayHandle,
        _client: &smithay::reexports::wayland_server::Client,
        resource: New<ZwlrScreencopyManagerV1>,
        _global_data: &(),
        data_init: &mut smithay::reexports::wayland_server::DataInit<'_, Self>,
    ) {
        data_init.init(resource, ());
    }
}

impl smithay::reexports::wayland_server::Dispatch<ZwlrScreencopyManagerV1, ()> for FoxycatWm {
    fn request(
        state: &mut Self,
        _client: &smithay::reexports::wayland_server::Client,
        resource: &ZwlrScreencopyManagerV1,
        request: ManagerRequest,
        _data: &(),
        _dhandle: &smithay::reexports::wayland_server::DisplayHandle,
        data_init: &mut smithay::reexports::wayland_server::DataInit<'_, Self>,
    ) {
        match request {
            ManagerRequest::CaptureOutput {
                frame,
                overlay_cursor,
                output,
            } => {
                create_screencopy_frame(
                    state,
                    frame,
                    data_init,
                    resource.version(),
                    output,
                    overlay_cursor,
                    None,
                );
            }
            ManagerRequest::CaptureOutputRegion {
                frame,
                overlay_cursor,
                output,
                x,
                y,
                width,
                height,
            } => {
                create_screencopy_frame(
                    state,
                    frame,
                    data_init,
                    resource.version(),
                    output,
                    overlay_cursor,
                    Some((x, y, width, height)),
                );
            }
            ManagerRequest::Destroy => {}
            _ => unreachable!(),
        }
    }
}

impl smithay::reexports::wayland_server::Dispatch<ZwlrScreencopyFrameV1, ScreencopyFrameData>
    for FoxycatWm
{
    fn request(
        state: &mut Self,
        _client: &smithay::reexports::wayland_server::Client,
        resource: &ZwlrScreencopyFrameV1,
        request: FrameRequest,
        data: &ScreencopyFrameData,
        _dhandle: &smithay::reexports::wayland_server::DisplayHandle,
        _data_init: &mut smithay::reexports::wayland_server::DataInit<'_, Self>,
    ) {
        match request {
            FrameRequest::Copy { buffer } => {
                perform_copy(state, resource, data, &buffer, false);
            }
            FrameRequest::CopyWithDamage { buffer } => {
                perform_copy(state, resource, data, &buffer, true);
            }
            FrameRequest::Destroy => {}
            _ => unreachable!(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn size(w: i32, h: i32) -> Size<i32, Logical> {
        Size::from((w, h))
    }

    fn mode(w: i32, h: i32) -> Size<i32, Physical> {
        Size::from((w, h))
    }

    /// REQ: FR-WM-025 — full logical regions map to the complete output
    /// framebuffer, accounting for rotation and scale.
    #[test]
    fn region_buffer_box_handles_scale_and_rotation() {
        assert_eq!(
            region_buffer_box(
                size(1280, 700),
                mode(1280, 700),
                Transform::Normal,
                1.0,
                0,
                0,
                1280,
                700
            ),
            Some(Rectangle::new((0, 0).into(), (1280, 700).into()))
        );
        assert_eq!(
            region_buffer_box(
                size(640, 350),
                mode(1280, 700),
                Transform::Normal,
                2.0,
                0,
                0,
                640,
                350
            ),
            Some(Rectangle::new((0, 0).into(), (1280, 700).into()))
        );
        assert_eq!(
            region_buffer_box(
                size(700, 1280),
                mode(1280, 700),
                Transform::_90,
                1.0,
                0,
                0,
                700,
                1280
            ),
            Some(Rectangle::new((0, 0).into(), (1280, 700).into()))
        );
        assert_eq!(
            region_buffer_box(
                size(700, 1280),
                mode(1280, 700),
                Transform::_90,
                1.0,
                10,
                20,
                30,
                40
            ),
            Some(Rectangle::new((20, 700 - 10 - 30).into(), (40, 30).into()))
        );
        assert_eq!(
            region_buffer_box(
                size(700, 1280),
                mode(1280, 700),
                Transform::Flipped90,
                1.0,
                10,
                20,
                30,
                40
            ),
            Some(Rectangle::new((20, 10).into(), (40, 30).into()))
        );
        assert_eq!(
            region_buffer_box(
                size(700, 1280),
                mode(1280, 700),
                Transform::Flipped270,
                1.0,
                10,
                20,
                30,
                40
            ),
            Some(Rectangle::new((1220, 660).into(), (40, 30).into()))
        );
    }

    /// REQ: FR-WM-025 — region limits account for fractional scale and clamp
    /// to the output buffer extents.
    #[test]
    fn region_buffer_box_scales_and_clamps() {
        assert_eq!(
            region_buffer_box(
                size(640, 350),
                mode(1280, 700),
                Transform::Normal,
                2.0,
                100,
                50,
                30,
                40
            ),
            Some(Rectangle::new((200, 100).into(), (60, 80).into()))
        );
        assert_eq!(
            region_buffer_box(
                size(1024, 560),
                mode(2560, 1400),
                Transform::Normal,
                2.5,
                1000,
                500,
                100,
                100
            ),
            Some(Rectangle::new((2500, 1250).into(), (60, 150).into()))
        );
    }

    /// REQ: FR-WM-025 — region capture clips to the output extents and
    /// rejects empty/out-of-bounds requests.
    #[test]
    fn region_buffer_box_clips_and_rejects_empty() {
        assert_eq!(
            region_buffer_box(
                size(100, 100),
                mode(100, 100),
                Transform::Normal,
                1.0,
                -10,
                -10,
                30,
                30
            ),
            Some(Rectangle::new((0, 0).into(), (20, 20).into()))
        );
        assert_eq!(
            region_buffer_box(
                size(100, 100),
                mode(100, 100),
                Transform::Normal,
                1.0,
                90,
                90,
                30,
                30
            ),
            Some(Rectangle::new((90, 90).into(), (10, 10).into()))
        );
        assert_eq!(
            region_buffer_box(
                size(100, 100),
                mode(100, 100),
                Transform::Normal,
                1.0,
                200,
                0,
                10,
                10
            ),
            None
        );
        assert_eq!(
            region_buffer_box(
                size(100, 100),
                mode(100, 100),
                Transform::Normal,
                1.0,
                0,
                0,
                0,
                10
            ),
            None
        );
    }
}
