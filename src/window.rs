//! Space element wrapper that adds FoxyCat server-side decorations to
//! managed toplevel windows (FR-WM-011).

use std::sync::{Arc, Mutex};

use smithay::{
    backend::{
        allocator::Fourcc,
        renderer::{
            ImportAll, ImportMem, Renderer, Texture,
            element::{
                AsRenderElements, Kind,
                memory::{MemoryRenderBuffer, MemoryRenderBufferRenderElement},
                surface::WaylandSurfaceRenderElement,
            },
        },
    },
    desktop::{Window, WindowSurfaceType, space::SpaceElement},
    output::Output,
    utils::{IsAlive, Logical, Physical, Point, Rectangle, Scale, Size, Transform},
    wayland::seat::WaylandFocus,
    xwayland::X11Surface,
};

use crate::{
    decorations::{DecorationButton, Decorations, FrameHit},
    focus::FocusTarget,
};

smithay::backend::renderer::element::render_elements! {
    /// Render elements for managed windows: compositor-drawn window content
    /// and server-side titlebar decorations.
    pub WmRenderElement<R> where R: ImportAll + ImportMem;
    Surface = WaylandSurfaceRenderElement<R>,
    Decoration = MemoryRenderBufferRenderElement<R>,
}

struct WindowDecoration {
    decorations: Arc<Decorations>,
    server_side: bool,
    title: String,
    active: bool,
    hovered: Option<DecorationButton>,
    content_width: i32,
    content_height: i32,
    content_loc: Point<i32, Logical>,
    buffer: MemoryRenderBuffer,
    dirty: bool,
}

impl WindowDecoration {
    fn new(decorations: Arc<Decorations>) -> Self {
        Self {
            decorations,
            server_side: false,
            title: String::new(),
            active: false,
            hovered: None,
            content_width: 1,
            content_height: 1,
            content_loc: Point::from((0, 0)),
            buffer: MemoryRenderBuffer::new(Fourcc::Abgr8888, (1, 1), 1, Transform::Normal, None),
            dirty: true,
        }
    }

    fn titlebar_height(&self) -> i32 {
        if self.server_side {
            self.decorations.titlebar_height()
        } else {
            0
        }
    }

    fn frame_size(&self) -> Size<i32, Logical> {
        let content_height = self.content_height.max(1);
        Size::from((
            self.content_width.max(1),
            content_height + self.titlebar_height(),
        ))
    }

    /// Offset from the managed element's render origin to the client's
    /// surface origin (logical pixels). Server-side frames render the
    /// titlebar at the frame origin and the client below it; CSD clients
    /// render their surface at the render origin reported via
    /// `ManagedWindow::geometry().loc`.
    fn content_offset(&self) -> Point<i32, Logical> {
        if self.server_side {
            Point::from((
                -self.content_loc.x,
                self.decorations.titlebar_height() - self.content_loc.y,
            ))
        } else {
            Point::from((0, 0))
        }
    }

    fn refresh_from_window(&mut self, window: &Window) {
        let geometry = window_content_geometry(window);
        let width = geometry.size.w.max(1);
        let height = geometry.size.h.max(1);
        if self.content_width != width
            || self.content_height != height
            || self.content_loc != geometry.loc
        {
            self.content_width = width;
            self.content_height = height;
            self.content_loc = geometry.loc;
            self.dirty = true;
        }
    }

    fn mark_dirty(&mut self) {
        self.dirty = true;
    }

    fn render_buffer_if_dirty(&mut self) {
        if !self.dirty || !self.server_side {
            return;
        }
        let width = self.content_width.max(1);
        let height = self.decorations.titlebar_height().max(1);
        let mut context = self.buffer.render();
        context.resize((width, height));
        let rendered: Result<(), ()> = context.draw(|memory| {
            self.decorations
                .render_titlebar(&self.title, width, self.active, self.hovered, memory);
            Ok(vec![Rectangle::from_size(Size::from((width, height)))])
        });
        if rendered.is_ok() {
            self.dirty = false;
        }
        context.update_opaque_regions(None);
    }
}

fn window_content_geometry(window: &Window) -> Rectangle<i32, Logical> {
    if let Some(x11) = window.x11_surface() {
        let size = x11.geometry().size;
        Rectangle::from_size(Size::from((size.w.max(1), size.h.max(1))))
    } else {
        let geometry = window.geometry();
        Rectangle::new(
            geometry.loc,
            Size::from((geometry.size.w.max(1), geometry.size.h.max(1))),
        )
    }
}

/// A managed toplevel window (xdg-shell or XWayland X11) with optional
/// compositor-drawn server-side decorations.
///
/// Clones share the same window and decoration state, making it cheap to store
/// in the toplevel registry, the Smithay `Space`, and pointer grabs.
#[derive(Clone)]
pub struct ManagedWindow {
    inner: Window,
    decoration: Arc<Mutex<WindowDecoration>>,
}

impl ManagedWindow {
    pub fn new(window: Window, decorations: Arc<Decorations>) -> Self {
        Self {
            inner: window,
            decoration: Arc::new(Mutex::new(WindowDecoration::new(decorations))),
        }
    }

