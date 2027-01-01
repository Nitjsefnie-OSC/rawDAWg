//! Play, a seek, a loop wrap and an edit give every automated parameter the value its curve has at
//! the playhead (CORE-08; issue #157), however many there are and however little room a block has.

use rawdawg_audio_engine::NoAssets;
use rawdawg_audio_engine::commands::{EngineCommand, TransportMode};
use rawdawg_audio_engine::engine::{Engine, EngineHandle, MAX_RESTORED_PARAMS_PER_BLOCK};
use rawdawg_audio_engine::plan::compile;
use rawdawg_dsp::processor::{PrepareError, PrepareSpec, ProcessContext, Processor};
use rawdawg_project::{
    AutomationCurve, AutomationMode, AutomationPoint, AutomationTarget, Clip, ClipContent, Instance, Interpolation, Lane, LoopRange, MixerChannel, Note, Project, Track,
};
use rawdawg_rt::alloc_guard::{GuardAllocator, measure_rt};
use rawdawg_types::events::EventKind;
use rawdawg_types::limits::EngineLimits;
use rawdawg_types::units::{Db, Pan, SampleRate, Tick};
use rawdawg_types::{ChannelId, ClipId, CurveId, InstanceId, MixerChannelId, NoteId, ParamId, PointId, TrackId};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

#[global_allocator]
static GUARD: GuardAllocator = GuardAllocator;

const BLOCK: usize = 256;
/// Frames in a tick at 120 BPM and 48 kHz.
const TICK: i64 = 25;
const LATENCY: u32 = 4096;
/// A bar and a half: the pattern's length.
const LENGTH: i64 = 5760;
/// The song's loop: it starts amid the curves.
const LOOP: (i64, i64) = (1500, 5600);

/// What a processor was given: the parameters as they are now, how often one was written in the
/// last block, and the notes started.
#[derive(Default)]
struct Given {
    params: Vec<Option<f32>>,
    written: usize,
    notes: usize,
}

struct Spy(Arc<Mutex<Given>>);

impl Processor for Spy {
    fn type_id(&self) -> &'static str {
        "test.param_spy"
    }
    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }
    fn descriptors(&self) -> &'static [rawdawg_types::params::ParamDescriptor] {
        &[]
    }
    fn prepare(&mut self, _spec: &PrepareSpec) -> Result<(), PrepareError> {
        Ok(())
    }
    fn process(&mut self, ctx: &mut ProcessContext<'_>) {
        let mut given = self.0.lock().unwrap();
        given.written = 0;
        for e in ctx.events {
            match e.kind {
                EventKind::Param { id, value } => {
                    given.params[id.0 as usize] = Some(value);
                    given.written += 1;
                }
                EventKind::NoteOn { .. } => given.notes += 1,
                _ => {}
            }
        }
    }
    fn reset(&mut self) {}
    fn param(&self, _id: ParamId) -> Option<f32> {
        None
    }
    fn set_param(&mut self, _id: ParamId, _normalized: f32) -> bool {
        false
    }
    fn save_state(&self) -> Vec<u8> {
        Vec::new()
    }
    fn load_state(&mut self, _bytes: &[u8]) -> Result<(), String> {
        Ok(())
    }
}

/// A song of one pattern, and rack channels and a late insert with so many automated parameters
/// each, drawn in the pattern: every curve has its own steps, at 0 and at two ticks of its own.
struct Rig {
    project: Project,
    /// Each automated processor's parameters: their steps, by tick.
    steps: BTreeMap<InstanceId, Vec<Vec<(i64, f32)>>>,
}

