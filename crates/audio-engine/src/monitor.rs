//! What the input monitor plays: a bounded ring between the capture blocks, which arrive in the
//! input device's rhythm, and the engine's blocks.
//!
//! Whoever is monitored hears themselves late by what waits here, so nothing more than needed
//! may (issue #153). How much is needed depends on the two devices, and the ring finds it by
//! itself from its *rest*: the least that engine blocks left behind over [`WATCH_SECONDS`].
//!
//! - **An output that hangs** leaves a rest although the ring never ran dry: the input went on
//!   while nothing was played. An input clock a little faster than the output's does it slowly.
//!   Nobody needs that rest, and the ring skips it with a crossfade.
//! - **An input that is late** runs the ring dry first, which is heard as a gap. The late audio
//!   then is a rest for the next time. Skipping it would make every late delivery a gap, so the
//!   ring remembers how much was missing and keeps that (review 6581905308).
//!
//! What was missing once is not kept for good: after [`REMEMBER_WATCHES`] watches the ring keeps
//! what was used of the rest in that time. When the ring runs dry after it skipped something, it
//! remembers for twice as long, so an input that is late very rarely is not heard each time
//! either.

use rawdawg_dsp::AudioBuffer;

/// Frames the ring holds (≈ 170 ms at 48 kHz).
const RING: usize = 8192;
/// How long a rest has to go unused before it is skipped.
const WATCH_SECONDS: f64 = 2.0;
/// The rest that is always kept, and the least that is worth a skip.
const RESERVE_SECONDS: f64 = 0.002;
/// How long what the input needed is remembered, at first: a minute.
const REMEMBER_WATCHES: u32 = 30;
/// Frames of the crossfade over a skip.
const FADE: usize = 256;

pub(crate) struct MonitorRing {
    ring: AudioBuffer,
    read: usize,
    write: usize,
    fill: usize,
    /// The least that engine blocks left in the ring, and the frames they played, since the
    /// watch began.
    least_rest: usize,
    watched: usize,
    watch: usize,
    reserve: usize,
    /// The rest that is not skipped: what a late input needed, at least `reserve`.
    keep: usize,
    /// The highest rest of a watch since `keep` was set, and the most that one fell below it:
    /// what the input used of its rest.
    highest: usize,
    used: usize,
    /// Watches since `keep` was set, and how many until it is set to `used`.
    quiet: u32,
    remember: u32,
    /// The rest there was at the last skip, until the ring runs dry (0: nothing skipped).
    before_skip: usize,
    /// What was left behind by the last block that came after captured audio: what there was
    /// before the input was late.
    level: usize,
    delivered: bool,
    /// Frames missing since the ring ran dry (0: it did not), once anything was captured.
    missing: usize,
    fed: bool,
    /// Frames being skipped (0: none) and how much of the crossfade is done. Until it is, `read`
    /// stays on the audio that is left and the audio that goes on is `skip` after it.
    skip: usize,
    faded: usize,
}

impl MonitorRing {
    pub(crate) fn new(sample_rate: f64) -> Self {
        let reserve = (sample_rate * RESERVE_SECONDS) as usize;
        Self {
            ring: AudioBuffer::new(2, RING),
            read: 0,
            write: 0,
            fill: 0,
            least_rest: usize::MAX,
            watched: 0,
            watch: (sample_rate * WATCH_SECONDS) as usize,
            reserve,
            keep: reserve,
            highest: 0,
            used: 0,
            quiet: 0,
            remember: REMEMBER_WATCHES,
            before_skip: 0,
            level: 0,
            delivered: false,
            missing: 0,
            fed: false,
            skip: 0,
            faded: 0,
        }
    }

    pub(crate) fn clear(&mut self) {
        (self.read, self.write, self.fill) = (0, 0, 0);
        (self.skip, self.faded) = (0, 0);
        (self.keep, self.highest, self.used) = (self.reserve, 0, 0);
        (self.quiet, self.remember, self.before_skip) = (0, REMEMBER_WATCHES, 0);
        (self.level, self.delivered, self.missing, self.fed) = (0, false, 0, false);
        self.watch_again();
    }

    fn watch_again(&mut self) {
        (self.least_rest, self.watched) = (usize::MAX, 0);
    }

