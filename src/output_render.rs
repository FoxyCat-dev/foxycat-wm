//! Shared output render element enum for windows/layers, overlay surfaces
//! (lock and drag-and-drop icons), and the software cursor.

use smithay::{
    backend::renderer::{
        ImportAll, ImportDmaWl, ImportMem, ImportMemWl, Renderer,
        element::{
            Element, Id, Kind, RenderElement, UnderlyingStorage,
            memory::MemoryRenderBufferRenderElement, surface::WaylandSurfaceRenderElement,
        },
        utils::{CommitCounter, DamageSet, OpaqueRegions},
    },
    desktop::space::SpaceRenderElements,
    utils::{Buffer as BufferCoords, Physical, Point, Rectangle, Scale, Transform},
};

use crate::window::WmRenderElement;

/// Render elements used by output composition and screencopy.
///
/// Elements are ordered front-to-back for `OutputDamageTracker`: overlay
/// surfaces and cursor elements are inserted at the front.
pub(crate) enum OutputRenderElement<R>
where
    R: Renderer + ImportAll + ImportMem + ImportMemWl + ImportDmaWl,
    R::TextureId: 'static,
{
    Space(SpaceRenderElements<R, WmRenderElement<R>>),
    Surface(WaylandSurfaceRenderElement<R>),
    Cursor(MemoryRenderBufferRenderElement<R>),
}

impl<R> Element for OutputRenderElement<R>
where
    R: Renderer + ImportAll + ImportMem + ImportMemWl + ImportDmaWl,
    R::TextureId: 'static,
{
    fn id(&self) -> &Id {
        match self {
            Self::Space(element) => element.id(),
            Self::Surface(element) => element.id(),
            Self::Cursor(element) => element.id(),
        }
    }

    fn current_commit(&self) -> CommitCounter {
        match self {
            Self::Space(element) => element.current_commit(),
            Self::Surface(element) => element.current_commit(),
            Self::Cursor(element) => element.current_commit(),
        }
    }

    fn location(&self, scale: Scale<f64>) -> Point<i32, Physical> {
        match self {
            Self::Space(element) => element.location(scale),
            Self::Surface(element) => element.location(scale),
            Self::Cursor(element) => element.location(scale),
        }
    }

    fn src(&self) -> Rectangle<f64, BufferCoords> {
        match self {
            Self::Space(element) => element.src(),
            Self::Surface(element) => element.src(),
            Self::Cursor(element) => element.src(),
        }
    }

    fn transform(&self) -> Transform {
        match self {
            Self::Space(element) => element.transform(),
            Self::Surface(element) => element.transform(),
            Self::Cursor(element) => element.transform(),
        }
    }

    fn geometry(&self, scale: Scale<f64>) -> Rectangle<i32, Physical> {
        match self {
            Self::Space(element) => element.geometry(scale),
            Self::Surface(element) => element.geometry(scale),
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
            Self::Surface(element) => element.damage_since(scale, commit),
            Self::Cursor(element) => element.damage_since(scale, commit),
        }
    }

    fn opaque_regions(&self, scale: Scale<f64>) -> OpaqueRegions<i32, Physical> {
        match self {
            Self::Space(element) => element.opaque_regions(scale),
            Self::Surface(element) => element.opaque_regions(scale),
            Self::Cursor(element) => element.opaque_regions(scale),
        }
    }

    fn alpha(&self) -> f32 {
        match self {
            Self::Space(element) => element.alpha(),
            Self::Surface(element) => element.alpha(),
            Self::Cursor(element) => element.alpha(),
        }
    }

    fn kind(&self) -> Kind {
        match self {
            Self::Space(element) => element.kind(),
            Self::Surface(element) => element.kind(),
            Self::Cursor(element) => element.kind(),
        }
    }
}

impl<R> RenderElement<R> for OutputRenderElement<R>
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
            Self::Surface(element) => {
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
            Self::Surface(element) => element.underlying_storage(renderer),
            Self::Cursor(element) => element.underlying_storage(renderer),
        }
    }
}
