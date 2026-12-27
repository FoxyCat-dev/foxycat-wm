# foxycat-wm

FoxyCat's Wayland compositor and window manager built on [Smithay](https://github.com/Smithay/smithay) (MIT).

Implements `SPEC-WM-001`. Current milestone: **compositor core / nested winit backend** for development and integration testing.

## Current status (first milestone)

- Nested winit backend for development inside an existing Wayland session
- Wayland globals: `wl_compositor`, `wl_subcompositor`, `wl_shm`, `wl_seat`, `wl_output`, `xdg_output`, `wl_data_device_manager`, `xdg_shell`, `wlr_layer_shell_v1`, pointer constraints
- xdg-shell toplevels: map, render, pointer focus/raise on click, keyboard focus, basic move/resize requests, popups
- Layer-shell surfaces: mapped onto outputs via Smithay `LayerMap` (rendered by `Space::render_output` with background/bottom below and top/overlay above windows), arranged on commit/output resize, initial configure sent
- CLI: `foxycat-wm [-c|--command PROGRAM [ARGS...]]` (optionally spawns a Wayland client inside the nested compositor)
- Set `WAYLAND_DISPLAY` for children automatically; listen socket auto-selected

Not yet implemented in this milestone: udev/DRM/libinput backend, XWayland, server-side window decorations (xdg-decoration), greeter mode, session lock, `foxycat-ipc` integration, screencopy, configuration loading (`foxycat-config`), keybindings/workspaces. These follow in subsequent milestones.

## Build and run

Requires Rust (edition 2024) and the Wayland/xkbcommon/EGL development libraries, e.g. on Arch:

```sh
sudo pacman -S --needed pkgconf wayland libxkbcommon mesa
```

```sh
cargo build
# Run nested inside an existing Wayland session, optionally spawning a client:
cargo run -- -c wayland-info
RUST_LOG=debug cargo run -- -c /path/to/iced-layer-shell-spike
```

Environment variables:
- `WAYLAND_DISPLAY` is overwritten in the compositor process for spawned children.
- `RUST_LOG` controls tracing output (`tracing_subscriber::EnvFilter`).

## Attribution

Portions of the initial compositor skeleton are adapted from Smithay's `smallvil` and `anvil` examples (MIT). See `LICENSE.smithay`.

## License

MIT — see [LICENSE](LICENSE).
