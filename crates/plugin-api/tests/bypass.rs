//! The exported effects' Bypass (FX-02, PLUG-01; issue #154): on again, an effect does not play
//! what it held when it was bypassed, and neither switch clicks or leaves a gap.

use rawdawg_dsp::BusLayout;
use rawdawg_dsp::math::peak;
use rawdawg_dsp::processor::{PrepareSpec, Processor, TransportView};
use rawdawg_effects::{delay, granular, spectral, testfx};
use rawdawg_plugin_api::wrap::{EffectWrapper, WRAP_BYPASS};
use rawdawg_rt::alloc_guard::{GuardAllocator, measure_rt};
use rawdawg_types::ParamId;
use rawdawg_types::events::{EventKind, EventSource, TimedEvent};

#[global_allocator]
static GUARD: GuardAllocator = GuardAllocator;

const BLOCK: usize = 256;
const SECOND: usize = 48_000;

/// An effect in its wrapper, as the CLAP and VST3 adapters run it, fed a sine.
struct Rig {
    processor: Box<dyn Processor>,
    wrapper: EffectWrapper,
    frame: usize,
}

impl Rig {
    fn new(type_id: &str, params: serde_json::Value) -> Self {
        let state = serde_json::json!({ "version": 1, "params": params }).to_string();
        let mut processor = rawdawg_effects::make_effect(type_id, Some(state.as_bytes())).unwrap();
        processor.prepare(&PrepareSpec::new(SECOND as f64, BLOCK, BusLayout::Stereo)).unwrap();
        let mut wrapper = EffectWrapper::new(rawdawg_effects::info(type_id).is_some_and(|i| i.has_mix));
        wrapper.prepare(processor.latency_frames(), SECOND as f64, BLOCK, 1.0);
        Self { processor, wrapper, frame: 0 }
    }
    fn switch(&mut self, on: bool) {
        assert!(self.wrapper.apply_param(WRAP_BYPASS, if on { 0.0 } else { 1.0 }));
    }
    /// The next `frames` (whole blocks) of the left output, rendered without allocating.
    fn play(&mut self, frames: usize, level: f32, events: &[TimedEvent]) -> Vec<f32> {
        let transport = TransportView::stopped(SECOND as f64);
        let mut out = Vec::with_capacity(frames + BLOCK);
        while out.len() < frames {
            let mut input = [0.0f32; BLOCK];
            for x in &mut input {
                *x = level * (self.frame as f32 * std::f32::consts::TAU * 220.0 / SECOND as f32).sin();
                self.frame = (self.frame + 1) % SECOND;
            }
            let (mut l, mut r) = ([0.0f32; BLOCK], [0.0f32; BLOCK]);
            let ((), allocations) = measure_rt(|| self.wrapper.process_chunk(self.processor.as_mut(), BLOCK, events, &transport, [&input, &input], None, [&mut l, &mut r]));
            assert_eq!(allocations, 0, "the audio thread allocates nothing");
            out.extend_from_slice(&l);
        }
        out
    }
}

fn echoes(feedback: f32, mix: f32) -> Rig {
    Rig::new(delay::TYPE_ID, serde_json::json!({ "feedback": feedback, "mix": mix }))
}

#[test]
fn every_exported_effect_comes_back_silent() {
    for info in &rawdawg_effects::CATALOG {
        let mut rig = Rig::new(info.type_id, serde_json::json!({}));
        rig.play(SECOND, 0.5, &[]);
        rig.switch(false);
        rig.play(SECOND / 10, 0.0, &[]);
        assert_eq!(peak(&rig.play(SECOND, 0.0, &[])), 0.0, "{}: bypassed", info.name);
        rig.switch(true);
        let level = peak(&rig.play(SECOND, 0.0, &[]));
        assert!(level < 1e-6, "{}: {level} on again, with nothing playing", info.name);
    }
}

/// What Freeze holds is the effect, not a leftover (review 6582579920).
#[test]
fn a_frozen_sound_stays_through_a_bypass() {
    for (type_id, freeze) in [(granular::TYPE_ID, granular::P_FREEZE), (spectral::TYPE_ID, spectral::P_FREEZE)] {
        for thawed in [false, true] {
            let set = |on: f32| [TimedEvent::new(0, EventSource::Host, 0, EventKind::Param { id: ParamId(freeze), value: on })];
            let mut rig = Rig::new(type_id, serde_json::json!({}));
            rig.play(2 * SECOND, 0.5, &[]);
            rig.play(BLOCK, 0.5, &set(1.0));
            rig.play(2 * SECOND, 0.0, &[]);
            let frozen = peak(&rig.play(SECOND, 0.0, &[]));
            assert!(frozen > 0.05, "{type_id}: {frozen}");
            rig.switch(false);
            rig.play(SECOND / 10, 0.0, &[]);
            assert_eq!(peak(&rig.play(SECOND, 0.0, &set(if thawed { 0.0 } else { 1.0 }))), 0.0, "{type_id}: bypassed");
            rig.switch(true);
            rig.play(SECOND / 2, 0.0, &[]);
            let level = peak(&rig.play(SECOND, 0.0, &[]));
            assert!(if thawed { level < 1e-6 } else { level > 0.5 * frozen }, "{type_id}, thawed {thawed}: {level}, {frozen} before");
        }
    }
}