    /// The ring had `missing` frames too few for a block: with that much more it would have had
    /// enough, and with what was skipped last, maybe.
    fn ran_dry(&mut self, missing: usize) {
        self.missing = self.missing.saturating_add(missing);
        self.keep = self.keep.max(self.level.saturating_add(self.missing)).max(self.before_skip).min(RING);
        (self.highest, self.used, self.quiet) = (0, 0, 0);
        if self.before_skip > 0 {
            self.before_skip = 0;
            self.remember = self.remember.saturating_mul(2);
        }
    }

    /// A watch is over: skip what it found nobody needs.
    fn end_watch(&mut self) {
        let rest = self.least_rest;
        self.highest = self.highest.max(rest);
        self.used = self.used.max(self.highest - rest);
        self.quiet += 1;
        if self.quiet >= self.remember {
            self.keep = self.used.max(self.reserve);
            (self.highest, self.used, self.quiet) = (rest, 0, 0);
        }
        if rest > self.keep + self.reserve {
            self.skip = rest - self.keep;
            self.before_skip = rest;
            self.highest = self.keep;
        }
        self.watch_again();
    }

    /// Take captured audio in. Returns how many frames of the oldest were lost to it, when the
    /// ring is full.
    pub(crate) fn push(&mut self, left: &[f32], right: &[f32]) -> usize {
        self.fed |= !left.is_empty();
        self.delivered |= !left.is_empty();
        let mut lost = 0;
        let (l, r) = self.ring.stereo_mut(RING);
        for (a, b) in left.iter().zip(right) {
            if self.fill == RING {
                self.read = (self.read + 1) % RING;
                self.fill -= 1;
                lost += 1;
            }
            l[self.write] = *a;
            r[self.write] = *b;
            self.write = (self.write + 1) % RING;
            self.fill += 1;
        }
        lost
    }