fn rig(channels: &[usize], late_insert: usize) -> Rig {
    let mut p = Project::new_default("restore", serde_json::json!({}));
    p.patterns[0].length_ticks = Tick(LENGTH);
    let bus = MixerChannelId::new();
    let late = Instance::native(rawdawg_effects::testfx::TYPE_ID, serde_json::json!({ "version": 1, "params": { "latency": f64::from(LATENCY) / 4096.0 } }));
    p.mixer.channels.push(MixerChannel {
        id: bus,
        name: "Bus".into(),
        color: None,
        gain_db: Db::UNITY,
        pan: Pan::CENTER,
        mute: false,
        solo: false,
        inserts: vec![late, Instance::native("native.fx.stereo", serde_json::json!({}))],
        sends: vec![],
        output_id: Some(p.mixer.master_id),
    });
    for _ in 1..channels.len() {
        let mut c = p.channels[0].clone();
        c.id = ChannelId::new();
        c.instrument.id = InstanceId::new();
        p.patterns[0].lanes.push(Lane { channel_id: c.id, notes: vec![], controllers: vec![] });
        p.channels.push(c);
    }
    let mut targets: Vec<(InstanceId, usize)> = p.channels.iter().map(|c| c.instrument.id).zip(channels.iter().copied()).collect();
    targets.push((p.mixer.channels.last().unwrap().inserts[1].id, late_insert));
    let mut steps = BTreeMap::new();
    for (t, (instance_id, n)) in targets.into_iter().enumerate() {
        let of_one = |k: usize| {
            // (in no order: the last step before a place is another one's each time)
            let at = |m: usize| ((k * m + t * 311) % 2700) as i64;
            let value = |step: usize| ((k * 3 + step + t * 1000) % 4093) as f32 / 4096.0;
            vec![(0, value(0)), (10 + at(1237), value(1)), (2800 + at(2011), value(2))]
        };
        let all: Vec<Vec<(i64, f32)>> = (0..n).map(of_one).collect();
        for (k, steps) in all.iter().enumerate() {
            p.automation.push(AutomationCurve {
                id: CurveId::new(),
                name: format!("{t} {k}"),
                target: AutomationTarget { instance_id, param_id: k as u32 },
                points: steps.iter().map(|(t, v)| AutomationPoint { id: PointId::new(), tick: Tick(*t), value: *v, interpolation: Interpolation::Step }).collect(),
                mode: AutomationMode::Read,
                disabled: false,
                pattern_id: Some(p.patterns[0].id),
            });
        }
        steps.insert(instance_id, all);
    }
    let track_id = TrackId::new();
    p.tracks.push(Track { id: track_id, name: "T".into(), color: None, mute: false, solo: false, height: None, mixer_id: None });
    let content = ClipContent::Pattern { pattern_id: p.patterns[0].id, source_offset_ticks: Tick(0), looped: false };
    p.clips.push(Clip { split_from: None, id: ClipId::new(), track_id, start_tick: Tick(0), length_ticks: Tick(LENGTH), muted: false, content });
    p.r#loop = Some(LoopRange { start_tick: Tick(LOOP.0), end_tick: Tick(LOOP.1), enabled: true });
    Rig { project: p, steps }
}

/// The rig in an engine, a spy in place of every automated processor.
struct Playing<'a> {
    rig: &'a Rig,
    engine: Engine,
    handle: EngineHandle,
    given: BTreeMap<InstanceId, Arc<Mutex<Given>>>,
    limits: EngineLimits,
}

impl<'a> Playing<'a> {
    fn new(rig: &'a Rig, limits: EngineLimits) -> Self {
        let (engine, handle) = Engine::new(SampleRate(48_000), BLOCK, &limits);
        let given = rig.steps.iter().map(|(id, all)| (*id, Arc::new(Mutex::new(Given { params: vec![None; all.len()], ..Given::default() })))).collect();
        let mut s = Self { rig, engine, handle, given, limits };
        let mut plan = s.plan(1);
        s.spy(&mut plan);
        s.engine.install_plan(plan);
        s.send(EngineCommand::SetMode(TransportMode::Song));
        s
    }
    fn plan(&self, revision: u64) -> rawdawg_audio_engine::plan::Plan {
        compile(&self.rig.project, revision, BLOCK, &self.limits, &Default::default(), &NoAssets).unwrap().plan
    }
    fn spy(&self, plan: &mut rawdawg_audio_engine::plan::Plan) {
        for c in &mut plan.channels {
            c.processor = Box::new(Spy(self.given[&c.instance_id].clone()));
        }
        for i in plan.mixer.iter_mut().flat_map(|m| &mut m.inserts) {
            if let Some(g) = self.given.get(&i.instance_id) {
                i.processor = Box::new(Spy(g.clone()));
            }
        }
    }
    fn send(&mut self, c: EngineCommand) {
        assert!(self.handle.send(c).is_ok());
    }
    /// One block, and how many parameters it wrote on the rack.
    fn block(&mut self) -> usize {
        let (mut l, mut r) = ([0.0f32; BLOCK], [0.0f32; BLOCK]);
        let ((), allocations) = measure_rt(|| self.engine.render_block(&mut l, &mut r));
        assert_eq!(allocations, 0);
        self.rig.project.channels.iter().map(|c| self.given[&c.instrument.id].lock().unwrap().written).sum()
    }
    /// How many parameters do not have the value of their curve where the playhead is: on the
    /// rack, and on the late insert (where it was `LATENCY` frames ago).
    fn wrong(&self) -> (usize, usize) {
        let end = self.engine.position_frame();
        let mut wrong = (0, 0);
        for (id, all) in &self.rig.steps {
            let rack = self.rig.project.channels.iter().any(|c| c.instrument.id == *id);
            let end = if rack { end } else { end - i64::from(LATENCY) };
            let given = self.given[id].lock().unwrap();
            for (steps, has) in all.iter().zip(&given.params) {
                let curve = steps.iter().rev().find(|(t, _)| t * TICK < end).map(|s| s.1);
                if *has != curve {
                    *(if rack { &mut wrong.0 } else { &mut wrong.1 }) += 1;
                }
            }
        }
        wrong
    }
    fn dropped(&self) -> u64 {
        self.handle.status.dropped_events.get()
    }
}

