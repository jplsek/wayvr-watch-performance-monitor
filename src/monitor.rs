use std::{
    fs,
    path::{Path, PathBuf},
    sync::mpsc,
    thread,
    time::Duration,
};

use std::{
    cmp::Reverse,
    collections::{HashMap, VecDeque},
    time::Instant,
};

use crate::monado_metrics::proto;

const SYSTEM_SAMPLE_INTERVAL: Duration = Duration::from_millis(500);

const MONADO_WINDOW: Duration = Duration::from_secs(2);
const FPS_GRAPH_WINDOW: Duration = Duration::from_millis(500);
const MONADO_SNAPSHOT_INTERVAL: Duration = Duration::from_millis(200);

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct PerformanceSnapshot {
    pub app_fps: Option<f32>,
    pub displayed_fps: Option<f32>,
    pub recent_fps: Option<f32>,
    pub display_refresh_hz: Option<f32>,
    pub frame_time_ms: Option<f32>,
    pub discarded_frames: Option<u64>,
    pub reused_frame_ratio: Option<f32>,
    pub cpu_usage: Option<f32>,
    pub gpu_usage: Option<f32>,
    pub ram_used_bytes: Option<u64>,
    pub ram_total_bytes: Option<u64>,
    pub vram_used_bytes: Option<u64>,
    pub vram_total_bytes: Option<u64>,
}

#[derive(Clone, Copy, Debug, Default)]
struct SystemSample {
    cpu_usage: Option<f32>,
    gpu_usage: Option<f32>,
    ram_used_bytes: Option<u64>,
    ram_total_bytes: Option<u64>,
    vram_used_bytes: Option<u64>,
    vram_total_bytes: Option<u64>,
}

pub struct PerformanceMonitor {
    snapshot: PerformanceSnapshot,
    sample_rx: mpsc::Receiver<SystemSample>,
    stop_tx: Option<mpsc::Sender<()>>,
    worker: Option<thread::JoinHandle<()>>,
    monado: MonadoAnalyzer,
    next_monado_snapshot: Instant,
}

impl PerformanceMonitor {
    pub fn new(drm_device: Option<(i64, i64)>) -> Self {
        let (sample_tx, sample_rx) = mpsc::channel();
        let (stop_tx, stop_rx) = mpsc::channel();

        let worker = thread::Builder::new()
            .name("performance-monitor".into())
            .spawn(move || system_sample_worker(drm_device, sample_tx, stop_rx))
            .inspect_err(|e| log::warn!("Could not start performance monitor worker: {e}"))
            .ok();

        Self {
            snapshot: PerformanceSnapshot::default(),
            sample_rx,
            stop_tx: Some(stop_tx),
            worker,
            monado: MonadoAnalyzer::default(),
            next_monado_snapshot: Instant::now(),
        }
    }

    pub fn update(&mut self) {
        for sample in self.sample_rx.try_iter() {
            self.snapshot.cpu_usage = sample.cpu_usage;
            self.snapshot.gpu_usage = sample.gpu_usage;
            self.snapshot.ram_used_bytes = sample.ram_used_bytes;
            self.snapshot.ram_total_bytes = sample.ram_total_bytes;
            self.snapshot.vram_used_bytes = sample.vram_used_bytes;
            self.snapshot.vram_total_bytes = sample.vram_total_bytes;
        }

        {
            let now = Instant::now();
            if self.next_monado_snapshot <= now {
                self.monado.update_snapshot(now, &mut self.snapshot);
                self.next_monado_snapshot = now + MONADO_SNAPSHOT_INTERVAL;
            }
        }
    }

    pub const fn snapshot(&self) -> PerformanceSnapshot {
        self.snapshot
    }

    pub fn ingest_monado_records(&mut self, records: impl IntoIterator<Item = proto::Record>) {
        self.monado.ingest(records, Instant::now());
    }
}

