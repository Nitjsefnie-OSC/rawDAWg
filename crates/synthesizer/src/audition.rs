//! Offline audition rendering and candidate validation (non-RT).

use crate::arp::ArpSettings;
use crate::patch::Patch;
use crate::synth::Synth;
use rawdawg_dsp::analysis::features;
use rawdawg_dsp::processor::{PrepareSpec, ProcessContext, Processor, TransportView};
use rawdawg_dsp::{AudioBlock, BusLayout};
use rawdawg_types::events::{EventSource, TimedEvent};

/// Audition settings used for previews and candidate validation.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AuditionSpec {
    pub sample_rate: f64,
    pub pitch: u8,
    pub velocity: f32,
    pub hold_seconds: f32,
    pub tail_seconds: f32,
}

impl Default for AuditionSpec {
    fn default() -> Self {
        Self { sample_rate: 48_000.0, pitch: 60, velocity: 0.9, hold_seconds: 0.4, tail_seconds: 0.25 }
    }
}

/// A rendered audition: both channels, because a sound panned to one side is silent on the other.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Audition {
    pub left: Vec<f32>,
    pub right: Vec<f32>,
}

impl Audition {
    pub fn is_empty(&self) -> bool {
        self.left.is_empty() && self.right.is_empty()
    }

    pub fn is_finite(&self) -> bool {
        self.left.iter().chain(&self.right).all(|s| s.is_finite())
    }

    /// The channel with more energy (the left one when they are equal), to show the sound or
    /// analyse its spectrum. Never the sum of both: opposite phases would cancel in it.
    pub fn louder(&self) -> &[f32] {
        if rawdawg_dsp::math::rms(&self.right) > rawdawg_dsp::math::rms(&self.left) { &self.right } else { &self.left }
    }
}

/// Render an audition of `patch` with one held note, sounding through: the arpeggiator is
/// left out, so sounds are compared (and checked for silence) as sounds. Non-RT, allocates.
pub fn render_patch(patch: &Patch, spec: &AuditionSpec) -> Result<Audition, String> {
    let mut synth = Synth::new(Patch { arp: ArpSettings { on: false, ..patch.arp }, ..patch.clone() });
    let block = 256usize;
    synth.prepare(&PrepareSpec::new(spec.sample_rate, block, BusLayout::Stereo)).map_err(|e| e.to_string())?;
    let hold = (spec.hold_seconds.max(0.01) * spec.sample_rate as f32) as usize;
    let total = hold + (spec.tail_seconds.max(0.0) * spec.sample_rate as f32) as usize;
    let mut out = Audition { left: Vec::with_capacity(total), right: Vec::with_capacity(total) };
    let mut l = vec![0.0f32; block];
    let mut r = vec![0.0f32; block];
    let transport = TransportView::stopped(spec.sample_rate);
    let mut pos = 0usize;
    while pos < total {
        let n = block.min(total - pos);
        let mut events: Vec<TimedEvent> = Vec::new();
        if pos == 0 {
            events.push(TimedEvent::note_on(0, EventSource::Preview, 0, 1, spec.pitch, spec.velocity));
        }
        if hold >= pos && hold < pos + n {
            events.push(TimedEvent::note_off((hold - pos) as u32, EventSource::Preview, 0, 1, spec.pitch));
        }
        let mut outs: [&mut [f32]; 2] = [&mut l[..n], &mut r[..n]];
        let mut ctx = ProcessContext { audio: AudioBlock::output_only(n, &mut outs), events: &events, transport: &transport };
        synth.process(&mut ctx);
        out.left.extend_from_slice(&l[..n]);
        out.right.extend_from_slice(&r[..n]);
        pos += n;
    }
    Ok(out)
}

/// RMS of the mean power of two channels: that of either one when they are equal.
fn stereo_rms(l: &[f32], r: &[f32]) -> f32 {
    let (l, r) = (rawdawg_dsp::math::rms(l), rawdawg_dsp::math::rms(r));
    ((l * l + r * r) * 0.5).sqrt()
}

/// Perceptual summary used to compare candidates.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SoundFeatures {
    /// From the mean power of both channels, which equal-power panning leaves alone: a sound
    /// measures as loud on one side as in the centre.
    pub rms: f32,
    /// The higher of the two channels' peaks.
    pub peak: f32,
    pub centroid_hz: f64,
    pub flatness: f64,
    /// Fraction of the hold window still above -40 dB (sustain vs. percussive).
    pub sustain: f32,
}

impl SoundFeatures {
    pub fn of(audition: &Audition, sample_rate: f64) -> Self {
        let (left, right) = (&audition.left, &audition.right);
        let (_, centroid, flatness) = features(audition.louder(), sample_rate);
        let rms = stereo_rms(left, right);
        let peak = rawdawg_dsp::math::peak(left).max(rawdawg_dsp::math::peak(right));
        let win = ((sample_rate * 0.02) as usize).max(1);
        let mut loud = 0usize;
        let mut total = 0usize;
        for (l, r) in left.chunks(win).zip(right.chunks(win)) {
            total += 1;
            if stereo_rms(l, r) > 0.01 {
                loud += 1;
            }
        }
        Self { rms, peak, centroid_hz: centroid, flatness, sustain: if total == 0 { 0.0 } else { loud as f32 / total as f32 } }
    }