/// The issue's case and a bigger one: after Play, a seek, a loop wrap and a plan swap every
/// parameter has its curve's value, as soon as the blocks it takes allow, and keeps it.
#[test]
fn every_automated_parameter_has_its_curves_value_after_a_jump() {
    for (channels, late_insert) in [(vec![100], 0), (vec![40, 300, 3], 700)] {
        let rig = rig(&channels, late_insert);
        rawdawg_project::validate(&rig.project).unwrap();
        let what = format!("{channels:?} and {late_insert}");
        let all = channels.iter().sum::<usize>() + late_insert;
        let blocks = all.div_ceil(MAX_RESTORED_PARAMS_PER_BLOCK);
        let mut at = Playing::new(&rig, EngineLimits::DEFAULT);
        // right from then on, block after block, for `n` blocks
        let check = |at: &mut Playing, why: &str, n: usize| {
            for b in 1..=n {
                let written = at.block();
                // (what is due in a block besides is a few steps, and nothing else once all are)
                let restored = if b > blocks { 0 } else { MAX_RESTORED_PARAMS_PER_BLOCK };
                assert!(written <= restored + 40, "{what}, {why}, block {b}: {written} written");
                let (rack, late) = at.wrong();
                if b >= blocks {
                    assert_eq!(rack, 0, "{what}, {why}, block {b}: on the rack");
                }
                if b >= blocks + (LATENCY as usize).div_ceil(BLOCK) {
                    assert_eq!(late, 0, "{what}, {why}, block {b}: on the late insert");
                }
            }
        };
        at.send(EngineCommand::SeekTick(5000));
        at.send(EngineCommand::Play);
        check(&mut at, "Play", 40);
        at.send(EngineCommand::SeekTick(1500));
        check(&mut at, "a seek back", 40);
        at.send(EngineCommand::SeekTick(3500));
        check(&mut at, "a seek on", 40);
        // an edit whose processors are new, in the middle of a restore
        at.send(EngineCommand::SeekTick(1500));
        at.block();
        for g in at.given.values() {
            g.lock().unwrap().params.fill(None);
        }
        let mut plan = at.plan(2);
        at.spy(&mut plan);
        assert!(at.handle.publish_plan(plan).is_ok());
        check(&mut at, "an edit", 40);
        // round the loop, once the values before its end are all written
        at.send(EngineCommand::SeekTick(LOOP.1 - 80));
        check(&mut at, "before the loop's end", 7);
        assert!(at.engine.position_frame() > (LOOP.1 - 20) * TICK);
        at.block();
        assert!((LOOP.0 * TICK..LOOP.0 * TICK + BLOCK as i64).contains(&at.engine.position_frame()), "round the loop");
        check(&mut at, "the loop", 40);
        assert_eq!(at.dropped(), 0, "{what}");
    }
}

