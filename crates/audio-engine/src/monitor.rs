//! What the input monitor plays: a bounded ring between the capture blocks, which arrive in the
//! input device's rhythm, and the engine's blocks.
//!
//! Whoever is monitored hears themselves late by what waits here, so nothing more than needed
//! may (issue #153). What nobody needed is the *rest*: the least that engine blocks left behind
//! over [`WATCH_SECONDS`]. The ring skips it with a crossfade, down to a small reserve and to what
//! a late input needs.
//!
//! What a late input needs is not read from the ring, whose level also moves with an output that
//! hangs and with what is skipped (reviews 6581905308 and 6582082573). It is read from the
//! *balance*: the frames captured minus the frames asked for, whether there were enough or not.
//!
//! - An input that is late makes the balance fall and, in less than a second, come back. How deep
//!   that valley is, is the rest that it takes to play through it.
//! - An output that hangs makes it rise (the input went on while nothing was asked for), and so
//!   does, slowly, an input clock faster than the output's.
//! - Audio the input lost makes it fall for good, and no rest would have helped.
//!
//! The deepest valley is remembered for a minute or two, so that one bad moment does not make the
//! monitor late for good. An input that is late again after it was forgotten makes that time
//! longer, up to [`REMEMBER_MOST`].

use rawdawg_dsp::AudioBuffer;

/// Frames the ring holds (≈ 170 ms at 48 kHz).
const RING: usize = 8192;
/// How long a rest has to go unused before it is skipped.
const WATCH_SECONDS: f64 = 2.0;
/// The steps a watch is made of: long enough that each holds a few of both devices' buffers.
const STEPS: usize = 16;
/// The steps a valley is looked for in, with what is before and after it: a second.
const VALLEY_STEPS: usize = 8;
/// The rest that is always kept, and the least that is worth a skip.
const RESERVE_SECONDS: f64 = 0.002;
/// Watches after which the valleys seen before them are forgotten, at first and at most: a minute
/// and eight.
const REMEMBER: u32 = 30;
const REMEMBER_MOST: u32 = 8 * REMEMBER;
/// Frames of the crossfade over a skip.
const FADE: usize = 256;

pub(crate) struct MonitorRing {
    ring: AudioBuffer,
    read: usize,
    write: usize,
    fill: usize,
    /// Frames being skipped (0: none) and how much of the crossfade is done. Until it is, `read`
    /// stays on the audio that is left and the audio that goes on is `skip` after it.
    skip: usize,
    faded: usize,
    reserve: usize,
    /// Frames in a step, those asked for since this one began, and the least that was left behind
    /// in it.
    step: usize,
    asked: usize,
    rest: usize,
    /// The steps of this watch, and the least and the highest of their rests.
    steps: usize,
    least_rest: usize,
    highest_rest: usize,
    lateness: Lateness,
}

impl MonitorRing {
    pub(crate) fn new(sample_rate: f64) -> Self {
        Self {
            ring: AudioBuffer::new(2, RING),
            read: 0,
            write: 0,
            fill: 0,
            skip: 0,
            faded: 0,
            reserve: (sample_rate * RESERVE_SECONDS) as usize,
            step: (sample_rate * WATCH_SECONDS) as usize / STEPS,
            asked: 0,
            rest: usize::MAX,
            steps: 0,
            least_rest: usize::MAX,
            highest_rest: 0,
            lateness: Lateness::default(),
        }
    }

    pub(crate) fn clear(&mut self) {
        (self.read, self.write, self.fill) = (0, 0, 0);
        (self.skip, self.faded) = (0, 0);
        (self.asked, self.rest) = (0, usize::MAX);
        self.watch_again();
        self.lateness = Lateness::default();
    }

    fn watch_again(&mut self) {
        (self.steps, self.least_rest, self.highest_rest) = (0, usize::MAX, 0);
    }

    /// Take captured audio in. Returns how many frames of the oldest were lost to it, when the
    /// ring is full.
    pub(crate) fn push(&mut self, left: &[f32], right: &[f32]) -> usize {
        self.lateness.captured(left.len());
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
        // (the input ran dry during the crossfade: a gap ends it, and what comes next is new)
        if self.skip > 0 && (self.faded == FADE || take < left.len()) {
            self.read = (self.read + self.skip) % RING;
            self.fill -= self.skip;
            (self.skip, self.faded) = (0, 0);
        }
        self.lateness.asked_for(left.len());
        self.rest = self.rest.min(self.fill - self.skip);
        self.asked += left.len();
        if self.asked >= self.step {
            self.end_step();
        }
    }

    fn end_step(&mut self) {
        self.lateness.end_step();
        self.least_rest = self.least_rest.min(self.rest);
        self.highest_rest = self.highest_rest.max(self.rest);
        (self.asked, self.rest) = (0, usize::MAX);
        self.steps += 1;
        if self.steps < STEPS {
            return;
        }
        self.lateness.end_watch();
        // what was never used, and what would still be there if the input were as late as it is
        // now and then
        let spare = self.least_rest.min(self.highest_rest.saturating_sub(self.lateness.needs));
        if self.skip == 0 && spare > 2 * self.reserve {
            self.skip = spare - self.reserve;
        }
        self.watch_again();
    }
}

