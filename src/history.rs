use std::collections::VecDeque;
use std::sync::Arc;

use crate::model::Snapshot;
use crate::recording::MAX_FRAMES;

pub type Frames = VecDeque<Arc<Snapshot>>;

struct Review {
    frames: Frames,
    cursor: usize,
    file: Option<String>,
}

#[derive(Default)]
pub struct History {
    live: Frames,
    review: Option<Review>,
}

impl History {
    pub fn push(&mut self, frame: Arc<Snapshot>) {
        if self.live.len() == MAX_FRAMES {
            self.live.pop_front();
        }
        while self
            .live
            .front()
            .is_some_and(|first| frame.at_ms - first.at_ms > 300_000)
        {
            self.live.pop_front();
        }
        self.live.push_back(frame);
    }

    pub fn frames(&self) -> &Frames {
        self.review.as_ref().map_or(&self.live, |r| &r.frames)
    }

    pub fn index(&self) -> usize {
        self.review
            .as_ref()
            .map_or_else(|| self.live.len().saturating_sub(1), |r| r.cursor)
    }

    pub fn current(&self) -> Option<&Snapshot> {
        self.frames().get(self.index()).map(Arc::as_ref)
    }

    pub fn reviewing(&self) -> bool {
        self.review.is_some()
    }

    pub fn file(&self) -> Option<&str> {
        self.review.as_ref()?.file.as_deref()
    }

    pub fn open(&mut self, frames: Vec<Arc<Snapshot>>, name: String) {
        self.review = Some(Review {
            cursor: frames.len() - 1,
            frames: frames.into(),
            file: Some(name),
        });
    }

    pub fn resume(&mut self) {
        self.review = None;
    }

    pub fn move_by(&mut self, distance: isize) {
        self.seek(self.index().saturating_add_signed(distance));
    }

    pub fn seek(&mut self, index: usize) {
        if self.frames().is_empty() {
            return;
        }
        let review = self.review.get_or_insert_with(|| Review {
            frames: self.live.clone(),
            cursor: 0,
            file: None,
        });
        review.cursor = index.min(review.frames.len() - 1);
    }

    pub fn nearest(&self, fraction: f64) -> usize {
        let frames = self.frames();
        let Some(first) = frames.front() else {
            return 0;
        };
        if fraction >= 1.0 {
            return frames.len() - 1;
        }
        let span = frames.back().unwrap().at_ms - first.at_ms;
        let offset = (span as f64 * fraction).round() as u64;
        let time = first.at_ms + offset.min(span);
        let right = frames.partition_point(|s| s.at_ms < time);
        if right > 0
            && (right == frames.len()
                || time - frames[right - 1].at_ms < frames[right].at_ms - time)
        {
            right - 1
        } else {
            right
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Process, ProcessId};

    fn sample(at_ms: u64, generation: u64) -> Arc<Snapshot> {
        let process = |pid, cpu| Process {
            id: ProcessId {
                pid,
                created: generation,
            },
            name: Arc::from("Editor.exe"),
            parent_pid: 0,
            threads: 1,
            handles: 3,
            cpu,
            memory: 4096,
            read_bps: None,
            write_bps: None,
        };
        Arc::new(Snapshot {
            at_ms,
            clock_ms: 1000,
            cpu: None,
            cores: vec![],
            memory_used: 1,
            memory_total: 8,
            telemetry: Default::default(),
            processes: vec![
                process(7, None),
                process(11, Some(12.)),
                process(10, Some(12.)),
            ],
        })
    }

    #[test]
    fn rewind_keeps_exited_processes_when_live_ring_wraps_and_pids_repeat() {
        let mut h = History::default();
        h.push(sample(0, 100));
        let id = h.current().unwrap().processes[0].id;
        h.move_by(0);
        for i in 1..=400 {
            h.push(sample(i * 1000, 101));
        }
        assert_eq!(
            h.current().unwrap().get(id).unwrap().name.as_ref(),
            "Editor.exe"
        );
        h.resume();
        assert!(h.current().unwrap().get(id).is_none());
        assert_eq!(h.frames()[0].at_ms, 100_000);
        assert_eq!(h.current().unwrap().at_ms, 400_000);
    }

    #[test]
    fn scrubbing_the_right_edge_keeps_the_last_sample_even_after_float_rounding() {
        let mut h = History::default();
        h.open(
            [1, u64::MAX - 1, u64::MAX].map(|ms| sample(ms, 1)).into(),
            "large".into(),
        );
        assert_eq!(h.nearest(-0.01), 0);
        assert_eq!(h.nearest(1.0), 2);
        assert_eq!(h.nearest(1.01), 2);
    }

    #[test]
    fn scrub_uses_real_spacing_and_bounds_when_samples_are_delayed() {
        let mut h = History::default();
        h.open(
            [0, 1000, 9000, 10000].map(|ms| sample(ms, 1)).into(),
            "test".into(),
        );
        assert_eq!(h.nearest(0.46), 1);
        assert_eq!(h.nearest(0.56), 2);
        h.move_by(-100);
        assert_eq!(h.current().unwrap().at_ms, 0);
        h.move_by(50);
        assert_eq!(h.current().unwrap().at_ms, 10000);
        h.push(sample(9, 2));
        h.resume();
        assert_eq!(h.current().unwrap().at_ms, 9);
    }
}
