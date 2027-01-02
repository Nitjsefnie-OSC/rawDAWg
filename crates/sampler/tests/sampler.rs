//! T-SAMPLER: one-shot/loop bounds and interpolation, pitch/octave duration,
//! envelope, sample-rate conversion, SF2 zones, bank/program, loop,
//! unsupported-feature warning, malformed RIFF rejection, allocation-free process.

use rawdawg_dsp::analysis::{dominant_frequency, fundamental_frequency};
use rawdawg_dsp::math::{peak, rms};
use rawdawg_dsp::processor::{PrepareSpec, ProcessContext, Processor, TransportView};
use rawdawg_dsp::{AudioBlock, BusLayout};
use rawdawg_rt::alloc_guard::{GuardAllocator, measure_rt};
use rawdawg_sampler::sf2::{self, FixtureSample, FixtureZone, Gen};
use rawdawg_sampler::sf2_player::{Sf2Patch, Sf2Player};
use rawdawg_sampler::{SampleAsset, Sampler, SamplerPatch};
use rawdawg_types::events::{EventKind, EventSource, TimedEvent};
use std::sync::Arc;

#[global_allocator]
static GLOBAL: GuardAllocator = GuardAllocator;

const SR: f64 = 48_000.0;

fn run(proc_: &mut dyn Processor, total: usize, block: usize, events: &[(usize, TimedEvent)]) -> Vec<f32> {
    run_stereo(proc_, total, block, events).0
}

/// [`run`], with the left and the right channel.
fn run_stereo(proc_: &mut dyn Processor, total: usize, block: usize, events: &[(usize, TimedEvent)]) -> (Vec<f32>, Vec<f32>) {
    let mut l = vec![0.0f32; block];
    let mut r = vec![0.0f32; block];
    let transport = TransportView::stopped(SR);
    let (mut out, mut right) = (Vec::with_capacity(total), Vec::with_capacity(total));
    let mut pos = 0;
    while pos < total {
        let n = block.min(total - pos);
        let mut evs: Vec<TimedEvent> = events.iter().filter(|(at, _)| *at >= pos && *at < pos + n).map(|(at, e)| TimedEvent { frame: (*at - pos) as u32, ..*e }).collect();
        rawdawg_types::events::sort_events(&mut evs);
        let mut outs: [&mut [f32]; 2] = [&mut l[..n], &mut r[..n]];
        let mut ctx = ProcessContext { audio: AudioBlock::output_only(n, &mut outs), events: &evs, transport: &transport };
        proc_.process(&mut ctx);
        out.extend_from_slice(&l[..n]);
        right.extend_from_slice(&r[..n]);
        pos += n;
    }
    (out, right)
}

fn on(id: u32, pitch: u8) -> TimedEvent {
    TimedEvent::note_on(0, EventSource::TypingKeyboard, 0, id, pitch, 1.0)
}
fn off(id: u32, pitch: u8) -> TimedEvent {
    TimedEvent::note_off(0, EventSource::TypingKeyboard, 0, id, pitch)
}

/// 0.5 s sine at 440 Hz, 44.1 kHz (to also exercise rate conversion).
fn sine_asset() -> Arc<SampleAsset> {
    let rate = 44_100u32;
    let n = rate as usize / 2;
    SampleAsset::mono("sine", rate, (0..n).map(|i| (std::f64::consts::TAU * 440.0 * i as f64 / f64::from(rate)).sin() as f32 * 0.5).collect())
}

fn sampler(patch: SamplerPatch, asset: Arc<SampleAsset>) -> Sampler {
    let mut s = Sampler::new(patch, Some(asset));
    s.prepare(&PrepareSpec::new(SR, 256, BusLayout::Stereo)).unwrap();
    s
}

#[test]
fn root_pitch_plays_back_at_original_pitch_across_sample_rates() {
    let patch = SamplerPatch { root_pitch: 69, env: rawdawg_dsp::envelope::AdsrParams { attack_s: 0.0, decay_s: 0.0, sustain: 1.0, release_s: 0.01 }, ..SamplerPatch::default() };
    let mut s = sampler(patch, sine_asset());
    let buf = run(&mut s, 20_000, 256, &[(0, on(1, 69))]);
    let f = dominant_frequency(&buf[1000..20_000], SR);
    assert!((f - 440.0).abs() < 1.0, "{f}");
    assert!(peak(&buf) <= 0.6);
    // one octave up: 880 Hz and half the duration (one-shot plays to the end)
    let patch = SamplerPatch {
        root_pitch: 69,
        one_shot: true,
        env: rawdawg_dsp::envelope::AdsrParams { attack_s: 0.0, decay_s: 0.0, sustain: 1.0, release_s: 0.001 },
        ..SamplerPatch::default()
    };
    let mut s2 = sampler(patch, sine_asset());
    let buf2 = run(&mut s2, 48_000, 256, &[(0, on(1, 81)), (100, off(1, 81))]);
    assert!((dominant_frequency(&buf2[500..10_000], SR) - 880.0).abs() < 2.0);
    // 0.5 s at 44.1k played 2× faster at 48k: 0.5*48000/2 ≈ 12000 frames of sound
    let last = buf2.iter().rposition(|s| s.abs() > 1e-4).unwrap();
    assert!((11_000..13_500).contains(&last), "one-shot length {last}");
}

#[test]
fn gated_note_releases_and_loop_keeps_sounding() {
    let gated = SamplerPatch { root_pitch: 69, env: rawdawg_dsp::envelope::AdsrParams { attack_s: 0.0, decay_s: 0.0, sustain: 1.0, release_s: 0.02 }, ..SamplerPatch::default() };
    let mut s = sampler(gated, sine_asset());
    let buf = run(&mut s, 24_000, 256, &[(0, on(1, 69)), (4800, off(1, 69))]);
    assert!(rms(&buf[1000..4000]) > 0.1);
    assert_eq!(peak(&buf[8000..]), 0.0, "released note is silent");
    // looped: well beyond the 0.5 s sample the note still sounds, in tune, without clicks
    let looped = SamplerPatch {
        root_pitch: 69,
        loop_mode: rawdawg_sampler::sampler::LoopMode::Forward,
        loop_start: 0.1,
        loop_end: 0.9,
        loop_crossfade_ms: 4.0,
        env: rawdawg_dsp::envelope::AdsrParams { attack_s: 0.0, decay_s: 0.0, sustain: 1.0, release_s: 0.02 },
        ..SamplerPatch::default()
    };
    let mut s2 = sampler(looped, sine_asset());
    let buf2 = run(&mut s2, 96_000, 256, &[(0, on(1, 69))]);
    assert!(rms(&buf2[80_000..96_000]) > 0.1, "loop sustains");
    assert!((dominant_frequency(&buf2[60_000..96_000], SR) - 440.0).abs() < 1.5);
    let max_jump = buf2[20_000..].windows(2).map(|w| (w[1] - w[0]).abs()).fold(0.0f32, f32::max);
    assert!(max_jump < 0.08, "loop click {max_jump}");
}

#[test]
fn start_end_bounds_and_envelope_apply() {
    // start at 50%: a 0.5 s sample at 44.1k gives ~0.25 s of material → ~12000 frames at 48k... plus rate ratio
    let patch = SamplerPatch {
        root_pitch: 69,
        one_shot: true,
        start: 0.5,
        end: 1.0,
        env: rawdawg_dsp::envelope::AdsrParams { attack_s: 0.0, decay_s: 0.0, sustain: 1.0, release_s: 0.001 },
        ..SamplerPatch::default()
    };
    let mut s = sampler(patch, sine_asset());
    let buf = run(&mut s, 48_000, 256, &[(0, on(1, 69)), (10, off(1, 69))]);
    let last = buf.iter().rposition(|s| s.abs() > 1e-4).unwrap();
    assert!((11_000..13_500).contains(&last), "half the sample: {last}");
    let slow = SamplerPatch { root_pitch: 69, env: rawdawg_dsp::envelope::AdsrParams { attack_s: 0.2, decay_s: 0.0, sustain: 1.0, release_s: 0.05 }, ..SamplerPatch::default() };
    let mut s2 = sampler(slow, sine_asset());
    let buf2 = run(&mut s2, 24_000, 256, &[(0, on(1, 69))]);
    assert!(peak(&buf2[..2000]) < peak(&buf2[9000..11_000]) * 0.6, "attack ramps");
}

/// One second at 48 kHz that peaks at 0.5: 440 Hz in the first half, 1760 Hz in the second.
fn two_halves() -> Arc<SampleAsset> {
    let n = SR as usize;
    let wave = |i: usize| {
        let freq = if i < n / 2 { 440.0 } else { 1760.0 };
        (std::f64::consts::TAU * freq * i as f64 / SR).sin() as f32 * 0.5
    };
    SampleAsset::mono("halves", SR as u32, (0..n).map(wave).collect())
}

/// A patch that plays key 60 at the sample's own pitch, with Loop on.
fn looping(start: f32, end: f32, loop_start: f32, loop_end: f32) -> SamplerPatch {
    SamplerPatch {
        start,
        end,
        loop_mode: rawdawg_sampler::sampler::LoopMode::Forward,
        loop_start,
        loop_end,
        env: rawdawg_dsp::envelope::AdsrParams { attack_s: 0.0, decay_s: 0.0, sustain: 1.0, release_s: 0.001 },
        ..SamplerPatch::default()
    }
}

