use std::fmt;
use std::sync::Mutex;

/// Pipeline stage reported to progress callbacks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    Resolving,
    Downloading,
    Verifying,
    Flattening,
    Extracting,
    BuildingExt4,
    FixingMetadata,
    Done,
}

impl fmt::Display for Phase {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let s = match self {
            Phase::Resolving => "resolve",
            Phase::Downloading => "download",
            Phase::Verifying => "verify",
            Phase::Flattening => "flatten",
            Phase::Extracting => "extract",
            Phase::BuildingExt4 => "mke2fs",
            Phase::FixingMetadata => "metadata",
            Phase::Done => "done",
        };
        f.write_str(s)
    }
}

/// A progress sample.
///
/// `layer_done` / `layer_total` are for the layer being transferred (or the
/// last one that was), so a CLI can draw both per-layer and overall bars.
#[derive(Clone, Debug)]
pub struct Progress {
    pub phase: Phase,
    pub layer_index: usize,
    pub layer_count: usize,
    pub layer_digest: Option<String>,
    pub layer_done: u64,
    pub layer_total: u64,
    pub overall_done: u64,
    pub overall_total: u64,
    /// Free-form note for phase changes (`"flattened 18.4 MiB"`).
    pub message: Option<String>,
}

impl Progress {
    pub fn overall_fraction(&self) -> f32 {
        if self.overall_total == 0 {
            0.0
        } else {
            (self.overall_done as f64 / self.overall_total as f64).clamp(0.0, 1.0) as f32
        }
    }

    pub fn layer_fraction(&self) -> f32 {
        if self.layer_total == 0 {
            0.0
        } else {
            (self.layer_done as f64 / self.layer_total as f64).clamp(0.0, 1.0) as f32
        }
    }
}

type Callback<'a> = &'a (dyn Fn(Progress) + Send + Sync);

/// Serializes callbacks so parallel layer downloads can share one callback.
pub struct ProgressSink<'a> {
    cb: Option<Callback<'a>>,
    lock: Mutex<()>,
}

impl<'a> ProgressSink<'a> {
    pub fn new(cb: Option<Callback<'a>>) -> Self {
        Self {
            cb,
            lock: Mutex::new(()),
        }
    }

    pub fn enabled(&self) -> bool {
        self.cb.is_some()
    }

    pub fn emit(&self, progress: Progress) {
        if let Some(cb) = self.cb {
            let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
            cb(progress);
        }
    }
}