/// How late the input is now and then, whatever the ring holds.
struct Lateness {
    /// Frames captured minus frames asked for, and the least of it in this step.
    balance: i64,
    least: i64,
    /// Something was captured: before that, the input is not late but not there yet.
    fed: bool,
    /// The least of each of the last steps, oldest first.
    steps: [i64; VALLEY_STEPS],
    count: usize,
    /// The deepest valley that is remembered, and the deepest since the last time one was
    /// forgotten, `age` watches ago.
    needs: usize,
    deepest: usize,
    age: u32,
    remember: u32,
    /// A deeper valley than `needs` was forgotten.
    forgot: bool,
}

impl Default for Lateness {
    fn default() -> Self {
        Self { balance: 0, least: i64::MAX, fed: false, steps: [0; VALLEY_STEPS], count: 0, needs: 0, deepest: 0, age: 0, remember: REMEMBER, forgot: false }
    }
}

impl Lateness {
    fn captured(&mut self, frames: usize) {
        self.fed |= frames > 0;
        self.balance += frames as i64;
    }

    fn asked_for(&mut self, frames: usize) {
        self.balance -= frames as i64;
        self.least = self.least.min(self.balance);
    }

    /// The deepest valley that ends in a step with this least balance: how far the balance was
    /// below both what it had been and what it is now.
    fn valley(&self, now: i64) -> usize {
        let (mut lowest, mut deepest) = (now, 0);
        for before in self.steps[..self.count].iter().rev() {
            deepest = deepest.max(now.min(*before) - lowest);
            lowest = lowest.min(*before);
        }
        deepest as usize
    }

    fn end_step(&mut self) {
        if !self.fed {
            return;
        }
        let least = std::mem::replace(&mut self.least, i64::MAX);
        let valley = self.valley(least);
        if self.count == VALLEY_STEPS {
            self.steps.rotate_left(1);
            self.count -= 1;
        }
        self.steps[self.count] = least;
        self.count += 1;
        self.deepest = self.deepest.max(valley);
        if valley > self.needs {
            self.needs = valley;
            if std::mem::take(&mut self.forgot) {
                self.remember = (2 * self.remember).min(REMEMBER_MOST);
            }
        }
    }

    fn end_watch(&mut self) {
        self.age += 1;
        if self.age >= self.remember {
            self.forgot |= self.deepest < self.needs;
            self.needs = self.deepest;
            (self.deepest, self.age) = (0, 0);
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
        rig.steady(80);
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
        rig.steady(5);
        assert_eq!(rig.waiting(), 96);
    }

    /// What an output that hangs leaves is not taken for what a late input needs, in any order
    /// (review 6582082573: after a hang and one late block, the next hang was heard for minutes,
    /// and for longer each round).
    #[test]
    fn a_late_input_and_a_hanging_output_are_told_apart() {
        let mut rig = Rig::new();
        rig.steady(1);
        for round in 0..40 {
            rig.step(BLOCK + 3072);
            rig.steady(5);
            assert!(rig.waiting() <= BLOCK + 96, "round {round}: {} frames wait after a hang", rig.waiting());
            rig.late();
            rig.steady(5);
            assert!(rig.waiting() <= BLOCK + 96, "round {round}: {} frames wait after a late block", rig.waiting());
        }
        assert_eq!(rig.gaps, 1);
    }

    /// What a hang leaves is skipped as well when the input is late in every watch.
    #[test]
    fn a_hang_is_caught_up_with_an_input_that_is_late_all_the_time() {
        let mut rig = Rig::new();
        for i in 0..20 {
            rig.steady(1);
            rig.late();
            if i == 10 {
                rig.step(BLOCK + 3072);
            }
        }
        rig.steady(1);
        assert!(rig.waiting() <= BLOCK + 96, "{} frames wait", rig.waiting());
        assert_eq!(rig.gaps, 1);
    }

    /// However often it was wrong to forget, it is forgotten after a while.
    #[test]
    fn nothing_is_remembered_for_hours() {
        let mut rig = Rig::new();
        for round in 0..6 {
            rig.steady(17 * 60);
            assert_eq!(rig.waiting(), if round == 0 { 0 } else { 96 }, "round {round}");
            rig.late();
        }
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

    /// Audio that the input lost says nothing about how late it is.
    #[test]
    fn lost_audio_keeps_no_rest() {
        let mut rig = Rig::new();
        for _ in 0..10 {
            rig.steady(1);
            rig.step(0);
        }
        assert_eq!(rig.gaps, 10);
        rig.steady(2);
        rig.step(BLOCK + 1500);
        rig.steady(5);
        assert_eq!(rig.waiting(), 96);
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
