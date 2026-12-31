use std::cell::RefCell;
use std::rc::Rc;
use std::time::Duration;

use smithay::{
    backend::{
        allocator::{Format, dmabuf::Dmabuf},
        egl::EGLDevice,
        renderer::{
            ImportDma, ImportMemWl,
            damage::OutputDamageTracker,
            gles::{GlesRenderer, GlesTexture},
        },
        winit::{self, WinitEvent, WinitGraphicsBackend},
    },
    desktop::layer_map_for_output,
    input::pointer::CursorIcon,
    output::{Mode, Output, PhysicalProperties, Subpixel},
    reexports::{calloop::EventLoop, wayland_server::protocol::wl_buffer},
    utils::{Rectangle, Transform},
};
use tracing::debug;

use crate::{
    FoxycatWm,
    output_render::OutputRenderElement,
    screencopy::{ScreencopyBackend, ScreencopyRequest, capture_output_to_shm},
    state::DmabufImporter,
};

struct WinitDmabufImporter {
    backend: Rc<RefCell<WinitGraphicsBackend<GlesRenderer>>>,
}

impl DmabufImporter for WinitDmabufImporter {
    fn import_dmabuf(&self, dmabuf: &Dmabuf) -> bool {
        self.backend
            .try_borrow_mut()
            .map(|mut backend| backend.renderer().import_dmabuf(dmabuf, None).is_ok())
            .unwrap_or(false)
    }
}

struct WinitScreencopyBackend {
    backend: Rc<RefCell<WinitGraphicsBackend<GlesRenderer>>>,
}

impl ScreencopyBackend for WinitScreencopyBackend {
    fn capture_shm(
        &mut self,
        wm: &mut FoxycatWm,
        request: &ScreencopyRequest,
        buffer: &wl_buffer::WlBuffer,
    ) -> Result<(), String> {
        let mut backend = self
            .backend
            .try_borrow_mut()
            .map_err(|_| "winit renderer is busy".to_owned())?;
        capture_output_to_shm::<GlesRenderer, GlesTexture>(wm, backend.renderer(), request, buffer)
    }
}

