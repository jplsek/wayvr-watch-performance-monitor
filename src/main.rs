mod monado_metrics;
mod monitor;

use std::{
    collections::HashMap,
    fs, io,
    os::unix::net::UnixDatagram,
    path::{Path, PathBuf},
    process, thread,
    time::{Duration, Instant},
};

use anyhow::Context;
use monado_metrics::metrics_fd::MonadoMetricsFd;
use monitor::{PerformanceMonitor, PerformanceSnapshot};
use wayvr_ipc::{
    client::{WayVRClient, WayVRClientMutex},
    packet_client::{WlxModifyPanelCommand, WlxModifyPanelParams},
};

const UPDATE_INTERVAL: Duration = Duration::from_millis(250);
const RETRY_INTERVAL: Duration = Duration::from_secs(1);
const MONADO_RETRY_INTERVAL: Duration = Duration::from_secs(5);
const WATCH_NAME: &str = "watch";
const WAYVR_IPC_CLIENT_NAME_MAX_LEN: usize = 31;

fn main() -> anyhow::Result<()> {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();

    let Some(control) = ControlSocket::acquire()? else {
        return Ok(());
    };

    let mut monitor = PerformanceMonitor::new(None);
    let mut monado = MonadoMetricsRuntime::default();
    let mut watch = WatchClient::default();
    let mut next_ui_update = Instant::now();
    let mut logged_fps_ready = false;

    log::info!("WayVR watch performance monitor started");

    loop {
        control.drain()?;
        monado.update(&mut monitor);
        monitor.update();
        let snapshot = monitor.snapshot();

        if !logged_fps_ready && (snapshot.displayed_fps.is_some() || snapshot.app_fps.is_some()) {
            log::info!(
                "Monado metrics ready: fps={:?}, refresh_rate_hz={:?}",
                snapshot.displayed_fps.or(snapshot.app_fps),
                snapshot.display_refresh_hz
            );
            logged_fps_ready = true;
        }

        let now = Instant::now();
        if now >= next_ui_update {
            watch.update(snapshot);
            next_ui_update = now + UPDATE_INTERVAL;
        }

        thread::sleep(Duration::from_millis(20));
    }
}

struct ControlSocket {
    socket: UnixDatagram,
    path: PathBuf,
}

impl ControlSocket {
    fn acquire() -> anyhow::Result<Option<Self>> {
        let path = control_socket_path();
        match Self::bind(&path) {
            Ok(control) => Ok(Some(control)),
            Err(error) if error.kind() == io::ErrorKind::AddrInUse => {
                let sender = UnixDatagram::unbound()?;
                match sender.send_to(b"ping", &path) {
                    Ok(_) => Ok(None),
                    Err(_) => {
                        fs::remove_file(&path).with_context(|| {
                            format!("could not remove stale control socket {}", path.display())
                        })?;
                        Ok(Some(Self::bind(&path)?))
                    }
                }
            }
            Err(error) => Err(error.into()),
        }
    }

    fn bind(path: &Path) -> io::Result<Self> {
        let socket = UnixDatagram::bind(path)?;
        socket.set_nonblocking(true)?;
        Ok(Self {
            socket,
            path: path.to_owned(),
        })
    }

    fn drain(&self) -> io::Result<()> {
        let mut buffer = [0; 32];
        loop {
            match self.socket.recv(&mut buffer) {
                Ok(_) => {}
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(()),
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => return Err(error),
            }
        }
    }
}

impl Drop for ControlSocket {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

fn control_socket_path() -> PathBuf {
    // SAFETY: geteuid has no preconditions and cannot fail.
    let uid = unsafe { libc::geteuid() };
    PathBuf::from(format!("/tmp/wayvr-watch-performance-monitor-{uid}.sock"))
}

#[derive(Default)]
struct MonadoMetricsRuntime {
    connection: Option<libmonado::Monado>,
    metrics: Option<MonadoMetricsFd>,
    next_retry: Option<Instant>,
}

impl MonadoMetricsRuntime {
    fn update(&mut self, monitor: &mut PerformanceMonitor) {
        let now = Instant::now();
        if self.metrics.is_none()
            && self.next_retry.is_none_or(|next_retry| next_retry <= now)
            && let Err(error) = self.connect()
        {
            log::debug!("Monado metrics are not available yet: {error:#}");
            self.next_retry = Some(now + MONADO_RETRY_INTERVAL);
        }

        let Some(metrics) = &mut self.metrics else {
            return;
        };

        match metrics.update() {
            Ok(records) => monitor.ingest_monado_records(records),
            Err(error) => {
                log::warn!("Monado metrics stream failed: {error}");
                self.metrics = None;
                self.connection = None;
                self.next_retry = Some(now + MONADO_RETRY_INTERVAL);
            }
        }
    }

    fn connect(&mut self) -> anyhow::Result<()> {
        let mut connection = libmonado::Monado::auto_connect()
            .map_err(|error| anyhow::anyhow!("could not connect to the Monado service: {error}"))?;
        let metrics = MonadoMetricsFd::new(&mut connection)?;
        self.connection = Some(connection);
        self.metrics = Some(metrics);
        self.next_retry = None;
        log::info!("Connected to Monado metrics");
        Ok(())
    }
}

#[derive(Default)]
struct WatchClient {
    client: Option<WayVRClientMutex>,
    next_retry: Option<Instant>,
    cached_text: HashMap<&'static str, String>,
}

impl WatchClient {
    fn update(&mut self, snapshot: PerformanceSnapshot) {
        if self.client.is_none() && !self.try_connect() {
            return;
        }

        for (element, text) in formatted_metrics(snapshot) {
            if self.cached_text.get(element) == Some(&text) {
                continue;
            }
            if self
                .send(element, WlxModifyPanelCommand::SetText(text.clone()))
                .is_err()
            {
                self.disconnect();
                return;
            }
            self.cached_text.insert(element, text);
        }
    }

