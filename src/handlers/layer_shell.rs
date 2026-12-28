//! Layer-shell commit handling: arrange layers and send initial configures
//! (pattern adapted from Smithay's anvil example, MIT).

use smithay::{
    desktop::WindowSurfaceType,
    reexports::wayland_server::protocol::wl_surface::WlSurface,
    utils::SERIAL_COUNTER,
    wayland::{compositor::with_states, shell::wlr_layer::LayerSurfaceData},
};

use crate::FoxycatWm;

/// Called from `CompositorHandler::commit` after buffer handling.
pub fn handle_commit(wm: &mut FoxycatWm, surface: &WlSurface) {
    let Some(output) = wm
        .space
        .outputs()
        .find(|output| {
            smithay::desktop::layer_map_for_output(output)
                .layer_for_surface(surface, WindowSurfaceType::TOPLEVEL)
                .is_some()
        })
        .cloned()
    else {
        return;
    };

    let initial_configure_sent = with_states(surface, |states| {
        states
            .data_map
            .get::<LayerSurfaceData>()
            .map(|data| data.lock().unwrap().initial_configure_sent)
            .unwrap_or(true)
    });

    {
        let mut map = smithay::desktop::layer_map_for_output(&output);
        // Arrange before sending the initial configure so requested sizes are respected.
        map.arrange();
        if !initial_configure_sent
            && let Some(layer) = map.layer_for_surface(surface, WindowSurfaceType::TOPLEVEL)
        {
            layer.layer_surface().send_configure();
        }
    }

    // Mapping/unmapping (null buffer), layer changes, or keyboard
    // interactivity changes may change layer-shell keyboard focus.
    let serial = SERIAL_COUNTER.next_serial();
    wm.sync_layer_keyboard_focus(serial);
}
