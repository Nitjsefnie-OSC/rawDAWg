//! An effect with latency makes everything later by the same amount, and nothing else: each
//! project is played with the latency and without it, and must sound the same, shifted
//! (ADR 0024; issues #138, #141, #143, #144, #146).

use rawdawg_audio_engine::commands::{EngineCommand, TransportMode};
use rawdawg_audio_engine::engine::Engine;
use rawdawg_audio_engine::offline::{OfflineOptions, render_project, render_project_with};
use rawdawg_audio_engine::plan::compile;
use rawdawg_dsp::math::peak;
use rawdawg_project::{AutomationCurve, Clip, ClipContent, Instance, Interpolation, LoopRange, MixerChannel, Note, Project, Send, SendTap, Track};
use rawdawg_rt::alloc_guard::{GuardAllocator, measure_rt};
use rawdawg_types::limits::EngineLimits;
use rawdawg_types::units::{Db, Pan, SampleRate, Tick};
use rawdawg_types::{ClipId, MixerChannelId, NoteId, TrackId};
use std::path::{Path, PathBuf};

#[global_allocator]
static GUARD: GuardAllocator = GuardAllocator;

const LATENCY: u32 = 1024;

fn latency_insert(frames: u32) -> Instance {
    Instance::native(rawdawg_effects::testfx::TYPE_ID, serde_json::json!({ "version": 1, "params": { "latency": f64::from(frames) / 4096.0 } }))
}

/// The same project (the same ids, which the synth's phases come from) without its latency.
fn prompt(late: &Project) -> Project {
    let mut p = late.clone();
    for i in p.mixer.channels.iter_mut().flat_map(|m| m.inserts.iter_mut()).filter(|i| i.type_id.as_str() == rawdawg_effects::testfx::TYPE_ID) {
        i.state = latency_insert(0).state;
    }
    p
}

fn note(tick: i64, duration: i64, pitch: u8) -> Note {
    Note {
        unlatch_keeps: false,
        unlatch_spares_steps: false,
        unlatch: None,
        order: None,
        choke: None,
        id: NoteId::new(),
        tick: Tick(tick),
        duration_ticks: Tick(duration),
        pitch,
        velocity: 0.9,
        channel: 0,
    }
}

fn strip(p: &mut Project, name: &str, inserts: Vec<Instance>) -> MixerChannelId {
    let id = MixerChannelId::new();
    let master = p.mixer.master_id;
    p.mixer.channels.push(MixerChannel {
        id,
        name: name.into(),
        color: None,
        gain_db: Db::UNITY,
        pan: Pan::CENTER,
        mute: false,
        solo: false,
        inserts,
        sends: vec![],
        output_id: Some(master),
    });
    id
}

/// One synth on a strip with `inserts`, playing `notes` in a one-bar pattern.
fn synth(notes: &[(i64, i64, u8)], inserts: Vec<Instance>) -> (Project, MixerChannelId) {
    let mut p = Project::new_default("t", serde_json::json!({}));
    p.patterns[0].lanes[0].notes = notes.iter().map(|(t, d, k)| note(*t, *d, *k)).collect();
    let id = strip(&mut p, "Strip", inserts);
    p.channels[0].mixer_id = id;
    (p, id)
}