    /// Add the next frames to an engine block, as many as there are.
    pub(crate) fn play(&mut self, left: &mut [f32], right: &mut [f32]) {
        // (what is being skipped is not there to play: `skip` is never more than the ring holds)
        let take = left.len().min(self.fill - self.skip);
        let (l, r) = self.ring.stereo_mut(RING);
        for (i, (out_l, out_r)) in left.iter_mut().zip(right.iter_mut()).take(take).enumerate() {
            let next = (self.read + self.skip + i) % RING;
            let (mut a, mut b) = (l[next], r[next]);
            if self.skip > 0 && self.faded < FADE {
                let before = (self.read + i) % RING;
                let t = (self.faded + 1) as f32 / FADE as f32;
                a = l[before] + (a - l[before]) * t;
                b = r[before] + (b - r[before]) * t;
                self.faded += 1;
            }
            *out_l += a;
            *out_r += b;
        }
        self.read = (self.read + take) % RING;
        self.fill -= take;
        let delivered = std::mem::take(&mut self.delivered);
        if take == left.len() {
            self.missing = 0;
            if delivered {
                self.level = self.fill - self.skip;
            }
        } else if self.fed {
            self.ran_dry(left.len() - take);
        }
        if self.skip > 0 {
            // (the input ran dry during the crossfade: a gap ends it, and what comes next is new)
            if self.faded == FADE || take < left.len() {
                self.read = (self.read + self.skip) % RING;
                self.fill -= self.skip;
                (self.skip, self.faded) = (0, 0);
            }
            return;
        }
        self.least_rest = self.least_rest.min(self.fill);
        self.watched += left.len();
        if self.watched >= self.watch {
            self.end_watch();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RATE: usize = 48_000;
    const BLOCK: usize = 256;

    /// A ring and the audio it is fed, in blocks.
    struct Rig {
        ring: MonitorRing,
        gaps: usize,
    }

    impl Rig {
        fn new() -> Self {
            Self { ring: MonitorRing::new(RATE as f64), gaps: 0 }
        }
        /// Capture `frames` and play a block.
        fn step(&mut self, frames: usize) {
            let audio = [0.25f32; RING];
            self.ring.push(&audio[..frames], &audio[..frames]);
            let mut out = [0.0f32; 2 * BLOCK];
            let (l, r) = out.split_at_mut(BLOCK);
            self.ring.play(l, r);
            self.gaps += usize::from(l[BLOCK - 1] == 0.0);
        }
        fn steady(&mut self, seconds: usize) {
            for _ in 0..seconds * RATE / BLOCK {
                self.step(BLOCK);
            }
        }
        /// One block late, and on time again.
        fn late(&mut self) {
            self.step(0);
            self.step(2 * BLOCK);
        }
        fn waiting(&self) -> usize {
            self.ring.fill - self.ring.skip
        }
    }

    /// An input that is late less often than the ring remembers is a gap a few times, not each
    /// time: it remembers for longer after each of them.
    #[test]
    fn a_gap_after_a_skip_is_remembered_for_longer() {
        let mut rig = Rig::new();
        rig.steady(1);
        for _ in 0..40 {
            rig.late();
            rig.steady(150);
        }
        // (a minute, two, four: the third time is the last)
        assert_eq!(rig.gaps, 3);
    }

    /// What a late input needed once does not make the monitor late for good.
    #[test]
    fn a_rest_that_is_not_used_again_is_skipped_in_the_end() {
        let mut rig = Rig::new();
        rig.steady(10);
        rig.late();
        rig.steady(50);
        assert_eq!((rig.gaps, rig.waiting()), (1, BLOCK), "kept for now");
        rig.steady(20);
        assert_eq!((rig.gaps, rig.waiting()), (1, 96));
        // nor does an input that stopped for a second, whose audio is lost, hold on to what an
        // output that hangs leaves
        let mut rig = Rig::new();
        rig.steady(10);
        for _ in 0..RATE / BLOCK {
            rig.step(0);
        }
        rig.steady(10);
        rig.step(BLOCK + 3072);
        rig.steady(70);
        assert_eq!(rig.waiting(), 96);
    }

    /// An input that is late now and then does not keep the ring from catching up with what an
    /// output that hangs leaves on top.
    #[test]
    fn a_late_input_and_a_hanging_output_are_told_apart() {
        let mut rig = Rig::new();
        rig.steady(1);
        for i in 0..40 {
            rig.late();
            rig.steady(5);
            if i % 10 == 4 {
                rig.step(BLOCK + 3072);
                rig.steady(5);
                assert_eq!(rig.waiting(), BLOCK, "what the late input needs, no more");
            }
        }
        assert_eq!(rig.gaps, 1);
    }

    /// An input that slows down uses up its rest before the ring runs dry, which then misses less
    /// than the input was late. A skip down to that is made once, not each time.
    #[test]
    fn a_skip_that_made_a_gap_is_not_made_again() {
        let mut rig = Rig::new();
        rig.steady(1);
        for i in 0..40 {
            // half of each block, for a while, and the other half at once
            let blocks = if i == 0 { 16 } else { 32 };
            for _ in 0..blocks {
                rig.step(BLOCK / 2);
            }
            rig.step(BLOCK + blocks * BLOCK / 2);
            rig.steady(5);
        }
        let gaps = rig.gaps;
        assert!(gaps > 0);
        for _ in 0..40 {
            for _ in 0..32 {
                rig.step(BLOCK / 2);
            }
            rig.step(17 * BLOCK);
            rig.steady(5);
        }
        assert_eq!(rig.gaps, gaps, "the gaps stop");
    }

    /// Short losses say how long one of them was, not all of them together.
    #[test]
    fn several_gaps_are_not_added_up() {
        let mut rig = Rig::new();
        for _ in 0..10 {
            rig.steady(1);
            rig.step(0);
        }
        assert_eq!(rig.gaps, 10);
        rig.step(BLOCK + 1500);
        rig.steady(5);
        assert_eq!(rig.waiting(), BLOCK);
    }

    /// Before the input delivers anything there is no gap to learn from.
    #[test]
    fn waiting_for_the_first_audio_keeps_no_rest() {
        let mut rig = Rig::new();
        for _ in 0..100 {
            rig.step(0);
        }
        rig.step(BLOCK + 3072);
        rig.steady(5);
        assert_eq!(rig.waiting(), 96);
        // and after monitoring was switched off, nothing is remembered
        rig.late();
        rig.ring.clear();
        rig.step(BLOCK + 3072);
        rig.steady(5);
        assert_eq!(rig.waiting(), 96);
    }
}