/// Issue #159: with Loop on, a note played the part of the sample that Start and End cut off.
#[test]
fn start_and_end_limit_what_a_loop_plays() {
    // (Start, End, Loop Start, Loop End), the half that is heard and the one that is cut off
    for (bounds, heard, cut) in
        [((0.0, 0.5, 0.0, 1.0), 440.0, 1760.0), ((0.0, 0.5, 0.25, 1.0), 440.0, 1760.0), ((0.5, 1.0, 0.0, 1.0), 1760.0, 440.0), ((0.5, 1.0, 0.0, 0.75), 1760.0, 440.0)]
    {
        let (start, end, ls, le) = bounds;
        let buf = run(&mut sampler(looping(start, end, ls, le), two_halves()), 144_000, 256, &[(0, on(1, 60))]);
        // three seconds of a sample of which half a second is left
        for (at, part) in buf.chunks(4_800).enumerate() {
            assert!(tone(part, heard) > 0.3, "{bounds:?}: {heard} Hz at {at}: {}", tone(part, heard));
            assert!(tone(part, cut) < 0.02, "{bounds:?}: {cut} Hz at {at}: {}", tone(part, cut));
        }
    }
}

/// A loop inside Start and End is played as it is set: the note reaches it, then stays in it.
#[test]
fn a_loop_within_start_and_end_keeps_its_own_bounds() {
    // 440 Hz up to the middle, then a loop over 1760 Hz only
    let buf = run(&mut sampler(looping(0.25, 1.0, 0.5, 0.75), two_halves()), 96_000, 256, &[(0, on(1, 60))]);
    assert!(tone(&buf[..11_000], 440.0) > 0.4);
    assert!(tone(&buf[13_000..], 1760.0) > 0.4);
    assert!(tone(&buf[13_000..], 440.0) < 0.01);
    // and from the start a loop over the first quarter never gets to the 1760 Hz
    let buf = run(&mut sampler(looping(0.0, 1.0, 0.0, 0.25), two_halves()), 96_000, 256, &[(0, on(1, 60))]);
    assert!(tone(&buf, 440.0) > 0.4);
    assert!(tone(&buf, 1760.0) < 0.01);
}

/// A loop that lies wholly outside Start and End has nothing to repeat: the note plays once,
/// and a one-shot plays out as without a loop.
#[test]
fn a_loop_outside_start_and_end_plays_the_note_once() {
    for (bounds, heard) in [((0.5, 1.0, 0.0, 0.2), 1760.0), ((0.5, 1.0, 0.0, 0.5), 1760.0), ((0.0, 0.5, 0.6, 1.0), 440.0), ((0.0, 0.5, 0.5, 1.0), 440.0)] {
        let (start, end, ls, le) = bounds;
        let patch = looping(start, end, ls, le);
        let held = run(&mut sampler(patch.clone(), two_halves()), 48_000, 256, &[(0, on(1, 60))]);
        assert!(tone(&held[..23_900], heard) > 0.45, "{bounds:?}: {}", tone(&held[..23_900], heard));
        assert_eq!(peak(&held[24_010..]), 0.0, "{bounds:?}: it ends at End");
        let device = EventSource::TypingKeyboard;
        for end in
            [off(1, 60), TimedEvent::new(0, device, 0, EventKind::Control { cc: 123, value: 0.0 }), TimedEvent::new(0, device, 0, EventKind::AllNotesOff { source: Some(device) })]
        {
            let one_shot = run(&mut sampler(SamplerPatch { one_shot: true, ..patch.clone() }, two_halves()), 48_000, 256, &[(0, on(1, 60)), (4_800, end)]);
            assert_eq!(one_shot, held, "{bounds:?}: a one-shot plays out after {:?}", end.kind);
        }
    }
}

/// Issue #161: a note that stepped far past the loop's end mixed the loop's crossfade far
/// beyond its two samples, up to 100 dB over them.
#[test]
fn a_note_far_past_its_loop_stays_within_the_samples_level() {
    for (bounds, pitch) in [((0.5, 1.0, 0.0, 0.2), 60), ((0.5, 1.0, 0.0, 0.01), 60), ((0.0, 0.01, 0.0, 1.0), 127), ((0.0, 1.0, 0.0, 0.001), 127)] {
        let (start, end, ls, le) = bounds;
        let buf = run(&mut sampler(looping(start, end, ls, le), two_halves()), 48_000, 256, &[(0, on(1, pitch))]);
        assert!((0.1..0.6).contains(&peak(&buf)), "{bounds:?}, key {pitch}: {}", peak(&buf));
    }
    // a single cycle of 64 frames, played up to far more than its length per frame
    let cycle = SampleAsset::mono("cycle", SR as u32, (0..64).map(|i| (std::f64::consts::TAU * f64::from(i) / 64.0).sin() as f32 * 0.5).collect());
    for pitch in [60, 97, 110, 127] {
        let buf = run(&mut sampler(SamplerPatch { root_pitch: 36, ..looping(0.0, 1.0, 0.0, 1.0) }, cycle.clone()), 48_000, 256, &[(0, on(1, pitch))]);
        assert!((0.1..0.6).contains(&peak(&buf)), "a cycle on key {pitch}: {}", peak(&buf));
    }
}

/// End moved to before the place a looping note has reached: the note goes on in what is left.
#[test]
fn moving_end_while_a_note_loops_keeps_it_in_the_loop() {
    let end_at = |v: f32| TimedEvent::new(0, EventSource::Transport, 0, EventKind::Param { id: rawdawg_types::ParamId(rawdawg_sampler::sampler::P_END), value: v });
    let buf = run(&mut sampler(looping(0.0, 1.0, 0.0, 1.0), two_halves()), 96_000, 256, &[(0, on(1, 60)), (40_000, end_at(0.1))]);
    assert!(peak(&buf) < 0.6, "{}", peak(&buf));
    assert!(tone(&buf[30_000..40_000], 1760.0) > 0.45, "it had reached the second half");
    for part in buf[40_000..].chunks(4_800) {
        assert!(tone(part, 440.0) > 0.3, "{}", tone(part, 440.0));
        assert!(tone(part, 1760.0) < 0.02, "{}", tone(part, 1760.0));
    }
}

/// Loop turned off after some rounds: the note plays on from where it is, to End.
#[test]
fn a_looping_note_plays_on_to_end_when_loop_is_turned_off() {
    let id = rawdawg_types::ParamId(rawdawg_sampler::sampler::P_LOOP_MODE);
    let loop_off = TimedEvent::new(0, EventSource::Transport, 0, EventKind::Param { id, value: 0.0 });
    // two rounds and a quarter of a second of the third
    let buf = run(&mut sampler(looping(0.0, 1.0, 0.0, 1.0), two_halves()), 192_000, 256, &[(0, on(1, 60)), (108_000, loop_off)]);
    assert!(tone(&buf[108_000..119_900], 440.0) > 0.45, "the rest of the first half");
    assert!(tone(&buf[120_100..143_900], 1760.0) > 0.45, "then the second");
    assert_eq!(peak(&buf[144_010..]), 0.0, "and it ends at End");
}

/// A loop shorter than two frames is widened to two, within Start and End: a sample of a few
/// frames is the one place where the smallest loop the controls allow is that short.
#[test]
fn the_shortest_loop_is_two_frames_within_start_and_end() {
    // the frames' values tell which of them are heard
    let steps = SampleAsset::mono("steps", SR as u32, (0..100).map(|i| i as f32 / 200.0).collect());
    for (bounds, lowest, highest) in [((0.0, 1.0, 0.5, 0.505), 50, 51), ((0.0, 1.0, 0.995, 1.0), 98, 99), ((0.3, 0.59, 0.585, 1.0), 57, 58), ((0.3, 0.59, 0.0, 0.305), 30, 31)] {
        let (start, end, ls, le) = bounds;
        let patch = SamplerPatch { loop_crossfade_ms: 0.0, ..looping(start, end, ls, le) };
        let buf = run(&mut sampler(patch, steps.clone()), 2_400, 256, &[(0, on(1, 60))]);
        let (lo, hi) = buf[1_000..].iter().fold((f32::MAX, f32::MIN), |(lo, hi), x| (lo.min(*x), hi.max(*x)));
        assert!((lo * 200.0 - lowest as f32).abs() < 0.01 && (hi * 200.0 - highest as f32).abs() < 0.01, "{bounds:?}: {} to {}", lo * 200.0, hi * 200.0);
    }
    // a loop that only touches Start or End has nothing between them, also where the percentage
    // is not a whole number of frames
    for (start, end, ls, le) in [(0.3, 1.0, 0.0, 0.3), (0.0, 0.6, 0.6, 1.0)] {
        let buf = run(&mut sampler(looping(start, end, ls, le), steps.clone()), 2_400, 256, &[(0, on(1, 60))]);
        assert!(peak(&buf[..100]) > 0.25);
        assert_eq!(peak(&buf[100..]), 0.0, "Start {start}, End {end}, a loop from {ls} to {le}");
    }
    // a single frame between Start and End cannot loop
    let buf = run(&mut sampler(looping(0.5, 0.505, 0.0, 1.0), steps), 2_400, 256, &[(0, on(1, 60))]);
    assert!(peak(&buf[..1]) > 0.2);
    assert_eq!(peak(&buf[1..]), 0.0);
}