/// Values drawn all over the song for an effect behind latency, and a loop after them all: they
/// wait for its audio together, though never so many are due at once.
#[test]
fn a_late_effect_waits_for_all_its_values_at_once() {
    let mut rig = rig(&[0], 700);
    let p = &mut rig.project;
    let track_id = p.tracks[0].id;
    for (k, (curve, steps)) in p.automation.iter_mut().zip(rig.steps.values_mut().flatten()).enumerate() {
        // (an automation clip for each, one after another)
        let start_tick = Tick(8 * k as i64);
        curve.pattern_id = None;
        curve.points.truncate(1);
        *steps = vec![(start_tick.0, curve.points[0].value)];
        let content = ClipContent::Automation { curve_id: curve.id, source_offset_ticks: Tick(0), looped: false };
        p.clips.push(Clip { split_from: None, id: ClipId::new(), track_id, start_tick, length_ticks: Tick(8), muted: false, content });
    }
    p.r#loop = Some(LoopRange { start_tick: Tick(LENGTH - 60), end_tick: Tick(LENGTH), enabled: true });
    rawdawg_project::validate(p).unwrap();
    let mut at = Playing::new(&rig, EngineLimits::DEFAULT);
    at.send(EngineCommand::SeekTick(LENGTH - 60));
    at.send(EngineCommand::Play);
    let blocks = 700usize.div_ceil(MAX_RESTORED_PARAMS_PER_BLOCK) + (LATENCY as usize).div_ceil(BLOCK);
    (0..blocks).for_each(|_| _ = at.block());
    let id = rig.project.mixer.channels.last().unwrap().inserts[1].id;
    let given = at.given[&id].lock().unwrap();
    let missing = rig.steps[&id].iter().zip(&given.params).filter(|(steps, has)| **has != Some(steps[0].1)).count();
    assert_eq!((missing, at.dropped()), (0, 0));
}

/// More values than an effect behind latency has room for, block after block: every parameter
/// gets its turn, with a value from just before, and the last ones are in place soon after.
#[test]
fn a_lasting_overload_of_a_late_effect_leaves_no_backlog() {
    let mut rig = rig(&[0], 40);
    for (k, (curve, steps)) in rig.project.automation.iter_mut().zip(rig.steps.values_mut().flatten()).enumerate() {
        // (a step a block for each of the 40, 150 blocks long)
        *steps = (0..150).map(|n| (10 * n, ((k * 7 + n as usize * 13) % 97) as f32 / 97.0)).collect();
        curve.points = steps.iter().map(|(t, v)| AutomationPoint { id: PointId::new(), tick: Tick(*t), value: *v, interpolation: Interpolation::Step }).collect();
    }
    let mut at = Playing::new(&rig, EngineLimits { max_scheduled_events_per_block: 16, ..EngineLimits::DEFAULT });
    at.send(EngineCommand::Play);
    let insert = rig.project.mixer.channels.last().unwrap().inserts[1].id;
    while at.engine.position_frame() < 1490 * TICK + i64::from(LATENCY) {
        at.block();
        // the step each is at: 40 take turns at 16 places a block, so none is far behind
        let now = (at.engine.position_frame() - 1 - i64::from(LATENCY)) / (10 * TICK);
        if now >= 10 {
            for (k, (steps, has)) in rig.steps[&insert].iter().zip(&at.given[&insert].lock().unwrap().params).enumerate() {
                let recent = &steps[now as usize - 5..=now as usize];
                assert!(recent.iter().any(|s| Some(s.1) == *has), "parameter {k} at step {now}");
            }
        }
    }
    assert!(at.dropped() > 2000, "{}", at.dropped());
    // the newest of each of the 40, 16 a block
    (0..3).for_each(|_| _ = at.block());
    assert_eq!(at.wrong().1, 0);
}

/// A plan every other block, as a fast drag of a fader gives: the values on their way to a late
/// effect are not sent again with each, so its queue has room for what falls due, and an edited
/// curve's value is sent.
#[test]
fn edits_in_quick_succession_keep_a_late_effects_values() {
    let rig = rig(&[0], 300);
    let insert = rig.project.mixer.channels.last().unwrap().inserts[1].id;
    let mut at = Playing::new(&rig, EngineLimits::DEFAULT);
    at.send(EngineCommand::SeekTick(LOOP.0));
    at.send(EngineCommand::Play);
    let late = (LATENCY as usize).div_ceil(BLOCK);
    (0..late + 2).for_each(|_| _ = at.block());
    for n in 0..150 {
        assert_eq!((at.wrong().1, at.dropped()), (0, 0), "edit {n}");
        let mut plan = at.plan(2 + n);
        at.spy(&mut plan);
        at.handle.collect_retired();
        assert!(at.handle.publish_plan(plan).is_ok());
        at.block();
        at.block();
    }
    // one that moves a step's value, then another: both arrive, with the audio
    for (revision, value) in [(1000, 0.111), (1001, 0.222)] {
        let mut edited = rig.project.clone();
        edited.automation[0].points.iter_mut().for_each(|p| p.value = value);
        let mut plan = compile(&edited, revision, BLOCK, &at.limits, &Default::default(), &NoAssets).unwrap().plan;
        at.spy(&mut plan);
        at.handle.collect_retired();
        assert!(at.handle.publish_plan(plan).is_ok());
        (0..late + 1).for_each(|_| _ = at.block());
        assert_eq!(at.given[&insert].lock().unwrap().params[0], Some(value));
    }
}

