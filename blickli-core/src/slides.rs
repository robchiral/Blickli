//! Slide decode queue and per-file invalidation.

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// Queued decodes kept: the active slide and its two neighbors.
const BACKLOG: usize = 3;

pub(crate) struct SlideRequest {
    pub path: PathBuf,
    /// `None` uses the default slide size (and decodes animations); `Some` decodes a larger still for zoom.
    pub max_px: Option<i32>,
    /// The active slide and its zoom re-decodes run ahead of prefetches.
    pub priority: bool,
    pub generation: u64,
}

/// How often each file changed under the engine. A decode begun before its
/// file's latest change is stale; decodes of other files are unaffected.
#[derive(Default)]
pub(crate) struct Generations(Mutex<HashMap<PathBuf, u64>>);

impl Generations {
    pub fn of(&self, path: &Path) -> u64 {
        self.0.lock().unwrap().get(path).copied().unwrap_or(0)
    }

    pub fn bump(&self, paths: &[PathBuf]) {
        let mut generations = self.0.lock().unwrap();
        for path in paths {
            *generations.entry(path.clone()).or_default() += 1;
        }
    }
}

/// Pending decodes in the order they will run.
#[derive(Default)]
pub(crate) struct SlideBacklog(VecDeque<SlideRequest>);

impl SlideBacklog {
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Queue a request, replacing any for the same file. While scrubbing, the
    /// newest active slide runs next and the oldest leftovers are dropped.
    pub fn push(&mut self, request: SlideRequest) {
        self.0.retain(|queued| queued.path != request.path);
        if request.priority {
            // Only one slide is active: an earlier one is now just a neighbor.
            for queued in &mut self.0 {
                queued.priority = false;
            }
            self.0.push_front(request);
        } else {
            self.0.push_back(request);
        }
        if self.0.len() > BACKLOG {
            let oldest = self.0.iter().position(|queued| !queued.priority);
            self.0.remove(oldest.unwrap_or(0));
        }
    }

    /// The next request whose file hasn't changed since it was made.
    pub fn next(&mut self, generations: &Generations) -> Option<SlideRequest> {
        while let Some(request) = self.0.pop_front() {
            if request.generation == generations.of(&request.path) {
                return Some(request);
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(name: &str, priority: bool) -> SlideRequest {
        SlideRequest {
            path: PathBuf::from(name),
            max_px: None,
            priority,
            generation: 0,
        }
    }

    fn drain(mut backlog: SlideBacklog, generations: &Generations) -> Vec<String> {
        std::iter::from_fn(|| backlog.next(generations))
            .map(|request| request.path.to_string_lossy().into_owned())
            .collect()
    }

    #[test]
    fn scrubbing_decodes_the_newest_slide_and_its_neighbors() {
        let mut backlog = SlideBacklog::default();
        // Each step asks for the slide, the one after, and the one before.
        for step in 5..10 {
            backlog.push(request(&step.to_string(), true));
            backlog.push(request(&(step + 1).to_string(), false));
            backlog.push(request(&(step - 1).to_string(), false));
        }
        assert_eq!(drain(backlog, &Generations::default()), ["9", "10", "8"]);
    }

    #[test]
    fn late_prefetches_never_push_out_the_active_slide() {
        let mut backlog = SlideBacklog::default();
        backlog.push(request("active", true));
        for name in ["a", "b", "c"] {
            backlog.push(request(name, false));
        }
        assert_eq!(
            drain(backlog, &Generations::default()),
            ["active", "b", "c"]
        );
    }

    #[test]
    fn a_changed_file_drops_only_its_own_requests() {
        let generations = Generations::default();
        let mut backlog = SlideBacklog::default();
        backlog.push(request("active", true));
        backlog.push(request("edited", false));
        generations.bump(&[PathBuf::from("edited")]);
        assert_eq!(drain(backlog, &generations), ["active"]);
    }
}
