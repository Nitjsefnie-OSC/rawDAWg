//! Pan, mute and solo glide like a fader (CORE-05, QUAL-02; issue #155): an edit while the song
//! plays is a short fade on every path it opens or shuts, without a step, and ends where the
//! edited project plays from its start.

use rawdawg_audio_engine::ProjectAssetCache;
use rawdawg_audio_engine::commands::{EngineCommand, TransportMode};
use rawdawg_audio_engine::engine::Engine;
use rawdawg_audio_engine::plan::compile;
use rawdawg_dsp::math::peak;
use rawdawg_project::{Clip, ClipContent, Instance, MixerChannel, Note, Project, Send, SendTap, Track};
use rawdawg_rt::alloc_guard::{GuardAllocator, measure_rt};
use rawdawg_types::limits::EngineLimits;
use rawdawg_types::units::{Db, Pan, SampleRate, Tick};
use rawdawg_types::{ClipId, MixerChannelId, NoteId, TrackId};
use std::path::PathBuf;

#[global_allocator]
static GUARD: GuardAllocator = GuardAllocator;

const BLOCK: usize = 256;
/// Blocks between two edits (0.53 s): a glide of 10 ms has long ended.
const APART: usize = 100;

/// Two rack channels (low sines) and an audio clip on strip 1, clips on strip 2, on a bus and on
/// the master. Strip 2 is late, so strip 1 waits for it in the master and in the bus, to which
/// both send. Strip 1 also keys strip 2: soloing strip 2 keeps strip 1 running, out of the mix.
struct Song {
    project: Project,
    root: PathBuf,
}

impl Drop for Song {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn song(tag: &str) -> Song {
    let sine =
        rawdawg_synthesizer::Patch { layers: vec![rawdawg_synthesizer::patch::Layer::basic(rawdawg_dsp::oscillator::BasicWave::Sine)], ..rawdawg_synthesizer::Patch::default() };
    let mut p = Project::new_default("Glide", serde_json::to_value(&sine).unwrap());
    p.mixer.master_protection = false; // (a limiter would round off what this listens for)
    let master = p.mixer.master_id;
    let mut strip = |name: &str, output_id, inserts, sends| {
        let id = MixerChannelId::new();
        p.mixer.channels.push(MixerChannel {
            id,
            name: name.into(),
            color: None,
            gain_db: Db(-3.0),
            pan: Pan::CENTER,
            mute: false,
            solo: false,
            inserts,
            sends,
            output_id: Some(output_id),
        });
        id
    };
    let send = |target_id, tap, sidechain| Send { target_id, level_db: Db(-6.0), tap, sidechain };
    let bus = strip("Bus", master, vec![], vec![]);
    let late = Instance::native(rawdawg_effects::testfx::TYPE_ID, serde_json::json!({ "version": 1, "params": { "latency": 1.0 } }));
    let two = strip("Two", master, vec![late], vec![send(bus, SendTap::PostFader, false)]);
    let sends = vec![send(bus, SendTap::PreFader, false), send(bus, SendTap::PostFader, false), send(two, SendTap::PostFader, true)];
    let one = strip("One", master, vec![], sends);

    // the two rack channels hold a note for 16 s each
    let length = Tick(3840 * 8);
    let note = |pitch| Note {
        unlatch_keeps: false,
        unlatch_spares_steps: false,
        unlatch: None,
        order: None,
        choke: None,
        id: NoteId::new(),
        tick: Tick(0),
        duration_ticks: length,
        pitch,
        velocity: 0.5,
        channel: 0,
    };
    let pattern = p.patterns[0].id;
    p.patterns[0].length_ticks = length;
    p.patterns[0].lanes[0].notes = vec![note(33)];
    p.channels[0].mixer_id = one;
    let mut second = p.channels[0].clone();
    second.id = rawdawg_types::ChannelId::new();
    second.instrument.id = rawdawg_types::InstanceId::new();
    p.patterns[0].lanes.push(rawdawg_project::Lane { channel_id: second.id, notes: vec![note(36)], controllers: vec![] });
    p.channels.push(second);