/// A folder with a 0.5 s tone, and a clip of it at `start` on a track of its own per mixer channel.
fn add_clips(tag: &str, p: &mut Project, to: &[Option<MixerChannelId>], start: i64) -> PathBuf {
    let root = std::env::temp_dir().join(format!("rawdawg-latency-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let wav = root.join("tone.wav");
    let spec = hound::WavSpec { channels: 1, sample_rate: 48_000, bits_per_sample: 16, sample_format: hound::SampleFormat::Int };
    let mut w = hound::WavWriter::create(&wav, spec).unwrap();
    for i in 0..24_000 {
        w.write_sample(((std::f64::consts::TAU * 440.0 * f64::from(i) / 48_000.0).cos() * 8000.0) as i16).unwrap();
    }
    w.finalize().unwrap();
    let dir = root.join("A.rawdawg");
    rawdawg_project::save_project_dir(&dir, p).unwrap();
    let asset = rawdawg_project::assets::import_asset(&dir, &wav).unwrap();
    p.assets.push(asset.clone());
    for mixer_id in to {
        let track_id = TrackId::new();
        p.tracks.push(Track { id: track_id, name: "Audio".into(), color: None, mute: false, solo: false, height: None, mixer_id: *mixer_id });
        p.clips.push(Clip {
            split_from: None,
            id: ClipId::new(),
            track_id,
            start_tick: Tick(start),
            length_ticks: Tick(960),
            muted: false,
            content: ClipContent::Audio {
                asset_id: asset.id.clone(),
                source_offset_frames: 0,
                source_length_frames: 24_000,
                gain_db: Db(0.0),
                fade_in_frames: 0,
                fade_out_frames: 0,
                playback_rate: 1.0,
                fade_in_offset_frames: 0,
                fade_out_offset_frames: 0,
            },
        });
    }
    dir
}

/// What a device would get: `frames` frames after `commands`, the plan published again (as an
/// edit elsewhere does) before the blocks in `swaps`.
fn played(p: &Project, dir: Option<&Path>, commands: Vec<EngineCommand>, frames: usize, swaps: &[usize]) -> Vec<f32> {
    let swaps: Vec<_> = swaps.iter().map(|b| (*b, p)).collect();
    played_edited(p, dir, commands, frames, &swaps)
}

/// [`played`], with the project each of the `edits` published before its block.
fn played_edited(p: &Project, dir: Option<&Path>, commands: Vec<EngineCommand>, frames: usize, edits: &[(usize, &Project)]) -> Vec<f32> {
    let limits = EngineLimits::DEFAULT;
    // (the master limiter looks ahead 48 frames)
    let unprotected = |p: &Project| Project { mixer: rawdawg_project::Mixer { master_protection: false, ..p.mixer.clone() }, ..p.clone() };
    let p = &unprotected(p);
    let mut cache = rawdawg_audio_engine::ProjectAssetCache::new(dir.map(Path::to_path_buf));
    cache.sync(dir.map(Path::to_path_buf), p);
    let first = compile(p, 1, 256, &limits, &Default::default(), &cache).unwrap();
    let (mut engine, mut handle) = Engine::new(SampleRate(48_000), 256, &limits);
    engine.install_plan(first.plan);
    for c in commands {
        handle.send(c).ok().unwrap();
    }
    let (mut l, mut r) = (vec![0.0f32; 256], vec![0.0f32; 256]);
    let mut out = Vec::with_capacity(frames + 256);
    let mut b = 0;
    while out.len() < frames {
        if let Some((_, p)) = edits.iter().find(|(at, _)| *at == b) {
            let next = compile(&unprotected(p), 2 + b as u64, 256, &limits, &first.fingerprints, &cache).unwrap();
            handle.publish_plan(next.plan).ok().unwrap();
        }
        let (_, allocations) = measure_rt(|| engine.render_block(&mut l, &mut r));
        assert_eq!(allocations, 0, "block {b} allocates");
        out.extend_from_slice(&l);
        handle.collect_retired();
        b += 1;
    }
    assert_eq!(engine.status().dropped_events.get(), 0);
    out
}

/// `late` is `prompt`, `by` frames later.
fn assert_shifted(what: &str, late: &[f32], prompt: &[f32], by: usize) {
    assert!(peak(prompt) > 0.05, "{what}: something plays");
    assert_eq!(peak(&late[..by]), 0.0, "{what}: nothing before");
    let (at, worst) = late[by..].iter().zip(prompt).map(|(a, b)| (a - b).abs()).enumerate().fold((0, 0.0f32), |m, x| if x.1 > m.1 { x } else { m });
    assert!(worst < 1e-4, "{what}: differs by {worst} at frame {at}");
}

#[test]
fn audio_clips_stay_with_the_synths_they_play_beside() {
    // a synth late on its strip, a clip on the master and one on the late strip's own input
    let (late, dir) = {
        let (mut p, _) = synth(&[(0, 240, 69), (1920, 960, 64)], vec![latency_insert(LATENCY)]);
        let late_bus = strip(&mut p, "Bus", vec![]);
        p.mixer.channels.iter_mut().find(|m| m.name == "Strip").unwrap().output_id = Some(late_bus);
        let dir = add_clips("clips", &mut p, &[None, Some(late_bus)], 480);
        let track_id = p.tracks[0].id;
        p.clips.push(Clip {
            split_from: None,
            id: ClipId::new(),
            track_id,
            start_tick: Tick(0),
            length_ticks: Tick(3840),
            muted: false,
            content: ClipContent::Pattern { pattern_id: p.patterns[0].id, source_offset_ticks: Tick(0), looped: false },
        });
        (p, dir)
    };
    // also when the project is edited while the clips play (at 12 000 frames, block 47, for 0.5 s)
    for swaps in [&[][..], &[48, 60, 61, 100]] {
        let play = |p: &Project| played(p, Some(&dir), vec![EngineCommand::SetMode(TransportMode::Song), EngineCommand::Play], 96_000, swaps);
        assert_shifted("clips", &play(&late), &play(&prompt(&late)), LATENCY as usize);
    }
    let _ = std::fs::remove_dir_all(dir.parent().unwrap());
}

#[test]
fn the_metronome_and_the_count_in_click_with_the_music_that_is_heard() {
    let late = synth(&[(0, 240, 69), (960, 240, 69), (1920, 240, 69)], vec![latency_insert(LATENCY)]).0;
    for (what, start) in [("metronome", EngineCommand::Play), ("count-in", EngineCommand::PlayWithCountIn { beats: 2 })] {
        for swaps in [&[][..], &[3, 5, 95, 190]] {
            // (a swap in the middle of a click too)
            let play = |p: &Project| played(p, None, vec![EngineCommand::SetMetronome(true), start.clone()], 120_000, swaps);
            assert_shifted(what, &play(&late), &play(&prompt(&late)), LATENCY as usize);
        }
    }
}

#[test]
fn a_sidechain_reaches_each_insert_with_the_audio_it_acts_on() {
    let gate = || {
        let on = serde_json::json!({ "version": 1, "params": { "sidechain": 1.0, "attack": 0.0, "hold": 0.2, "release": 0.2 } });
        Instance::native("native.fx.gate", on)
    };
    // a held pad through the gate, opened by a kick on another strip that is not heard itself;
    // latency before, between and after the gates, and bypassed
    let project = |a: u32, b: u32, bypass: bool| {
        let mut first = latency_insert(a);
        first.bypass = bypass;
        let (mut p, pad) = synth(&[(0, 3840, 57)], vec![first, gate(), latency_insert(b), gate()]);
        let kick = strip(&mut p, "Kick", vec![]);
        let mut ch = p.channels[0].clone();
        ch.id = rawdawg_types::ChannelId::new();
        ch.instrument.id = rawdawg_types::InstanceId::new();
        ch.mixer_id = kick;
        p.patterns[0].lanes.push(rawdawg_project::Lane { channel_id: ch.id, notes: vec![note(960, 120, 45), note(2880, 120, 45)], controllers: vec![] });
        p.channels.push(ch);
        let k = p.mixer.channels.iter_mut().find(|m| m.id == kick).unwrap();
        k.mute = true;
        k.sends.push(Send { target_id: pad, level_db: Db::UNITY, tap: SendTap::PreFader, sidechain: true });
        p
    };
    for (a, b, bypass) in [(LATENCY, 0, false), (LATENCY, 512, false), (0, 512, false), (LATENCY, 256, true)] {
        let late = project(a, b, bypass);
        for swaps in [&[][..], &[95, 96, 97, 300]] {
            let play = |p: &Project| played(p, None, vec![EngineCommand::Play], 110_000, swaps);
            let reference = play(&prompt(&late));
            assert!(peak(&reference[20_000..23_900]) < 0.01 && peak(&reference[24_500..26_000]) > 0.05, "the kick on beat 2 opens the pad");
            assert_shifted(&format!("sidechain, latency {a} and {b}, bypassed {bypass}"), &play(&late), &reference, (a + b) as usize);
        }
    }
}

#[test]
fn automation_reaches_each_insert_with_the_audio_it_acts_on() {
    let gain = || Instance::native("native.fx.stereo", serde_json::json!({}));
    // a held note, its gain drawn over the pattern up to its very end: at the loop's end the last
    // values are still on their way to the insert when the transport is back at the start. The
    // second insert is on the bus the late strip feeds
    let late = {
        let (mut p, id) = synth(&[(0, 3840, 57)], vec![latency_insert(LATENCY), gain()]);
        let bus = strip(&mut p, "Bus", vec![gain()]);
        p.mixer.channels.iter_mut().find(|m| m.id == id).unwrap().output_id = Some(bus);
        for (mixer, points) in [
            (id, [(0, 0.2, Interpolation::Linear), (1920, 0.8, Interpolation::Linear), (3800, 0.3, Interpolation::Linear), (3835, 0.75, Interpolation::Step)]),
            (bus, [(0, 0.7, Interpolation::Linear), (700, 0.4, Interpolation::Step), (2000, 0.7, Interpolation::Step), (3830, 0.5, Interpolation::Step)]),
        ] {
            let instance_id = p.mixer.channels.iter().find(|m| m.id == mixer).unwrap().inserts.last().unwrap().id;
            p.automation.push(AutomationCurve {
                id: rawdawg_types::CurveId::new(),
                name: "gain".into(),
                target: rawdawg_project::AutomationTarget { instance_id, param_id: rawdawg_effects::stereo::P_GAIN },
                points: points
                    .map(|(t, value, interpolation)| rawdawg_project::AutomationPoint { id: rawdawg_types::PointId::new(), tick: Tick(t), value, interpolation })
                    .to_vec(),
                mode: rawdawg_project::AutomationMode::Read,
                disabled: false,
                pattern_id: Some(p.patterns[0].id),
            });
        }
        p
    };
    for swaps in [&[][..], &[100, 374, 375, 376, 377, 500]] {
        // three passes of the loop (96 000 frames each: it wraps in block 375)
        let play = |p: &Project| played(p, None, vec![EngineCommand::Play], 260_000, swaps);
        assert_shifted("automation", &play(&late), &play(&prompt(&late)), LATENCY as usize);
    }
}

#[test]
fn a_deleted_curve_still_reaches_the_audio_it_was_played_with() {
    // the only curve of a gain behind the latency, deleted while its step (at 24 000 frames, in
    // block 93) and what follows are on their way: that audio was played with it
    let (mut p, id) = synth(&[(0, 3840, 57)], vec![latency_insert(4096), Instance::native("native.fx.stereo", serde_json::json!({}))]);
    let deleted = p.clone();
    let instance_id = p.mixer.channels.iter().find(|m| m.id == id).unwrap().inserts[1].id;
    let point = |tick: i64, value: f32| rawdawg_project::AutomationPoint { id: rawdawg_types::PointId::new(), tick: Tick(tick), value, interpolation: Interpolation::Step };
    // (also with more automation than there is room for in the plan after it, and replaced by a
    // curve with more)
    let mut sparse = p.clone();
    for dense in [false, true] {
        let mut points = vec![point(0, 0.7)];
        points.extend((0..if dense { 900 } else { 1 }).map(|i| point(960 + i, if i % 2 == 0 { 0.2 } else { 0.5 })));
        let curve = |param_id: u32| AutomationCurve {
            id: rawdawg_types::CurveId::new(),
            name: "gain".into(),
            target: rawdawg_project::AutomationTarget { instance_id, param_id },
            points: points.iter().map(|p| point(p.tick.0, p.value)).collect(),
            mode: rawdawg_project::AutomationMode::Read,
            disabled: false,
            pattern_id: Some(p.patterns[0].id),
        };
        p.automation = vec![curve(rawdawg_effects::stereo::P_GAIN)];
        if dense {
            p.automation.push(curve(rawdawg_effects::stereo::P_WIDTH));
        }
        for edits in [&[95usize][..], &[95, 96], &[95, 97, 98]] {
            // deleted, undone, deleted again
            let play = |p: &Project, deleted: &Project| {
                let edits: Vec<_> = edits.iter().enumerate().map(|(i, b)| (*b, if i % 2 == 0 { deleted } else { p })).collect();
                played_edited(p, None, vec![EngineCommand::Play], 60_000, &edits)
            };
            let reference = play(&prompt(&p), &prompt(&deleted));
            assert!(peak(&reference[20_000..23_000]) > 1.5 * peak(&reference[26_000..30_000]), "the step is heard");
            assert_shifted(&format!("deleted, dense {dense}, {edits:?}"), &play(&p, &deleted), &reference, 4096);
        }
        if !dense {
            sparse = p.clone();
        }
    }
    let play = |a: &Project, b: &Project| played_edited(a, None, vec![EngineCommand::Play], 60_000, &[(95, b)]);
    assert_shifted("made denser", &play(&sparse, &p), &play(&prompt(&sparse), &prompt(&p)), 4096);
}

#[test]
fn a_deleted_clip_is_heard_up_to_where_it_was_deleted() {
    // the only clip of the master, and of a late strip, is deleted while it plays (from 12 000
    // frames, block 47, for 0.5 s): what of it was on its way still comes out
    let (mut p, _) = synth(&[(0, 240, 69)], vec![latency_insert(4096)]);
    let bus = strip(&mut p, "Bus", vec![]);
    p.mixer.channels.iter_mut().find(|m| m.name == "Strip").unwrap().output_id = Some(bus);
    for (on, to) in [("the master", None), ("a strip", Some(bus))] {
        let mut p = p.clone();
        let dir = add_clips("deleted", &mut p, &[to], 480);
        let mut deleted = p.clone();
        deleted.clips.clear();
        // or moved to a mixer channel with nothing late
        let mut moved = p.clone();
        let prompt_strip = strip(&mut moved, "Prompt", vec![]);
        moved.tracks[0].mixer_id = Some(prompt_strip);
        let mut before_move = moved.clone();
        before_move.tracks[0].mixer_id = to;
        for (what, a, b) in [("deleted", &p, &deleted), ("moved", &before_move, &moved)] {
            for edits in [&[70usize][..], &[70, 75], &[70, 71, 72, 90]] {
                // deleted, undone, deleted again
                let play = |a: &Project, b: &Project| {
                    let edits: Vec<_> = edits.iter().enumerate().map(|(i, at)| (*at, if i % 2 == 0 { b } else { a })).collect();
                    played_edited(a, Some(&dir), vec![EngineCommand::SetMode(TransportMode::Song), EngineCommand::Play], 60_000, &edits)
                };
                let reference = play(&prompt(a), &prompt(b));
                assert!(peak(&reference[70 * 256 - 1000..70 * 256]) > 0.05, "it plays when it is {what}");
                assert_shifted(&format!("{what} on {on}, {edits:?}"), &play(a, b), &reference, 4096);
            }
        }
        let _ = std::fs::remove_dir_all(dir.parent().unwrap());
    }
}

#[test]
fn an_export_and_its_stems_start_with_the_song_and_hold_its_end() {
    let (late, dir) = {
        let (mut p, _) = synth(&[(0, 240, 69), (3360, 480, 64)], vec![latency_insert(LATENCY)]);
        let dry = strip(&mut p, "Dry", vec![]);
        let (s, d) = (p.mixer.channels.iter().find(|m| m.name == "Strip").unwrap().id, dry);
        let dir = add_clips("export", &mut p, &[Some(s), Some(d)], 0);
        let track_id = p.tracks[0].id;
        p.clips.push(Clip {
            split_from: None,
            id: ClipId::new(),
            track_id,
            start_tick: Tick(0),
            length_ticks: Tick(3840),
            muted: false,
            content: ClipContent::Pattern { pattern_id: p.patterns[0].id, source_offset_ticks: Tick(0), looped: false },
        });
        p.r#loop = Some(LoopRange { start_tick: Tick(0), end_tick: Tick(3840), enabled: false });
        (p, dir)
    };
    for (unprotected, start, block) in [(true, 0, 256), (false, 0, 256), (true, 240, 256), (true, 0, 333)] {
        let render = |p: &Project, stems: bool| {
            let opts = OfflineOptions {
                mode: TransportMode::Song,
                start_tick: Tick(start),
                tail_seconds: 0.0,
                block_frames: block,
                unprotected,
                project_dir: Some(dir.to_path_buf()),
                ..Default::default()
            };
            if !stems {
                return (render_project(p, &opts).unwrap().0, Vec::new());
            }
            let mut buffers = Vec::new();
            let (l, _, stats) = render_project_with(p, &opts, &mut |_, _| true, Some(&mut buffers)).unwrap();
            assert_eq!(stats.frames, l.len());
            let names: Vec<String> = p.mixer.channels.iter().map(|m| m.name.clone()).collect();
            (l, buffers.into_iter().zip(names).map(|((_, l, _), n)| (n, l)).collect())
        };
        let what = format!("unprotected {unprotected}, from {start}, blocks of {block}");
        let ((a, a_stems), (b, b_stems)) = (render(&late, true), render(&prompt(&late), true));
        assert_eq!(a.len(), 96_000 - start as usize * 25);
        assert_shifted(&what, &a, &b, 0);
        assert!(peak(&a[..64]) > 0.05, "{what}: the first frames are the song's");
        assert!(peak(&a[a.len() - 64..]) > 0.01, "{what}: so are the last");
        assert_eq!(a_stems.len(), late.mixer.channels.len());
        for ((name, x), (_, y)) in a_stems.iter().zip(&b_stems) {
            if name != "Insert 1" {
                // (nothing plays on it)
                assert_shifted(&format!("{what}: stem {name}"), x, y, 0);
            }
        }
        // the mix is the same with and without stems
        assert!(render(&late, false).0 == a, "{what}");
    }
    let _ = std::fs::remove_dir_all(dir.parent().unwrap());
}

#[test]
fn a_loop_shorter_than_the_latency_keeps_all_its_automation() {
    use rawdawg_effects::stereo::{P_BALANCE, P_GAIN, P_PAN, P_WIDTH};
    // 600 frames a pass, 4 096 late: the values of seven passes wait at once
    let (mut p, id) = synth(&[(0, 24, 57)], vec![latency_insert(4096), Instance::native("native.fx.stereo", serde_json::json!({}))]);
    p.patterns[0].length_ticks = Tick(24);
    let instance_id = p.mixer.channels.iter().find(|m| m.id == id).unwrap().inserts[1].id;
    for param_id in [P_GAIN, P_PAN, P_BALANCE, P_WIDTH] {
        p.automation.push(AutomationCurve {
            id: rawdawg_types::CurveId::new(),
            name: "dense".into(),
            target: rawdawg_project::AutomationTarget { instance_id, param_id },
            points: (0..24)
                .map(|t| rawdawg_project::AutomationPoint { id: rawdawg_types::PointId::new(), tick: Tick(t), value: 0.3 + 0.02 * t as f32, interpolation: Interpolation::Step })
                .collect(),
            mode: rawdawg_project::AutomationMode::Read,
            disabled: false,
            pattern_id: Some(p.patterns[0].id),
        });
    }
    let play = |p: &Project| played(p, None, vec![EngineCommand::Play], 60_000, &[]);
    assert_shifted("short loop", &play(&p), &play(&prompt(&p)), 4096);
}

#[test]
fn monitored_input_is_heard_at_once() {
    use rawdawg_audio_io::capture::CaptureBlock;
    let (mut p, _) = synth(&[], vec![latency_insert(LATENCY)]);
    p.mixer.master_protection = false;
    let limits = EngineLimits::DEFAULT;
    let compiled = compile(&p, 1, 256, &limits, &Default::default(), &rawdawg_audio_engine::NoAssets).unwrap();
    assert_eq!(compiled.output_latency, LATENCY);
    let (mut engine, mut handle) = Engine::new(SampleRate(48_000), 256, &limits);
    engine.install_plan(compiled.plan);
    let (mut input, queue) = rawdawg_rt::ControlQueue::create::<CaptureBlock>(4);
    engine.set_monitor_queue(Some(queue));
    let master = engine.master_index();
    handle.send(EngineCommand::SetMonitor(Some(master))).ok().unwrap();
    let mut block = CaptureBlock { frames: 64, ..Default::default() };
    block.left[..64].fill(0.25);
    input.push(block).ok().unwrap();
    let (mut l, mut r) = (vec![0.0f32; 256], vec![0.0f32; 256]);
    engine.render_block(&mut l, &mut r);
    assert!(l[..64].iter().all(|v| (*v - 0.25).abs() < 1e-6), "{:?}", &l[..4]);
}

/// An engine that plays nothing but its monitored input, which is a count of its frames: what it
/// plays says how late it is.
struct MonitorRig {
    engine: Engine,
    handle: rawdawg_audio_engine::EngineHandle,
    input: rawdawg_rt::QueueProducer<rawdawg_audio_io::capture::CaptureBlock>,
    /// Frames captured so far.
    captured: usize,
    out: Vec<f32>,
}

impl MonitorRig {
    /// One captured frame, in the samples.
    const STEP: f32 = 1.0 / (1 << 22) as f32;

    fn new() -> Self {
        let (mut p, _) = synth(&[], vec![]);
        p.mixer.master_protection = false;
        let limits = EngineLimits::DEFAULT;
        let (mut engine, mut handle) = Engine::new(SampleRate(48_000), 2048, &limits);
        engine.install_plan(compile(&p, 1, 2048, &limits, &Default::default(), &rawdawg_audio_engine::NoAssets).unwrap().plan);
        let (input, queue) = rawdawg_rt::ControlQueue::create(64);
        engine.set_monitor_queue(Some(queue));
        let master = engine.master_index();
        handle.send(EngineCommand::SetMonitor(Some(master))).ok().unwrap();
        Self { engine, handle, input, captured: 0, out: Vec::new() }
    }

    fn capture(&mut self, frames: usize) {
        use rawdawg_audio_io::capture::{BLOCK_FRAMES, CaptureBlock};
        let end = self.captured + frames;
        while self.captured < end {
            let n = BLOCK_FRAMES.min(end - self.captured);
            let mut block = CaptureBlock { frames: n as u16, ..Default::default() };
            for i in 0..n {
                self.captured += 1;
                block.left[i] = self.captured as f32 * Self::STEP;
                block.right[i] = block.left[i];
            }
            self.input.push(block).ok().unwrap();
        }
    }

    /// An engine block, and how many captured frames it leaves unheard. (`None`: it ends in a
    /// gap.)
    fn play(&mut self, frames: usize) -> Option<usize> {
        let (mut l, mut r) = (vec![0.0f32; frames], vec![0.0f32; frames]);
        let (_, allocated) = measure_rt(|| self.engine.render_block(&mut l, &mut r));
        assert_eq!(allocated, 0, "allocations in a block");
        assert_eq!(l, r);
        self.out.extend_from_slice(&l);
        let heard = (l[frames - 1] / Self::STEP).round() as usize;
        (heard > 0).then(|| self.captured - heard)
    }

    /// Frames, among those played since `from`, that did not simply follow the one before.
    fn breaks(&self, from: usize) -> usize {
        self.out[from..].windows(2).filter(|w| ((w[1] - w[0]) / Self::STEP - 1.0).abs() > 0.6).count()
    }
}

/// Issue #153: what the input went on to capture while the output hung was played later, for
/// good: every hiccup made monitoring that much later until it was restarted.
#[test]
fn monitoring_catches_up_after_an_audio_hiccup() {
    for block in [32, 256, 1024] {
        let mut rig = MonitorRig::new();
        let seconds = |rig: &mut MonitorRig, s: usize| {
            let mut late = None;
            for _ in 0..s * 48_000 / block {
                rig.capture(block);
                late = rig.play(block);
            }
            late.expect("no gap")
        };
        assert_eq!(seconds(&mut rig, 1), 0);
        // three hiccups of 64 ms, and one longer than what the engine keeps
        for hiccup in [3072, 3072, 3072, 12_000] {
            let from = rig.out.len();
            rig.capture(hiccup);
            assert!(seconds(&mut rig, 1) >= 3072, "blocks of {block}: the rest is there at first");
            let late = seconds(&mut rig, 4);
            assert_eq!(late, 96, "blocks of {block}: the 2 ms that are kept, after a hiccup of {hiccup}");
            // no click: the skip is spread over its crossfade
            let from = from + 24_000;
            let step = rig.out[from..].windows(2).map(|w| (w[1] - w[0]).abs() / MonitorRig::STEP).fold(0.0f32, f32::max);
            assert!(step <= 8192.0 / 256.0 + 2.0, "blocks of {block}: a jump of {step} frames");
            assert!(rig.breaks(from) <= 260, "blocks of {block}: one skip, not several: {}", rig.breaks(from));
        }
    }
}

/// The input can stop, and monitoring can be switched off, while the engine skips to the newest
/// audio.
#[test]
fn monitoring_can_stop_while_it_catches_up() {
    // (the crossfade lasts 8 of these blocks)
    let skipping = || {
        let mut rig = MonitorRig::new();
        rig.capture(3072);
        loop {
            rig.capture(32);
            let before = rig.out.len();
            rig.play(32);
            if before > 0 && rig.breaks(before - 1) > 0 {
                return rig;
            }
            assert!(before < 5 * 48_000, "nothing was skipped");
        }
    };
    let mut rig = skipping();
    let from = rig.out.len();
    while rig.play(32).is_some() {
        assert!(rig.out.len() < from + 4096, "it plays what it has played already");
    }
    // what comes after the gap is heard at once, with nothing of before in it
    let from = rig.out.len();
    rig.capture(32);
    assert_eq!((rig.play(32), rig.breaks(from)), (Some(0), 0));

    let mut rig = skipping();
    let master = rig.engine.master_index();
    for target in [None, Some(master)] {
        rig.handle.send(EngineCommand::SetMonitor(target)).ok().unwrap();
        rig.capture(32);
        let late = rig.play(32);
        assert_eq!(late, target.map(|_| 0), "monitoring {target:?}");
    }
}

/// What an input needs to wait for the output's rhythm is not skipped: that would be a gap each
/// time.
#[test]
fn monitoring_keeps_what_the_devices_rhythms_need() {
    // (frames captured at once, frames played at once)
    for (capture, play) in [(1024, 256), (441, 256), (256, 1024), (480, 64)] {
        let mut rig = MonitorRig::new();
        let mut played = 0;
        while played < 20 * 48_000 {
            while rig.captured < played + play {
                rig.capture(capture);
            }
            rig.play(play);
            played += play;
        }
        assert_eq!(rig.breaks(0), 0, "{capture} frames captured at once, {play} played");
    }
}

/// An input that is late now and then is heard as one gap, the first time: after it there is a
/// rest for the next times, and skipping that made a new gap each time the input was late less
/// often than the engine watches for a rest nobody needs (review 6581905308).
#[test]
fn monitoring_has_no_gap_each_time_a_late_input_is_late() {
    for block in [256, 512] {
        for late_by in [block, 2048, 6144] {
            for every in [1, 3, 5, 10] {
                let mut rig = MonitorRig::new();
                let (period, mut owed, mut gaps) = (every * 48_000 / block, 0, 0);
                for i in 1..=100 * 48_000 / block {
                    owed += block;
                    if i % period >= late_by / block {
                        rig.capture(owed);
                        owed = 0;
                    }
                    let from = rig.out.len().max(1) - 1;
                    rig.play(block);
                    gaps += usize::from(rig.out[from..].windows(2).any(|w| w[0] != 0.0 && w[1] == 0.0));
                }
                assert_eq!(gaps, 1, "{late_by} frames late every {every} s, blocks of {block}");
            }
        }
    }
}

/// An input clock that is a little faster than the output's makes the same delay, slowly.
#[test]
fn monitoring_keeps_up_with_a_faster_input_clock() {
    let mut rig = MonitorRig::new();
    let mut late = None;
    for i in 0..60 * 48_000 / 256 {
        // 1 frame in 2 560: 390 ppm, far more than two real devices differ by
        rig.capture(if i % 10 == 0 { 257 } else { 256 });
        late = rig.play(256);
        assert!(late.expect("no gap") < 300, "{late:?} frames late after {i} blocks");
    }
    assert!(late.is_some());
}