/// A loop shorter than a block asks for every value again in each block, before the last ones
/// are written: the next block goes on where the last one stopped.
#[test]
fn a_short_loop_keeps_no_value_waiting() {
    let mut rig = rig(&[900], 0);
    rig.project.r#loop = Some(LoopRange { start_tick: Tick(2790), end_tick: Tick(2798), enabled: true });
    let mut at = Playing::new(&rig, EngineLimits::DEFAULT);
    at.send(EngineCommand::SeekTick(2790));
    at.send(EngineCommand::Play);
    for _ in 0..4 {
        // (and the bound is the block's, not each pass's)
        let written = at.block();
        assert!(written <= MAX_RESTORED_PARAMS_PER_BLOCK + 40, "{written} written");
    }
    assert_eq!(at.wrong().0, 0);
}

/// With room for 16 events a block and processor: the values come a few at a time, a processor
/// with more of them than fit holds no other one back, the note at the playhead is played, and a
/// value refused in its own block is written in a later one.
#[test]
fn values_that_find_no_room_follow_in_the_next_blocks() {
    let mut rig = rig(&[400, 4], 400);
    for curve in &mut rig.project.automation {
        // (all the last steps at one tick, more than a block has room for)
        if curve.target.instance_id != rig.project.channels[1].instrument.id {
            curve.points[2].tick = Tick(4000);
            rig.steps.get_mut(&curve.target.instance_id).unwrap()[curve.target.param_id as usize][2].0 = 4000;
        }
    }
    let note = |tick| Note {
        unlatch_keeps: false,
        unlatch_spares_steps: false,
        unlatch: None,
        order: None,
        choke: None,
        id: NoteId::new(),
        tick: Tick(tick),
        duration_ticks: Tick(100),
        pitch: 60,
        velocity: 0.8,
        channel: 0,
    };
    rig.project.patterns[0].lanes[0].notes = vec![note(2790)];
    rawdawg_project::validate(&rig.project).unwrap();
    let limits = EngineLimits { max_scheduled_events_per_block: 16, ..EngineLimits::DEFAULT };
    let mut at = Playing::new(&rig, limits);
    at.send(EngineCommand::SeekTick(2790));
    at.send(EngineCommand::Play);
    at.block();
    let [many, few] = [0, 1].map(|c| at.given[&rig.project.channels[c].instrument.id].clone());
    assert_eq!(many.lock().unwrap().notes, 1, "the note where the playhead is");
    assert!(few.lock().unwrap().params.iter().all(Option::is_some), "the other processor's values at once");
    // 8 of the 400 a block, half of the room; a note's end or the seek's release may take a place
    let until_right = |at: &mut Playing| {
        (1..100).find(|_| {
            at.block();
            at.wrong().0 == 0
        })
    };
    let blocks = until_right(&mut at);
    assert!(matches!(blocks, Some(49..=51)), "{blocks:?}");
    // the late insert gets its first ones a latency after the seek, 16 a block
    (0..400 / 16).for_each(|_| _ = at.block());
    assert_eq!(at.wrong(), (0, 0), "on the late insert too");
    assert_eq!(at.dropped(), 0, "none of them lost");
    // the 400 steps of tick 4 000: 16 fit in their block
    while at.engine.position_frame() <= 4000 * TICK {
        at.block();
    }
    assert!(at.dropped() > 300 && at.wrong().0 > 300);
    let blocks = until_right(&mut at);
    assert!(matches!(blocks, Some(40..=51)), "{blocks:?}");
    // and the 400 of the late insert (16 + 25 blocks later). None of those is replaced by a newer
    // one, so only the rack's refused ones are counted
    assert_eq!(at.wrong(), (0, 0), "on the late insert too");
    assert!(at.dropped() < 400, "{}", at.dropped());
    assert_eq!(at.wrong().0, 0, "the refused ones too");
}