/// Issue #173: Fine Tune and Root Note were heard on a sounding note only once the pitch wheel
/// moved, when it jumped to them.
#[test]
fn a_sounding_note_follows_fine_tune_and_root_note_at_once() {
    use rawdawg_sampler::sampler::{LoopMode, P_FINE, P_GAIN, P_ROOT};
    use rawdawg_types::ParamId;
    let src = EventSource::TypingKeyboard;
    let set = |id, value| TimedEvent::new(0, src, 0, EventKind::Param { id: ParamId(id), value });
    // -100 to 100 cents, and keys 0 to 127
    let fine = |cents: f32| set(P_FINE, (cents + 100.0) / 200.0);
    let root = |key: u8| set(P_ROOT, f32::from(key) / 127.0);
    let bend = |channel, value| TimedEvent::new(0, src, channel, EventKind::PitchBend { value });
    let held = || sampler(SamplerPatch { loop_mode: LoopMode::Forward, loop_crossfade_ms: 0.0, ..SamplerPatch::default() }, sine_asset());
    // two notes, an octave apart, on channels 0 and 1, the first with its wheel a semitone up
    let notes = [(0, bend(0, 0.5)), (0, TimedEvent::note_on(0, src, 0, 1, 60, 1.0)), (0, TimedEvent::note_on(0, src, 1, 2, 72, 1.0))];
    // they sound this many semitones above the sample, and nowhere else
    let both_at = |what: &str, buf: &[f32], semitones: [f64; 2]| {
        let whole = f64::from(rms(buf));
        for from_root in semitones {
            let freq = 440.0 * 2f64.powf(from_root / 12.0);
            let share = tone(buf, freq) / whole;
            assert!((share - 1.0).abs() < 0.02, "{what}: {share:.3} at {freq:.1} Hz");
        }
    };
    let sound_at = |what: &str, buf: &[f32], moved: f64| both_at(what, buf, [1.0 + moved, 12.0 + moved]);
    let plain = run(&mut held(), 48_000, 256, &notes);
    sound_at("as they start", &plain[4_000..24_000], 0.0);
    let step = |buf: &[f32]| buf.windows(2).map(|w| (w[1] - w[0]).abs()).fold(0.0, f32::max);
    for (what, edits, semitones) in [
        ("fine tune up", vec![fine(100.0)], 1.0),
        ("fine tune down", vec![fine(-50.0)], -0.5),
        ("root note down", vec![root(57)], 3.0),
        ("root note up", vec![root(67)], -7.0),
        ("both", vec![fine(50.0), root(61)], -0.5),
        ("there and back", vec![fine(100.0), fine(0.0)], 0.0),
        ("another control", vec![set(P_GAIN, 60.0 / 72.0)], 0.0),
    ] {
        // in the middle of a block
        let events: Vec<_> = notes.iter().copied().chain(edits.iter().map(|e| (24_100, *e))).collect();
        let buf = run(&mut held(), 48_000, 256, &events);
        assert!(buf[..24_100] == plain[..24_100], "{what}: nothing before it");
        sound_at(what, &buf[24_100..44_100], semitones);
        assert!(step(&buf[24_000..24_200]) < step(&plain) * 1.3, "{what}: no click");
        // the wheel of one channel then moves only its note, and only by the bend
        let centred: Vec<_> = events.iter().copied().chain([(24_200, bend(0, 0.0)), (24_300, bend(0, 0.5))]).collect();
        sound_at(what, &run(&mut held(), 48_000, 256, &centred)[24_300..44_300], semitones);
    }
    // the wheel moves the sounding note of its channel
    let wheel: Vec<_> = notes.iter().copied().chain([(24_100, bend(1, -1.0))]).collect();
    both_at("the wheel", &run(&mut held(), 48_000, 256, &wheel)[24_100..44_100], [1.0, 10.0]);
    // a whole patch, as an undo or a preset sets it
    let mut s = held();
    run(&mut s, 1024, 256, &notes);
    let patch = SamplerPatch { fine_cents: 100.0, ..s.patch().clone() };
    s.set_patch(patch).unwrap();
    sound_at("a patch", &run(&mut s, 20_000, 256, &[]), 1.0);
    // on the audio thread: nothing is allocated
    let (mut l, mut r) = (vec![0.0f32; 512], vec![0.0f32; 512]);
    let (transport, events) = (TransportView::stopped(SR), [fine(30.0), root(62), bend(1, 0.2)]);
    let (_, allocs) = measure_rt(|| {
        let mut outs: [&mut [f32]; 2] = [&mut l, &mut r];
        s.process(&mut ProcessContext { audio: AudioBlock::output_only(512, &mut outs), events: &events, transport: &transport });
    });
    assert_eq!(allocs, 0);
}

#[test]
fn sampler_without_asset_is_silent_and_state_round_trips() {
    let mut s = Sampler::new(SamplerPatch::default(), None);
    s.prepare(&PrepareSpec::new(SR, 256, BusLayout::Stereo)).unwrap();
    let buf = run(&mut s, 4096, 256, &[(0, on(1, 60))]);
    assert_eq!(peak(&buf), 0.0);
    let bytes = s.save_state();
    let mut t = Sampler::new(SamplerPatch::default(), None);
    t.load_state(&bytes).unwrap();
    assert_eq!(t.patch(), s.patch());
    assert!(t.load_state(b"{\"version\": 9}").is_err());
    assert!(s.set_param(rawdawg_types::ParamId(rawdawg_sampler::sampler::P_ROOT), 0.5));
    assert_eq!(s.patch().root_pitch, 64);
}

#[test]
fn sampler_process_is_allocation_free() {
    let mut s = sampler(SamplerPatch { loop_mode: rawdawg_sampler::sampler::LoopMode::Forward, ..SamplerPatch::default() }, sine_asset());
    run(&mut s, 1024, 256, &[(0, on(1, 60))]);
    let mut l = vec![0.0f32; 512];
    let mut r = vec![0.0f32; 512];
    let transport = TransportView::stopped(SR);
    let events = vec![on(2, 64), on(3, 67), TimedEvent::new(0, EventSource::TypingKeyboard, 0, EventKind::PitchBend { value: 0.5 }), off(1, 60)];
    let (_, allocs) = measure_rt(|| {
        for _ in 0..50 {
            let mut outs: [&mut [f32]; 2] = [&mut l[..512], &mut r[..512]];
            let mut ctx = ProcessContext { audio: AudioBlock::output_only(512, &mut outs), events: &events, transport: &transport };
            s.process(&mut ctx);
        }
    });
    assert_eq!(allocs, 0);
}

fn sine_i16(n: usize, period: usize) -> Vec<i16> {
    (0..n).map(|i| ((i as f64 / period as f64 * std::f64::consts::TAU).sin() * 16000.0) as i16).collect()
}

fn fixture_font() -> Arc<sf2::SoundFont> {
    // sample 0: 440 Hz at 44.1k root A4 looped; sample 1: 880 Hz for high keys; velocity split on sample 2 (quiet)
    let bytes = sf2::build_fixture(
        "Fixture",
        0,
        0,
        &[
            FixtureSample { name: "a4", data: sine_i16(44_100, 100), rate: 44_100, root: 69, loop_start: 100, loop_end: 44_000 },
            FixtureSample { name: "a5", data: sine_i16(22_050, 50), rate: 44_100, root: 81, loop_start: 50, loop_end: 22_000 },
            FixtureSample { name: "soft", data: sine_i16(44_100, 200), rate: 44_100, root: 57, loop_start: 200, loop_end: 44_000 },
        ],
        &[
            FixtureZone { sample: 0, key_lo: 0, key_hi: 75, vel_lo: 64, vel_hi: 127, loop_mode: 1, extra: vec![] },
            FixtureZone { sample: 1, key_lo: 76, key_hi: 127, vel_lo: 64, vel_hi: 127, loop_mode: 1, extra: vec![] },
            FixtureZone { sample: 2, key_lo: 0, key_hi: 127, vel_lo: 0, vel_hi: 63, loop_mode: 1, extra: vec![(Gen::InitialAttenuation as u16, 120)] },
        ],
    );
    Arc::new(sf2::parse(&bytes).unwrap())
}

#[test]
fn sf2_key_and_velocity_zones_select_samples_and_pitch_tracks() {
    let mut p = Sf2Player::new(Sf2Patch::default(), Some(fixture_font()));
    p.prepare(&PrepareSpec::new(SR, 256, BusLayout::Stereo)).unwrap();
    assert_eq!(p.presets().len(), 1);
    // A4 at full velocity: zone 0, 440 Hz
    let buf = run(&mut p, 24_000, 256, &[(0, on(1, 69))]);
    assert!((dominant_frequency(&buf[2000..24_000], SR) - 440.0).abs() < 1.5);
    assert!(rms(&buf[4000..]) > 0.1);
    // C6 (84) → zone 1 (880 Hz sample rooted at A5): C6 = 1046.5 Hz
    let mut p2 = Sf2Player::new(Sf2Patch::default(), Some(fixture_font()));
    p2.prepare(&PrepareSpec::new(SR, 256, BusLayout::Stereo)).unwrap();
    let buf2 = run(&mut p2, 24_000, 256, &[(0, on(1, 84))]);
    assert!((fundamental_frequency(&buf2[2000..24_000], SR, 0.2) - 1046.5).abs() < 3.0);
    // low velocity → quiet zone (initialAttenuation 12 dB + velocity curve)
    let mut p3 = Sf2Player::new(Sf2Patch::default(), Some(fixture_font()));
    p3.prepare(&PrepareSpec::new(SR, 256, BusLayout::Stereo)).unwrap();
    let soft = TimedEvent::note_on(0, EventSource::TypingKeyboard, 0, 1, 69, 0.3);
    let buf3 = run(&mut p3, 24_000, 256, &[(0, soft)]);
    assert!(rms(&buf3[4000..]) < rms(&buf[4000..]) * 0.5, "velocity zone is quieter");
    // the soft sample is a 220.5 Hz tone rooted at A3, so A4 plays it one octave up
    assert!((dominant_frequency(&buf3[2000..24_000], SR) - 441.0).abs() < 3.0, "soft zone pitch");
}

/// Issue #167: velocity had half the effect the format's default modulator gives it.
#[test]
fn sf2_velocity_follows_the_formats_default_curve() {
    let sample = FixtureSample { name: "a4", data: sine_i16(44_100, 100), rate: 44_100, root: 69, loop_start: 100, loop_end: 44_000 };
    // (the zone's own attenuation, in centibels, adds to the velocity's)
    for (attenuation, own_db) in [(0, 0.0), (60, -6.0)] {
        let zone = FixtureZone { sample: 0, key_lo: 0, key_hi: 127, vel_lo: 0, vel_hi: 127, loop_mode: 1, extra: vec![(Gen::InitialAttenuation as u16, attenuation)] };
        let font = Arc::new(sf2::parse(&sf2::build_fixture("Velocity", 0, 0, std::slice::from_ref(&sample), &[zone])).unwrap());
        let level = |velocity: u8| {
            let mut p = Sf2Player::new(Sf2Patch::default(), Some(font.clone()));
            p.prepare(&PrepareSpec::new(SR, 256, BusLayout::Stereo)).unwrap();
            let on = TimedEvent::note_on(0, EventSource::TypingKeyboard, 0, 1, 69, f32::from(velocity) / 127.0);
            20.0 * rms(&run(&mut p, 24_000, 256, &[(0, on)])[4_800..]).log10()
        };
        // the sample's own level: a sine of 16,000 of 32,768
        let full = 20.0 * (16_000.0f32 / 32_768.0 / 2f32.sqrt()).log10() + own_db;
        for (velocity, db) in [(127, 0.0), (100, -4.15), (64, -11.9), (32, -23.95), (16, -35.99), (1, -84.15)] {
            let got = level(velocity) - full;
            assert!((got - db).abs() < 0.1, "velocity {velocity}, zone at {own_db} dB: {got} dB, not {db}");
        }
    }
}

