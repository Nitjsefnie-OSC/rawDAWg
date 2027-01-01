//! Switching an insert off and on (CORE-05, FX-02; issue #154): an effect that was bypassed comes
//! back silent, whatever it still held, and neither switch clicks or leaves a gap.

use rawdawg_audio_engine::commands::EngineCommand;
use rawdawg_audio_engine::engine::{Engine, EngineHandle};
use rawdawg_audio_engine::externals::{ExternalPlugins, PluginRole};
use rawdawg_audio_engine::plan::compile_with;
use rawdawg_dsp::math::peak;
use rawdawg_dsp::processor::{PrepareError, PrepareSpec, ProcessContext, Processor, Tail};
use rawdawg_effects::{delay, granular, spectral, testfx};
use rawdawg_project::{Instance, PluginFormat, Project};
use rawdawg_rt::alloc_guard::{GuardAllocator, measure_rt};
use rawdawg_types::events::{EventSource, TimedEvent};
use rawdawg_types::limits::EngineLimits;
use rawdawg_types::units::SampleRate;
use rawdawg_types::{InstanceId, ParamDescriptor, ParamId};
use std::collections::HashMap;

#[global_allocator]
static GUARD: GuardAllocator = GuardAllocator;

const BLOCK: usize = 256;
const SECOND: usize = 48_000;
/// Blocks a switch takes to fade (10 ms), and one more.
const FADE: usize = 3 * BLOCK;

/// A hosted effect: its audio half moves from plan to plan, as a CLAP or VST3 plugin's does.
struct Hosted {
    audio: Option<Box<dyn Processor>>,
}

impl Processor for Hosted {
    fn type_id(&self) -> &'static str {
        "clap:test.delay"
    }
    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }
    fn carries_live_state(&self) -> bool {
        true
    }
    fn migrate_from(&mut self, old: &mut dyn Processor) {
        if let Some(old) = old.as_any_mut().downcast_mut::<Hosted>() {
            std::mem::swap(&mut self.audio, &mut old.audio);
        }
    }
    fn descriptors(&self) -> &'static [ParamDescriptor] {
        self.audio.as_ref().map_or(&[], |a| a.descriptors())
    }
    fn prepare(&mut self, _: &PrepareSpec) -> Result<(), PrepareError> {
        Ok(())
    }
    fn process(&mut self, ctx: &mut ProcessContext<'_>) {
        self.audio.as_mut().expect("the running half").process(ctx);
    }
    fn reset(&mut self) {
        panic!("a reset forgets the parameter writes that wait for the next block");
    }
    fn silence(&mut self) {
        self.audio.as_mut().expect("the running half").reset();
    }
    fn tail(&self) -> Tail {
        self.audio.as_ref().map_or(Tail::Unknown, |a| a.tail())
    }
    fn param(&self, id: ParamId) -> Option<f32> {
        self.audio.as_ref()?.param(id)
    }
    fn set_param(&mut self, id: ParamId, normalized: f32) -> bool {
        self.audio.as_mut().is_some_and(|a| a.set_param(id, normalized))
    }
    fn save_state(&self) -> Vec<u8> {
        vec![]
    }
    fn load_state(&mut self, _: &[u8]) -> Result<(), String> {
        Ok(())
    }
}

struct Host;

impl ExternalPlugins for Host {
    fn instantiate(&mut self, inst: &Instance, _: PluginRole, spec: &PrepareSpec) -> Result<Option<Box<dyn Processor>>, String> {
        let mut audio = rawdawg_effects::make_effect(inst.type_id.as_str(), Some(inst.state.to_string().as_bytes()))?;
        audio.prepare(spec).map_err(|e| e.to_string())?;
        Ok(Some(Box::new(Hosted { audio: Some(audio) })))
    }
}

/// The engine playing one channel (a sine) through one insert of the master.
struct Rig {
    project: Project,
    engine: Engine,
    handle: EngineHandle,
    live: HashMap<InstanceId, u64>,
    revision: u64,
}

