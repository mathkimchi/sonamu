//! Frame timings, logged every `REPORT_EVERY` when `SONAMU_PROFILE` is set

use std::{
    collections::BTreeMap,
    fmt::Write as _,
    sync::{Arc, LazyLock, Mutex},
    time::{Duration, Instant},
};

const REPORT_EVERY: Duration = Duration::from_secs(2);

/// `SONAMU_PROFILE` is set
pub fn enabled() -> bool {
    static ENABLED: LazyLock<bool> = LazyLock::new(|| std::env::var_os("SONAMU_PROFILE").is_some());
    *ENABLED
}

/// Now, if profiling: `None` otherwise, so a normal run doesn't read the clock
#[must_use]
pub fn start() -> Option<Instant> {
    enabled().then(Instant::now)
}

thread_local! {
    /// This thread's values for its `Profile`'s next `frame_done`, from code without it (`add`)
    static PENDING: std::cell::RefCell<BTreeMap<&'static str, f64>> = std::cell::RefCell::default();
}

/// Adds `value` to `key` of the frame this thread's `Profile` is on
pub fn add(key: &'static str, value: f64) {
    if enabled() {
        PENDING.with_borrow_mut(|pending| *pending.entry(key).or_default() += value);
    }
}

/// Adds the time since `start` (from `start()`) to `key` of this thread's frame
pub fn add_since(key: &'static str, start: Option<Instant>) {
    if let Some(start) = start {
        add(key, start.elapsed().as_secs_f64() * 1000.0);
    }
}

/// Per-frame values, each a sum over its frame (eg every text's prepare time). A value is summarized
/// over the frames that had it: `n` is how many did. Times are in ms.
pub struct Profile {
    name: &'static str,
    frame: BTreeMap<&'static str, f64>,
    frames: BTreeMap<&'static str, Vec<f64>>,
    frame_count: u32,
    since: Instant,
}
impl Profile {
    #[must_use]
    pub fn new(name: &'static str) -> Self {
        Self {
            name,
            frame: BTreeMap::new(),
            frames: BTreeMap::new(),
            frame_count: 0,
            since: Instant::now(),
        }
    }

    /// Adds `value` to this frame's `key`
    pub fn add(&mut self, key: &'static str, value: f64) {
        if enabled() {
            *self.frame.entry(key).or_default() += value;
        }
    }

    /// Adds how long `f` took to this frame's `key`
    pub fn time<T>(&mut self, key: &'static str, f: impl FnOnce() -> T) -> T {
        let start = start();
        let result = f();
        self.add_since(key, start);
        result
    }

    /// Adds the time since `start` (from `start()`) to this frame's `key`
    pub fn add_since(&mut self, key: &'static str, start: Option<Instant>) {
        if let Some(start) = start {
            self.add(key, start.elapsed().as_secs_f64() * 1000.0);
        }
    }

    /// Ends the frame; logs the summary every `REPORT_EVERY`
    pub fn frame_done(&mut self) {
        if !enabled() {
            return;
        }
        self.frame_count += 1;
        PENDING.with_borrow_mut(|pending| {
            for (key, value) in std::mem::take(pending) {
                *self.frame.entry(key).or_default() += value;
            }
        });
        for (key, value) in std::mem::take(&mut self.frame) {
            self.frames.entry(key).or_default().push(value);
        }
        let elapsed = self.since.elapsed();
        if elapsed < REPORT_EVERY {
            return;
        }
        let mut report = format!(
            "profile {}: {} frames, {:.1}/s",
            self.name,
            self.frame_count,
            f64::from(self.frame_count) / elapsed.as_secs_f64()
        );
        for (key, values) in &mut self.frames {
            values.sort_by(f64::total_cmp);
            let percentile = |p: usize| values[(values.len() - 1) * p / 100];
            let _ = write!(
                report,
                "\n  {key:<16} n {:>4}  p50 {:>8.3}  p99 {:>8.3}  max {:>8.3}",
                values.len(),
                percentile(50),
                percentile(99),
                percentile(100)
            );
        }
        log::info!("{report}");
        self.frames.clear();
        self.frame_count = 0;
        self.since = Instant::now();
    }
}