#[test]
fn sf2_loops_sustain_and_release_works_and_unknown_program_falls_back() {
    let mut p = Sf2Player::new(Sf2Patch { bank: 5, preset: 77, ..Sf2Patch::default() }, Some(fixture_font()));
    p.prepare(&PrepareSpec::new(SR, 256, BusLayout::Stereo)).unwrap();
    let buf = run(&mut p, 96_000, 256, &[(0, on(1, 69)), (72_000, off(1, 69))]);
    assert!(rms(&buf[60_000..70_000]) > 0.1, "looped sample sustains past its length (fallback preset)");
    assert!(rms(&buf[90_000..]) < 0.01, "released");
    let mut q = Sf2Player::new(Sf2Patch::default(), None);
    q.prepare(&PrepareSpec::new(SR, 256, BusLayout::Stereo)).unwrap();
    assert_eq!(peak(&run(&mut q, 2048, 256, &[(0, on(1, 60))])), 0.0);
}

/// Issue #168: a sample marked as having no pitch (original key 255) was played as if it sounded
/// at key 127, 67 semitones too low.
#[test]
fn a_sample_with_no_pitch_sounds_as_recorded_at_key_60() {
    // the sample is a 441 Hz tone
    let recorded = 441.0;
    for (original, override_key, played, expected) in [
        (255, None, 60, recorded),
        (255, None, 72, recorded * 2.0),
        // not allowed by the format
        (128, None, 60, recorded),
        (254, None, 60, recorded),
        // the zone's own root key is used instead, unless it is -1, which means none
        (255, Some(72), 72, recorded),
        (255, Some(-1), 60, recorded),
        // the original keys there are
        (0, None, 0, recorded),
        (60, None, 60, recorded),
        (127, None, 127, recorded),
        (127, None, 115, recorded / 2.0),
    ] {
        let extra = override_key.map(|key| (Gen::OverridingRootKey as u16, key)).into_iter().collect();
        let bytes = sf2::build_fixture(
            "Unpitched",
            0,
            0,
            &[FixtureSample { name: "hit", data: sine_i16(44_100, 100), rate: 44_100, root: original, loop_start: 0, loop_end: 44_100 }],
            &[FixtureZone { sample: 0, key_lo: 0, key_hi: 127, vel_lo: 0, vel_hi: 127, loop_mode: 1, extra }],
        );
        let mut p = Sf2Player::new(Sf2Patch::default(), Some(Arc::new(sf2::parse(&bytes).unwrap())));
        p.prepare(&PrepareSpec::new(SR, 256, BusLayout::Stereo)).unwrap();
        let buf = run(&mut p, 24_000, 256, &[(0, on(1, played))]);
        let whole = f64::from(rms(&buf[4_000..])) * std::f64::consts::SQRT_2;
        assert!(whole > 0.05, "original key {original}, root {override_key:?}, key {played}: silent");
        let share = tone(&buf[4_000..], expected) / whole;
        assert!(share > 0.95, "original key {original}, root {override_key:?}, key {played}: {share:.3} of the sound is at {expected} Hz");
    }
}

#[test]
fn sf2_unsupported_generators_and_malformed_files_are_surfaced() {
    let bytes = sf2::build_fixture(
        "X",
        0,
        0,
        &[FixtureSample { name: "s", data: sine_i16(1000, 50), rate: 44_100, root: 60, loop_start: 0, loop_end: 1000 }],
        &[FixtureZone { sample: 0, key_lo: 0, key_hi: 127, vel_lo: 0, vel_hi: 127, loop_mode: 0, extra: vec![(6, 50)] }],
    );
    let sf = sf2::parse(&bytes).unwrap();
    assert_eq!(sf.unsupported_generators, vec![6]);
    assert!(sf.warnings()[0].contains("vibLfoToPitch"));
    assert!(sf2::parse(b"RIFF\x04\0\0\0junk").is_err());
}

/// Issue #170: the addresses of a ROM sample are in a sound card's memory, but were taken as being
/// in the file: past its data the font was refused, and inside it another sample was played.
#[test]
fn the_rom_samples_of_a_font_are_silent_and_the_others_play() {
    const ROM: u16 = 0x8000;
    const NOTICE: &str = "ROM samples are referenced and will be silent";
    // keys 0 to 65 play the sample "file" and keys 60 to 127 the sample "card", whose type and
    // addresses are the given ones
    let font = |zones: &[u16], kind: u16, (start, end): (u32, u32)| {
        let sample = |name, period| FixtureSample { name, data: sine_i16(44_100, period), rate: 44_100, root: 62, loop_start: 0, loop_end: 44_100 };
        let zones: Vec<FixtureZone> = zones
            .iter()
            .map(|&sample| {
                let (key_lo, key_hi) = [(0, 65), (60, 127)][usize::from(sample)];
                FixtureZone { sample, key_lo, key_hi, vel_lo: 0, vel_hi: 127, loop_mode: 1, extra: vec![] }
            })
            .collect();
        let mut bytes = sf2::build_fixture("Card", 0, 0, &[sample("file", 100), sample("card", 50)], &zones);
        // the second sample header
        let header = bytes.windows(4).position(|w| w == b"shdr").unwrap() + 8 + 46;
        bytes[header + 20..header + 24].copy_from_slice(&start.to_le_bytes());
        bytes[header + 24..header + 28].copy_from_slice(&end.to_le_bytes());
        bytes[header + 44..header + 46].copy_from_slice(&kind.to_le_bytes());
        sf2::parse(&bytes)
    };
    let play = |font: sf2::SoundFont, key: u8| {
        let mut p = Sf2Player::new(Sf2Patch::default(), Some(Arc::new(font)));
        p.prepare(&PrepareSpec::new(SR, 256, BusLayout::Stereo)).unwrap();
        run(&mut p, 24_000, 256, &[(0, on(1, key))])
    };
    let inside = (0, 44_100);
    // a sample in the file, for comparison: it plays, and there is no notice
    let plain = font(&[0, 1], 1, inside).unwrap();
    assert!(!plain.warnings().iter().any(|w| w == NOTICE));
    assert!(rms(&play(plain, 70)) > 0.1);
    let alone = play(font(&[0], 1, inside).unwrap(), 62);
    assert!(rms(&alone) > 0.1);
    // mono, right, left and linked ROM samples, with addresses inside the file's data, past it, and
    // the wrong way round
    for kind in [1, 2, 4, 8].map(|k| ROM | k) {
        for at in [inside, (1_000_000, 1_044_100), (1_044_100, 1_000_000)] {
            let rom = font(&[0, 1], kind, at).unwrap_or_else(|e| panic!("type {kind:#x} at {at:?}: {e}"));
            assert!(rom.warnings().iter().any(|w| w == NOTICE), "type {kind:#x} at {at:?}: no notice");
            assert!(play(rom.clone(), 62) == alone, "type {kind:#x} at {at:?}: the sample in the file plays alone");
            assert_eq!(peak(&play(rom, 70)), 0.0, "type {kind:#x} at {at:?}: the ROM sample is silent");
        }
    }
    // the addresses of a sample in the file are still checked
    for at in [(1_000_000, 1_044_100), (44_100, 0)] {
        assert!(matches!(font(&[0, 1], 1, at), Err(sf2::Sf2Error::Malformed(_))), "a sample in the file at {at:?}");
    }
}

#[test]
fn all_sound_off_silences_only_the_channel_it_addresses_in_the_sampler_and_the_sf2_player() {
    // review 6157979554: All Sound Off (CC 120) on MIDI channel 0 stopped every voice, a note
    // on channel 1 too. A4 on channel 0 and A5 on channel 1, then CC 120 on channel 0: A5 plays on
    let src = EventSource::TypingKeyboard;
    let events = [
        (0, TimedEvent::note_on(0, src, 0, 1, 69, 1.0)),
        (0, TimedEvent::note_on(0, src, 1, 2, 81, 1.0)),
        (4_800, TimedEvent::new(0, src, 0, EventKind::Control { cc: 120, value: 0.0 })),
    ];
    // the half-second sample an octave up lasts about 12 000 frames: heard from 6 000 to 11 000
    let mut s = sampler(SamplerPatch { root_pitch: 69, ..SamplerPatch::default() }, sine_asset());
    let buf = run(&mut s, 19_200, 256, &events);
    let after = &buf[6_000..11_000];
    assert!(rms(after) > 0.05, "sampler: channel 1 still sounds");
    assert!((dominant_frequency(after, SR) - 880.0).abs() < 5.0, "sampler: only its note: {}", dominant_frequency(after, SR));
    let mut p = Sf2Player::new(Sf2Patch::default(), Some(fixture_font()));
    p.prepare(&PrepareSpec::new(SR, 256, BusLayout::Stereo)).unwrap();
    let buf = run(&mut p, 19_200, 256, &events);
    let after = &buf[6_000..19_200];
    assert!(rms(after) > 0.05, "sf2: channel 1 still sounds");
    assert!((fundamental_frequency(after, SR, 0.2) - 880.0).abs() < 5.0, "sf2: only its note: {}", fundamental_frequency(after, SR, 0.2));
}

