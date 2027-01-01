//! Parameter smoothing: one-pole exponential smoother with snap-to-target.

/// One-pole smoother toward a target value. `set_time` is non-RT or RT (cheap).
#[derive(Clone, Copy, Debug)]
pub struct Smoother {
    current: f64,
    target: f64,
    coeff: f64,
}

impl Smoother {
    /// Create at `value` with the given smoothing time (seconds) at `sample_rate`.
    pub fn new(value: f32, time_s: f32, sample_rate: f32) -> Self {
        Self { current: f64::from(value), target: f64::from(value), coeff: f64::from(crate::math::one_pole_coeff(time_s, sample_rate)) }
    }
    pub fn set_time(&mut self, time_s: f32, sample_rate: f32) {
        self.coeff = f64::from(crate::math::one_pole_coeff(time_s, sample_rate));
    }
    pub fn set_target(&mut self, target: f32) {
        if target.is_finite() {
            self.target = f64::from(target);
        }
    }
    /// Jump immediately (reset / stepped parameters).
    pub fn snap(&mut self, value: f32) {
        self.current = f64::from(value);
        self.target = self.current;
    }
    /// Take over from `prev`, the smoother this one replaces (a recompiled plan, a rebuilt
    /// processor): continue from where `prev` is, toward this smoother's own target and at
    /// its own time, so a replaced value glides to the new one instead of jumping or staying.
    pub fn continue_from(&mut self, prev: &Smoother) {
        self.current = prev.current;
    }
    pub fn target(&self) -> f32 {
        self.target as f32
    }
    pub fn current(&self) -> f32 {
        self.current as f32
    }
    pub fn is_settled(&self) -> bool {
        self.current == self.target
    }
    #[inline]
    pub fn next(&mut self) -> f32 {
        let diff = self.target - self.current;
        if diff.abs() <= 1e-9 * self.target.abs().max(1.0) {
            self.current = self.target;
        } else {
            self.current += diff * self.coeff;
        }
        self.current as f32
    }
    /// Advance by `n` samples without producing intermediate values.
    pub fn skip(&mut self, n: usize) {
        if n == 0 {
            return;
        }
        let remain = (1.0 - self.coeff).powi(n.min(i32::MAX as usize) as i32);
        self.current = self.target - (self.target - self.current) * remain;
        if (self.current - self.target).abs() <= 1e-9 * self.target.abs().max(1.0) {
            self.current = self.target;
        }
    }
}

/// Linear ramp over a fixed number of samples (used for crossfades / bypass).
#[derive(Clone, Copy, Debug)]
pub struct LinearRamp {
    current: f32,
    target: f32,
    step: f32,
    remaining: u32,
}

impl LinearRamp {
    pub fn new(value: f32) -> Self {
        Self { current: value, target: value, step: 0.0, remaining: 0 }
    }
    pub fn ramp_to(&mut self, target: f32, samples: u32) {
        self.target = target;
        if samples == 0 {
            self.current = target;
            self.remaining = 0;
            self.step = 0.0;
        } else {
            self.remaining = samples;
            self.step = (target - self.current) / samples as f32;
        }
    }
    pub fn is_done(&self) -> bool {
        self.remaining == 0
    }
    pub fn current(&self) -> f32 {
        self.current
    }
    #[inline]
    pub fn next(&mut self) -> f32 {
        if self.remaining > 0 {
            self.remaining -= 1;
            self.current += self.step;
            if self.remaining == 0 {
                self.current = self.target;
            }
        }
        self.current
    }
}

/// How long switching an effect on or off takes to fade.
const BYPASS_FADE_SECONDS: f32 = 0.01;