pub fn init_winit(
    event_loop: &mut EventLoop<FoxycatWm>,
    state: &mut FoxycatWm,
) -> Result<(), Box<dyn std::error::Error>> {
    let (backend, winit) = winit::init::<GlesRenderer>()?;
    let backend = Rc::new(RefCell::new(backend));
    state.nested_winit = true;
    state
        .shm_state
        .update_formats(backend.borrow_mut().renderer().shm_formats());
    state.screencopy_backend = Some(Rc::new(RefCell::new(WinitScreencopyBackend {
        backend: backend.clone(),
    })));
    // REQ: FR-WM-028 — nested Wayland EGL may expose a real DRM render node
    // (hardware host); advertise dmabuf feedback when available and fall back
    // to v3 on software-only EGL devices.
    let (render_node, dmabuf_formats) = {
        let mut backend_guard = backend.borrow_mut();
        let renderer = backend_guard.renderer();
        let formats: Vec<Format> = renderer.dmabuf_formats().iter().copied().collect();
        let render_node = EGLDevice::device_for_display(renderer.egl_context().display())
            .ok()
            .and_then(|device| device.try_get_render_node().ok().flatten());
        (render_node, formats)
    };
    let dmabuf_importer: Rc<dyn DmabufImporter> = Rc::new(WinitDmabufImporter {
        backend: backend.clone(),
    });
    state.install_dmabuf_support(dmabuf_formats, render_node, dmabuf_importer);

    let mode = Mode {
        size: backend.borrow().window_size(),
        refresh: 60_000,
    };

    let output = Output::new(
        "winit".to_string(),
        PhysicalProperties {
            size: (0, 0).into(),
            subpixel: Subpixel::Unknown,
            make: "Smithay".into(),
            model: "Winit".into(),
        },
    );
    let _global = output.create_global::<FoxycatWm>(&state.display_handle);
    output.change_current_state(
        Some(mode),
        Some(Transform::Flipped180),
        None,
        Some((0, 0).into()),
    );
    output.set_preferred(mode);

    state.space.map_output(&output, (0, 0));
    state.ipc_upsert_output(mode.size.w, mode.size.h);

    let mut damage_tracker = OutputDamageTracker::from_output(&output);
    backend.borrow().window().request_redraw();

    let backend_for_events = backend.clone();
    let mut applied_cursor: Option<(CursorIcon, bool)> = None;
    event_loop
        .handle()
        .insert_source(winit, move |event, _, state| {
            match event {
                WinitEvent::Resized { size, .. } => {
                    let (width, height) = (size.w, size.h);
                    output.change_current_state(
                        Some(Mode {
                            size,
                            refresh: 60_000,
                        }),
                        None,
                        None,
                        None,
                    );
                    layer_map_for_output(&output).arrange();
                    state.on_output_changed_for_lock(&output);
                    state.ipc_upsert_output(width, height);
                }
                WinitEvent::Input(event) => {
                    state.process_input_event(event);
                    sync_host_cursor(&backend_for_events, state, &mut applied_cursor);
                }
                WinitEvent::Redraw => {
                    state.refresh_pointer_cursor();
                    sync_host_cursor(&backend_for_events, state, &mut applied_cursor);
                    let mut backend = backend_for_events.borrow_mut();
                    let size = backend.window_size();
                    let damage = Rectangle::from_size(size);
                    let locked = state.session_locked();

                    {
                        let (renderer, mut framebuffer) = backend.bind().unwrap();
                        let (elements, clear_color): (
                            Vec<OutputRenderElement<GlesRenderer>>,
                            [f32; 4],
                        ) = if locked {
                            (
                                state
                                    .lock_render_elements::<GlesRenderer>(renderer, &output)
                                    .into_iter()
                                    .map(OutputRenderElement::Surface)
                                    .collect(),
                                [0.0, 0.0, 0.0, 1.0],
                            )
                        } else {
                            let mut elements: Vec<OutputRenderElement<GlesRenderer>> =
                                smithay::desktop::space::space_render_elements(
                                    renderer,
                                    [&state.space],
                                    &output,
                                    1.0,
                                )
                                .unwrap()
                                .into_iter()
                                .map(OutputRenderElement::Space)
                                .collect();
                            let dnd_icon: Vec<OutputRenderElement<GlesRenderer>> =
                                crate::dnd::dnd_icon_render_elements(state, renderer, &output)
                                    .into_iter()
                                    .map(OutputRenderElement::Surface)
                                    .collect();
                            if !dnd_icon.is_empty() {
                                elements.splice(0..0, dnd_icon);
                            }
                            (elements, [0.1, 0.1, 0.1, 1.0])
                        };
                        damage_tracker
                            .render_output(renderer, &mut framebuffer, 0, &elements, clear_color)
                            .unwrap();
                    }
                    backend.submit(Some(&[damage])).unwrap();
                    state.session_lock_frame_presented(&output);

                    let now = state.start_time.elapsed();
                    if locked {
                        state.send_lock_frame_callbacks(&output, now, Some(Duration::ZERO));
                    } else {
                        state.space.elements().for_each(|window| {
                            window.send_frame(&output, now, Some(Duration::ZERO), |_, _| {
                                Some(output.clone())
                            })
                        });
                        let layers: Vec<_> =
                            layer_map_for_output(&output).layers().cloned().collect();
                        for layer in layers {
                            layer.send_frame(&output, now, Some(Duration::ZERO), |_, _| {
                                Some(output.clone())
                            });
                        }
                        crate::dnd::send_dnd_icon_frame_callbacks(
                            state,
                            &output,
                            now,
                            Some(Duration::ZERO),
                        );
                    }

                    state.space.refresh();
                    state.popups.cleanup();
                    let _ = state.display_handle.flush_clients();

                    // Ask for redraw to schedule new frame.
                    backend.window().request_redraw();
                }
                WinitEvent::CloseRequested => {
                    state.loop_signal.stop();
                }
                _ => (),
            };
        })?;

    Ok(())
}

fn sync_host_cursor(
    backend: &Rc<RefCell<WinitGraphicsBackend<GlesRenderer>>>,
    state: &FoxycatWm,
    applied: &mut Option<(CursorIcon, bool)>,
) {
    let desired = (state.cursor_icon(), state.cursor_visible());
    if *applied != Some(desired) {
        debug!(icon = ?desired.0, visible = desired.1, "updating host window cursor");
        let backend = backend.borrow();
        backend.window().set_cursor(desired.0);
        backend.window().set_cursor_visible(desired.1);
        *applied = Some(desired);
    }
}
