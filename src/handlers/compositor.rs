use crate::{FoxycatWm, grabs::resize_grab, state::ClientState};
use smithay::{
    backend::{allocator::dmabuf::Dmabuf, renderer::utils::on_commit_buffer_handler},
    reexports::wayland_server::{
        Client,
        protocol::{wl_buffer, wl_surface::WlSurface},
    },
    wayland::{
        buffer::BufferHandler,
        compositor::{
            CompositorClientState, CompositorHandler, CompositorState, get_parent,
            is_sync_subsurface,
        },
        dmabuf::{DmabufGlobal, DmabufHandler, DmabufState, ImportNotifier},
        seat::WaylandFocus,
        shm::{ShmHandler, ShmState},
    },
    xwayland::XWaylandClientData,
};

use super::xdg_shell;

impl CompositorHandler for FoxycatWm {
    fn compositor_state(&mut self) -> &mut CompositorState {
        &mut self.compositor_state
    }

    fn client_compositor_state<'a>(&self, client: &'a Client) -> &'a CompositorClientState {
        if let Some(data) = client.get_data::<ClientState>() {
            &data.compositor_state
        } else if let Some(data) = client.get_data::<XWaylandClientData>() {
            &data.compositor_state
        } else {
            panic!("Wayland client has no compositor client state")
        }
    }

    fn commit(&mut self, surface: &WlSurface) {
        on_commit_buffer_handler::<Self>(surface);
        self.on_dnd_icon_commit(surface);
        if !is_sync_subsurface(surface) {
            let mut root = surface.clone();
            while let Some(parent) = get_parent(&root) {
                root = parent;
            }
            if let Some(window) = self
                .space
                .elements()
                .find(|w| w.wl_surface().as_deref() == Some(&root))
            {
                if !window.is_x11() {
                    window.on_commit();
                }
                window.sync_content_size();
            }
        };

        xdg_shell::handle_commit(&mut self.popups, &self.space, surface);
        if let Some(smithay::desktop::PopupKind::InputMethod(popup)) =
            self.popups.find_popup(surface)
        {
            self.reposition_input_method_popup(&popup);
        }
        super::layer_shell::handle_commit(self, surface);
        resize_grab::handle_commit(&mut self.space, surface);
        self.sync_toplevel_locations();
    }
}

impl BufferHandler for FoxycatWm {
    fn buffer_destroyed(&mut self, _buffer: &wl_buffer::WlBuffer) {}
}

impl DmabufHandler for FoxycatWm {
    fn dmabuf_state(&mut self) -> &mut DmabufState {
        &mut self.dmabuf_state
    }

    // REQ: FR-WM-028 — import client dmabuf buffers into the active backend
    // renderer (so XWayland's Glamor/DRI3 buffers can be composited) and
    // preserve the DRM node association used by the renderer/scanout paths.
    fn dmabuf_imported(
        &mut self,
        _global: &DmabufGlobal,
        dmabuf: Dmabuf,
        notifier: ImportNotifier,
    ) {
        let imported = self
            .dmabuf_importer
            .as_ref()
            .is_some_and(|importer| importer.import_dmabuf(&dmabuf));
        if imported {
            if dmabuf.node().is_none()
                && let Some(node) = self.dmabuf_node
            {
                dmabuf.set_node(node);
            }
            let _ = notifier.successful::<Self>();
        } else {
            notifier.failed();
        }
    }
}

impl ShmHandler for FoxycatWm {
    fn shm_state(&self) -> &ShmState {
        &self.shm_state
    }
}