    /// Perceptual distance (unitless): dB level, octave centroid, flatness, sustain.
    pub fn distance(&self, other: &Self) -> f32 {
        let db = (rawdawg_dsp::math::lin_to_db(self.rms) - rawdawg_dsp::math::lin_to_db(other.rms)).abs() / 6.0;
        let oct = ((self.centroid_hz.max(20.0) / other.centroid_hz.max(20.0)).log2().abs()) as f32;
        let flat = (self.flatness - other.flatness).abs() as f32 * 4.0;
        let sus = (self.sustain - other.sustain).abs() * 2.0;
        db + oct + flat + sus
    }

    /// Short descriptive tags for evolution cards.
    pub fn tags(&self) -> Vec<&'static str> {
        let mut t = Vec::new();
        t.push(if self.centroid_hz < 600.0 {
            "dark"
        } else if self.centroid_hz < 2500.0 {
            "warm"
        } else {
            "bright"
        });
        if self.flatness > 0.3 {
            t.push("noisy");
        }
        t.push(if self.sustain > 0.8 { "sustained" } else { "plucky" });
        if self.peak > 0.9 {
            t.push("loud");
        } else if self.rms < 0.02 {
            t.push("quiet");
        }
        t
    }
}

/// Why a candidate was rejected.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Rejection {
    Invalid(String),
    NonFinite,
    Silent,
    TooLoud,
}

/// Validate a candidate by structure and by a short offline audition.
/// Returns the audition features on success.
pub fn validate_candidate(patch: &Patch, spec: &AuditionSpec) -> Result<SoundFeatures, Rejection> {
    patch.validate().map_err(Rejection::Invalid)?;
    judge(&render_patch(patch, spec).map_err(Rejection::Invalid)?, spec.sample_rate)
}

fn judge(audition: &Audition, sample_rate: f64) -> Result<SoundFeatures, Rejection> {
    if !audition.is_finite() {
        return Err(Rejection::NonFinite);
    }
    let f = SoundFeatures::of(audition, sample_rate);
    if f.rms < 0.003 {
        return Err(Rejection::Silent);
    }
    if f.peak > 2.0 {
        return Err(Rejection::TooLoud);
    }
    Ok(f)
}

/// Cheap, stable hash of a patch's state for preview caches.
pub fn patch_hash(patch: &Patch) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    patch.to_json().hash(&mut h);
    h.finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn panned(pan: f32) -> Patch {
        let mut p = Patch::default();
        for l in &mut p.layers {
            l.pan = pan;
        }
        p
    }

    #[test]
    fn a_sound_measures_the_same_wherever_it_is_panned() {
        let spec = AuditionSpec::default();
        let centre = validate_candidate(&panned(0.0), &spec).unwrap();
        for pan in [-1.0, -0.9, 0.5, 0.9, 1.0] {
            let f = validate_candidate(&panned(pan), &spec).unwrap_or_else(|e| panic!("pan {pan}: {e:?}"));
            let db = 20.0 * (f.rms / centre.rms).log10();
            assert!(db.abs() < 0.1, "pan {pan}: {db:.2} dB from the centre");
            assert!((f.centroid_hz / centre.centroid_hz - 1.0).abs() < 0.01, "pan {pan}: centroid {} against {}", f.centroid_hz, centre.centroid_hz);
            assert_eq!(f.sustain, centre.sustain, "pan {pan}");
        }
        // what a card draws is the side that sounds
        for pan in [-1.0, 1.0] {
            let a = render_patch(&panned(pan), &spec).unwrap();
            assert!(rawdawg_dsp::math::rms(a.louder()) > 0.01, "pan {pan}");
        }
    }

    #[test]
    fn a_silent_sound_is_still_refused_and_either_channel_can_refuse_one() {
        let mut silent = panned(1.0);
        for l in &mut silent.layers {
            l.enabled = false;
        }
        assert_eq!(validate_candidate(&silent, &AuditionSpec::default()), Err(Rejection::Silent));
        let tone = |gain: f32| (0..9_600).map(|i| gain * (i as f32 * 0.05).sin()).collect::<Vec<f32>>();
        let mut broken = tone(0.1);
        broken[500] = f32::NAN;
        for (bad, why) in [(tone(2.5), Rejection::TooLoud), (broken, Rejection::NonFinite)] {
            assert_eq!(judge(&Audition { left: bad.clone(), right: tone(0.1) }, 48_000.0), Err(why.clone()), "left");
            assert_eq!(judge(&Audition { left: tone(0.1), right: bad }, 48_000.0), Err(why), "right");
        }
        // opposite phases do not cancel
        let (left, right) = (tone(0.1), tone(-0.1));
        assert!(judge(&Audition { left, right }, 48_000.0).is_ok());
    }
}
