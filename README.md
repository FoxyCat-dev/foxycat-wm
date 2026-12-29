# foxycat-wm

FoxyCat's Wayland compositor and window manager built on [Smithay](https://github.com/Smithay/smithay) (MIT).

Implements `SPEC-WM-001`. Current milestone: **XWayland integration, xdg-activation, primary selection, SIGHUP config reload, remaining v1 protocols, session lock, screencopy, layer-shell input focus priority, session/greeter lifecycle, Wayland DnD transport and pointer cursor shape feedback**.

## Current status

- **Backends (FR-WM-001/008):** production udev/DRM/libinput/libseat backend (primary GPU via DRM/GBM, connector hotplug scanning, LibSeat session pause/resume, libinput keyboard/pointer/touchpad hotplug, shape-aware software cursor with per-shape bitmaps/hotspots) plus nested winit backend for development/testing that mirrors compositor cursor shapes and visibility to the host window cursor. `--backend <auto|udev|winit>`, `--udev`, `--winit`/`--nested` flags; automatic selection uses nested winit when `WAYLAND_DISPLAY`/`DISPLAY` is set, otherwise udev.
- **Renderer selection (FR-WM-002/003):** `renderer = "auto" | "gl" | "pixman"` config applied on udev backend; `auto` prefers GL/EGL and falls back to the pixman software renderer with a diagnostic when GL initialization fails. Nested winit uses GL (logs a diagnostic if pixman is requested).
- **Output configuration (FR-WM-004/023):** `[outputs."<connector>"]` settings are applied through DRM: `enabled`, `mode` (`WxH` or `WxH@R`, closest refresh match), `position`, `scale`, `rotation` (`normal`/`left`/`right`/`inverted`), `primary` (at most one; first enabled output primary when unset). Unconfigured outputs use preferred mode at scale 1.0 and are auto-placed to the right. Unknown connectors/unavailable modes warn and fall back. Output hotplug publishes/removes IPC outputs and relocates windows from removed outputs; primary changes propagate over IPC.
- **Input (FR-WM-005):** libinput handles keyboard/pointer/touchpad hotplug, relative pointer motion (winit absolute), scroll axes, LEDs for added keyboards; keyboard layout/variant/options come from `wm.toml` with `XKB_DEFAULT_*` fallback.
- Wayland globals: `wl_compositor`, `wl_subcompositor`, `wl_shm`, `wl_seat`, `wp_cursor_shape_manager_v1`, `wl_output`, `xdg_output`, `wl_data_device_manager`, `xdg_shell`, `zxdg_decoration_manager_v1`, `xdg_activation_v1`, `wp_primary_selection_unstable_v1`, `wlr_layer_shell_v1`, pointer constraints, viewporter, `wp_single_pixel_buffer_v1`, `zwp_idle_inhibit_manager_v1`, `zwp_relative_pointer_v1`, `ext_session_lock_v1`, `zwlr_screencopy_manager_v1`, `xwayland_shell_v1`, `xwayland_keyboard_grab`
- **Screen capture (FR-WM-025):** `zwlr_screencopy_manager_v1` (v3) captures full outputs and logical regions into client `wl_shm` ARGB8888 buffers, rendering the current composited scene (normal/XWayland windows, layer-shell surfaces, session-lock surfaces when locked, and optional cursor overlay) into an offscreen output-sized framebuffer honoring output scale and rotation/transform. Supports sequential and simultaneous frames, `copy_with_damage`, clipped/out-of-range regions, protocol errors for invalid or already-used buffers, and safe cancellation/destroy/disconnect paths.
- **Session lock (FR-WM-014):** `ext_session_lock_v1` switches the compositor into locked mode atomically on request: normal windows, layer-shell surfaces and other clients stop rendering (only the lock client's per-output lock surfaces are drawn, falling back to an opaque black frame when an output has no live lock surface), keyboard focus moves to its lock surfaces with keybindings bypassed, pointer grabs and normal pointer/toplevel focus are cleared, and only lock-surface pointer/keyboard input is delivered. The `locked` event waits for a locked frame on every output; output mode changes re-configure lock surfaces and output removal/re-addition stays covered. Unlock happens only on `unlock_and_destroy`; a disconnected lock client leaves the session locked with black fallback frames and further lock requests are rejected.
- xdg-shell toplevels: map, render, pointer focus/raise on click, keyboard focus, basic move/resize requests, popups
- **Extra protocol support (FR-WM-009):** `wp_single_pixel_buffer_v1` buffers render through the Smithay surface-element/GL/pixman paths; `zwp_idle_inhibit_manager_v1` tracks inhibitor counts per surface (`idle_inhibited()` prunes dead surfaces) for future idle/DPMS policy; `zwp_relative_pointer_v1` receives relative motion events from both relative and absolute pointer input.
- Layer-shell surfaces: mapped onto outputs via Smithay `LayerMap` (rendered by `Space::render_output` with background/bottom below and top/overlay above windows), arranged on commit/output resize, initial configure sent; layer priority is honored for pointer hit testing (overlay/top above windows, bottom/background below, input regions respected) and keyboard focus (`none` never receives focus, top-most `exclusive` overlay/top surface is always focused, `on_demand` uses click-to-focus, bottom/background `exclusive` uses normal focus semantics; focus follows dynamic interactivity commits, null-buffer unmaps, layer destroy, and session lock/unlock)
- **XWayland (FR-WM-013/015):** starts XWayland during normal session startup when the `Xwayland` binary is available, runs Smithay's `X11Wm`, and exports `DISPLAY=:N` to child processes (any inherited `DISPLAY` is cleared first so it is only set when this compositor's XWayland is ready); if XWayland is unavailable or fails to start, logs a diagnostic and continues without X11 support. X11 toplevels are managed as first-class windows: map/SSD frame, focus and keyboard/pointer routing via X11 surfaces, move/resize requests via compositor grabs, maximize/unmaximize, minimize/restore, fullscreen/unfullscreen, close via `WM_DELETE_WINDOW`, dynamic workspaces, IPC toplevel entries and task switching, title/class updates, and override-redirect windows tracked separately. X11 clipboard and primary selections are bridged in both directions with the Wayland data device and primary selection. `xdg_activation_v1` validates tokens (seat/serial or freshness) and focuses/raises the target surface, switching workspace if needed.
- **IPC server (`foxycat-ipc`, pinned git rev):** binds `$XDG_RUNTIME_DIR/foxycat/wm.sock` with a custom `RequestHandler`, bridges client commands to the calloop event loop, publishes outputs, toplevels, workspace changes and focus state; implements `activate_workspace`, `focus_toplevel`, `close_toplevel` with `invalid_id`/`unknown_command` responses
- **Window-management state:** toplevel registry (id, app_id, title, workspace), focus tracking with activated states + keyboard focus, raises on click/focus, title/app_id change updates, close request delivery, dynamic workspace creation/removal/renumbering and per-workspace window visibility
- **Configuration (`wm.toml` via `foxycat-config`, pinned git rev):** `renderer`, `input.keyboard` (applied to the keyboard via XKB; config > `XKB_DEFAULT_*` > `us`), `outputs.<connector>` (validated, stored for future output application), `keybindings` defaults/overrides with chord grammar, unknown-action warnings, duplicate/invalid-chord errors and default fallback
- **Live reload (FR-WM-024):** `SIGHUP` reloads `wm.toml` through `foxycat-config` on the calloop signal source without restarting or terminating the compositor; `[keybindings]` and `[input.keyboard]` (XKB keymap) are applied live, while `renderer` and `[outputs.*]` keep current runtime values and emit informational diagnostics when they differ. Invalid reloads follow `SPEC-CFG-001`: built-in defaults apply to live settings with logged diagnostics; rejected XKB keymaps fall back to defaults (or keep the previous keymap) with a warning.
- **Server-side decorations (FR-WM-011):** advertises `zxdg_decoration_manager_v1` and answers clients that request it with server-side mode by default; a client-side mode request is honored with client-side mode and no compositor titlebar, and toplevels not using xdg-decoration also keep their own decorations (no double decorations). XWayland toplevels always receive the same server-side decorations. Draws a theme-token titlebar (surface/border/primary accent colors, rounded top corners, typography token font, spacing/radii metrics, close/minimize/maximize glyphs from the bundled MIT `foxycat-theme` icon set), follows title/activation/resize changes and renders via a damage-tracked memory buffer element. Hit-testing handles titlebar drag, double-click maximize/restore, minimize/maximize/close buttons and 8-direction resize borders; pointer cursor feedback switches to the matching directional resize icon over borders/corners and a grabbing icon while moving/resizing, while honoring client-requested pointer shapes (including overlay crosshairs) and hidden cursors over client and layer surfaces; minimizing and maximize/snap geometry account for the titlebar.
- **Keybinding execution (FR-WM-020):** keyboard input filter matches configured chords (`Modifiers` + xkbcommon keysym name, keysym names case-insensitive) and executes actions: spawn `foxycat-terminal` / `foxycat-files`, `foxycat-shell --toggle-launcher` / `--lock`, MRU Alt+Tab / Alt+Shift+Tab cycling (restores minimized windows), close focused toplevel, workspace next/previous, move focused window to next/previous workspace and follow, snap left/right (half work area via Tiled states + configure size), toggle maximize, restore/unmaximize or minimize (`Super+Down`); unmatched keys are forwarded to the focused client
- Work area excludes layer-shell exclusive zones; minimized windows are unmapped and restored by focus/cycle/IPC `focus_toplevel`
- **Session lifecycle (FR-WM-006/007):** normal mode starts the IPC server and XWayland (when available), then launches `foxycat-shell` after XWayland is ready so it inherits the session environment (`WAYLAND_DISPLAY`, `DISPLAY` when available, `XDG_RUNTIME_DIR`, XDG session variables). Unexpected shell exits log a diagnostic and restart after a 1-second backoff; shutdown via SIGTERM/SIGINT (or event loop exit) terminates tracked children without restarting the shell. `--greeter` runs the same compositor as a minimal greeter: starts the IPC server and launches `foxycat-dm greeter` inheriting `GREETD_SOCK`, starts no shell/XWayland/`-c` user commands, and propagates the greeter exit status (0 exits cleanly; abnormal exits non-zero). Child processes get the default signal mask restored before exec.
- **Wayland drag-and-drop transport (FR-WM-009, FR-FILES-020):** client-initiated `wl_data_device` drags use Smithay's data source/offer transport (MIME offers, copy/move/ask action negotiation, pipe transfer, drop/finish/cancel). The optional drag icon surface is tracked, follows the pointer with `wl_surface.offset` buffer deltas, renders above windows/layers/cursor on winit and udev, receives frame callbacks, and is cleared on drop/cancel and session lock. XWayland clipboard/primary selection bridging remains active.
- CLI: `foxycat-wm [--backend auto|udev|winit] [--greeter] [-c|--command PROGRAM [ARGS...]]` (optionally spawns a Wayland client inside the compositor; the command is started after XWayland is ready when available so it inherits `DISPLAY`, or immediately with a diagnostic when XWayland is unavailable; `--udev`/`--winit` aliases; `--greeter` cannot be combined with `-c`)
- Set `WAYLAND_DISPLAY` for children automatically; listen socket auto-selected

No FR-WM requirements remain unimplemented in this milestone; hardware udev/DRM behavior still requires verification on a real seat.

## Build and run

Requires Rust (edition 2024) and Wayland/xkbcommon/EGL/DRM/libinput/libseat/pixman development libraries, e.g. on Arch:

```sh
sudo pacman -S --needed pkgconf wayland libxkbcommon mesa libinput libseat libudev pixman
# Optional X11 application support at runtime:
sudo pacman -S --needed xwayland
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
- An inherited `DISPLAY` is cleared; when XWayland is ready the compositor sets `DISPLAY=:N` for children (left unset with a diagnostic when XWayland is unavailable).
- `RUST_LOG` controls tracing output (`tracing_subscriber::EnvFilter`).

## Attribution

Portions of the initial compositor skeleton are adapted from Smithay's `smallvil` and `anvil` examples (MIT). See `LICENSE.smithay`.

## License

MIT — see [LICENSE](LICENSE).
