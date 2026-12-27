# foxycat-wm

FoxyCat's Wayland compositor and window manager built on [Smithay](https://github.com/Smithay/smithay) (MIT).

Implements `SPEC-WM-001`. Current milestone: **udev/DRM/libseat backend, renderer and output configuration**.

## Current status

- **Backends (FR-WM-001/008):** production udev/DRM/libinput/libseat backend (primary GPU via DRM/GBM, connector hotplug scanning, LibSeat session pause/resume, libinput keyboard/pointer/touchpad hotplug, software cursor) plus nested winit backend for development/testing. `--backend <auto|udev|winit>`, `--udev`, `--winit`/`--nested` flags; automatic selection uses nested winit when `WAYLAND_DISPLAY`/`DISPLAY` is set, otherwise udev.
- **Renderer selection (FR-WM-002/003):** `renderer = "auto" | "gl" | "pixman"` config applied on udev backend; `auto` prefers GL/EGL and falls back to the pixman software renderer with a diagnostic when GL initialization fails. Nested winit uses GL (logs a diagnostic if pixman is requested).
- **Output configuration (FR-WM-004/023):** `[outputs."<connector>"]` settings are applied through DRM: `enabled`, `mode` (`WxH` or `WxH@R`, closest refresh match), `position`, `scale`, `rotation` (`normal`/`left`/`right`/`inverted`), `primary` (at most one; first enabled output primary when unset). Unconfigured outputs use preferred mode at scale 1.0 and are auto-placed to the right. Unknown connectors/unavailable modes warn and fall back. Output hotplug publishes/removes IPC outputs and relocates windows from removed outputs; primary changes propagate over IPC.
- **Input (FR-WM-005):** libinput handles keyboard/pointer/touchpad hotplug, relative pointer motion (winit absolute), scroll axes, LEDs for added keyboards; keyboard layout/variant/options come from `wm.toml` with `XKB_DEFAULT_*` fallback.
- Wayland globals: `wl_compositor`, `wl_subcompositor`, `wl_shm`, `wl_seat`, `wl_output`, `xdg_output`, `wl_data_device_manager`, `xdg_shell`, `zxdg_decoration_manager_v1`, `wlr_layer_shell_v1`, pointer constraints
- xdg-shell toplevels: map, render, pointer focus/raise on click, keyboard focus, basic move/resize requests, popups
- Layer-shell surfaces: mapped onto outputs via Smithay `LayerMap` (rendered by `Space::render_output` with background/bottom below and top/overlay above windows), arranged on commit/output resize, initial configure sent
- **IPC server (`foxycat-ipc`, pinned git rev):** binds `$XDG_RUNTIME_DIR/foxycat/wm.sock` with a custom `RequestHandler`, bridges client commands to the calloop event loop, publishes outputs, toplevels, workspace changes and focus state; implements `activate_workspace`, `focus_toplevel`, `close_toplevel` with `invalid_id`/`unknown_command` responses
- **Window-management state:** toplevel registry (id, app_id, title, workspace), focus tracking with activated states + keyboard focus, raises on click/focus, title/app_id change updates, close request delivery, dynamic workspace creation/removal/renumbering and per-workspace window visibility
- **Configuration (`wm.toml` via `foxycat-config`, pinned git rev):** `renderer`, `input.keyboard` (applied to the keyboard via XKB; config > `XKB_DEFAULT_*` > `us`), `outputs.<connector>` (validated, stored for future output application), `keybindings` defaults/overrides with chord grammar, unknown-action warnings, duplicate/invalid-chord errors and default fallback
- **Server-side decorations (FR-WM-011):** advertises `zxdg_decoration_manager_v1` and answers clients that request it with server-side mode; manages toplevels not using xdg-decoration without compositor titlebars (no double decorations). Draws a theme-token titlebar (surface/border/primary accent colors, rounded top corners, typography token font, spacing/radii metrics, close/minimize/maximize glyphs from the bundled MIT `foxycat-theme` icon set), follows title/activation/resize changes and renders via a damage-tracked memory buffer element. Hit-testing handles titlebar drag, double-click maximize/restore, minimize/maximize/close buttons and 8-direction resize borders; minimizing and maximize/snap geometry account for the titlebar. XWayland toplevels will use the same decorations once XWayland support lands
- **Keybinding execution (FR-WM-020):** keyboard input filter matches configured chords (`Modifiers` + xkbcommon keysym name, keysym names case-insensitive) and executes actions: spawn `foxycat-terminal` / `foxycat-files`, `foxycat-shell --toggle-launcher` / `--lock`, MRU Alt+Tab / Alt+Shift+Tab cycling (restores minimized windows), close focused toplevel, workspace next/previous, move focused window to next/previous workspace and follow, snap left/right (half work area via Tiled states + configure size), toggle maximize, restore/unmaximize or minimize (`Super+Down`); unmatched keys are forwarded to the focused client
- Work area excludes layer-shell exclusive zones; minimized windows are unmapped and restored by focus/cycle/IPC `focus_toplevel`
- CLI: `foxycat-wm [--backend auto|udev|winit] [-c|--command PROGRAM [ARGS...]]` (optionally spawns a Wayland client inside the compositor; `--udev`/`--winit` aliases)
- Set `WAYLAND_DISPLAY` for children automatically; listen socket auto-selected

Not yet implemented in this milestone: XWayland (including its decorations), `SIGHUP` live config reload, shell/greeter lifecycle and `--greeter` mode, session lock, screencopy, xdg-activation, layer-shell input focus priority, and Wayland DnD transport. These follow in subsequent milestones.

## Build and run

Requires Rust (edition 2024) and Wayland/xkbcommon/EGL/DRM/libinput/libseat/pixman development libraries, e.g. on Arch:

```sh
sudo pacman -S --needed pkgconf wayland libxkbcommon mesa libinput libseat libudev pixman
```

```sh
cargo build
# Run nested inside an existing Wayland session, optionally spawning a client:
cargo run -- -c wayland-info
RUST_LOG=debug cargo run -- -c /path/to/iced-layer-shell-spike
# Force the nested backend or the production hardware backend:
cargo run -- --winit
cargo run -- --udev
```

Environment variables:
- `WAYLAND_DISPLAY` is overwritten in the compositor process for spawned children.
- `RUST_LOG` controls tracing output (`tracing_subscriber::EnvFilter`).

## Attribution

Portions of the initial compositor skeleton are adapted from Smithay's `smallvil` and `anvil` examples (MIT). See `LICENSE.smithay`.

## License

MIT — see [LICENSE](LICENSE).
