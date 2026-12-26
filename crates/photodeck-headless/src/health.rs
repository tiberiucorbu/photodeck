use std::collections::{HashMap, HashSet};

use parking_lot::Mutex;
use photodeck_proto::{CorruptFileInfo, HealthReport, PhotoId};

const MAX_SAMPLES: usize = 20;

#[derive(Default)]
struct HealthInner {
    attempted: HashSet<PhotoId>,
    failed: HashMap<PhotoId, CorruptFileInfo>,
    last_flagged: bool,
    last_failed_count: usize,
}

/// Tracks per-file decode/read outcomes across scans, thumbnails, previews, and pre-warming.
/// - Isolated corrupt files are recorded silently so they never disrupt browsing.
/// - Systemic failures (>= 5 failed AND >= 25% of attempted, OR >= 15 failed) flag `possible_bug`
///   so the UI alerts the user to a likely codec bug, unsupported format, or broken disk/mount.
#[derive(Default)]
pub struct HealthTracker {
    inner: Mutex<HealthInner>,
}

impl HealthTracker {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn reset(&self) {
        let mut inner = self.inner.lock();
        inner.attempted.clear();
        inner.failed.clear();
        inner.last_flagged = false;
        inner.last_failed_count = 0;
    }

    pub fn record_ok(&self, photo_id: &str) {
        let mut inner = self.inner.lock();
        inner.attempted.insert(photo_id.to_string());
        inner.failed.remove(photo_id);
    }

    /// Record a per-file failure. Returns `Some(HealthReport)` when an event should be pushed
    /// to connected UIs (e.g. newly crossed systemic threshold or meaningful count increase).
    pub fn record_failure(
        &self,
        photo_id: &str,
        filename: &str,
        path: &str,
        error: &str,
    ) -> Option<HealthReport> {
        let mut inner = self.inner.lock();
        inner.attempted.insert(photo_id.to_string());
        inner.failed.insert(
            photo_id.to_string(),
            CorruptFileInfo {
                photo_id: photo_id.to_string(),
                filename: filename.to_string(),
                path: path.to_string(),
                error: error.to_string(),
            },
        );

        let report = Self::build_report(&inner);
        let crossed_into_bug = report.possible_bug && !inner.last_flagged;
        let significant_jump =
            report.possible_bug && report.failed_count >= inner.last_failed_count + 5;

        if crossed_into_bug || significant_jump {
            inner.last_flagged = report.possible_bug;
            inner.last_failed_count = report.failed_count;
            Some(report)
        } else {
            None
        }
    }

    pub fn report(&self) -> HealthReport {
        let inner = self.inner.lock();
        Self::build_report(&inner)
    }

    fn build_report(inner: &HealthInner) -> HealthReport {
        let attempted = inner.attempted.len();
        let failed_count = inner.failed.len();
        let ratio = if attempted > 0 {
            failed_count as f32 / attempted as f32
        } else {
            0.0
        };
        let possible_bug = (failed_count >= 5 && ratio >= 0.25) || failed_count >= 15;
        let summary = if possible_bug {
            Some(format!(
                "{failed_count} of {attempted} files could not be read — this may indicate a decoder bug, unsupported format, or unreadable storage."
            ))
        } else {
            None
        };

        let mut samples: Vec<CorruptFileInfo> = inner.failed.values().cloned().collect();
        samples.sort_by(|a, b| a.filename.cmp(&b.filename));
        samples.truncate(MAX_SAMPLES);

        HealthReport {
            attempted,
            failed_count,
            possible_bug,
            summary,
            samples,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn isolated_corrupt_file_does_not_flag_bug() {
        let h = HealthTracker::new();
        for i in 0..20 {
            h.record_ok(&format!("ok_{i}"));
        }
        assert!(h.record_failure("bad_1", "bad.jpg", "/p/bad.jpg", "corrupt").is_none());
        let rep = h.report();
        assert_eq!(rep.failed_count, 1);
        assert!(!rep.possible_bug);
        assert!(rep.summary.is_none());
    }

    #[test]
    fn widespread_failures_flag_possible_bug() {
        let h = HealthTracker::new();
        for i in 0..5 {
            h.record_ok(&format!("ok_{i}"));
        }
        let mut triggered = None;
        for i in 0..5 {
            if let Some(rep) = h.record_failure(&format!("bad_{i}"), "bad.jpg", "/p/bad.jpg", "decode err") {
                triggered = Some(rep);
            }
        }
        let rep = triggered.expect("should emit health alert at 5/10 failures");
        assert!(rep.possible_bug);
        assert!(rep.summary.is_some());
    }
}