/// A render pass's GPU time, from timestamp queries. One is measured at a time, read back a frame or more later.
pub struct GpuTimer {
    queries: wgpu::QuerySet,
    resolved: wgpu::Buffer,
    readback: wgpu::Buffer,
    state: GpuTimerState,
    /// Set once `readback` is mapped: whether it mapped
    mapped: Arc<Mutex<Option<bool>>>,
    /// ns per tick
    period: f32,
}
#[derive(PartialEq)]
enum GpuTimerState {
    Idle,
    /// Its writes were given to this frame's pass
    Begun,
    /// `readback` is being mapped
    Mapping,
}
impl GpuTimer {
    const BYTES: u64 = 2 * size_of::<u64>() as u64;

    /// `None` unless profiling and the device has `TIMESTAMP_QUERY`
    #[must_use]
    pub fn new(device: &wgpu::Device, queue: &wgpu::Queue) -> Option<Self> {
        if !enabled() || !device.features().contains(wgpu::Features::TIMESTAMP_QUERY) {
            return None;
        }
        let buffer = |label, usage| {
            device.create_buffer(&wgpu::BufferDescriptor {
                label: Some(label),
                size: Self::BYTES,
                usage,
                mapped_at_creation: false,
            })
        };
        Some(Self {
            queries: device.create_query_set(&wgpu::QuerySetDescriptor {
                label: Some("gpu_timer"),
                ty: wgpu::QueryType::Timestamp,
                count: 2,
            }),
            resolved: buffer(
                "gpu_timer_resolved",
                wgpu::BufferUsages::QUERY_RESOLVE | wgpu::BufferUsages::COPY_SRC,
            ),
            readback: buffer(
                "gpu_timer_readback",
                wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            ),
            state: GpuTimerState::Idle,
            mapped: Arc::default(),
            period: queue.get_timestamp_period(),
        })
    }

    /// The pass's timestamp writes, unless the last measure is still being read
    pub fn begin(&mut self) -> Option<wgpu::RenderPassTimestampWrites<'_>> {
        (self.state == GpuTimerState::Idle).then(|| {
            self.state = GpuTimerState::Begun;
            wgpu::RenderPassTimestampWrites {
                query_set: &self.queries,
                beginning_of_pass_write_index: Some(0),
                end_of_pass_write_index: Some(1),
            }
        })
    }

    /// After the pass: copies its timestamps out
    pub fn resolve(&self, encoder: &mut wgpu::CommandEncoder) {
        if self.state == GpuTimerState::Begun {
            encoder.resolve_query_set(&self.queries, 0..2, &self.resolved, 0);
            encoder.copy_buffer_to_buffer(&self.resolved, 0, &self.readback, 0, Self::BYTES);
        }
    }

    /// After submitting: reads them back once the GPU is done
    pub fn submitted(&mut self) {
        if self.state != GpuTimerState::Begun {
            return;
        }
        self.state = GpuTimerState::Mapping;
        let mapped = self.mapped.clone();
        self.readback
            .map_async(wgpu::MapMode::Read, .., move |result| {
                *mapped.lock().unwrap() = Some(result.is_ok());
            });
    }

    /// Adds a finished measure to `profile`'s `gpu`
    pub fn collect(&mut self, device: &wgpu::Device, profile: &mut Profile) {
        if self.state != GpuTimerState::Mapping {
            return;
        }
        let _ = device.poll(wgpu::PollType::Poll);
        let Some(ok) = self.mapped.lock().unwrap().take() else {
            return;
        };
        if ok {
            let range = self.readback.get_mapped_range(..);
            let [start, end] = bytemuck::pod_read_unaligned::<[u64; 2]>(&range);
            drop(range);
            let ns = end.saturating_sub(start) as f64 * f64::from(self.period);
            profile.add("gpu", ns / 1e6);
            self.readback.unmap();
        }
        self.state = GpuTimerState::Idle;
    }
}