/// An effect's on/off switch, heard as a short fade between the effect and the signal it
/// processes, so that neither way clicks. Once the fade out has ended the effect is out of use
/// ([`BypassSwitch::is_resting`]) and need not run; what it still held then is old sound, so it
/// starts again from silence ([`BypassSwitch::turn`] says when).
#[derive(Clone, Copy, Debug)]
pub struct BypassSwitch {
    /// 1: only the effect is heard, 0: only the signal it processes.
    heard: LinearRamp,
    /// What an effect that started again is fed: its input fades in, or a delay would repeat the
    /// click of an input that starts at once.
    fed: LinearRamp,
    /// Frames until the effect gives all of that input (its latency and the fade): the dry
    /// signal stays until then, where the effect would leave a gap.
    wait: u32,
    fade: u32,
}

impl BypassSwitch {
    /// A switch that is already where it stands, without a fade.
    pub fn new(on: bool, sample_rate: f32) -> Self {
        Self { heard: LinearRamp::new(if on { 1.0 } else { 0.0 }), fed: LinearRamp::new(1.0), wait: 0, fade: (BYPASS_FADE_SECONDS * sample_rate) as u32 }
    }
    /// Switch the effect, of this latency, on or off; nothing when it already is. `true` when it
    /// was resting and is on again: it must then start from silence. Switched on again before it
    /// rests, it goes on as it is.
    #[must_use]
    pub fn turn(&mut self, on: bool, latency: u32) -> bool {
        let target = if on { 1.0 } else { 0.0 };
        if self.heard.target == target {
            return false;
        }
        let starts = self.is_resting();
        if starts {
            self.fed = LinearRamp::new(0.0);
            self.fed.ramp_to(1.0, self.fade);
            self.wait = latency.saturating_add(self.fade);
        }
        // (one that waits for its first sound has nothing to fade out)
        self.heard.ramp_to(target, if self.heard.current == target { 0 } else { self.fade });
        starts
    }
    /// Off, and the fade has ended: the effect is not heard.
    pub fn is_resting(&self) -> bool {
        self.heard.target == 0.0 && self.heard.is_done()
    }
    /// Frames until an effect that is switched off rests; the whole fade when it has not been
    /// turned off yet.
    pub fn frames_to_rest(&self) -> u32 {
        if self.heard.target == 0.0 { self.heard.remaining } else { self.fade }
    }
    /// On, and the fade has ended: only the effect is heard.
    pub fn is_on(&self) -> bool {
        self.heard.target == 1.0 && self.heard.is_done()
    }
    /// The effect has started again and its input still fades in ([`BypassSwitch::feed`]).
    pub fn is_starting(&self) -> bool {
        !self.fed.is_done()
    }
    /// Fade in the next frames of an input of the effect, both sides alike.
    pub fn feed(&mut self, left: &mut [f32], right: &mut [f32]) {
        for (l, r) in left.iter_mut().zip(right) {
            let g = self.fed.next();
            *l *= g;
            *r *= g;
        }
    }
    /// How much of the effect the next frame has (0: none, the signal it processes instead).
    #[inline]
    pub fn next(&mut self) -> f32 {
        if self.wait > 0 {
            self.wait -= 1;
            return self.heard.current;
        }
        self.heard.next()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_bypass_switch_fades_both_ways_and_says_when_the_effect_starts_again() {
        let mut s = BypassSwitch::new(true, 48_000.0);
        assert!(s.is_on() && !s.is_resting());
        assert!(!s.turn(true, 100), "it is on already");
        assert!(s.is_on());
        // off: down in 10 ms, without a step
        assert_eq!(s.frames_to_rest(), 480);
        assert!(!s.turn(false, 100));
        let mut last = 1.0;
        for i in 0..480 {
            assert!(!s.is_resting() && s.frames_to_rest() == 480 - i, "frame {i} still fades");
            let x = s.next();
            assert!(x < last && last - x < 0.003, "{last} to {x}");
            last = x;
        }
        assert!(s.is_resting() && s.frames_to_rest() == 0 && last == 0.0);
        // on again after the rest: from silence, once its first sound has come
        assert!(s.turn(true, 100), "what it held is old");
        assert!(!s.turn(true, 100), "once");
        assert!(s.is_starting());
        let (mut l, mut r) = ([1.0; 481], [-1.0; 481]);
        s.feed(&mut l, &mut r);
        assert!(l[0] > 0.0 && l.windows(2).all(|w| w[1] >= w[0] && w[1] - w[0] < 0.003) && l[479..] == [1.0; 2], "its input fades in: {l:?}");
        assert!(l.iter().zip(&r).all(|(l, r)| *l == -r) && !s.is_starting());
        for _ in 0..100 + 480 {
            assert_eq!(s.next(), 0.0, "the effect does not give all of its input yet");
        }
        assert!(s.next() > 0.0);
        // off and on before it rests: it goes on from where it is
        for _ in 0..200 {
            s.next();
        }
        let before = s.next();
        assert!(!s.turn(false, 100));
        let down = s.next();
        assert!(down < before && before - down < 0.003);
        assert!(!s.turn(true, 100), "it never rested");
        assert!(s.next() > down);
        // off while it waits for its first sound: nothing to fade out
        for _ in 0..480 {
            s.next();
        }
        assert!(s.is_on());
        assert!(!s.turn(false, 0));
        (0..480).for_each(|_| _ = s.next());
        assert!(s.turn(true, 100));
        s.next();
        assert!(!s.turn(false, 100));
        assert!(s.is_resting());
        assert!(BypassSwitch::new(false, 48_000.0).is_resting(), "a bypassed effect starts at rest");
    }

    #[test]
    fn smoother_converges_within_expected_time() {
        let sr = 48_000.0;
        let mut s = Smoother::new(0.0, 0.010, sr);
        s.set_target(1.0);
        // after one time constant (10 ms) ≈ 63.2%
        for _ in 0..480 {
            s.next();
        }
        assert!((s.current() - 0.632).abs() < 0.01, "{}", s.current());
        for _ in 0..48_000 {
            s.next();
        }
        assert!(s.is_settled());
        assert_eq!(s.current(), 1.0);
    }

    #[test]
    fn skip_matches_stepping() {
        let sr = 48_000.0;
        let mut a = Smoother::new(0.0, 0.005, sr);
        let mut b = a;
        a.set_target(1.0);
        b.set_target(1.0);
        for _ in 0..1000 {
            a.next();
        }
        b.skip(1000);
        assert!((a.current() - b.current()).abs() < 1e-4);
    }

    #[test]
    fn continue_from_keeps_the_new_target_and_glides_from_the_old_position() {
        let sr = 48_000.0;
        let mut old = Smoother::new(1.0, 0.010, sr);
        old.set_target(0.0);
        old.skip(100); // mid-glide, between two f32 values
        let mut new = Smoother::new(0.25, 0.010, sr);
        new.continue_from(&old);
        assert_eq!(new.current(), old.current(), "starts where the old one was");
        assert_eq!(new.target(), 0.25, "heads for its own value");
        let first = new.next();
        assert!((first - old.current()).abs() < 0.01, "no jump: {first}");
        new.skip(48_000);
        assert_eq!(new.current(), 0.25);
        // nothing of the old target survives a second hand-over
        let mut third = Smoother::new(0.25, 0.010, sr);
        third.continue_from(&new);
        assert!(third.is_settled());
    }

    #[test]
    fn nan_target_ignored() {
        let mut s = Smoother::new(0.5, 0.01, 48_000.0);
        s.set_target(f32::NAN);
        assert_eq!(s.target(), 0.5);
    }

    #[test]
    fn linear_ramp_hits_target_exactly() {
        let mut r = LinearRamp::new(0.0);
        r.ramp_to(1.0, 10);
        let mut last = 0.0;
        for _ in 0..10 {
            last = r.next();
        }
        assert_eq!(last, 1.0);
        assert!(r.is_done());
        assert_eq!(r.next(), 1.0);
    }
}
