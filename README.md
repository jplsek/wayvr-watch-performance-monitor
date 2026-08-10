# WayVR Watch Performance Monitor

WARNING: This is a vibe coded application. In theory, this will exist temporarily until proper support from Monado and WayVR are implemented themselves.

This repository contains a standalone performance-monitor sidecar for WayVR. It keeps metric collection outside WayVR while using a custom watch layout and WayVR's existing panel IPC for display updates.

The sidecar reports:

- application/displayed FPS and frame time from Monado metrics;
- display refresh rate, reused frames, and discarded frames;
- CPU, GPU, RAM, and VRAM usage.

![Screenshot](assets/screenshot.png)

## Install

The [WayVR repository](https://github.com/wayvr-org/wayvr) must be checked out alongside this repository because the monitor builds against its local `wayvr-ipc` crate:

```text
Projects/
├── wayvr/
└── wayvr-watch-performance-monitor/
```

This will replace your watch layout! Back up your existing `watch.xml` first if you want to preserve it.

```sh
cargo install --path . --locked
install -Dm644 assets/wayvr-watch-performance-monitor.desktop ~/.local/share/applications/wayvr-watch-performance-monitor.desktop
install -Dm644 assets/watch.xml ~/.config/wayvr/theme/gui/watch.xml
```

`~/.cargo/bin` will need to be in your `$PATH`.

Add `wayvr-watch-performance-monitor.desktop` to Envision's `xr_plugins` list and restart WayVR.

Once WayVR is launched, enter Edit Mode and enlarge the watch so the wider performance panel fits at the same physical size as the standard watch.

## Development build

You will need to do the first half of the install above.

Then from this repository's root:

```sh
cargo build --release
```

Run `tools/install-dev.sh` to build and install the development binary, watch override, and Envision desktop plugin into the current user's home directory. It also replaces any stale running sidecar with the newly installed binary. Add the installed desktop file to Envision's `xr_plugins` list and restart WayVR.

The Envision plugin starts the sidecar alongside WayVR so it begins observing Monado sessions before a game starts. The performance panel is always visible in the custom watch layout.

Monado's live metrics API is preferred. With older Monado builds, set `XRT_METRICS_FILE` for both Monado and the sidecar; the sidecar will follow that growing protobuf file instead.

## Debugging tools

Run `tools/restart-monitor.sh` to safely restart only the installed sidecar with the expected metrics environment. Its log is written to `~/.local/state/wayvr-watch-performance-monitor/monitor.log`. Set `WAYVR_MONITOR_LOG=debug` when running the script for more verbose output.

`tools/analyze-wayvr-metrics.js` summarizes sessions in a captured Monado metrics protobuf file. It is kept in the repository so it remains available across reboots and future clones.