#[test]
fn all_notes_off_releases_only_the_channel_it_addresses_in_the_sampler_and_the_sf2_player() {
    // review 6161024506: All Notes Off (CC 123) released every note of its source, whatever MIDI
    // channel it addressed. A4 on channel 0 and A5 on channel 1 (one source), CC 123 on channel 0
    let src = EventSource::Transport;
    let events = [
        (0, TimedEvent::note_on(0, src, 0, 1, 69, 1.0)),
        (0, TimedEvent::note_on(0, src, 1, 2, 81, 1.0)),
        (1_000, TimedEvent::new(0, src, 0, EventKind::Control { cc: 123, value: 0.0 })),
    ];
    // the sampler's release is 80 ms: from 6 000 on only A5 plays (the half-second sample an
    // octave up lasts about 12 000 frames)
    let mut s = sampler(SamplerPatch { root_pitch: 69, ..SamplerPatch::default() }, sine_asset());
    let buf = run(&mut s, 19_200, 256, &events);
    let after = &buf[6_000..11_000];
    assert!(rms(after) > 0.05, "sampler: channel 1 still sounds");
    assert!((dominant_frequency(after, SR) - 880.0).abs() < 5.0, "sampler: only its note: {}", dominant_frequency(after, SR));
    let mut p = Sf2Player::new(Sf2Patch::default(), Some(fixture_font()));
    p.prepare(&PrepareSpec::new(SR, 256, BusLayout::Stereo)).unwrap();
    let buf = run(&mut p, 48_000, 256, &events);
    let after = &buf[30_000..48_000];
    assert!(rms(after) > 0.05, "sf2: channel 1 still sounds");
    assert!((fundamental_frequency(after, SR, 0.2) - 880.0).abs() < 5.0, "sf2: only its note: {}", fundamental_frequency(after, SR, 0.2));
}

/// Amplitude of the `freq` component of `buf` (one Goertzel bin).
fn tone(buf: &[f32], freq: f64) -> f64 {
    let w = std::f64::consts::TAU * freq / SR;
    let (mut s1, mut s2) = (0.0f64, 0.0f64);
    for &x in buf {
        let s = f64::from(x) + 2.0 * w.cos() * s1 - s2;
        s2 = s1;
        s1 = s;
    }
    let power = s1 * s1 + s2 * s2 - 2.0 * w.cos() * s1 * s2;
    2.0 * power.max(0.0).sqrt() / buf.len() as f64
}

#[test]
fn all_notes_off_waits_for_the_sustain_pedal_in_the_sampler_and_the_sf2_player() {
    // review 6163174319: All Notes Off (CC 123) released the addressed channel's notes with its
    // sustain pedal down; MIDI 1.0 (All Notes Off under the Hold pedal) has the pedal hold them. Pedal down on channel
    // 0, A4 on 0 and A5 on 1 (looping), CC 123 on 0: both play on until the pedal lifts, then
    // only A5
    let src = EventSource::Transport;
    let events = [
        (0, TimedEvent::new(0, src, 0, EventKind::Control { cc: 64, value: 1.0 })),
        (0, TimedEvent::note_on(0, src, 0, 1, 69, 1.0)),
        (0, TimedEvent::note_on(0, src, 1, 2, 81, 1.0)),
        (1_000, TimedEvent::new(0, src, 0, EventKind::Control { cc: 123, value: 0.0 })),
        (40_000, TimedEvent::new(0, src, 0, EventKind::Control { cc: 64, value: 0.0 })),
    ];
    let looped = SamplerPatch {
        root_pitch: 69,
        loop_mode: rawdawg_sampler::sampler::LoopMode::Forward,
        loop_start: 0.1,
        loop_end: 0.9,
        loop_crossfade_ms: 4.0,
        env: rawdawg_dsp::envelope::AdsrParams { attack_s: 0.0, decay_s: 0.0, sustain: 1.0, release_s: 0.02 },
        ..SamplerPatch::default()
    };
    let mut s = sampler(looped, sine_asset());
    let mut p = Sf2Player::new(Sf2Patch::default(), Some(fixture_font()));
    p.prepare(&PrepareSpec::new(SR, 256, BusLayout::Stereo)).unwrap();
    // the font's samples are 441 Hz and 882 Hz tones (periods of 100 and 50 at 44.1 kHz)
    for (name, proc_, a4, a5) in [("sampler", &mut s as &mut dyn Processor, 440.0, 880.0), ("sf2", &mut p, 441.0, 882.0)] {
        let buf = run(proc_, 96_000, 256, &events);
        let held = &buf[20_000..38_000];
        assert!(tone(held, a4) > 0.05, "{name}: the pedal holds channel 0's note: {}", tone(held, a4));
        assert!(tone(held, a5) > 0.05, "{name}: channel 1 sounds: {}", tone(held, a5));
        let after = &buf[70_000..96_000];
        assert!(tone(after, a4) < 0.002, "{name}: pedal up releases it: {}", tone(after, a4));
        assert!(tone(after, a5) > 0.05, "{name}: channel 1 still sounds: {}", tone(after, a5));
    }
}

/// Issue #169: a sample that loops until its note is released (loop mode 3) looped on through the
/// release, and its ending was never heard.
#[test]
fn a_sample_that_loops_until_release_plays_its_ending_then() {
    // 20,000 frames at 441 Hz, the second half of them the loop, then an ending of 40,000 at 1764 Hz
    let (body, ending) = (441.0, 1764.0);
    let data: Vec<i16> = sine_i16(20_000, 100).into_iter().chain(sine_i16(40_000, 25)).collect();
    let play_from = |start: i16, loop_mode: i16, events: &[(usize, TimedEvent)]| {
        let extra = vec![(Gen::StartAddrsOffset as u16, start), (Gen::ReleaseVolEnv as u16, 2400)];
        let bytes = sf2::build_fixture(
            "Ending",
            0,
            0,
            &[FixtureSample { name: "s", data: data.clone(), rate: 44_100, root: 69, loop_start: 10_000, loop_end: 20_000 }],
            &[FixtureZone { sample: 0, key_lo: 0, key_hi: 127, vel_lo: 0, vel_hi: 127, loop_mode, extra }],
        );
        let mut p = Sf2Player::new(Sf2Patch::default(), Some(Arc::new(sf2::parse(&bytes).unwrap())));
        p.prepare(&PrepareSpec::new(SR, 256, BusLayout::Stereo)).unwrap();
        run(&mut p, 192_000, 256, events)
    };
    let play = |loop_mode, events: &[(usize, TimedEvent)]| play_from(0, loop_mode, events);
    let pedal = |value| TimedEvent::new(0, EventSource::TypingKeyboard, 0, EventKind::Control { cc: 64, value });
    // `buf` is a tone at `freq` and nothing else
    let only = |what: &str, buf: &[f32], freq: f64| {
        let whole = f64::from(rms(buf)) * std::f64::consts::SQRT_2;
        assert!(whole > 0.001, "{what}: silent");
        assert!(tone(buf, freq) / whole > 0.95, "{what}: {:.3} of the sound is at {freq} Hz", tone(buf, freq) / whole);
    };
    // let go after a second, in the third pass of the loop, which ends within 10,885 frames
    let note = [(0, on(1, 69)), (48_000, off(1, 69))];
    let buf = play(3, &note);
    only("held", &buf[24_000..48_000], body);
    only("released, to the end of the loop", &buf[48_100..50_000], body);
    only("released, after it", &buf[59_000..64_000], ending);
    assert!(peak(&buf[104_000..]) == 0.0, "the note ends with its sample");
    // the pedal holds the note, and so the loop, until it lifts
    let buf = play(3, &[(0, pedal(1.0)), note[0], note[1], (96_000, pedal(0.0))]);
    only("the pedal holds it", &buf[60_000..96_000], body);
    only("the pedal is up", &buf[107_000..112_000], ending);
    // let go before the loop: the sample plays through once
    let buf = play(3, &[note[0], (4_800, off(1, 69))]);
    only("released early", &buf[5_000..21_000], body);
    only("released early, later", &buf[22_000..27_000], ending);
    // a zone that starts inside the loop: let go in the second pass, 3,884 frames before that start
    for mode in [1, 3] {
        let buf = play_from(15_025, mode, &[note[0], (7_000, off(1, 69))]);
        only("released before its start", &buf[7_000..10_800], body);
        only("released before its start, later", &buf[17_000..22_000], if mode == 3 { ending } else { body });
    }
    // the other modes: 1 loops on, and 0 and 2 (not used by the format) never loop
    let buf = play(1, &note);
    only("mode 1, released", &buf[59_000..64_000], body);
    only("mode 1, later", &buf[104_000..109_000], body);
    for mode in [0, 2] {
        only("never looped", &play(mode, &note)[24_000..48_000], ending);
    }
}

