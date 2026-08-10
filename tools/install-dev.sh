#!/usr/bin/env bash
set -euo pipefail

crate_dir="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)"
binary_source="$crate_dir/target/release/wayvr-watch-performance-monitor"
binary_target="${HOME}/.local/bin/wayvr-watch-performance-monitor"
watch_target="${XDG_CONFIG_HOME:-${HOME}/.config}/wayvr/theme/gui/watch.xml"
desktop_target="${XDG_DATA_HOME:-${HOME}/.local/share}/applications/wayvr-watch-performance-monitor.desktop"

cargo build --release --manifest-path "$crate_dir/Cargo.toml"

install -Dm755 "$binary_source" "$binary_target"

if [[ -f "$watch_target" ]] && ! cmp -s "$crate_dir/assets/watch.xml" "$watch_target"; then
  backup_path="${watch_target}.backup.$(date +%Y%m%d-%H%M%S)"
  cp --preserve=mode,timestamps "$watch_target" "$backup_path"
  printf 'Backed up existing watch override: %s\n' "$backup_path"
fi
install -Dm644 "$crate_dir/assets/watch.xml" "$watch_target"

mkdir -p "$(dirname -- "$desktop_target")"
sed "s|@BINARY@|$binary_target|g" \
  "$crate_dir/assets/wayvr-watch-performance-monitor.desktop.in" > "$desktop_target"

printf 'Installed binary: %s\n' "$binary_target"
printf 'Installed watch override: %s\n' "$watch_target"
printf 'Installed Envision plugin: %s\n' "$desktop_target"
printf 'Add the Envision plugin to xr_plugins, then restart WayVR.\n'

"$crate_dir/tools/restart-monitor.sh"
