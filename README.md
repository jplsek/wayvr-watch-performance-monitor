# WayVR Watch Performance Monitor

WARNING: This is a vibe coded application. In theory, this will exist temporarily until proper support from Monado and WayVR are implemented themselves.

This repository contains a standalone performance-monitor sidecar for WayVR. It collects metrics outside WayVR and displays them in a custom overlay without replacing the watch layout.

The sidecar reports:

- application/displayed FPS and frame time from Monado metrics;
- display refresh rate, reused frames, and discarded frames;
- CPU, GPU, RAM, and VRAM usage.

## Install

**A running development build of WayVR is currently required.** Use [WayVR at `b56b4f20`](https://github.com/wayvr-org/wayvr/commit/b56b4f203f2f8a7a34614ccc09d6b94021ea03fc) or another build with the Custom Overlays settings and IPC protocol 6. The latest tagged release, `v26.8.0`, is not compatible. This requirement will go away once a tagged release ships both.

```sh
cargo install --path . --locked
install -Dm644 assets/wayvr-watch-performance-monitor.desktop \
  "${XDG_DATA_HOME:-$HOME/.local/share}/applications/wayvr-watch-performance-monitor.desktop"
install -Dm644 assets/performance-monitor/panel.xml \
  "${XDG_CONFIG_HOME:-$HOME/.config}/wayvr/theme/gui/performance-monitor/panel.xml"
```

`~/.cargo/bin` will need to be in your `$PATH`.

1. Add `wayvr-watch-performance-monitor.desktop` to Envision's `xr_plugins` list and restart WayVR. This starts metric collection before a game launches.
2. In WayVR, open **Settings → Overlays → Custom Overlays** and enable `performance-monitor`.
3. Show the panel from the watch's overlay buttons. If the watch shows sets instead, turn off **Sets on watch** in the same settings tab.
4. To keep the panel beside your wrist, open **Edit Mode → Positioning** on the panel, choose the left or right hand, and place and resize it next to the watch.

**Upgrading from the old watch layout?** The installer leaves `theme/gui/watch.xml` untouched. If that file came from this project, move it out of `theme/gui` (or restore your original layout), then restart WayVR. The new sidecar only updates the custom overlay.

## Development build

Build from this repository's root:

```sh
cargo build --release --locked
```

Run `tools/install-dev.sh` to build and install the development binary, custom overlay, and Envision desktop plugin into the current user's home directory. It also restarts the development sidecar. Follow the steps above to enable and show the panel.

Monado's live metrics API is preferred. With older Monado builds, set `XRT_METRICS_FILE` for both Monado and the sidecar; the sidecar will follow that growing protobuf file instead.

## Debugging tools

Run `tools/restart-monitor.sh` to safely restart only the installed sidecar with the expected metrics environment. Its log is written to `~/.local/state/wayvr-watch-performance-monitor/monitor.log`. Set `WAYVR_MONITOR_LOG=debug` when running the script for more verbose output.

`tools/analyze-wayvr-metrics.js` summarizes sessions in a captured Monado metrics protobuf file. It is kept in the repository so it remains available across reboots and future clones.