    // 16 s of a low tone, other ones on each strip by their rate
    let root = std::env::temp_dir().join(format!("rawdawg-glide-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let wav = root.join("tone.wav");
    let spec = hound::WavSpec { channels: 1, sample_rate: 48_000, bits_per_sample: 32, sample_format: hound::SampleFormat::Float };
    let mut w = hound::WavWriter::create(&wav, spec).unwrap();
    for i in 0..48_000 * 20 {
        w.write_sample((std::f64::consts::TAU * 40.0 * f64::from(i) / 48_000.0).sin() as f32 * 0.25).unwrap();
    }
    w.finalize().unwrap();
    let dir = root.join("A.rawdawg");
    rawdawg_project::save_project_dir(&dir, &p).unwrap();
    let asset = rawdawg_project::assets::import_asset(&dir, &wav).unwrap();
    p.assets.push(asset.clone());
    let clip = |track_id, content| Clip { split_from: None, id: ClipId::new(), track_id, start_tick: Tick(0), length_ticks: length, muted: false, content };
    let strips = [None, Some(one), Some(two), Some(bus), Some(master)];
    for (i, mixer_id) in strips.into_iter().enumerate() {
        let id = TrackId::new();
        p.tracks.push(Track { id, name: "T".into(), color: None, mute: false, solo: false, height: None, mixer_id });
        let content = if i == 0 {
            ClipContent::Pattern { pattern_id: pattern, source_offset_ticks: Tick(0), looped: false }
        } else {
            ClipContent::Audio {
                asset_id: asset.id.clone(),
                source_offset_frames: 0,
                source_length_frames: 48_000 * 20,
                gain_db: Db(0.0),
                fade_in_frames: 0,
                fade_out_frames: 0,
                playback_rate: 1.0 + 0.1 * i as f64,
                fade_in_offset_frames: 0,
                fade_out_offset_frames: 0,
            }
        };
        p.clips.push(clip(id, content));
    }
    rawdawg_project::validate(&p).unwrap();
    Song { project: p, root }
}

/// Both sides of `blocks` blocks of the song, each of `edits` published before its block.
fn play(song: &Song, first: &Project, blocks: usize, edits: &[(usize, &Project)]) -> [Vec<f32>; 2] {
    let limits = EngineLimits::DEFAULT;
    let dir = Some(song.root.join("A.rawdawg"));
    let mut cache = ProjectAssetCache::new(dir.clone());
    cache.sync(dir, first);
    let out = compile(first, 1, BLOCK, &limits, &Default::default(), &cache).unwrap();
    assert!(!out.plan.audio_clips.is_empty());
    let live = out.fingerprints;
    let (mut engine, mut handle) = Engine::new(SampleRate(48_000), BLOCK, &limits);
    engine.install_plan(out.plan);
    for c in [EngineCommand::SetMode(TransportMode::Song), EngineCommand::Play] {
        assert!(handle.send(c).is_ok());
    }
    let mut sides = [Vec::with_capacity(blocks * BLOCK), Vec::with_capacity(blocks * BLOCK)];
    let (mut l, mut r) = ([0.0f32; BLOCK], [0.0f32; BLOCK]);
    for b in 0..blocks {
        if let Some((_, p)) = edits.iter().find(|(at, _)| *at == b) {
            let next = compile(p, 2 + b as u64, BLOCK, &limits, &live, &cache).unwrap();
            handle.collect_retired();
            assert!(handle.publish_plan(next.plan).is_ok());
        }
        let ((), allocations) = measure_rt(|| engine.render_block(&mut l, &mut r));
        assert_eq!(allocations, 0, "the audio thread allocates nothing");
        sides[0].extend_from_slice(&l);
        sides[1].extend_from_slice(&r);
    }
    sides
}

fn biggest_step(x: &[f32]) -> f32 {
    x.windows(2).fold(0.0, |m, w| m.max((w[1] - w[0]).abs()))
}

type Edit = (&'static str, fn(&mut Project));

fn strip_named<'a>(p: &'a mut Project, name: &str) -> &'a mut MixerChannel {
    p.mixer.channels.iter_mut().find(|m| m.name == name).unwrap()
}

const EDITS: [Edit; 18] = [
    ("a rack channel's pan", |p| p.channels[0].pan = Pan(1.0)),
    ("a rack channel's mute", |p| p.channels[0].mute = true),
    ("a rack channel's solo", |p| p.channels[0].solo = true),
    ("strip 1's pan", |p| strip_named(p, "One").pan = Pan(-1.0)),
    ("strip 1's mute", |p| strip_named(p, "One").mute = true),
    ("strip 1's solo", |p| strip_named(p, "One").solo = true),
    ("strip 2's pan", |p| strip_named(p, "Two").pan = Pan(0.2)),
    ("strip 2's mute", |p| strip_named(p, "Two").mute = true),
    ("strip 2's solo", |p| strip_named(p, "Two").solo = true),
    ("the bus's pan", |p| strip_named(p, "Bus").pan = Pan(1.0)),
    ("the bus's mute", |p| strip_named(p, "Bus").mute = true),
    ("the bus's solo", |p| strip_named(p, "Bus").solo = true),
    ("the master's pan", |p| p.mixer.channels[0].pan = Pan(-0.5)),
    ("the master's mute", |p| p.mixer.channels[0].mute = true),
    ("the master's solo", |p| p.mixer.channels[0].solo = true),
    ("a solo on a muted strip", |p| {
        strip_named(p, "One").mute = true;
        strip_named(p, "One").solo = true;
    }),
    ("two solos", |p| {
        p.channels[1].solo = true;
        strip_named(p, "Bus").solo = true;
    }),
    ("solos of strip 2 and the bus, to which strip 1 sends", |p| {
        strip_named(p, "Two").solo = true;
        strip_named(p, "Bus").solo = true;
    }),
];

/// Each edit and its undo while the song plays: no step bigger than those of the tones and a
/// fade, and then the same sound, sample for sample, as the edited project played from its start.
#[test]
fn pan_mute_and_solo_glide_to_where_they_lead() {
    let song = song("edits");
    let p = &song.project;
    assert_eq!(p.mixer.channels[0].id, p.mixer.master_id);
    let blocks = 3 * APART;
    let steady = play(&song, p, blocks, &[]);
    assert!(peak(&steady[0]) > 0.5, "{}", peak(&steady[0]));
    // (the first block holds the clips' starts)
    let step = biggest_step(&steady[0][APART * BLOCK / 2..]);
    std::thread::scope(|s| {
        for (what, edit) in EDITS {
            let (song, steady) = (&song, &steady);
            s.spawn(move || {
                let mut edited = p.clone();
                edit(&mut edited);
                let heard = play(song, p, blocks, &[(APART, &edited), (2 * APART, p)]);
                let from_start = play(song, &edited, 2 * APART, &[]);
                for side in 0..2 {
                    let worst = biggest_step(&heard[side][APART * BLOCK / 2..]);
                    assert!(worst < 1.5 * step, "{what}: a step of {worst}, the tones' are {step}");
                    for (then, like, end) in [("edited", &from_start[side], 2 * APART), ("undone", &steady[side], blocks)] {
                        let last = (end - APART / 4) * BLOCK..end * BLOCK;
                        let off = heard[side][last.clone()].iter().zip(&like[last]).fold(0.0f32, |m, (a, b)| m.max((a - b).abs()));
                        assert!(off < 1e-5, "{what}, {then}: {off} from the project played from its start");
                    }
                }
                assert!(heard[0][..2 * APART * BLOCK] != steady[0][..2 * APART * BLOCK] || heard[1] != steady[1], "{what}: it is heard");
            });
        }
    });
}

/// A project that starts muted, panned or soloed is so from its first frame: nothing glides.
#[test]
fn a_song_starts_as_it_is_mixed() {
    let song = song("start");
    let mut p = song.project.clone();
    p.mixer.channels[0].mute = true;
    let muted = play(&song, &p, 20, &[]);
    assert_eq!(peak(&muted[0]).max(peak(&muted[1])), 0.0);
}