#[test]
fn the_engines_cancellation_of_a_source_lifts_its_sustain_pedal() {
    // review 6163823108: the engine's cancellation of a device released its notes but left its
    // pedal down, so its next note, played with the pedal up, was held. Pedal down, cancel,
    // then a note on and off from the same device: it ends
    let src = EventSource::MidiDevice(0);
    let events = [
        (0, TimedEvent::new(0, src, 0, EventKind::Control { cc: 64, value: 1.0 })),
        (1_000, TimedEvent::new(0, src, 0, EventKind::AllNotesOff { source: Some(src) })),
        (2_000, TimedEvent::note_on(0, src, 0, 1, 69, 1.0)),
        (4_000, TimedEvent::note_off(0, src, 0, 1, 69)),
    ];
    let looped = SamplerPatch {
        root_pitch: 69,
        loop_mode: rawdawg_sampler::sampler::LoopMode::Forward,
        loop_start: 0.1,
        loop_end: 0.9,
        loop_crossfade_ms: 4.0,
        env: rawdawg_dsp::envelope::AdsrParams { attack_s: 0.0, decay_s: 0.0, sustain: 1.0, release_s: 0.02 },
        ..SamplerPatch::default()
    };
    let mut s = sampler(looped.clone(), sine_asset());
    let mut p = Sf2Player::new(Sf2Patch::default(), Some(fixture_font()));
    p.prepare(&PrepareSpec::new(SR, 256, BusLayout::Stereo)).unwrap();
    for (name, proc_) in [("sampler", &mut s as &mut dyn Processor), ("sf2", &mut p)] {
        let buf = run(proc_, 96_000, 256, &events);
        assert!(rms(&buf[2_500..3_500]) > 0.05, "{name}: the note sounds");
        assert!(rms(&buf[60_000..96_000]) < 0.002, "{name}: and ends at its key, no pedal holding it");
    }
    // another input's note held by the cancelled device's pedal ends with the lift (one pedal
    // per channel, ADR 0012)
    let other = [
        (0, TimedEvent::new(0, src, 0, EventKind::Control { cc: 64, value: 1.0 })),
        (0, TimedEvent::note_on(0, EventSource::TypingKeyboard, 0, 1, 69, 1.0)),
        (1_000, TimedEvent::note_off(0, EventSource::TypingKeyboard, 0, 1, 69)),
        (20_000, TimedEvent::new(0, src, 0, EventKind::AllNotesOff { source: Some(src) })),
    ];
    let mut s = sampler(looped.clone(), sine_asset());
    let mut p = Sf2Player::new(Sf2Patch::default(), Some(fixture_font()));
    p.prepare(&PrepareSpec::new(SR, 256, BusLayout::Stereo)).unwrap();
    for (name, proc_) in [("sampler", &mut s as &mut dyn Processor), ("sf2", &mut p)] {
        let buf = run(proc_, 96_000, 256, &other);
        assert!(rms(&buf[10_000..19_000]) > 0.05, "{name}: held by the device's pedal");
        assert!(rms(&buf[60_000..96_000]) < 0.002, "{name}: released when the cancellation lifts it");
    }
    // review 6165370230: the cancellation of a device is a note off for its notes, so another
    // input's pedal holds them until it lifts; a panic of everything silences them
    let other = EventSource::TypingKeyboard;
    let held = [
        (0, TimedEvent::new(0, other, 0, EventKind::Control { cc: 64, value: 1.0 })),
        (0, TimedEvent::note_on(0, src, 0, 1, 69, 1.0)),
        (1_000, TimedEvent::note_off(0, src, 0, 1, 69)),
        (12_000, TimedEvent::new(0, src, 0, EventKind::AllNotesOff { source: Some(src) })),
        (48_000, TimedEvent::new(0, other, 0, EventKind::Control { cc: 64, value: 0.0 })),
    ];
    // (the pattern's pedal: a panic leaves it down, the transport plays on)
    let panic = [
        (0, TimedEvent::new(0, EventSource::Transport, 0, EventKind::Control { cc: 64, value: 1.0 })),
        (0, TimedEvent::note_on(0, src, 0, 1, 69, 1.0)),
        (12_000, TimedEvent::new(0, EventSource::Transport, 0, EventKind::AllNotesOff { source: None })),
    ];
    let mut s = sampler(looped.clone(), sine_asset());
    let mut p = Sf2Player::new(Sf2Patch::default(), Some(fixture_font()));
    p.prepare(&PrepareSpec::new(SR, 256, BusLayout::Stereo)).unwrap();
    for (name, proc_) in [("sampler", &mut s as &mut dyn Processor), ("sf2", &mut p)] {
        let buf = run(proc_, 96_000, 256, &held);
        assert!(rms(&buf[30_000..47_000]) > 0.05, "{name}: the other input's pedal holds the cancelled device's note");
        assert!(rms(&buf[70_000..96_000]) < 0.002, "{name}: its lift ends it");
        proc_.reset();
        let buf = run(proc_, 96_000, 256, &panic);
        assert!(rms(&buf[30_000..96_000]) < 0.002, "{name}: a panic silences what a pedal holds");
    }
    // the transport's cancellation (Stop, Pause) silences its notes, a one-shot's and those a
    // live pedal holds (independent review)
    let t = EventSource::Transport;
    let stop = [
        (0, TimedEvent::new(0, other, 0, EventKind::Control { cc: 64, value: 1.0 })),
        (0, TimedEvent::note_on(0, t, 0, 1, 69, 1.0)),
        (1_000, TimedEvent::new(0, t, 0, EventKind::AllNotesOff { source: Some(t) })),
    ];
    let mut one_shot = sampler(SamplerPatch { one_shot: true, root_pitch: 69, ..SamplerPatch::default() }, sine_asset());
    let buf = run(&mut one_shot, 24_000, 256, &stop);
    assert!(rms(&buf[8_000..20_000]) < 0.002, "sampler: Stop let a one-shot play out");
    // a device's cancellation lets its one-shot play out (as a note off does) unless it loops:
    // nothing else would end a looping one (independent review)
    let device_cancel = [(0, TimedEvent::note_on(0, src, 0, 1, 69, 1.0)), (1_000, TimedEvent::new(0, src, 0, EventKind::AllNotesOff { source: Some(src) }))];
    let mut one_shot = sampler(SamplerPatch { one_shot: true, root_pitch: 69, ..SamplerPatch::default() }, sine_asset());
    let buf = run(&mut one_shot, 24_000, 256, &device_cancel);
    assert!(rms(&buf[8_000..20_000]) > 0.05, "sampler: a one-shot plays out");
    let mut looping = sampler(SamplerPatch { one_shot: true, ..looped.clone() }, sine_asset());
    let buf = run(&mut looping, 96_000, 256, &device_cancel);
    assert!(rms(&buf[60_000..96_000]) < 0.002, "sampler: a looping one-shot ends with its device");
    let mut s = sampler(looped.clone(), sine_asset());
    let mut p = Sf2Player::new(Sf2Patch::default(), Some(fixture_font()));
    p.prepare(&PrepareSpec::new(SR, 256, BusLayout::Stereo)).unwrap();
    for (name, proc_) in [("sampler", &mut s as &mut dyn Processor), ("sf2", &mut p)] {
        let buf = run(proc_, 96_000, 256, &stop);
        assert!(rms(&buf[60_000..96_000]) < 0.002, "{name}: Stop left the pattern's note to a live pedal");
    }
    // a panic of everything lifts the live inputs' pedals, not the one a playing pattern
    // recorded (independent review)
    for src in [EventSource::Transport, EventSource::MidiDevice(0)] {
        let events = [
            (0, TimedEvent::new(0, src, 0, EventKind::Control { cc: 64, value: 1.0 })),
            (1_000, TimedEvent::new(0, src, 0, EventKind::AllNotesOff { source: None })),
            (2_000, TimedEvent::note_on(0, src, 0, 1, 69, 1.0)),
            (4_000, TimedEvent::note_off(0, src, 0, 1, 69)),
        ];
        let mut s = sampler(looped.clone(), sine_asset());
        let mut p = Sf2Player::new(Sf2Patch::default(), Some(fixture_font()));
        p.prepare(&PrepareSpec::new(SR, 256, BusLayout::Stereo)).unwrap();
        for (name, proc_) in [("sampler", &mut s as &mut dyn Processor), ("sf2", &mut p)] {
            let held = rms(&run(proc_, 96_000, 256, &events)[60_000..96_000]) > 0.05;
            assert_eq!(held, src == EventSource::Transport, "{name}: {src:?}'s pedal after a panic");
        }
    }
}

#[test]
fn a_looping_one_shot_ends_at_its_note_end_live_and_in_replay() {
    // review 6175852664: a one-shot ignores note-offs and plays its sample out; with a loop
    // nothing ended it but a device's cancellation, which a take saves as a plain note end:
    // replay looped on. A one-shot that loops is now released by any note end (a note-off, All
    // Notes Off, a cancellation), so the live performance and the take's replay (the
    // transport's note-off at the saved end) sound the same and stop there
    let device = EventSource::MidiDevice(0);
    let t = EventSource::Transport;
    let looped = SamplerPatch {
        one_shot: true,
        root_pitch: 69,
        loop_mode: rawdawg_sampler::sampler::LoopMode::Forward,
        loop_start: 0.1,
        loop_end: 0.9,
        loop_crossfade_ms: 4.0,
        env: rawdawg_dsp::envelope::AdsrParams { attack_s: 0.0, decay_s: 0.0, sustain: 1.0, release_s: 0.02 },
        ..SamplerPatch::default()
    };
    let replay = [(0, TimedEvent::note_on(0, t, 0, 1, 69, 1.0)), (4_800, TimedEvent::note_off(0, t, 0, 1, 69))];
    let ends = [
        ("key-up", TimedEvent::note_off(0, device, 0, 1, 69)),
        ("All Notes Off", TimedEvent::new(0, device, 0, EventKind::Control { cc: 123, value: 0.0 })),
        ("cancellation", TimedEvent::new(0, device, 0, EventKind::AllNotesOff { source: Some(device) })),
    ];
    for (what, end) in ends {
        let live = run(&mut sampler(looped.clone(), sine_asset()), 96_000, 256, &[(0, TimedEvent::note_on(0, device, 0, 1, 69, 1.0)), (4_800, end)]);
        let played = run(&mut sampler(looped.clone(), sine_asset()), 96_000, 256, &replay);
        assert!(rms(&live[1_000..4_000]) > 0.05, "{what}: it sounds");
        assert!(rms(&live[20_000..]) < 0.002, "{what}: live, it ends at its note end");
        assert!(rms(&played[20_000..]) < 0.002, "{what}: replayed, it ends at the saved note end");
        assert_eq!(live, played, "{what}: replay sounds as it was heard");
    }
    // a one-shot that does not loop plays out, live and in replay alike
    let plain = SamplerPatch { one_shot: true, root_pitch: 69, ..SamplerPatch::default() };
    let live =
        run(&mut sampler(plain.clone(), sine_asset()), 24_000, 256, &[(0, TimedEvent::note_on(0, device, 0, 1, 69, 1.0)), (1_000, TimedEvent::note_off(0, device, 0, 1, 69))]);
    let played = run(&mut sampler(plain, sine_asset()), 24_000, 256, &[(0, TimedEvent::note_on(0, t, 0, 1, 69, 1.0)), (1_000, TimedEvent::note_off(0, t, 0, 1, 69))]);
    assert!(rms(&live[8_000..20_000]) > 0.05, "a one-shot plays out");
    assert_eq!(live, played);
}

