//! Decoded audio kept in memory, under one budget for every open stream.
//!
//! A budget per stream multiplies with the queue: eight tracks at 64 MiB each
//! held whole songs nobody was going to hear again. Here the oldest fragment
//! of any stream leaves first. The two streams read last, the one playing and
//! the one preloaded behind it, always keep their start, the fragment being
//! read and the one after it: a small budget never pushes out what is about to
//! be heard, and going back to the start does not wait for the network.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

/// About three minutes of CD audio, or half a minute at 192 kHz and 24 bits.
pub const BUDGET: usize = 32 * 1024 * 1024;
/// Streams that keep their place: the one playing and the one preloaded. A
/// third would spend a hi-res budget on a track that already ended.
const READERS: usize = 2;

struct Fragment {
    stream: u64,
    index: usize,
    pcm: Arc<Vec<u8>>,
}

#[derive(Default)]
struct State {
    next_stream: u64,
    /// Least recently used first.
    fragments: VecDeque<Fragment>,
    /// The fragment each recent stream reads, latest stream last.
    readers: VecDeque<(u64, usize)>,
}

pub struct Pcm {
    budget: usize,
    state: Mutex<State>,
}

impl Pcm {
    pub fn new(budget: usize) -> Arc<Pcm> {
        Arc::new(Pcm { budget, state: Mutex::default() })
    }

    /// An identity for one stream's fragments.
    pub fn stream(&self) -> u64 {
        let mut state = self.state.lock().unwrap();
        state.next_stream += 1;
        state.next_stream
    }

    /// Notes where a stream is being read, which protects its start, that fragment and the next.
    pub fn reading(&self, stream: u64, index: usize) {
        let mut state = self.state.lock().unwrap();
        state.readers.retain(|(known, _)| *known != stream);
        state.readers.push_back((stream, index));
        if state.readers.len() > READERS {
            state.readers.pop_front();
        }
    }

    pub fn get(&self, stream: u64, index: usize) -> Option<Arc<Vec<u8>>> {
        let mut state = self.state.lock().unwrap();
        let position = state.fragments.iter().position(|kept| (kept.stream, kept.index) == (stream, index))?;
        let fragment = state.fragments.remove(position)?;
        let pcm = fragment.pcm.clone();
        state.fragments.push_back(fragment);
        Some(pcm)
    }

    pub fn contains(&self, stream: u64, index: usize) -> bool {
        self.state.lock().unwrap().fragments.iter().any(|kept| (kept.stream, kept.index) == (stream, index))
    }

    pub fn keep(&self, stream: u64, index: usize, pcm: Arc<Vec<u8>>) {
        let mut state = self.state.lock().unwrap();
        let State { fragments, readers, .. } = &mut *state;
        fragments.retain(|kept| (kept.stream, kept.index) != (stream, index));
        fragments.push_back(Fragment { stream, index, pcm });
        let mut held: usize = fragments.iter().map(|kept| kept.pcm.capacity()).sum();
        fragments.retain(|kept| {
            let protected = readers.iter()
                .any(|(reader, at)| *reader == kept.stream && (kept.index == 0 || kept.index == *at || kept.index == at + 1));
            if held <= self.budget || protected {
                return true;
            }
            held -= kept.pcm.capacity();
            false
        });
    }

    /// Lets go of a stream that is closed.
    pub fn forget(&self, stream: u64) {
        let mut state = self.state.lock().unwrap();
        state.fragments.retain(|kept| kept.stream != stream);
        state.readers.retain(|(known, _)| *known != stream);
    }

    #[cfg(test)]
    pub fn held(&self) -> usize {
        self.state.lock().unwrap().fragments.iter().map(|kept| kept.pcm.capacity()).sum()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fragment(bytes: usize) -> Arc<Vec<u8>> {
        Arc::new(vec![1; bytes])
    }

    /// Reads a stream forward as the player does: a fragment, then the next one ahead.
    fn play(pcm: &Pcm, stream: u64, fragments: std::ops::Range<usize>, bytes: usize) {
        for index in fragments {
            pcm.reading(stream, index);
            for wanted in [index, index + 1] {
                if pcm.get(stream, wanted).is_none() {
                    pcm.keep(stream, wanted, fragment(bytes));
                }
            }
        }
    }

    #[test]
    fn a_long_queue_stays_within_one_budget() {
        let pcm = Pcm::new(1000);
        for _ in 0..12 {
            let stream = pcm.stream();
            play(&pcm, stream, 0..40, 100);
            assert!(pcm.held() <= 1000, "{} held", pcm.held());
        }
        assert_eq!(pcm.held(), 1000, "and the budget is used");
    }

    #[test]
    fn a_preloaded_track_keeps_its_start_while_the_current_one_plays_out() {
        let pcm = Pcm::new(1000);
        let (current, next) = (pcm.stream(), pcm.stream());
        play(&pcm, current, 0..4, 100);
        play(&pcm, next, 0..1, 100);
        play(&pcm, current, 4..60, 100);
        assert!(pcm.contains(next, 0) && pcm.contains(next, 1));
    }

    #[test]
    fn the_track_playing_keeps_its_start_when_another_is_preloaded() {
        let pcm = Pcm::new(1000);
        let (before, current, next) = (pcm.stream(), pcm.stream(), pcm.stream());
        play(&pcm, before, 0..40, 100);
        play(&pcm, current, 0..40, 100);
        play(&pcm, next, 0..1, 100);
        assert!(pcm.contains(current, 0) && !pcm.contains(current, 1));
        assert!(!pcm.contains(before, 0), "a finished track keeps nothing");
        assert_eq!(pcm.held(), 1000);
    }

    #[test]
    fn fragments_larger_than_the_budget_do_not_push_out_the_one_being_read() {
        let pcm = Pcm::new(1000);
        let stream = pcm.stream();
        play(&pcm, stream, 0..5, 4000);
        assert!(pcm.contains(stream, 4) && pcm.contains(stream, 5));
        assert_eq!(pcm.held(), 12000, "only the place being read and the start go over");
    }

    #[test]
    fn a_fragment_used_again_outlives_an_older_one() {
        let pcm = Pcm::new(300);
        let stream = pcm.stream();
        for index in 0..3 {
            pcm.keep(stream, index, fragment(100));
        }
        assert!(pcm.get(stream, 0).is_some());
        pcm.keep(stream, 3, fragment(100));
        assert!(pcm.contains(stream, 0) && !pcm.contains(stream, 1));
    }

    #[test]
    fn a_closed_stream_leaves_nothing() {
        let pcm = Pcm::new(1000);
        let (closed, open) = (pcm.stream(), pcm.stream());
        play(&pcm, closed, 0..2, 100);
        play(&pcm, open, 0..1, 100);
        pcm.forget(closed);
        assert_eq!(pcm.held(), 200);
        assert!(pcm.contains(open, 0));
    }
}