impl Rig {
    fn new(insert: Instance) -> Self {
        use rawdawg_synthesizer::{Patch, patch::Layer};
        let sine = Patch { layers: vec![Layer::basic(rawdawg_dsp::oscillator::BasicWave::Sine)], ..Patch::default() };
        let mut project = Project::new_default("Bypass", serde_json::to_value(&sine).unwrap());
        let master = project.mixer.master_id;
        project.mixer_channel_mut(master).unwrap().inserts = vec![insert];
        Self::of(project)
    }
    /// (two rigs of one project sound the same: the synth's phases come from its ids)
    fn of(project: Project) -> Self {
        let (engine, handle) = Engine::new(SampleRate(SECOND as u32), BLOCK, &EngineLimits::DEFAULT);
        let mut rig = Self { project, engine, handle, live: HashMap::new(), revision: 0 };
        rig.publish();
        rig
    }
    fn insert(&mut self) -> &mut Instance {
        let master = self.project.mixer.master_id;
        &mut self.project.mixer_channel_mut(master).unwrap().inserts[0]
    }
    fn publish(&mut self) {
        self.revision += 1;
        let out = compile_with(&self.project, self.revision, BLOCK, &EngineLimits::DEFAULT, &self.live, &rawdawg_audio_engine::NoAssets, &mut Host).unwrap();
        self.live = out.fingerprints;
        self.handle.collect_retired();
        assert!(self.handle.publish_plan(out.plan).is_ok());
    }
    /// The On/Bypassed button.
    fn switch(&mut self, on: bool) {
        self.insert().bypass = !on;
        self.publish();
    }
    fn note(&mut self, down: bool) {
        let channel = self.project.channels[0].id;
        let (source, key) = (EventSource::TypingKeyboard, 57);
        let event = if down { TimedEvent::note_on(0, source, 0, 1, key, 0.5) } else { TimedEvent::note_off(0, source, 0, 1, key) };
        assert!(self.handle.send(EngineCommand::Live { channel, event }).is_ok());
    }
    fn set(&mut self, id: u32, value: f32) {
        let instance = self.insert().id;
        assert!(self.handle.send(EngineCommand::Param { instance, id: ParamId(id), value }).is_ok());
    }
    fn param(&mut self, id: u32) -> f32 {
        let instance = self.insert().id;
        self.engine.plan().processor_of(instance).unwrap().0.param(ParamId(id)).unwrap()
    }
    /// The next `frames` (whole blocks) of the left output, rendered without allocating.
    fn play(&mut self, frames: usize) -> Vec<f32> {
        let mut out = Vec::with_capacity(frames + BLOCK);
        let (mut l, mut r) = ([0.0f32; BLOCK], [0.0f32; BLOCK]);
        while out.len() < frames {
            let ((), allocations) = measure_rt(|| self.engine.render_block(&mut l, &mut r));
            assert_eq!(allocations, 0, "the audio thread allocates nothing");
            out.extend_from_slice(&l);
        }
        out
    }
}

/// 300 ms echoes that last: half dry, half echoes at `mix` 0.5.
fn echoes(mix: f32) -> Instance {
    let time = delay_descriptor(delay::P_TIME).to_normalized(300.0);
    Instance::native(delay::TYPE_ID, serde_json::json!({ "version": 1, "params": { "time": time, "feedback": 1.0, "mix": mix } }))
}

fn hosted_echoes() -> Instance {
    Instance { format: PluginFormat::Clap, ..echoes(0.5) }
}

fn delay_descriptor(id: u32) -> ParamDescriptor {
    let d = rawdawg_effects::make_effect(delay::TYPE_ID, None).unwrap();
    *d.descriptors().iter().find(|d| d.id.0 == id).unwrap()
}

fn biggest_step(x: &[f32]) -> f32 {
    x.windows(2).fold(0.0, |m, w| m.max((w[1] - w[0]).abs()))
}