/// A host may stop a plugin that has no tail: until the fade has ended, it still has one, or the
/// old sound would wait in it (review 6582579920).
#[test]
fn a_bypassed_plugin_has_a_tail_until_its_fade_ends() {
    let mut rig = echoes(1.0, 0.5);
    rig.play(SECOND, 0.5, &[]);
    assert_eq!(rig.wrapper.tail_frames(rig.processor.as_ref()), None, "its echoes never end");
    rig.switch(false);
    for left in [480, 480 - BLOCK as u32, 0, 0] {
        assert_eq!(rig.wrapper.tail_frames(rig.processor.as_ref()), Some(left));
        rig.play(BLOCK, 0.0, &[]);
    }
    rig.switch(true);
    assert_eq!(peak(&rig.play(SECOND, 0.0, &[])), 0.0, "stopped then, it comes back silent");
}

#[test]
fn a_quick_off_and_on_keeps_the_echoes_and_a_parameter_set_while_bypassed_stays() {
    let mut rig = echoes(1.0, 0.5);
    rig.play(SECOND / 4, 0.5, &[]);
    rig.play(SECOND, 0.0, &[]);
    rig.switch(false);
    rig.play(BLOCK, 0.0, &[]);
    rig.switch(true);
    assert!(peak(&rig.play(SECOND, 0.0, &[])) > 0.05, "it was never out of use");
    rig.switch(false);
    rig.play(SECOND / 10, 0.0, &[]);
    rig.play(BLOCK, 0.0, &[TimedEvent::new(0, EventSource::Host, 0, EventKind::Param { id: ParamId(delay::P_MIX), value: 0.25 })]);
    rig.switch(true);
    assert_eq!(peak(&rig.play(SECOND, 0.0, &[])), 0.0);
    assert_eq!(rig.processor.param(ParamId(delay::P_MIX)), Some(0.25));
}

#[test]
fn neither_switch_clicks() {
    let mut rig = echoes(0.0, 1.0);
    rig.play(2 * SECOND, 0.5, &[]);
    let step = |x: &[f32]| x.windows(2).fold(0.0f32, |m, w| m.max((w[1] - w[0]).abs()));
    let steady = step(&rig.play(SECOND, 0.5, &[]));
    for i in 0..8 {
        let mut around = rig.play(BLOCK * (1 + i % 3), 0.5, &[]);
        rig.switch(false);
        around.extend(rig.play(SECOND / 2, 0.5, &[]));
        assert!(peak(&around[SECOND / 4..]) > 0.49, "bypassed, the input is heard");
        rig.switch(true);
        around.extend(rig.play(SECOND, 0.5, &[]));
        let worst = step(&around);
        // (the echoes and the input may be out of step: both at once are twice the input)
        assert!(worst < 2.0 * steady, "switch {i}: a step of {worst}, the input's are {steady}");
    }
}

/// An effect that only delays: switching it is not heard, its latency leaves no gap.
#[test]
fn an_effect_with_latency_leaves_no_gap_when_it_is_turned_on() {
    let played = |switches: bool| {
        let mut rig = Rig::new(testfx::TYPE_ID, serde_json::json!({ "latency": 1.0 }));
        assert_eq!(rig.wrapper.latency(), 4096);
        let mut out = rig.play(SECOND, 0.5, &[]);
        for (on, frames) in [(false, SECOND / 2), (true, 8 * BLOCK), (false, BLOCK), (true, SECOND / 2), (false, BLOCK), (true, SECOND / 2)] {
            if switches {
                rig.switch(on);
            }
            out.extend(rig.play(frames, 0.5, &[]));
        }
        out
    };
    let (switched, steady) = (played(true), played(false));
    assert!(peak(&steady) > 0.49);
    let off = switched.iter().zip(&steady).fold(0.0f32, |m, (a, b)| m.max((a - b).abs()));
    assert!(off < 1e-5, "{off} apart");
}

/// A plugin that starts bypassed, or is reset, is there at once: nothing fades.
#[test]
fn a_prepared_or_reset_plugin_is_bypassed_from_its_first_frame() {
    let mut rig = echoes(0.0, 1.0);
    rig.switch(false);
    let input = rig.play(BLOCK, 0.5, &[]);
    assert!(peak(&input[..BLOCK]) > 0.49, "the input, from the first frame");
    rig.switch(true);
    rig.wrapper.reset(1.0);
    rig.processor.reset();
    assert_eq!(peak(&rig.play(BLOCK, 0.5, &[])), 0.0, "only echoes, and none yet");
}