impl Drop for PerformanceMonitor {
    fn drop(&mut self) {
        if let Some(stop_tx) = self.stop_tx.take() {
            let _ = stop_tx.send(());
        }
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn system_sample_worker(
    drm_device: Option<(i64, i64)>,
    sample_tx: mpsc::Sender<SystemSample>,
    stop_rx: mpsc::Receiver<()>,
) {
    let gpu = SysfsGpu::discover(drm_device);
    let mut previous_cpu = None;

    loop {
        let cpu = read_cpu_time();
        let cpu_usage = previous_cpu
            .zip(cpu)
            .and_then(|(previous, current)| cpu_usage_between(previous, current));
        previous_cpu = cpu;

        let (ram_used_bytes, ram_total_bytes) = read_ram_usage().unwrap_or_default();
        let gpu_sample = gpu.as_ref().map(SysfsGpu::sample).unwrap_or_default();

        if sample_tx
            .send(SystemSample {
                cpu_usage,
                gpu_usage: gpu_sample.usage,
                ram_used_bytes,
                ram_total_bytes,
                vram_used_bytes: gpu_sample.vram_used_bytes,
                vram_total_bytes: gpu_sample.vram_total_bytes,
            })
            .is_err()
        {
            break;
        }

        match stop_rx.recv_timeout(SYSTEM_SAMPLE_INTERVAL) {
            Ok(()) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct CpuTime {
    idle: u64,
    total: u64,
}

fn read_cpu_time() -> Option<CpuTime> {
    let stat = fs::read_to_string("/proc/stat").ok()?;
    parse_cpu_time(&stat)
}

fn parse_cpu_time(stat: &str) -> Option<CpuTime> {
    let line = stat.lines().next()?;
    let mut fields = line.split_ascii_whitespace();
    if fields.next()? != "cpu" {
        return None;
    }

    let times = fields
        .map(str::parse::<u64>)
        .collect::<Result<Vec<_>, _>>()
        .ok()?;
    if times.len() < 4 {
        return None;
    }

    Some(CpuTime {
        idle: times[3].saturating_add(times.get(4).copied().unwrap_or_default()),
        total: times.iter().copied().sum(),
    })
}

fn cpu_usage_between(previous: CpuTime, current: CpuTime) -> Option<f32> {
    let total = current.total.checked_sub(previous.total)?;
    let idle = current.idle.checked_sub(previous.idle)?;
    if total == 0 {
        return None;
    }
    Some((100.0 * (total.saturating_sub(idle)) as f32 / total as f32).clamp(0.0, 100.0))
}

fn read_ram_usage() -> Option<(Option<u64>, Option<u64>)> {
    let meminfo = fs::read_to_string("/proc/meminfo").ok()?;
    parse_ram_usage(&meminfo)
}

fn parse_ram_usage(meminfo: &str) -> Option<(Option<u64>, Option<u64>)> {
    let mut total_kib = None;
    let mut available_kib = None;

    for line in meminfo.lines() {
        let mut fields = line.split_ascii_whitespace();
        match fields.next()? {
            "MemTotal:" => total_kib = fields.next().and_then(|s| s.parse::<u64>().ok()),
            "MemAvailable:" => {
                available_kib = fields.next().and_then(|s| s.parse::<u64>().ok());
            }
            _ => {}
        }
    }

    let total_bytes = total_kib?.checked_mul(1024);
    let used_bytes = total_kib
        .zip(available_kib)
        .and_then(|(total, available)| total.checked_sub(available))
        .and_then(|used| used.checked_mul(1024));
    Some((used_bytes, total_bytes))
}

#[derive(Clone, Copy, Debug, Default)]
struct GpuSample {
    usage: Option<f32>,
    vram_used_bytes: Option<u64>,
    vram_total_bytes: Option<u64>,
}

struct SysfsGpu {
    device_path: PathBuf,
}

impl SysfsGpu {
    fn discover(drm_device: Option<(i64, i64)>) -> Option<Self> {
        if let Some((major, minor)) = drm_device {
            let device_path = PathBuf::from(format!("/sys/dev/char/{major}:{minor}/device"));
            if Self::supports_any_metric(&device_path) {
                log::info!("Using DRM device {major}:{minor} for performance telemetry");
                return Some(Self { device_path });
            }
        }

        let entries = fs::read_dir("/sys/class/drm").ok()?;
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if !name.strip_prefix("card").is_some_and(|suffix| {
                !suffix.is_empty() && suffix.chars().all(|c| c.is_ascii_digit())
            }) {
                continue;
            }

            let device_path = entry.path().join("device");
            if Self::supports_any_metric(&device_path) {
                log::info!("Using {} for performance telemetry", device_path.display());
                return Some(Self { device_path });
            }
        }

        log::info!("No supported DRM sysfs performance telemetry found");
        None
    }

    fn supports_any_metric(path: &Path) -> bool {
        [
            "gpu_busy_percent",
            "mem_info_vram_used",
            "mem_info_vram_total",
        ]
        .iter()
        .any(|name| path.join(name).is_file())
    }

    fn sample(&self) -> GpuSample {
        GpuSample {
            usage: read_number::<f32>(&self.device_path.join("gpu_busy_percent"))
                .map(|value| value.clamp(0.0, 100.0)),
            vram_used_bytes: read_number(&self.device_path.join("mem_info_vram_used")),
            vram_total_bytes: read_number(&self.device_path.join("mem_info_vram_total")),
        }
    }
}

fn read_number<T: std::str::FromStr>(path: &Path) -> Option<T> {
    fs::read_to_string(path).ok()?.trim().parse().ok()
}

#[derive(Clone, Copy)]
struct TimedSessionFrame {
    at: Instant,
    frame: proto::SessionFrame,
}

#[derive(Clone, Copy)]
struct TimedUsed {
    at: Instant,
    session_id: i64,
    new_frame: bool,
}

#[derive(Default)]
struct MonadoAnalyzer {
    session_frames: VecDeque<TimedSessionFrame>,
    used: VecDeque<TimedUsed>,
    last_used_frame: HashMap<i64, i64>,
    baseline_session_id: Option<i64>,
    session_first_seen: HashMap<i64, u64>,
    next_session_sequence: u64,
    latest_system_frame: Option<(Instant, proto::SystemFrame)>,
    latest_system_gpu_info: Option<proto::SystemGpuInfo>,
    latest_system_present_info: Option<proto::SystemPresentInfo>,
    version: Option<proto::Version>,
}

impl MonadoAnalyzer {
    fn ingest(&mut self, records: impl IntoIterator<Item = proto::Record>, now: Instant) {
        use proto::record;

        let records = records.into_iter().collect::<Vec<_>>();
        let latest_timestamp_ns = records.iter().filter_map(record_timestamp_ns).max();

        for record in records {
            let at = record_at(&record, latest_timestamp_ns, now);
            match record.record {
                Some(record::Record::Version(version)) => self.version = Some(version),
                Some(record::Record::SessionFrame(frame)) => {
                    self.observe_session(frame.session_id);
                    self.session_frames
                        .push_back(TimedSessionFrame { at, frame });
                }
                Some(record::Record::Used(used)) => {
                    self.observe_session(used.session_id);
                    let new_frame = self
                        .last_used_frame
                        .insert(used.session_id, used.session_frame_id)
                        != Some(used.session_frame_id);
                    self.used.push_back(TimedUsed {
                        at,
                        session_id: used.session_id,
                        new_frame,
                    });
                }
                Some(record::Record::SystemFrame(frame)) => {
                    self.latest_system_frame = Some((at, frame));
                }
                Some(record::Record::SystemGpuInfo(info)) => {
                    self.latest_system_gpu_info = Some(info);
                }
                Some(record::Record::SystemPresentInfo(info)) => {
                    self.latest_system_present_info = Some(info);
                }
                None => {}
            }
        }

        self.prune(now);
    }

    fn observe_session(&mut self, session_id: i64) {
        self.baseline_session_id.get_or_insert(session_id);
        self.session_first_seen
            .entry(session_id)
            .or_insert_with(|| {
                let sequence = self.next_session_sequence;
                self.next_session_sequence = self.next_session_sequence.wrapping_add(1);
                sequence
            });
    }

    fn update_snapshot(&mut self, now: Instant, snapshot: &mut PerformanceSnapshot) {
        self.prune(now);

        let selected_session = self.select_session();
        let mut app_fps = None;
        let mut displayed_fps = None;
        let mut recent_fps = None;
        let mut discarded_frames = None;
        let mut reused_frame_ratio = None;
        let recent_cutoff = now.checked_sub(FPS_GRAPH_WINDOW).unwrap_or(now);

        if let Some(session_id) = selected_session {
            let mut first_submission = None;
            let mut first_recent_submission = None;
            let mut delivered_count = 0;
            let mut recent_delivered_count = 0;
            let mut discarded_count = 0;
            for item in self
                .session_frames
                .iter()
                .filter(|item| item.frame.session_id == session_id)
            {
                first_submission.get_or_insert(item.at);
                if item.frame.discarded {
                    discarded_count += 1;
                } else {
                    delivered_count += 1;
                    if item.at >= recent_cutoff {
                        first_recent_submission.get_or_insert(item.at);
                        recent_delivered_count += 1;
                    }
                }
            }
            app_fps = event_rate(delivered_count, first_submission, now);
            let recent_app_fps = event_rate(recent_delivered_count, first_recent_submission, now);
            discarded_frames = Some(discarded_count);

            let mut first_presentation = None;
            let mut first_recent_presentation = None;
            let mut presentation_count = 0;
            let mut new_frames = 0;
            let mut recent_new_frames = 0;
            for item in self
                .used
                .iter()
                .filter(|item| item.session_id == session_id)
            {
                first_presentation.get_or_insert(item.at);
                presentation_count += 1;
                new_frames += usize::from(item.new_frame);
                if item.at >= recent_cutoff {
                    first_recent_presentation.get_or_insert(item.at);
                    recent_new_frames += usize::from(item.new_frame);
                }
            }
            displayed_fps = event_rate(new_frames, first_presentation, now);
            recent_fps = sampled_event_rate(recent_new_frames, first_recent_presentation, now)
                .or(recent_app_fps);
            if presentation_count != 0 {
                reused_frame_ratio =
                    Some((presentation_count - new_frames) as f32 / presentation_count as f32);
            }
        }

        let display_refresh_hz = self.latest_system_frame.and_then(|(at, frame)| {
            (now.duration_since(at) <= MONADO_WINDOW && frame.predicted_display_period_ns != 0)
                .then(|| 1_000_000_000.0 / frame.predicted_display_period_ns as f32)
        });

        snapshot.app_fps = app_fps;
        snapshot.displayed_fps = displayed_fps;
        snapshot.recent_fps = recent_fps;
        snapshot.display_refresh_hz = display_refresh_hz;
        snapshot.frame_time_ms = displayed_fps
            .or(app_fps)
            .filter(|fps| *fps > 0.0)
            .map(|fps| 1000.0 / fps);
        snapshot.discarded_frames = discarded_frames;
        snapshot.reused_frame_ratio = reused_frame_ratio;
    }

    fn select_session(&self) -> Option<i64> {
        #[derive(Default)]
        struct Activity {
            new_frames: usize,
            presentations: usize,
            latest: Option<Instant>,
        }

        let mut activity = HashMap::<i64, Activity>::new();
        for item in &self.used {
            let entry = activity.entry(item.session_id).or_default();
            entry.presentations += 1;
            entry.new_frames += usize::from(item.new_frame);
            entry.latest = Some(item.at);
        }

        let baseline_presentations = self
            .baseline_session_id
            .and_then(|session_id| activity.get(&session_id))
            .map_or(0, |activity| activity.presentations);

        // WayVR is the first session in the Envision startup sequence. A primary
        // application is still presented every compositor frame when its last
        // frame is being reused, so presentation activity identifies a slow
        // game more reliably than the number of new frames. Requiring at least
        // half of WayVR's presentation activity filters out helper/overlay
        // sessions that are only latched occasionally.
        let external_session = activity
            .iter()
            .filter(|(session_id, _)| Some(**session_id) != self.baseline_session_id)
            .filter(|(_, activity)| {
                baseline_presentations == 0
                    || activity.presentations.saturating_mul(2) >= baseline_presentations
            })
            .max_by_key(|(session_id, activity)| {
                (
                    activity.presentations,
                    Reverse(
                        self.session_first_seen
                            .get(session_id)
                            .copied()
                            .unwrap_or(u64::MAX),
                    ),
                    activity.latest,
                    activity.new_frames,
                    Reverse(**session_id),
                )
            })
            .map(|(session_id, _)| *session_id);

        external_session
            .or_else(|| {
                self.baseline_session_id
                    .filter(|session_id| activity.contains_key(session_id))
            })
            .or_else(|| {
                let mut submitted = HashMap::<i64, usize>::new();
                for item in &self.session_frames {
                    if !item.frame.discarded {
                        *submitted.entry(item.frame.session_id).or_default() += 1;
                    }
                }

                submitted
                    .keys()
                    .filter(|session_id| Some(**session_id) != self.baseline_session_id)
                    .min_by_key(|session_id| {
                        self.session_first_seen
                            .get(session_id)
                            .copied()
                            .unwrap_or(u64::MAX)
                    })
                    .copied()
                    .or_else(|| {
                        self.baseline_session_id
                            .filter(|session_id| submitted.contains_key(session_id))
                    })
            })
    }

    fn prune(&mut self, now: Instant) {
        let cutoff = now.checked_sub(MONADO_WINDOW).unwrap_or(now);
        while self
            .session_frames
            .front()
            .is_some_and(|item| item.at < cutoff)
        {
            self.session_frames.pop_front();
        }
        while self.used.front().is_some_and(|item| item.at < cutoff) {
            self.used.pop_front();
        }
    }
}

fn record_at(record: &proto::Record, latest_timestamp_ns: Option<u64>, now: Instant) -> Instant {
    record_timestamp_ns(record)
        .zip(latest_timestamp_ns)
        .and_then(|(timestamp_ns, latest_timestamp_ns)| {
            latest_timestamp_ns.checked_sub(timestamp_ns)
        })
        .and_then(|age_ns| now.checked_sub(Duration::from_nanos(age_ns)))
        .unwrap_or(now)
}

fn record_timestamp_ns(record: &proto::Record) -> Option<u64> {
    use proto::record;

    let timestamp = match record.record.as_ref()? {
        record::Record::Version(_) => 0,
        record::Record::SessionFrame(frame) => [
            frame.when_delivered_ns,
            frame.when_begin_ns,
            frame.when_wait_woke_ns,
            frame.when_predicted_ns,
            frame.predicted_display_time_ns,
        ]
        .into_iter()
        .find(|timestamp| *timestamp != 0)
        .unwrap_or(0),
        record::Record::Used(used) => used.when_ns,
        record::Record::SystemFrame(frame) => frame.predicted_display_time_ns,
        record::Record::SystemGpuInfo(info) => info.when_ns,
        record::Record::SystemPresentInfo(info) => [
            info.actual_present_time_ns,
            info.when_infoed_ns,
            info.when_submitted_ns,
            info.when_began_ns,
            info.when_woke_ns,
            info.when_predict_ns,
            info.predicted_display_time_ns,
        ]
        .into_iter()
        .find(|timestamp| *timestamp != 0)
        .unwrap_or(0),
    };

    (timestamp != 0).then_some(timestamp)
}

fn event_rate(count: usize, first_at: Option<Instant>, now: Instant) -> Option<f32> {
    let elapsed = now.duration_since(first_at?).as_secs_f32();
    (count > 0 && elapsed >= 0.25).then(|| count as f32 / elapsed)
}

fn sampled_event_rate(count: usize, first_at: Option<Instant>, now: Instant) -> Option<f32> {
    let elapsed = now.duration_since(first_at?).as_secs_f32();
    (elapsed >= 0.25).then(|| count as f32 / elapsed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_cpu_and_memory_samples() {
        let cpu = parse_cpu_time("cpu  10 2 3 40 5 6 7 8\n").unwrap();
        assert_eq!(cpu.total, 81);
        assert_eq!(cpu.idle, 45);

        let previous = CpuTime {
            idle: 20,
            total: 40,
        };
        let current = CpuTime {
            idle: 25,
            total: 60,
        };
        assert_eq!(cpu_usage_between(previous, current), Some(75.0));

        let memory = parse_ram_usage(
            "MemTotal:       1000 kB\nMemFree:         100 kB\nMemAvailable:    400 kB\n",
        );
        assert_eq!(memory, Some((Some(600 * 1024), Some(1000 * 1024))));
    }

    #[test]
    fn calculates_displayed_fps_reuse_and_discards() {
        use proto::record;

        let start = Instant::now();
        let mut analyzer = MonadoAnalyzer::default();

        for index in 0..60 {
            let at = start + Duration::from_millis(index * 10);
            let discarded = index == 10;
            analyzer.ingest(
                [
                    proto::Record {
                        record: Some(record::Record::SessionFrame(proto::SessionFrame {
                            session_id: 7,
                            frame_id: index as i64,
                            discarded,
                            ..Default::default()
                        })),
                    },
                    proto::Record {
                        record: Some(record::Record::Used(proto::Used {
                            session_id: 7,
                            session_frame_id: (index / 2) as i64,
                            system_frame_id: index as i64,
                            when_ns: 0,
                        })),
                    },
                ],
                at,
            );
        }
        analyzer.ingest(
            [proto::Record {
                record: Some(record::Record::SystemFrame(proto::SystemFrame {
                    predicted_display_period_ns: 10_000_000,
                    ..Default::default()
                })),
            }],
            start + Duration::from_millis(590),
        );

        let mut snapshot = PerformanceSnapshot::default();
        analyzer.update_snapshot(start + Duration::from_millis(600), &mut snapshot);

        assert!(
            snapshot
                .app_fps
                .is_some_and(|fps| (98.0..100.0).contains(&fps))
        );
        assert!(
            snapshot
                .displayed_fps
                .is_some_and(|fps| (49.0..51.0).contains(&fps))
        );
        assert!(
            snapshot
                .recent_fps
                .is_some_and(|fps| (49.0..51.0).contains(&fps))
        );
        assert_eq!(snapshot.discarded_frames, Some(1));
        assert_eq!(snapshot.reused_frame_ratio, Some(0.5));
        assert_eq!(snapshot.display_refresh_hz, Some(100.0));
    }

    #[test]
    fn preserves_event_timing_when_ingesting_metrics_backlog() {
        use proto::record;

        let now = Instant::now();
        let mut analyzer = MonadoAnalyzer::default();
        let mut records = Vec::new();
        let period_ns = 11_111_111;

        for index in 0..180 {
            let timestamp_ns = 1_000_000_000 + index * period_ns;
            records.push(proto::Record {
                record: Some(record::Record::SessionFrame(proto::SessionFrame {
                    session_id: 7,
                    frame_id: index as i64,
                    when_delivered_ns: timestamp_ns,
                    ..Default::default()
                })),
            });
            records.push(proto::Record {
                record: Some(record::Record::Used(proto::Used {
                    session_id: 7,
                    session_frame_id: index as i64,
                    system_frame_id: index as i64,
                    when_ns: timestamp_ns,
                })),
            });
        }

        analyzer.ingest(records, now);
        let mut snapshot = PerformanceSnapshot::default();
        analyzer.update_snapshot(now, &mut snapshot);

        assert!(
            snapshot
                .displayed_fps
                .is_some_and(|fps| (89.0..91.5).contains(&fps))
        );
    }

    #[test]
    fn selects_composited_game_session_and_falls_back_to_wayvr() {
        use proto::record;

        let start = Instant::now();
        let mut analyzer = MonadoAnalyzer::default();

        // Envision starts WayVR before the game, making it the baseline session.
        analyzer.ingest(
            [proto::Record {
                record: Some(record::Record::SessionFrame(proto::SessionFrame {
                    session_id: 0,
                    ..Default::default()
                })),
            }],
            start,
        );

        for index in 0..100 {
            let at = start + Duration::from_millis(index * 10);
            let game_frame_id = (index / 5) as i64;
            let mut records = vec![
                proto::Record {
                    record: Some(record::Record::SessionFrame(proto::SessionFrame {
                        session_id: 0,
                        frame_id: index as i64,
                        ..Default::default()
                    })),
                },
                proto::Record {
                    record: Some(record::Record::Used(proto::Used {
                        session_id: 0,
                        session_frame_id: index as i64,
                        system_frame_id: index as i64,
                        ..Default::default()
                    })),
                },
                proto::Record {
                    record: Some(record::Record::Used(proto::Used {
                        session_id: 3,
                        session_frame_id: game_frame_id,
                        system_frame_id: index as i64,
                        ..Default::default()
                    })),
                },
                proto::Record {
                    record: Some(record::Record::SessionFrame(proto::SessionFrame {
                        session_id: 4,
                        frame_id: index as i64,
                        ..Default::default()
                    })),
                },
            ];

            if index % 5 == 0 {
                records.push(proto::Record {
                    record: Some(record::Record::SessionFrame(proto::SessionFrame {
                        session_id: 3,
                        frame_id: game_frame_id,
                        ..Default::default()
                    })),
                });
            }
            if index % 50 == 0 {
                records.push(proto::Record {
                    record: Some(record::Record::Used(proto::Used {
                        session_id: 4,
                        session_frame_id: index as i64,
                        system_frame_id: index as i64,
                        ..Default::default()
                    })),
                });
            }

            analyzer.ingest(records, at);
        }

        assert_eq!(analyzer.select_session(), Some(3));
        let mut snapshot = PerformanceSnapshot::default();
        analyzer.update_snapshot(start + Duration::from_secs(1), &mut snapshot);
        assert!(
            snapshot
                .displayed_fps
                .is_some_and(|fps| (19.5..20.5).contains(&fps))
        );
        assert!(
            snapshot
                .reused_frame_ratio
                .is_some_and(|ratio| (0.79..0.81).contains(&ratio))
        );

        // Once the game and helper sessions stop producing records, the
        // baseline WayVR session remains and becomes the fallback again.
        for index in 200..300 {
            let at = start + Duration::from_millis(index * 10);
            analyzer.ingest(
                [
                    proto::Record {
                        record: Some(record::Record::SessionFrame(proto::SessionFrame {
                            session_id: 0,
                            frame_id: index as i64,
                            ..Default::default()
                        })),
                    },
                    proto::Record {
                        record: Some(record::Record::Used(proto::Used {
                            session_id: 0,
                            session_frame_id: index as i64,
                            system_frame_id: index as i64,
                            ..Default::default()
                        })),
                    },
                ],
                at,
            );
        }

        assert_eq!(analyzer.select_session(), Some(0));
        analyzer.update_snapshot(start + Duration::from_secs(3), &mut snapshot);
        assert!(
            snapshot
                .displayed_fps
                .is_some_and(|fps| (99.0..101.0).contains(&fps))
        );
    }
}