/// Review 6366749168 (3): a choke ends a note whatever holds it (the pedal, a one-shot sample),
/// in the sample instrument and the SoundFont player alike; a note-off under the pedal does not.
#[test]
fn a_choke_ends_a_note_the_pedal_holds() {
    let pedal = |at: usize| (at, TimedEvent::new(0, EventSource::TypingKeyboard, 0, EventKind::Control { cc: 64, value: 1.0 }));
    let choke = TimedEvent::new(0, EventSource::TypingKeyboard, 0, EventKind::NoteChoke { note_id: 1, pitch: 69 });
    let looped = SamplerPatch {
        root_pitch: 69,
        loop_mode: rawdawg_sampler::sampler::LoopMode::Forward,
        loop_start: 0.1,
        loop_end: 0.9,
        env: rawdawg_dsp::envelope::AdsrParams { attack_s: 0.0, decay_s: 0.0, sustain: 1.0, release_s: 0.02 },
        ..SamplerPatch::default()
    };
    let one_shot = SamplerPatch { one_shot: true, loop_mode: rawdawg_sampler::sampler::LoopMode::Off, ..looped.clone() };
    for patch in [looped, one_shot] {
        let held = run(&mut sampler(patch.clone(), sine_asset()), 24_000, 256, &[pedal(0), (0, on(1, 69)), (2000, off(1, 69))]);
        assert!(rms(&held[8000..10_000]) > 0.1, "the pedal holds a note-off ({patch:?})");
        let cut = run(&mut sampler(patch.clone(), sine_asset()), 24_000, 256, &[pedal(0), (0, on(1, 69)), (2000, choke)]);
        assert_eq!(peak(&cut[6000..]), 0.0, "a choke ends it ({patch:?})");
    }
    let sf2 = || {
        let mut p = Sf2Player::new(Sf2Patch::default(), Some(fixture_font()));
        p.prepare(&PrepareSpec::new(SR, 256, BusLayout::Stereo)).unwrap();
        p
    };
    let held = run(&mut sf2(), 48_000, 256, &[pedal(0), (0, on(1, 69)), (2000, off(1, 69))]);
    assert!(rms(&held[20_000..24_000]) > 0.05, "the pedal holds a SoundFont note-off");
    let cut = run(&mut sf2(), 48_000, 256, &[pedal(0), (0, on(1, 69)), (2000, choke)]);
    assert!(rms(&cut[40_000..]) < rms(&held[40_000..]) * 0.1, "a choke ends the SoundFont note");
    // a choke of every note on the key (they take it whole, review 6405504064) ends it too
    let any = TimedEvent::new(0, EventSource::TypingKeyboard, 0, EventKind::NoteChoke { note_id: rawdawg_types::events::any_note_id(69), pitch: 69 });
    let looped = SamplerPatch { root_pitch: 69, loop_mode: rawdawg_sampler::sampler::LoopMode::Forward, loop_start: 0.1, loop_end: 0.9, ..SamplerPatch::default() };
    let cut = run(&mut sampler(looped, sine_asset()), 24_000, 256, &[pedal(0), (0, on(1, 69)), (2000, any)]);
    assert_eq!(peak(&cut[12_000..]), 0.0, "a wildcard choke ends the sample note");
    let cut = run(&mut sf2(), 48_000, 256, &[pedal(0), (0, on(1, 69)), (2000, any)]);
    assert!(rms(&cut[40_000..]) < rms(&held[40_000..]) * 0.1, "a wildcard choke ends the SoundFont note");
}

/// [`fixture_font`]'s A4 and A5, with a release of two seconds.
fn ringing_font() -> Arc<sf2::SoundFont> {
    let release = vec![(Gen::ReleaseVolEnv as u16, 1200)];
    let bytes = sf2::build_fixture(
        "Ringing",
        0,
        0,
        &[
            FixtureSample { name: "a4", data: sine_i16(44_100, 100), rate: 44_100, root: 69, loop_start: 100, loop_end: 44_000 },
            FixtureSample { name: "a5", data: sine_i16(22_050, 50), rate: 44_100, root: 81, loop_start: 50, loop_end: 22_000 },
        ],
        &[
            FixtureZone { sample: 0, key_lo: 0, key_hi: 75, vel_lo: 0, vel_hi: 127, loop_mode: 1, extra: release.clone() },
            FixtureZone { sample: 1, key_lo: 76, key_hi: 127, vel_lo: 0, vel_hi: 127, loop_mode: 1, extra: release },
        ],
    );
    Arc::new(sf2::parse(&bytes).unwrap())
}

/// A drum kit whose keys each play a left and a right layer, with their own pitch and exclusive
/// class, and a release of two seconds: (key, sine period in frames, class of the left layer, class of the right layer).
fn stereo_kit(keys: &[(u8, usize, i16, i16)]) -> Arc<sf2::SoundFont> {
    let samples: Vec<FixtureSample> =
        keys.iter().map(|&(key, period, ..)| FixtureSample { name: "hit", data: sine_i16(44_100, period), rate: 44_100, root: key, loop_start: 0, loop_end: 44_100 }).collect();
    let mut zones = Vec::new();
    for (i, &(key, _, left, right)) in keys.iter().enumerate() {
        for (pan, class) in [(-500, left), (500, right)] {
            let extra = vec![(Gen::Pan as u16, pan), (Gen::ExclusiveClass as u16, class), (Gen::ReleaseVolEnv as u16, 1200)];
            zones.push(FixtureZone { sample: i as u16, key_lo: key, key_hi: key, vel_lo: 0, vel_hi: 127, loop_mode: 1, extra });
        }
    }
    Arc::new(sf2::parse(&sf2::build_fixture("Kit", 0, 0, &samples, &zones)).unwrap())
}

/// A preset gives each of its instruments the keys and velocities it plays, within the
/// instrument's own.
#[test]
fn a_presets_zones_choose_the_instruments_by_key_and_velocity() {
    // the fixture's preset plays one instrument: A4 and A5 at a velocity of 64 and more, another
    // sample below it. Here two zones play it, each over a part of the keyboard or of the velocities
    let range = |lo: u8, hi: u8| i16::from_le_bytes([lo, hi]);
    let layers = |zones: &[&[(Gen, i16)]], pitch: u8, velocity: f32| {
        let mut font = (*fixture_font()).clone();
        let zone = font.presets[0].zones[0].clone();
        font.presets[0].zones = zones
            .iter()
            .map(|ranges| {
                let mut z = zone.clone();
                z.generators.retain(|(g, _)| *g != Gen::KeyRange as u16 && *g != Gen::VelRange as u16);
                z.generators.extend(ranges.iter().map(|(g, v)| (*g as u16, *v)));
                z
            })
            .collect();
        let mut p = Sf2Player::new(Sf2Patch::default(), Some(Arc::new(font)));
        p.prepare(&PrepareSpec::new(SR, 256, BusLayout::Stereo)).unwrap();
        run(&mut p, 256, 256, &[(0, TimedEvent::note_on(0, EventSource::TypingKeyboard, 0, 1, pitch, velocity))]);
        (p.active_voice_count(), p.unmapped_notes)
    };
    // keys 0 to 60, and 60 to 72: one plays below the overlap, two in it, none above
    let keys: &[&[(Gen, i16)]] = &[&[(Gen::KeyRange, range(0, 60))], &[(Gen::KeyRange, range(60, 72))]];
    assert_eq!([0, 59, 60, 61, 72, 73, 127].map(|k| layers(keys, k, 1.0)), [(1, 0), (1, 0), (2, 0), (1, 0), (1, 0), (0, 1), (0, 1)]);
    // velocities 80 to 100, and 100 to 127
    let velocities: &[&[(Gen, i16)]] = &[&[(Gen::VelRange, range(80, 100))], &[(Gen::VelRange, range(100, 127))]];
    assert_eq!([1, 79, 80, 100, 101, 127].map(|v| layers(velocities, 69, v as f32 / 127.0)), [(0, 1), (0, 1), (1, 0), (2, 0), (1, 0), (1, 0)]);
}

