//! Slideshow playlist state supporting stepping, looping, and shuffle.

use rand::seq::SliceRandom;
use rand::RngExt;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

/// Original position of a slide removed from a playlist, used to restore it on undo.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RemovedSlide {
    pub file_index: usize,
    pub play_position: usize,
    pub was_shuffled: bool,
}

pub struct Playlist {
    files: Vec<PathBuf>,
    /// Index into `order` when shuffled, or directly into `files` otherwise.
    position: usize,
    /// Shuffled permutation of indices into `files`; empty when unshuffled.
    order: Vec<usize>,
    pub looping: bool,
}

impl Playlist {
    pub fn new(files: Vec<PathBuf>, start: usize) -> Self {
        let start = start.min(files.len().saturating_sub(1));
        Playlist {
            files,
            position: start,
            order: Vec::new(),
            looping: false,
        }
    }

    pub fn len(&self) -> usize {
        self.files.len()
    }

    pub fn is_empty(&self) -> bool {
        self.files.is_empty()
    }

    pub fn shuffled(&self) -> bool {
        !self.order.is_empty()
    }

    /// Current file's index in the sorted `files` list.
    pub fn current_index(&self) -> usize {
        if self.shuffled() {
            self.order[self.position]
        } else {
            self.position
        }
    }

    /// Current play position in the active order (shuffled or sorted).
    pub fn play_position(&self) -> usize {
        self.position
    }

    pub fn current(&self) -> Option<&PathBuf> {
        self.files.get(self.current_index())
    }

    /// File `delta` steps from the current position in play order (for prefetching).
    pub fn peek(&self, delta: i64) -> Option<&PathBuf> {
        let target = self.target_position(delta)?;
        let index = if self.shuffled() {
            self.order[target]
        } else {
            target
        };
        self.files.get(index)
    }

    /// Advance by `delta` in play order; returns `false` at boundaries when not looping.
    pub fn step(&mut self, delta: i64) -> bool {
        match self.target_position(delta) {
            Some(position) => {
                self.position = position;
                true
            }
            None => false,
        }
    }

    fn target_position(&self, delta: i64) -> Option<usize> {
        let len = self.files.len() as i64;
        if len == 0 {
            return None;
        }
        let next = self.position as i64 + delta;
        if next >= 0 && next < len {
            Some(next as usize)
        } else if self.looping {
            Some(next.rem_euclid(len) as usize)
        } else {
            None
        }
    }

    /// Jump by `delta` (Page Up/Down), clamping at ends unless looping.
    pub fn jump(&mut self, delta: i64) -> bool {
        let len = self.files.len() as i64;
        if len == 0 {
            return false;
        }
        if self.looping {
            return self.step(delta);
        }
        let target = (self.position as i64 + delta).clamp(0, len - 1) as usize;
        let moved = target != self.position;
        self.position = target;
        moved
    }

    pub fn jump_first(&mut self) {
        self.position = 0;
    }

    pub fn jump_last(&mut self) {
        self.position = self.files.len().saturating_sub(1);
    }

    /// Step in sorted order even while shuffled (option-arrow).
    pub fn step_original(&mut self, delta: i64) -> bool {
        if !self.shuffled() {
            return self.step(delta);
        }
        let len = self.files.len() as i64;
        let mut target = self.current_index() as i64 + delta;
        if self.looping {
            target = target.rem_euclid(len);
        } else if target < 0 || target >= len {
            return false;
        }
        if let Some(position) = self.order.iter().position(|&i| i == target as usize) {
            self.position = position;
            true
        } else {
            false
        }
    }