    /// Creates a managed X11 window; XWayland windows always receive
    /// server-side decorations (FR-WM-011).
    pub fn new_x11(x11: X11Surface, decorations: Arc<Decorations>) -> Self {
        let window = Self::new(Window::new_x11_window(x11), decorations);
        window.set_server_side(true);
        window
    }

    pub fn inner(&self) -> &Window {
        &self.inner
    }

    pub fn x11_surface(&self) -> Option<&X11Surface> {
        self.inner.x11_surface()
    }

    pub fn is_x11(&self) -> bool {
        self.inner.is_x11()
    }

    /// Wayland surface associated with this window, if any.
    pub fn target_wl_surface(
        &self,
    ) -> Option<smithay::reexports::wayland_server::protocol::wl_surface::WlSurface> {
        self.inner.wl_surface().map(|surface| surface.into_owned())
    }

    /// Input (keyboard/pointer) focus target for this window.
    pub fn focus_target(&self) -> Option<FocusTarget> {
        if let Some(x11) = self.inner.x11_surface() {
            Some(FocusTarget::X11Surface(x11.clone()))
        } else {
            self.target_wl_surface().map(FocusTarget::WlSurface)
        }
    }

    /// Requests the client to close the window.
    pub fn request_close(&self) {
        if let Some(toplevel) = self.inner.toplevel() {
            toplevel.send_close();
        } else if let Some(x11) = self.inner.x11_surface()
            && let Err(error) = x11.close()
        {
            tracing::warn!(
                ?error,
                window = x11.window_id(),
                "failed to close X11 window"
            );
        }
    }

    pub fn server_side(&self) -> bool {
        self.decoration
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .server_side
    }

    pub fn set_server_side(&self, enabled: bool) {
        let mut decoration = self
            .decoration
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if decoration.server_side != enabled {
            decoration.server_side = enabled;
            decoration.mark_dirty();
        }
    }

    /// Updates the window's activated state and server-side titlebar visuals;
    /// returns whether the client activation state changed.
    pub fn set_activated(&self, activated: bool) -> bool {
        let changed = self.inner.set_activated(activated);
        let mut decoration = self
            .decoration
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if decoration.active != activated {
            decoration.active = activated;
            decoration.mark_dirty();
        }
        changed
    }

    pub fn set_title(&self, title: impl Into<String>) {
        let title = title.into();
        let mut decoration = self
            .decoration
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if decoration.title != title {
            decoration.title = title;
            decoration.mark_dirty();
        }
    }

    pub fn set_hovered(&self, hovered: Option<DecorationButton>) {
        let mut decoration = self
            .decoration
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if decoration.hovered != hovered {
            decoration.hovered = hovered;
            decoration.mark_dirty();
        }
    }

    pub fn hovered(&self) -> Option<DecorationButton> {
        self.decoration
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .hovered
    }

    pub fn titlebar_height(&self) -> i32 {
        self.decoration
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .titlebar_height()
    }

    pub fn frame_size(&self) -> Size<i32, Logical> {
        self.decoration
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .frame_size()
    }

    pub fn content_size(&self) -> Size<i32, Logical> {
        let decoration = self
            .decoration
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        Size::from((
            decoration.content_width.max(1),
            decoration.content_height.max(1),
        ))
    }

    /// Offset from the element render origin to the client's surface origin.
    pub fn content_offset(&self) -> Point<i32, Logical> {
        self.decoration
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .content_offset()
    }

    /// Re-reads the client surface geometry so titlebar width tracks content
    /// resizes. Call after commits or before rendering.
    pub fn sync_content_size(&self) {
        let mut decoration = self
            .decoration
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        decoration.refresh_from_window(&self.inner);
    }

    /// Hit-tests a point relative to the top-left of the frame.
    pub fn hit_test(&self, local: Point<f64, Logical>) -> FrameHit {
        let decoration = self
            .decoration
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let frame_size = decoration.frame_size();
        decoration
            .decorations
            .hit_test(frame_size, local, decoration.server_side)
    }

    /// Returns the hit test and frame-local point for a space-relative point
    /// when its frame contains the point.
    pub fn hit_test_space_point(
        &self,
        frame_origin: Point<i32, Logical>,
        point: Point<f64, Logical>,
    ) -> Option<FrameHit> {
        let local = point - frame_origin.to_f64();
        let bounds = self.bbox().to_f64();
        if bounds.contains(local) {
            Some(self.hit_test(local))
        } else {
            None
        }
    }

    pub fn content_point(&self, local: Point<f64, Logical>) -> Point<f64, Logical> {
        local - self.content_offset().to_f64()
    }

    pub fn surface_under_content(
        &self,
        local: Point<f64, Logical>,
    ) -> Option<(
        smithay::reexports::wayland_server::protocol::wl_surface::WlSurface,
        Point<i32, Logical>,
    )> {
        let offset = self.content_offset();
        let content_point = local - offset.to_f64();
        if self.server_side() && content_point.y < 0.0 {
            return None;
        }
        self.inner
            .surface_under(content_point, WindowSurfaceType::ALL)
            .map(|(surface, location)| (surface, location + offset))
    }
}