/// The steps of the issue: a short note into long echoes, bypassed while they ring, and on again
/// seconds later with nothing playing. The echoes from back then are not heard.
#[test]
fn an_effect_turned_on_again_does_not_play_the_echoes_it_held() {
    for insert in [echoes(0.5), hosted_echoes()] {
        let what = format!("{:?}", insert.format);
        let mut rig = Rig::new(insert);
        rig.note(true);
        rig.play(SECOND / 4);
        rig.note(false);
        rig.play(SECOND);
        assert!(peak(&rig.play(SECOND)) > 0.02, "{what}: the echoes ring");
        rig.switch(false);
        rig.play(FADE);
        assert!(peak(&rig.play(3 * SECOND)) < 1e-6, "{what}: bypassed");
        rig.switch(true);
        assert!(peak(&rig.play(2 * SECOND)) < 1e-6, "{what}: on again, with nothing playing");
        // and it works: new notes echo
        rig.note(true);
        rig.play(SECOND / 4);
        rig.note(false);
        rig.play(SECOND);
        assert!(peak(&rig.play(SECOND)) > 0.02, "{what}: new echoes ring");
    }
}

/// Off and on again before the fade has ended: the effect was never out of use, so its echoes go
/// on where they were.
#[test]
fn a_quick_off_and_on_keeps_the_echoes() {
    for insert in [echoes(0.5), hosted_echoes()] {
        let what = format!("{:?}", insert.format);
        let project = Rig::new(insert).project;
        let echoes = |quick: bool| {
            let mut rig = Rig::of(project.clone());
            rig.note(true);
            rig.play(SECOND / 4);
            rig.note(false);
            rig.play(SECOND);
            if quick {
                rig.switch(false);
                rig.play(BLOCK);
                rig.switch(true);
            } else {
                rig.play(BLOCK);
            }
            rig.play(FADE);
            rig.play(SECOND)
        };
        let (kept, whole) = (echoes(true), echoes(false));
        assert!(peak(&whole) > 0.02);
        let off = kept.iter().zip(&whole).fold(0.0f32, |m, (a, b)| m.max((a - b).abs()));
        assert!(off < 1e-5, "{what}: the same echoes, {off} apart");
    }
}

/// A held note through a delay that lets only its echoes through: bypassed, the note itself is
/// heard, and on again nothing for 300 ms. Both are fades: no step is bigger than the note's own.
#[test]
fn neither_switch_clicks() {
    let mut rig = Rig::new(echoes(1.0));
    rig.set(delay::P_FEEDBACK, 0.0);
    rig.note(true);
    rig.play(2 * SECOND);
    let steady = rig.play(SECOND);
    let (level, step) = (peak(&steady), biggest_step(&steady));
    assert!(level > 0.05, "{level}");
    // the blocks around each switch, at several places of the wave
    for i in 0..8 {
        let mut around = rig.play(BLOCK * (1 + i % 3));
        rig.switch(false);
        around.extend(rig.play(SECOND / 2));
        rig.switch(true);
        around.extend(rig.play(SECOND));
        let worst = biggest_step(&around);
        // (the echoes and the note may be out of step: both at once are twice the note)
        assert!(worst < 2.0 * step, "switch {i}: a step of {worst}, the note's are {step}");
        assert!(peak(&around[SECOND / 4..SECOND / 2]) > 0.9 * level, "bypassed, the note is heard");
    }
}

/// An effect with latency gives its first sound that much later: the signal it processes stays
/// until then. These two only delay (the limiter, which has no wet/dry, far below its ceiling), so
/// switching them is not heard at all.
#[test]
fn an_effect_with_latency_leaves_no_gap_when_it_is_turned_on() {
    let limiter = Instance::native(rawdawg_effects::dynamics::limiter::TYPE_ID, serde_json::json!({ "version": 1, "params": {} }));
    let delays = Instance::native(testfx::TYPE_ID, serde_json::json!({ "version": 1, "params": { "latency": 1.0 } }));
    for insert in [limiter, delays] {
        switching_is_not_heard(insert);
    }
}

