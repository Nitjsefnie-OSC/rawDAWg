//! What the input monitor plays: a bounded ring between the capture blocks, which arrive in the
//! input device's rhythm, and the engine's blocks.
//!
//! Whoever is monitored hears themselves late by what waits here, so nothing more than needed
//! may (issue #153). How much is needed depends on the two devices' rhythms, and the ring finds
//! it by itself: what an engine block leaves behind is there for the next ones, and the least
//! that is left over [`WATCH_SECONDS`] was never needed. An audio hiccup leaves such a rest (the
//! input went on while nothing was played), and so does an input clock a little faster than the
//! output's. The ring skips it, with a crossfade, down to a small reserve.

use rawdawg_dsp::AudioBuffer;

/// Frames the ring holds (≈ 170 ms at 48 kHz).
const RING: usize = 8192;
/// How long a rest has to go unused before it is skipped. Long on purpose: a device that is late
/// now and then needs its rest at those moments, and skipping it between them would make each of
/// them heard as a gap.
const WATCH_SECONDS: f64 = 2.0;
/// The rest that is kept, and the least that is worth a skip.
const RESERVE_SECONDS: f64 = 0.002;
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
    /// Frames being skipped (0: none) and how much of the crossfade is done. Until it is, `read`
    /// stays on the audio that is left and the audio that goes on is `skip` after it.
    skip: usize,
    faded: usize,
}

impl MonitorRing {
    pub(crate) fn new(sample_rate: f64) -> Self {
        Self {
            ring: AudioBuffer::new(2, RING),
            read: 0,
            write: 0,
            fill: 0,
            least_rest: usize::MAX,
            watched: 0,
            watch: (sample_rate * WATCH_SECONDS) as usize,
            reserve: (sample_rate * RESERVE_SECONDS) as usize,
            skip: 0,
            faded: 0,
        }
    }

    pub(crate) fn clear(&mut self) {
        (self.read, self.write, self.fill) = (0, 0, 0);
        (self.skip, self.faded) = (0, 0);
        self.watch_again();
    }

    fn watch_again(&mut self) {
        (self.least_rest, self.watched) = (usize::MAX, 0);
    }

    /// Take captured audio in. Returns how many frames of the oldest were lost to it, when the
    /// ring is full.
    pub(crate) fn push(&mut self, left: &[f32], right: &[f32]) -> usize {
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
            if self.least_rest > 2 * self.reserve {
                self.skip = self.least_rest - self.reserve;
            }
            self.watch_again();
        }
    }
}