/// Issue #164: every note-on allocated its list of layers on the audio thread.
#[test]
fn the_sf2_player_allocates_nothing_whatever_it_is_sent() {
    // twelve layers on one key, of an exclusive class; the keys below play one, those above none
    let layer = |key_lo, key_hi, class| FixtureZone {
        sample: 0,
        key_lo,
        key_hi,
        vel_lo: 0,
        vel_hi: 127,
        loop_mode: 1,
        extra: vec![(Gen::ExclusiveClass as u16, class), (Gen::ReleaseVolEnv as u16, 1200)],
    };
    let zones: Vec<FixtureZone> = (0..12).map(|_| layer(69, 69, 1)).chain([layer(0, 68, 0)]).collect();
    let sample = FixtureSample { name: "a4", data: sine_i16(44_100, 100), rate: 44_100, root: 69, loop_start: 100, loop_end: 44_000 };
    let font = Arc::new(sf2::parse(&sf2::build_fixture("Layers", 0, 0, &[sample], &zones)).unwrap());
    let key = EventSource::TypingKeyboard;
    let ev = |kind| TimedEvent::new(0, key, 0, kind);
    let cc = |cc, value| ev(EventKind::Control { cc, value });
    let param = |id, value| ev(EventKind::Param { id: rawdawg_types::ParamId(id), value });
    use rawdawg_sampler::sf2_player::{P_BEND, P_GAIN, P_PRESET};
    // (more voices than one note's layers, and fewer)
    for (max_voices, layers) in [(32, 12), (4, 8)] {
        let mut p = Sf2Player::new(Sf2Patch { max_voices, ..Sf2Patch::default() }, Some(font.clone()));
        p.prepare(&PrepareSpec::new(SR, 256, BusLayout::Stereo)).unwrap();
        let (mut l, mut r) = ([0.0f32; 256], [0.0f32; 256]);
        let transport = TransportView::stopped(SR);
        // (every step plays a block of its own, and says which one allocated)
        let steps: [(&str, Vec<TimedEvent>); 12] = [
            ("nothing", vec![]),
            ("a note of many layers", vec![on(1, 69)]),
            ("the same key again, which ends them", vec![on(2, 69)]),
            ("notes of one layer", vec![on(3, 60), on(4, 64)]),
            ("a key with no zone", vec![on(5, 100)]),
            ("its release, a choke", vec![off(3, 60), ev(EventKind::NoteChoke { note_id: 4, pitch: 64 })]),
            ("the pedal, and a release under it", vec![cc(64, 1.0), off(2, 69), cc(64, 0.0)]),
            ("bend and parameters", vec![ev(EventKind::PitchBend { value: 0.5 }), param(P_GAIN, 0.5), param(P_BEND, 0.5), param(P_PRESET, 1.0)]),
            ("a program the font does not have", vec![on(6, 69)]),
            ("All Notes Off, All Sound Off, Reset All Controllers", vec![cc(123, 0.0), on(7, 69), cc(120, 0.0), cc(121, 0.0)]),
            ("the engine's cancellations", vec![on(8, 69), ev(EventKind::AllNotesOff { source: Some(key) }), on(9, 69), ev(EventKind::AllNotesOff { source: None })]),
            ("a reset, and a last note", vec![ev(EventKind::Reset), on(10, 69)]),
        ];
        for (what, events) in &steps {
            let (_, allocs) = measure_rt(|| {
                let mut outs: [&mut [f32]; 2] = [&mut l, &mut r];
                p.process(&mut ProcessContext { audio: AudioBlock::output_only(256, &mut outs), events, transport: &transport });
            });
            assert_eq!(allocs, 0, "{max_voices} voices, {what}");
        }
        assert_eq!(p.unmapped_notes, 1);
        assert_eq!(p.active_voice_count(), layers, "{max_voices} voices: the last note's layers");
        assert!(peak(&l) > 0.05, "and they sound");
    }
}

/// Issue #160: each layer of a note ended the ones before it when they share an exclusive class,
/// so a stereo hi-hat sounded on one side only.
#[test]
fn the_layers_of_a_note_sound_together_and_end_the_other_notes_of_their_class() {
    let play = |kit: &[(u8, usize, i16, i16)], events: &[(usize, TimedEvent)]| {
        let mut p = Sf2Player::new(Sf2Patch::default(), Some(stereo_kit(kit)));
        p.prepare(&PrepareSpec::new(SR, 256, BusLayout::Stereo)).unwrap();
        run_stereo(&mut p, 24_000, 256, events)
    };
    // the two samples' pitches: 44,100 / 100 and 44,100 / 50
    let (first, second) = (441.0, 882.0);
    // one hit alone sounds as it does with no class, on both sides
    let hit = [(0, on(1, 46))];
    let plain = play(&[(46, 100, 0, 0)], &hit);
    assert!(peak(&plain.0) > 0.1 && peak(&plain.1) > 0.1);
    assert!(play(&[(46, 100, 1, 1)], &hit) == plain, "a stereo hit with a class sounds on both sides");
    // a second hit of the class ends the first on both sides, and sounds on both
    let hits = [(0, on(1, 46)), (12_000, on(2, 42))];
    for (what, kit, left_ends, right_ends) in [
        ("one class", [(46, 100, 1, 1), (42, 50, 1, 1)], true, true),
        ("no class", [(46, 100, 0, 0), (42, 50, 0, 0)], false, false),
        ("another class", [(46, 100, 1, 1), (42, 50, 2, 2)], false, false),
        ("a class and none", [(46, 100, 1, 1), (42, 50, 0, 0)], false, false),
        ("none and a class", [(46, 100, 0, 0), (42, 50, 1, 1)], false, false),
        ("a class in each layer", [(46, 100, 1, 2), (42, 50, 2, 1)], true, true),
        ("the first layer's class", [(46, 100, 1, 2), (42, 50, 1, 3)], true, false),
        ("the last layer's class", [(46, 100, 1, 2), (42, 50, 3, 2)], false, true),
    ] {
        let (left, right) = play(&kit, &hits);
        for (side, buf, ends) in [("left", &left, left_ends), ("right", &right, right_ends)] {
            assert!(tone(&buf[2_000..11_000], first) > 0.1, "{what}, {side}: the first hit");
            assert!(tone(&buf[14_000..], second) > 0.1, "{what}, {side}: the second hit");
            assert_eq!(tone(&buf[14_000..], first) < 0.005, ends, "{what}, {side}: the first after the second: {}", tone(&buf[14_000..], first));
        }
    }
    // the same key again: the new hit replaces the old one, and both its layers sound
    let (left, right) = play(&[(46, 100, 1, 1)], &[(0, on(1, 46)), (12_000, on(2, 46))]);
    for buf in [left, right] {
        let (before, after) = (tone(&buf[2_000..11_000], first), tone(&buf[14_000..], first));
        assert!((after / before - 1.0).abs() < 0.05, "one hit sounds: {before}, then {after}");
    }
}

#[test]
fn a_choke_stops_a_note_at_once_held_or_ringing_and_only_its_senders() {
    // review 6426295402: a choke stops the note with no release, held or after its key-up, in the
    // sampler and the SoundFont player. Two MIDI devices sharing a voice slot (0 and 27) each
    // play a note with note id 1: device 0's choke leaves device 27's
    let (a, b) = (EventSource::MidiDevice(0), EventSource::MidiDevice(27));
    let choke = |src, pitch| TimedEvent::new(0, src, 0, EventKind::NoteChoke { note_id: 1, pitch });
    let long = rawdawg_dsp::envelope::AdsrParams { attack_s: 0.0, decay_s: 0.0, sustain: 1.0, release_s: 2.0 };
    for after_key_up in [false, true] {
        let mut events = vec![(0, TimedEvent::note_on(0, a, 0, 1, 69, 1.0)), (0, TimedEvent::note_on(0, b, 0, 1, 81, 1.0))];
        if after_key_up {
            events.push((2_400, TimedEvent::note_off(0, a, 0, 1, 69)));
        }
        events.push((4_800, choke(a, 69)));
        let patch = SamplerPatch { root_pitch: 69, env: long, loop_mode: rawdawg_sampler::sampler::LoopMode::Forward, ..SamplerPatch::default() };
        let mut s = sampler(patch, sine_asset());
        let buf = run(&mut s, 12_000, 256, &events);
        assert!(tone(&buf[3_000..4_600], 440.0) > 0.05, "sampler, after key-up {after_key_up}: A4 sounds before the choke");
        assert!(tone(&buf[5_400..9_000], 440.0) < 0.002, "sampler, after key-up {after_key_up}: the choke stopped A4 at once: {}", tone(&buf[5_400..9_000], 440.0));
        assert!(tone(&buf[5_400..9_000], 880.0) > 0.05, "sampler, after key-up {after_key_up}: device 27's A5 plays on");
        // (the SoundFont player against the same notes with no choke: its A4 is all that differs)
        let sf2 = |events: &[(usize, TimedEvent)]| {
            let mut p = Sf2Player::new(Sf2Patch::default(), Some(ringing_font()));
            p.prepare(&PrepareSpec::new(SR, 256, BusLayout::Stereo)).unwrap();
            run(&mut p, 12_000, 256, events)
        };
        let (cut, kept) = (sf2(&events), sf2(&events[..events.len() - 1]));
        let a4 = |buf: &[f32]| tone(&buf[5_400..9_000], 441.0);
        assert!(a4(&kept) > 0.01, "sf2, after key-up {after_key_up}: A4 sounds there with no choke: {}", a4(&kept));
        assert!(a4(&cut) < 0.2 * a4(&kept), "sf2, after key-up {after_key_up}: the choke stopped A4 at once: {} of {}", a4(&cut), a4(&kept));
        assert!(tone(&cut[5_400..9_000], 882.0) > 0.01, "sf2, after key-up {after_key_up}: device 27's A5 plays on");
    }
    // both devices on A4 with note id 1: device 0's choke leaves device 27's, half the level
    let both = [(0, TimedEvent::note_on(0, a, 0, 1, 69, 1.0)), (0, TimedEvent::note_on(0, b, 0, 1, 69, 1.0)), (4_800, choke(a, 69))];
    let patch = SamplerPatch { root_pitch: 69, env: long, loop_mode: rawdawg_sampler::sampler::LoopMode::Forward, ..SamplerPatch::default() };
    let level = |events: &[(usize, TimedEvent)]| tone(&run(&mut sampler(patch.clone(), sine_asset()), 12_000, 256, events)[5_400..9_000], 440.0);
    let (cut, kept) = (level(&both), level(&both[..2]));
    assert!((0.3..0.7).contains(&(cut / kept)), "sampler: one of the two A4s left: {cut} of {kept}");
    let level = |events: &[(usize, TimedEvent)]| {
        let mut p = Sf2Player::new(Sf2Patch::default(), Some(ringing_font()));
        p.prepare(&PrepareSpec::new(SR, 256, BusLayout::Stereo)).unwrap();
        tone(&run(&mut p, 12_000, 256, events)[5_400..9_000], 441.0)
    };
    let (cut, kept) = (level(&both), level(&both[..2]));
    assert!((0.3..0.7).contains(&(cut / kept)), "sf2: one of the two A4s left: {cut} of {kept}");
}