    /// Remove `paths` in one pass, keeping the play position on the next remaining item.
    /// Returns each removed path alongside its prior position so undo can restore it in place.
    pub fn remove_all(&mut self, paths: &[PathBuf]) -> Vec<(PathBuf, RemovedSlide)> {
        if paths.is_empty() || self.files.is_empty() {
            return Vec::new();
        }
        let going: HashSet<&Path> = paths.iter().map(PathBuf::as_path).collect();
        let mut kept = 0;
        let new_index: Vec<Option<usize>> = self
            .files
            .iter()
            .map(|file| {
                (!going.contains(file.as_path())).then(|| {
                    kept += 1;
                    kept - 1
                })
            })
            .collect();
        if kept == self.files.len() {
            return Vec::new();
        }
        let removed: Vec<(PathBuf, RemovedSlide)> = if self.shuffled() {
            self.order
                .iter()
                .enumerate()
                .filter(|&(_, &file_index)| new_index[file_index].is_none())
                .map(|(play_position, &file_index)| {
                    (
                        self.files[file_index].clone(),
                        RemovedSlide {
                            file_index,
                            play_position,
                            was_shuffled: true,
                        },
                    )
                })
                .collect()
        } else {
            self.files
                .iter()
                .enumerate()
                .filter(|&(file_index, _)| new_index[file_index].is_none())
                .map(|(file_index, file)| {
                    (
                        file.clone(),
                        RemovedSlide {
                            file_index,
                            play_position: file_index,
                            was_shuffled: false,
                        },
                    )
                })
                .collect()
        };
        let gone = |file: &usize| new_index[*file].is_none();
        if self.shuffled() {
            self.position -= self.order[..self.position]
                .iter()
                .filter(|i| gone(i))
                .count();
            self.order = self.order.iter().filter_map(|&i| new_index[i]).collect();
        } else {
            self.position -= (0..self.position).filter(gone).count();
        }
        let mut index = 0;
        self.files.retain(|_| {
            index += 1;
            new_index[index - 1].is_some()
        });
        self.position = self.position.min(self.files.len().saturating_sub(1));
        removed
    }

    /// Re-insert previously removed (or newly returned) slides, preserving sorted and shuffled order.
    /// When `select_first` is `true`, moves the current slide to the first inserted item.
    /// Returns `true` if at least one slide was inserted.
    pub fn restore_all(&mut self, items: Vec<(PathBuf, RemovedSlide)>, select_first: bool) -> bool {
        if items.is_empty() {
            return false;
        }
        let mut seen: HashSet<PathBuf> = self.files.iter().cloned().collect();
        let pending: Vec<(PathBuf, RemovedSlide)> = items
            .into_iter()
            .filter(|(path, _)| seen.insert(path.clone()))
            .collect();
        if pending.is_empty() {
            return false;
        }
        let target_path = if select_first {
            Some(pending[0].0.clone())
        } else {
            self.current().cloned()
        };
        let mut by_file: Vec<(PathBuf, RemovedSlide)> = pending.clone();
        by_file.sort_by_key(|(_, slot)| slot.file_index);

        if self.shuffled() {
            for (path, slot) in by_file {
                let fi = slot.file_index.min(self.files.len());
                self.files.insert(fi, path);
                for idx in &mut self.order {
                    if *idx >= fi {
                        *idx += 1;
                    }
                }
            }
            let restored_set: HashSet<&Path> =
                pending.iter().map(|(path, _)| path.as_path()).collect();
            let final_index: HashMap<&Path, usize> = self
                .files
                .iter()
                .enumerate()
                .filter(|(_, path)| restored_set.contains(path.as_path()))
                .map(|(i, path)| (path.as_path(), i))
                .collect();
            let fallback_pos = self.position;
            let mut by_play: Vec<(usize, usize)> = pending
                .iter()
                .filter_map(|(path, slot)| {
                    let fi = *final_index.get(path.as_path())?;
                    let play_pos = if slot.was_shuffled {
                        slot.play_position
                    } else {
                        fallback_pos
                    };
                    Some((play_pos, fi))
                })
                .collect();
            by_play.sort_by_key(|&(play_pos, _)| play_pos);
            for (play_pos, fi) in by_play {
                let pp = play_pos.min(self.order.len());
                self.order.insert(pp, fi);
            }
            if let Some(target) = target_path {
                if let Some(fi) = self.files.iter().position(|p| *p == target) {
                    if let Some(pos) = self.order.iter().position(|&i| i == fi) {
                        self.position = pos;
                    }
                }
            }
        } else {
            for (path, slot) in by_file {
                let fi = slot.file_index.min(self.files.len());
                self.files.insert(fi, path);
            }
            if let Some(target) = target_path {
                if let Some(pos) = self.files.iter().position(|p| *p == target) {
                    self.position = pos;
                }
            }
        }
        true
    }