    fn try_connect(&mut self) -> bool {
        let now = Instant::now();
        if self.next_retry.is_some_and(|next_retry| next_retry > now) {
            return false;
        }

        let client_name = ipc_client_name(process::id());
        match smol::block_on(WayVRClient::new(&client_name)) {
            Ok(client) => {
                self.client = Some(client);
                self.next_retry = None;
                self.cached_text.clear();
                log::info!("Connected to WayVR IPC");
                true
            }
            Err(error) => {
                log::debug!("WayVR IPC is not available yet: {error:#}");
                self.next_retry = Some(now + RETRY_INTERVAL);
                false
            }
        }
    }

    fn send(&self, element: &str, command: WlxModifyPanelCommand) -> anyhow::Result<()> {
        let client = self
            .client
            .as_ref()
            .context("WayVR IPC is not connected")?
            .clone();
        smol::block_on(WayVRClient::fn_wlx_modify_panel(
            client,
            WlxModifyPanelParams {
                overlay: WATCH_NAME.into(),
                element: element.into(),
                command,
            },
        ))
    }

    fn disconnect(&mut self) {
        log::warn!("Lost the WayVR IPC connection; waiting to reconnect");
        self.client = None;
        self.next_retry = Some(Instant::now() + RETRY_INTERVAL);
        self.cached_text.clear();
    }
}

fn ipc_client_name(pid: u32) -> String {
    let name = format!("wayvr-perf-{pid}");
    debug_assert!(name.len() <= WAYVR_IPC_CLIENT_NAME_MAX_LEN);
    name
}

fn formatted_metrics(snapshot: PerformanceSnapshot) -> [(&'static str, String); 10] {
    [
        (
            "perf_fps_label",
            if snapshot.displayed_fps.is_some() || snapshot.app_fps.is_none() {
                "FPS".into()
            } else {
                "APP FPS".into()
            },
        ),
        (
            "perf_fps",
            format_number(snapshot.displayed_fps.or(snapshot.app_fps), 1),
        ),
        (
            "perf_frame_time",
            format_with_suffix(snapshot.frame_time_ms, 1, " ms"),
        ),
        (
            "perf_refresh_rate",
            format_with_suffix(snapshot.display_refresh_hz, 0, " Hz"),
        ),
        ("perf_cpu", format_with_suffix(snapshot.cpu_usage, 0, "%")),
        ("perf_gpu", format_with_suffix(snapshot.gpu_usage, 0, "%")),
        (
            "perf_ram",
            format_byte_pair(snapshot.ram_used_bytes, snapshot.ram_total_bytes),
        ),
        (
            "perf_vram",
            format_byte_pair(snapshot.vram_used_bytes, snapshot.vram_total_bytes),
        ),
        (
            "perf_reused",
            format_with_suffix(
                snapshot.reused_frame_ratio.map(|ratio| ratio * 100.0),
                0,
                "%",
            ),
        ),
        (
            "perf_discarded",
            snapshot
                .discarded_frames
                .map_or_else(|| "N/A".into(), |frames| frames.to_string()),
        ),
    ]
}

fn format_number(value: Option<f32>, precision: usize) -> String {
    value.map_or_else(|| "N/A".into(), |value| format!("{value:.precision$}"))
}

fn format_with_suffix(value: Option<f32>, precision: usize, suffix: &str) -> String {
    value.map_or_else(
        || "N/A".into(),
        |value| format!("{value:.precision$}{suffix}"),
    )
}

fn format_byte_pair(used: Option<u64>, total: Option<u64>) -> String {
    const GIB: f32 = 1024.0 * 1024.0 * 1024.0;
    match (used, total) {
        (Some(used), Some(total)) => {
            format!("{:.1}/{:.1} GB", used as f32 / GIB, total as f32 / GIB)
        }
        _ => "N/A".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ipc_client_name_fits_wayvr_limit() {
        let name = ipc_client_name(u32::MAX);
        assert!(name.len() <= WAYVR_IPC_CLIENT_NAME_MAX_LEN);
        assert_eq!(name, "wayvr-perf-4294967295");
    }

    #[test]
    fn formats_missing_and_available_metrics() {
        let missing = formatted_metrics(PerformanceSnapshot::default());
        assert_eq!(missing[0].1, "FPS");
        assert_eq!(missing[1].1, "N/A");

        let available = formatted_metrics(PerformanceSnapshot {
            displayed_fps: Some(59.94),
            display_refresh_hz: Some(90.0),
            ram_used_bytes: Some(8 * 1024 * 1024 * 1024),
            ram_total_bytes: Some(16 * 1024 * 1024 * 1024),
            ..Default::default()
        });
        assert_eq!(available[1].1, "59.9");
        assert_eq!(available[3].1, "90 Hz");
        assert_eq!(available[6].1, "8.0/16.0 GB");
    }
}