impl std::ops::Deref for ManagedWindow {
    type Target = Window;

    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}

impl PartialEq for ManagedWindow {
    fn eq(&self, other: &Self) -> bool {
        self.inner == other.inner
    }
}

impl Eq for ManagedWindow {}

impl std::fmt::Debug for ManagedWindow {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ManagedWindow")
            .field("inner", &self.inner)
            .finish()
    }
}

impl IsAlive for ManagedWindow {
    fn alive(&self) -> bool {
        self.inner.alive()
    }
}

impl SpaceElement for ManagedWindow {
    fn geometry(&self) -> Rectangle<i32, Logical> {
        let decoration = self
            .decoration
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let size = decoration.frame_size();
        if decoration.server_side {
            Rectangle::from_size(size)
        } else {
            // Smithay subtracts this loc from the space location to derive
            // the render origin, aligning the space geometry with the
            // client's visible xdg_surface window geometry.
            Rectangle::new(decoration.content_loc, size)
        }
    }

    fn bbox(&self) -> Rectangle<i32, Logical> {
        let (server_side, titlebar, width, content_offset) = {
            let decoration = self
                .decoration
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let size = decoration.frame_size();
            (
                decoration.server_side,
                decoration.decorations.titlebar_height(),
                size.w,
                decoration.content_offset(),
            )
        };
        let inner_bbox = self.inner.bbox_with_popups();
        if server_side {
            let titlebar_rect = Rectangle::from_size(Size::from((width, titlebar)));
            let content_rect = Rectangle::new(inner_bbox.loc + content_offset, inner_bbox.size);
            titlebar_rect.merge(content_rect)
        } else {
            inner_bbox
        }
    }

    fn is_in_input_region(&self, point: &Point<f64, Logical>) -> bool {
        let decoration = self
            .decoration
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if decoration.server_side {
            let frame_size = decoration.frame_size();
            let frame = Rectangle::from_size(frame_size).to_f64();
            if !frame.contains(*point) {
                return false;
            }
            let titlebar = f64::from(decoration.titlebar_height());
            if point.y < titlebar {
                return true;
            }
            let content_point = *point - decoration.content_offset().to_f64();
            self.inner.is_in_input_region(&content_point)
                || decoration
                    .decorations
                    .hit_test(frame_size, *point, true)
                    .ne(&FrameHit::Content)
        } else {
            // For CSD windows Space has already passed surface-origin
            // coordinates (render_location = space location - geometry.loc).
            self.inner.is_in_input_region(point)
        }
    }

    fn z_index(&self) -> u8 {
        SpaceElement::z_index(&self.inner)
    }

    fn set_activate(&self, activated: bool) {
        self.set_activated(activated);
    }

    fn output_enter(&self, output: &Output, overlap: Rectangle<i32, Logical>) {
        let bbox_loc = self.bbox().loc;
        let content_offset = self.content_offset();
        let overlap = Rectangle::new(overlap.loc + bbox_loc - content_offset, overlap.size);
        self.inner.output_enter(output, overlap);
    }

    fn output_leave(&self, output: &Output) {
        self.inner.output_leave(output);
    }

    fn refresh(&self) {
        self.inner.refresh();
        self.sync_content_size();
    }
}

impl<R> AsRenderElements<R> for ManagedWindow
where
    R: Renderer + ImportAll + ImportMem,
    R::TextureId: Clone + Texture + Send + 'static,
{
    type RenderElement = WmRenderElement<R>;

    fn render_elements<C: From<Self::RenderElement>>(
        &self,
        renderer: &mut R,
        location: Point<i32, Physical>,
        scale: Scale<f64>,
        alpha: f32,
    ) -> Vec<C> {
        self.sync_content_size();
        let server_side = self.server_side();
        let content_offset = self.content_offset();
        let content_location = if content_offset != Point::from((0, 0)) {
            location + content_offset.to_physical_precise_round(scale)
        } else {
            location
        };

        let content: Vec<WaylandSurfaceRenderElement<R>> =
            self.inner
                .render_elements(renderer, content_location, scale, alpha);
        let mut elements: Vec<WmRenderElement<R>> =
            content.into_iter().map(WmRenderElement::Surface).collect();

        if server_side {
            let mut decoration = self
                .decoration
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            decoration.refresh_from_window(&self.inner);
            decoration.render_buffer_if_dirty();
            match MemoryRenderBufferRenderElement::from_buffer(
                renderer,
                location.to_f64(),
                &decoration.buffer,
                Some(alpha),
                None,
                None,
                Kind::Unspecified,
            ) {
                Ok(element) => elements.push(WmRenderElement::Decoration(element)),
                Err(error) => {
                    tracing::warn!(?error, "failed to prepare decoration render element");
                }
            }
        }

        elements.into_iter().map(C::from).collect()
    }
}

impl WaylandFocus for ManagedWindow {
    fn wl_surface(
        &self,
    ) -> Option<
        std::borrow::Cow<'_, smithay::reexports::wayland_server::protocol::wl_surface::WlSurface>,
    > {
        self.inner.wl_surface()
    }
}