    /// Update a path in place (e.g. when a crop converts formats).
    pub fn rename(&mut self, from: &Path, to: &Path) {
        for file in self.files.iter_mut().filter(|file| file.as_path() == from) {
            *file = to.to_path_buf();
        }
    }

    /// Toggle shuffle while keeping the current file selected.
    pub fn set_shuffled(&mut self, shuffled: bool) {
        if shuffled == self.shuffled() || self.files.is_empty() {
            return;
        }
        if shuffled {
            let current = self.current_index();
            self.shuffle_from_start();
            let at = self.order.iter().position(|&i| i == current).unwrap();
            self.order.swap(0, at);
        } else {
            self.position = self.current_index();
            self.order.clear();
        }
    }

    pub fn shuffle_from_start(&mut self) {
        self.order = (0..self.files.len()).collect();
        self.order.shuffle(&mut rand::rng());
        self.position = 0;
    }

    /// Start a new shuffled pass with a different first file from the one on screen.
    pub fn reshuffle(&mut self) -> bool {
        if self.order.len() < 2 {
            return false;
        }
        let current = self.current_index();
        let mut rng = rand::rng();
        self.order.shuffle(&mut rng);
        if self.order[0] == current {
            self.order.swap(0, rng.random_range(1..self.files.len()));
        }
        self.position = 0;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn playlist(n: usize) -> Playlist {
        Playlist::new((0..n).map(path).collect(), 0)
    }

    fn path(i: usize) -> PathBuf {
        PathBuf::from(format!("/f/{i}.jpg"))
    }

    /// Every file in play order, from the first position to the last.
    fn walk(pl: &mut Playlist) -> Vec<PathBuf> {
        pl.jump_first();
        let mut seen = vec![pl.current().unwrap().clone()];
        while pl.step(1) {
            seen.push(pl.current().unwrap().clone());
        }
        seen
    }

    /// Checks that one pass plays each of the files numbered in `files` once.
    #[track_caller]
    fn assert_plays_once(pl: &mut Playlist, files: impl IntoIterator<Item = usize>) {
        let mut seen = walk(pl);
        seen.sort();
        assert_eq!(seen, files.into_iter().map(path).collect::<Vec<_>>());
    }

    #[test]
    fn steps_stop_at_the_edges_unless_looping() {
        let mut pl = playlist(3);
        assert!(pl.step(1) && pl.step(1));
        assert_eq!(pl.current(), Some(&path(2)));
        assert!(!pl.step(1));
        assert!(pl.peek(1).is_none());
        pl.looping = true;
        assert_eq!(pl.peek(1), Some(&path(0)));
        assert!(pl.step(1));
        assert_eq!(pl.current(), Some(&path(0)));
        assert!(pl.step(-1));
        assert_eq!(pl.current(), Some(&path(2)));
    }

    #[test]
    fn page_jumps_stop_at_the_ends() {
        let mut pl = playlist(4);
        assert!(pl.jump(10));
        assert_eq!(pl.current_index(), 3);
        assert!(!pl.jump(10), "already at the end");
        assert!(pl.jump(-10));
        assert_eq!(pl.current_index(), 0);
        pl.looping = true;
        assert!(pl.jump(5));
        assert_eq!(pl.current_index(), 1);
    }

    #[test]
    fn shuffle_plays_each_file_once_and_keeps_the_current_one() {
        let mut pl = playlist(10);
        pl.step(2);
        pl.set_shuffled(true);
        assert_eq!(pl.play_position(), 0);
        assert_eq!(pl.current(), Some(&path(2)), "the current file plays first");
        assert_plays_once(&mut pl, 0..10);
        let last = pl.current().cloned();
        pl.set_shuffled(false);
        assert_eq!(pl.current(), last.as_ref());
    }

    #[test]
    fn reshuffle_starts_a_full_pass_on_a_different_file() {
        let mut pl = playlist(10);
        assert!(!pl.reshuffle(), "nothing to reshuffle in sorted order");
        pl.set_shuffled(true);
        for position in 0..10 {
            pl.jump_first();
            assert!(pl.step(position));
            let current = pl.current_index();
            assert!(pl.reshuffle());
            assert_eq!(pl.play_position(), 0);
            assert_ne!(pl.current_index(), current);
            assert_plays_once(&mut pl, 0..10);
        }
    }

    #[test]
    fn reshuffle_with_fewer_than_two_files_is_a_no_op() {
        assert!(!playlist(0).reshuffle());
        let mut pl = playlist(1);
        pl.set_shuffled(true);
        assert!(!pl.reshuffle());
        assert_eq!(pl.current(), Some(&path(0)));
    }

    /// Shuffles four files over and over, and checks that `possible` orders
    /// come up and that each is as likely as the others.
    #[track_caller]
    fn assert_uniform(possible: usize, shuffle: impl Fn(&mut Playlist)) {
        let mut counts: HashMap<Vec<PathBuf>, usize> = HashMap::new();
        for _ in 0..possible * 1000 {
            let mut pl = playlist(4);
            pl.step(2);
            shuffle(&mut pl);
            *counts.entry(walk(&mut pl)).or_default() += 1;
        }
        assert_eq!(counts.len(), possible);
        // 250 is about eight standard deviations: chance alone never gets there.
        for (order, count) in counts {
            assert!(count.abs_diff(1000) < 250, "{order:?} came up {count} times");
        }
    }

    #[test]
    fn every_shuffled_order_is_equally_likely() {
        assert_uniform(24, Playlist::shuffle_from_start);
        // File 2 is on screen: it plays first, or after a reshuffle anywhere but first.
        assert_uniform(6, |pl| pl.set_shuffled(true));
        assert_uniform(18, |pl| {
            pl.set_shuffled(true);
            pl.reshuffle();
        });
    }

    #[test]
    fn step_original_follows_sorted_order_while_shuffled() {
        let mut pl = playlist(5);
        pl.step(1);
        pl.set_shuffled(true);
        assert!(pl.step_original(1));
        assert_eq!(pl.current(), Some(&path(2)));
        assert!(pl.step_original(-2));
        assert_eq!(pl.current(), Some(&path(0)));
        assert!(!pl.step_original(-1));
    }

    #[test]
    fn removing_the_current_file_moves_to_the_next() {
        let mut pl = playlist(8);
        pl.step(3);
        pl.remove_all(&[path(0), path(3), path(4)]);
        assert_eq!(pl.current(), Some(&path(5)));
        pl.remove_all(&[path(7)]);
        assert_eq!(pl.current(), Some(&path(5)));
        assert_eq!(pl.len(), 4);
        pl.jump_last();
        pl.remove_all(&[path(6)]);
        assert_eq!(pl.current(), Some(&path(5)), "past the end steps back");
        pl.remove_all(&[path(1), path(2), path(5)]);
        assert!(pl.is_empty() && pl.current().is_none());
    }

    #[test]
    fn removing_while_shuffled_keeps_the_rest_reachable() {
        let mut pl = playlist(8);
        pl.set_shuffled(true);
        pl.step(3);
        let current = pl.current().unwrap().clone();
        let next = pl.peek(1).unwrap().clone();
        let others: Vec<usize> = (0..8)
            .filter(|&i| path(i) != current && path(i) != next)
            .collect();
        let gone: Vec<PathBuf> = others[..3].iter().map(|&i| path(i)).collect();
        pl.remove_all(&gone);
        assert_eq!(pl.current(), Some(&current));
        pl.remove_all(&[current]);
        assert_eq!(pl.current(), Some(&next));

        let mut left = others[3..].to_vec();
        left.push((0..8).find(|&i| path(i) == next).unwrap());
        left.sort_unstable();
        assert_plays_once(&mut pl, left);
    }

    #[test]
    fn a_renamed_file_keeps_its_place() {
        let mut pl = playlist(3);
        pl.step(1);
        pl.rename(&path(1), Path::new("/f/1.png"));
        assert_eq!(pl.current(), Some(&PathBuf::from("/f/1.png")));
        assert_eq!(pl.len(), 3);
    }

    #[test]
    fn restoring_removed_slides_puts_them_back_in_order() {
        let sorted: Vec<PathBuf> = (0..5).map(path).collect();
        let mut pl = playlist(5);
        pl.step(1);

        let first = pl.remove_all(&[path(1)]);
        assert_eq!(pl.current(), Some(&path(2)));
        let second = pl.remove_all(&[path(2)]);
        assert_eq!(pl.current(), Some(&path(3)));

        // Undone last to first, each file returns to its index and is shown.
        assert!(pl.restore_all(second, true));
        assert_eq!(pl.current(), Some(&path(2)));
        assert_eq!(pl.current_index(), 1);
        assert!(pl.restore_all(first.clone(), true));
        assert_eq!(pl.current(), Some(&path(1)));
        assert_eq!(pl.current_index(), 1);
        assert_eq!(walk(&mut pl), sorted);

        assert!(!pl.restore_all(first, true), "already back");

        let batch = pl.remove_all(&[path(1), path(3)]);
        assert_eq!(pl.len(), 3);
        assert!(pl.restore_all(batch, true));
        assert_eq!(pl.current(), Some(&path(1)));
        assert_eq!(walk(&mut pl), sorted);
    }

    #[test]
    fn restoring_while_shuffled_brings_back_the_play_order() {
        let mut pl = playlist(6);
        pl.set_shuffled(true);
        let original = walk(&mut pl);

        // The second and third slides go, then come back last to first.
        pl.jump_first();
        assert!(pl.step(1));
        let first = pl.remove_all(&original[1..2]);
        let second = pl.remove_all(&original[2..3]);
        assert_eq!(pl.current(), Some(&original[3]));
        assert!(pl.restore_all(second, true));
        assert_eq!(pl.current(), Some(&original[2]));
        assert!(pl.restore_all(first, true));
        assert_eq!(pl.current(), Some(&original[1]));
        assert_eq!(walk(&mut pl), original);

        let batch = pl.remove_all(&[original[1].clone(), original[4].clone()]);
        assert_eq!(pl.len(), 4);
        assert!(pl.restore_all(batch, true));
        assert_eq!(walk(&mut pl), original);
    }

    #[test]
    fn restoring_after_shuffle_was_toggled_keeps_every_file() {
        // Removed while shuffled, restored in sorted order.
        let mut pl = playlist(6);
        pl.set_shuffled(true);
        let removed = pl.remove_all(&[path(2)]);
        pl.set_shuffled(false);
        assert!(pl.restore_all(removed, true));
        assert_eq!(pl.current(), Some(&path(2)));
        assert_eq!(pl.current_index(), 2);
        assert_eq!(pl.len(), 6);

        // Removed in sorted order, restored while shuffled.
        let removed = pl.remove_all(&[path(4)]);
        pl.set_shuffled(true);
        assert!(pl.restore_all(removed, true));
        assert_eq!(pl.current(), Some(&path(4)));
        assert_plays_once(&mut pl, 0..6);
    }
}