fn switching_is_not_heard(insert: Instance) {
    let what = insert.type_id.as_str().to_owned();
    let mut rig = Rig::new(insert);
    rig.play(BLOCK);
    assert!(rig.engine.plan().mixer.iter().flat_map(|m| &m.inserts).all(|i| i.latency > 0), "{what}");
    let project = rig.project;
    let played = |switches: bool| {
        let mut rig = Rig::of(project.clone());
        rig.note(true);
        let mut out = rig.play(SECOND);
        // off and on after a rest, off again while it waits for its first sound, on, and quickly
        for (on, frames) in [(false, SECOND / 2), (true, 8 * BLOCK), (false, BLOCK), (true, SECOND / 2), (false, BLOCK), (true, SECOND / 2)] {
            if switches {
                rig.switch(on);
            }
            out.extend(rig.play(frames));
        }
        out
    };
    let (switched, steady) = (played(true), played(false));
    assert!(peak(&steady) > 0.05);
    let (at, off) = switched.iter().zip(&steady).map(|(a, b)| (a - b).abs()).enumerate().fold((0, 0.0f32), |m, x| if x.1 > m.1 { x } else { m });
    assert!(off < 1e-5, "{what}: {off} apart at frame {at}");
}

/// What was set while the effect was bypassed (automation, a mapped controller) is what it has
/// when it is on again, though the project does not say so; so is a change sent just before the
/// switch, which reaches the engine after it.
#[test]
fn an_effect_turned_on_again_has_the_parameters_set_meanwhile() {
    for insert in [echoes(0.5), hosted_echoes()] {
        let what = format!("{:?}", insert.format);
        let mut rig = Rig::new(insert);
        rig.play(BLOCK);
        rig.switch(false);
        rig.play(FADE);
        rig.set(delay::P_MIX, 0.25);
        rig.play(BLOCK);
        assert_eq!(rig.param(delay::P_MIX), 0.25, "{what}: bypassed");
        rig.set(delay::P_DAMP, 0.125);
        rig.switch(true);
        rig.play(BLOCK);
        assert_eq!((rig.param(delay::P_MIX), rig.param(delay::P_DAMP)), (0.25, 0.125), "{what}: on again");
    }
}

/// What Freeze holds is the effect, not a leftover: it is there when the effect is on again
/// (review 6582579920). Once Freeze was switched off meanwhile, what it held is old sound.
#[test]
fn a_frozen_sound_stays_through_a_bypass() {
    for (type_id, freeze) in [(granular::TYPE_ID, granular::P_FREEZE), (spectral::TYPE_ID, spectral::P_FREEZE)] {
        for format in [PluginFormat::Native, PluginFormat::Clap] {
            for thawed in [false, true] {
                let what = format!("{type_id} {format:?}, switched off meanwhile {thawed}");
                let insert = Instance::native(type_id, serde_json::json!({ "version": 1, "params": {} }));
                let mut rig = Rig::new(Instance { format, ..insert });
                rig.note(true);
                rig.play(2 * SECOND);
                rig.set(freeze, 1.0);
                rig.note(false);
                rig.play(2 * SECOND);
                let frozen = peak(&rig.play(SECOND));
                assert!(frozen > 0.01, "{what}: {frozen}");
                rig.switch(false);
                rig.play(FADE);
                assert!(peak(&rig.play(SECOND)) < 1e-6, "{what}: bypassed");
                if thawed {
                    rig.set(freeze, 0.0);
                    rig.play(BLOCK);
                }
                rig.switch(true);
                rig.play(SECOND / 2);
                let level = peak(&rig.play(SECOND));
                if thawed {
                    assert!(level < 1e-6, "{what}: {level}, {frozen} before");
                } else {
                    assert!(level > 0.5 * frozen, "{what}: {level}, {frozen} before");
                }
            }
        }
    }
}

/// Every effect we have, its sound cut by a bypass and turned on again in silence.
#[test]
fn every_effect_comes_back_silent() {
    std::thread::scope(|s| {
        for info in &rawdawg_effects::CATALOG {
            s.spawn(move || {
                let mut rig = Rig::new(Instance::native(info.type_id, serde_json::json!({ "version": 1, "params": {} })));
                rig.note(true);
                rig.play(SECOND);
                rig.switch(false);
                rig.note(false);
                rig.play(2 * SECOND);
                rig.switch(true);
                let level = peak(&rig.play(SECOND));
                assert!(level < 1e-6, "{}: {level} on again, with nothing playing", info.name);
            });
        }
    });
}
