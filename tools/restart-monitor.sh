#!/usr/bin/env bash
set -euo pipefail

binary="${HOME}/.local/bin/wayvr-watch-performance-monitor"
runtime_dir="${XDG_RUNTIME_DIR:-/run/user/$(id -u)}"
metrics_file="${XRT_METRICS_FILE:-${runtime_dir}/wayvr-monado-metrics.pb}"
state_dir="${XDG_STATE_HOME:-${HOME}/.local/state}/wayvr-watch-performance-monitor"
log_file="${state_dir}/monitor.log"
socket_path="/tmp/wayvr-watch-performance-monitor-$(id -u).sock"
unit_name="wayvr-watch-performance-monitor.service"
monitor_log_level="${WAYVR_MONITOR_LOG:-info}"

if [[ ! -x "$binary" ]]; then
  printf 'Monitor binary is not installed: %s\n' "$binary" >&2
  printf 'Run tools/install-dev.sh first.\n' >&2
  exit 1
fi

use_systemd=0
if command -v systemd-run >/dev/null 2>&1 && systemctl --user show-environment >/dev/null 2>&1; then
  use_systemd=1
  systemctl --user stop "$unit_name" 2>/dev/null || true
  systemctl --user reset-failed "$unit_name" 2>/dev/null || true
fi

monitor_pids=()
for process_dir in /proc/[0-9]*; do
  executable="$(readlink -- "$process_dir/exe" 2>/dev/null || true)"
  case "$executable" in
    "$binary"|"$binary (deleted)")
      monitor_pids+=("${process_dir##*/}")
      ;;
  esac
done

if ((${#monitor_pids[@]})); then
  kill -TERM "${monitor_pids[@]}"
  for _ in {1..50}; do
    any_running=0
    for monitor_pid in "${monitor_pids[@]}"; do
      if kill -0 "$monitor_pid" 2>/dev/null; then
        any_running=1
        break
      fi
    done
    ((any_running == 0)) && break
    sleep 0.1
  done

  if ((any_running != 0)); then
    printf 'Monitor did not stop cleanly; refusing to start a duplicate.\n' >&2
    exit 1
  fi
fi

[[ ! -S "$socket_path" ]] || rm -- "$socket_path"
mkdir -p -- "$state_dir"
printf '\n=== monitor restart %s ===\n' "$(date --iso-8601=seconds)" >> "$log_file"

if ((use_systemd)); then
  systemd-run --user \
    --unit="$unit_name" \
    --collect \
    --service-type=exec \
    --property="StandardOutput=append:$log_file" \
    --property="StandardError=append:$log_file" \
    --setenv="XRT_METRICS_FILE=$metrics_file" \
    --setenv=XRT_METRICS_EARLY_FLUSH=1 \
    --setenv="RUST_LOG=$monitor_log_level" \
    "$binary" >/dev/null
  sleep 1
  if ! systemctl --user is-active --quiet "$unit_name"; then
    printf 'Monitor service failed to start. Recent log output:\n' >&2
    tail -n 40 "$log_file" >&2
    exit 1
  fi
  monitor_pid="$(systemctl --user show --property=MainPID --value "$unit_name")"
else
  nohup env \
    XRT_METRICS_FILE="$metrics_file" \
    XRT_METRICS_EARLY_FLUSH=1 \
    RUST_LOG="$monitor_log_level" \
    "$binary" >> "$log_file" 2>&1 </dev/null &
  monitor_pid=$!

  sleep 1
  if ! kill -0 "$monitor_pid" 2>/dev/null; then
    printf 'Monitor failed to start. Recent log output:\n' >&2
    tail -n 40 "$log_file" >&2
    exit 1
  fi
fi

printf 'Monitor restarted (PID %s).\n' "$monitor_pid"
printf 'Metrics file: %s\n' "$metrics_file"
printf 'Log file: %s\n' "$log_file"
printf 'Enable performance-monitor in WayVR Settings > Overlays > Custom Overlays.\n'
