//! CORE-07/08 and DATA-02: removing an automated/mapped instance orphans its curves and
//! drops its mappings with an exact undo; effect and rack preset files round-trip.

use rawdawg_project::preset::{MAX_MANIFEST_BYTES, PresetError, PresetManifest, read_preset, write_preset};
use rawdawg_project::{AutomationCurve, AutomationMode, AutomationPoint, AutomationTarget, Command, History, Instance, Interpolation, MidiMapping, PluginFormat, Project};
use rawdawg_types::units::Tick;
use rawdawg_types::{CurveId, MappingId, PointId};

#[test]
fn removing_an_instance_orphans_its_curves_drops_its_mappings_and_undo_restores_both() {
    let mut p = Project::new_default("orphans", serde_json::json!({}));
    let mut h = History::new();
    let ch = p.channels[0].clone();
    let inst = ch.instrument.id;
    let curve = AutomationCurve {
        id: CurveId::new(),
        name: "cutoff".into(),
        target: AutomationTarget { instance_id: inst, param_id: 7 },
        points: vec![AutomationPoint { id: PointId::new(), tick: Tick(0), value: 0.3, interpolation: Interpolation::Linear }],
        mode: AutomationMode::Read,
        disabled: false,
        pattern_id: None,
    };
    h.apply(&mut p, Command::AddAutomationCurve { curve: curve.clone() }).unwrap();
    let mapping =
        MidiMapping { id: MappingId::new(), device: None, channel: None, cc: 1, target: AutomationTarget { instance_id: inst, param_id: 7 }, min: 0.0, max: 1.0, invert: false };
    h.apply(&mut p, Command::SetMidiMappings { mappings: vec![mapping.clone()] }).unwrap();
    // an insert with its own curve and mapping
    let master = p.mixer.master_id;
    let fx = Instance::native("native.fx.eq", serde_json::Value::Null);
    let fx_id = fx.id;
    h.apply(&mut p, Command::AddInsert { mixer_id: master, instance: fx, index: None }).unwrap();
    let fx_curve = AutomationCurve {
        id: CurveId::new(),
        name: "gain".into(),
        target: AutomationTarget { instance_id: fx_id, param_id: 1 },
        points: vec![],
        mode: AutomationMode::Read,
        disabled: false,
        pattern_id: None,
    };
    h.apply(&mut p, Command::AddAutomationCurve { curve: fx_curve.clone() }).unwrap();
    // remove the channel: the curve is kept but disabled, the mapping is gone, the project stays valid
    h.apply(&mut p, Command::RemoveChannel { id: ch.id }).unwrap();
    rawdawg_project::validate(&p).unwrap();
    let c = p.automation.iter().find(|c| c.id == curve.id).expect("orphan curve kept");
    assert!(c.disabled && c.points.len() == 1 && c.target.instance_id == inst, "orphan keeps its points and target");
    assert!(p.midi_mappings.is_empty(), "mappings of a removed instance are dropped");
    assert!(!p.automation.iter().find(|c| c.id == fx_curve.id).unwrap().disabled, "other curves untouched");
    h.undo(&mut p).unwrap();
    let c = p.automation.iter().find(|c| c.id == curve.id).unwrap();
    assert!(!c.disabled, "undo re-enables the curve");
    assert_eq!(p.midi_mappings, vec![mapping], "undo restores the mapping");
    assert!(p.channels.iter().any(|x| x.id == ch.id));
    // same for inserts
    h.apply(&mut p, Command::RemoveInsert { mixer_id: master, instance_id: fx_id }).unwrap();
    rawdawg_project::validate(&p).unwrap();
    assert!(p.automation.iter().find(|c| c.id == fx_curve.id).unwrap().disabled);
    h.undo(&mut p).unwrap();
    assert!(!p.automation.iter().find(|c| c.id == fx_curve.id).unwrap().disabled);
    assert_eq!(p.mixer_channel(master).unwrap().inserts.len(), 1);
    // repairing: retarget the orphan to another instance re-enables it
    h.apply(&mut p, Command::RemoveChannel { id: ch.id }).unwrap();
    let repaired =
        AutomationCurve { target: AutomationTarget { instance_id: fx_id, param_id: 7 }, disabled: false, ..p.automation.iter().find(|c| c.id == curve.id).unwrap().clone() };
    h.apply(&mut p, Command::UpdateAutomationCurve { curve: repaired }).unwrap();
    rawdawg_project::validate(&p).unwrap();
    assert!(!p.automation.iter().find(|c| c.id == curve.id).unwrap().disabled);
}

#[test]
fn effect_and_rack_presets_round_trip_through_files() {
    let dir = std::env::temp_dir().join(format!("rawdawg-presets-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let state = serde_json::json!({ "version": 1, "params": { "decay": 0.7, "mix": 0.4 } });
    let m = PresetManifest::new_effect("Big hall", "native.fx.reverb", state.clone());
    let path = dir.join("hall.rawdawgpreset");
    write_preset(&path, &m, &[]).unwrap();
    let back = read_preset(&path).unwrap();
    assert_eq!(back.manifest.kind, "effect");
    assert_eq!(back.manifest.type_id, "native.fx.reverb");
    assert_eq!(back.manifest.state, state);
    assert_eq!(back.manifest.name, "Big hall");
    // rack: two inserts with bypass/mix come back as fresh instances in order
    let mut a = Instance::native("native.fx.eq", serde_json::json!({ "version": 1, "params": { "output": 0.5 } }));
    a.display_name = "EQ".into();
    let mut b = Instance::native("native.fx.compressor", serde_json::Value::Null);
    b.bypass = true;
    b.mix = 0.25;
    let (rack, assets) = PresetManifest::new_rack("Vocal chain", &[a.clone(), b.clone()]).unwrap();
    assert!(assets.is_empty());
    let rpath = dir.join("vocal.rawdawgpreset");
    write_preset(&rpath, &rack, &[]).unwrap();
    let loaded = read_preset(&rpath).unwrap();
    assert_eq!(loaded.manifest.kind, "rack");
    let inserts = loaded.rack_inserts().unwrap();
    assert_eq!(inserts.len(), 2);
    assert_eq!(inserts[0].type_id.as_str(), "native.fx.eq");
    assert_eq!(inserts[0].display_name, "EQ");
    assert_eq!(inserts[0].state, a.state);
    assert_ne!(inserts[0].id, a.id, "fresh ids");
    assert!(inserts[1].bypass && (inserts[1].mix - 0.25).abs() < 1e-6);
    let _ = std::fs::remove_dir_all(&dir);
}

fn plugin(format: PluginFormat, id: &str, name: &str, state: serde_json::Value) -> Instance {
    let mut inst = Instance::external(format, id, name, "Example Audio", "2.1.0", Some(format!("/plugins/{id}")));
    inst.state = state;
    inst
}

/// `inst` with the id of `of`, to compare everything else.
fn with_id(inst: &Instance, of: &Instance) -> Instance {
    Instance { id: of.id, ..inst.clone() }
}

#[test]
fn a_rack_preset_brings_hosted_plugins_back_as_they_were() {
    use rawdawg_types::b64;
    let dir = std::env::temp_dir().join(format!("rawdawg-rack-plugins-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let big: Vec<u8> = (0..200_000u32).map(|i| (i.wrapping_mul(2_654_435_761) >> 24) as u8).collect();
    let eq = Instance::native("native.fx.eq", serde_json::json!({ "version": 1, "params": { "output": 0.5 } }));
    let mut small = plugin(PluginFormat::Clap, "com.example.fx", "Example FX", serde_json::json!({ "format": "clap", "plugin_id": "com.example.fx", "clap_state_b64": "AAEC" }));
    small.bypass = true;
    small.mix = 0.25;
    let vst3 = |controller: &str| serde_json::json!({ "format": "vst3", "plugin_id": "ABCD", "vst3_component_b64": b64::encode(&big), "vst3_controller_b64": controller });
    let large = plugin(PluginFormat::Vst3, "ABCD", "Big Verb", vst3("AAEC"));
    // the same large state in a second insert, and a plugin that was never edited
    let twin = plugin(PluginFormat::Vst3, "ABCD", "Big Verb 2", vst3("AwQF"));
    let untouched = plugin(PluginFormat::Clap, "com.example.new", "New FX", serde_json::Value::Null);
    let chain = [small, eq, large, twin, untouched];
    let (manifest, assets) = PresetManifest::new_rack("Chain", &chain).unwrap();
    assert_eq!(assets.len(), 1, "one file for the bytes two inserts share");
    assert_eq!(assets[0].1, big, "the plugin's bytes, not base64");
    let path = dir.join("chain.rawdawgpreset");
    write_preset(&path, &manifest, &assets).unwrap();
    let back = read_preset(&path).unwrap().rack_inserts().unwrap();
    assert_eq!(back.len(), chain.len());
    for (b, saved) in back.iter().zip(&chain) {
        assert_ne!(b.id, saved.id, "a fresh id");
        assert_eq!(with_id(b, saved), *saved);
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_rack_preset_that_cannot_hold_or_return_a_plugin_state_says_so() {
    let dir = std::env::temp_dir().join(format!("rawdawg-rack-refusals-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    // the state's file was missing when the project was opened: not in memory, so not saved
    let file = format!("plugin-state/{}.bin", "a".repeat(64));
    let lost = plugin(PluginFormat::Clap, "com.example.fx", "Example FX", serde_json::json!({ "clap_state_b64": { "plugin_state_file": file, "bytes": 5 } }));
    let mut older = plugin(PluginFormat::Clap, "com.example.fx", "Example FX", serde_json::Value::Null);
    older.opaque_state_path = Some(file.clone());
    for inst in [&lost, &older] {
        let err = PresetManifest::new_rack("Chain", std::slice::from_ref(inst)).unwrap_err();
        assert!(matches!(&err, PresetError::StateNotRead { name, file: f } if name == "Example FX" && *f == file), "{err}");
    }
    // a preset that could not be read back is not written
    let path = dir.join("rack.rawdawgpreset");
    let huge = Instance::native("native.fx.eq", serde_json::json!({ "note": "x".repeat(MAX_MANIFEST_BYTES as usize) }));
    let (manifest, assets) = PresetManifest::new_rack("Chain", &[huge]).unwrap();
    assert!(matches!(write_preset(&path, &manifest, &assets), Err(PresetError::TooLarge { .. })));
    assert!(!path.exists());
    // reading: every insert comes back as it was, or none does
    let read = |inserts: serde_json::Value| {
        let (mut manifest, _) = PresetManifest::new_rack("Chain", &[]).unwrap();
        manifest.state = serde_json::json!({ "inserts": inserts });
        write_preset(&path, &manifest, &[]).unwrap();
        read_preset(&path).unwrap().rack_inserts()
    };
    let eq = serde_json::json!({ "type_id": "native.fx.eq" });
    for (bad, why) in [
        (serde_json::json!({ "type_id": "com.example.au", "format": "au" }), "a plugin format this version does not know"),
        (serde_json::json!({ "format": "clap" }), "no type"),
        (serde_json::json!({ "type_id": "x", "format": "clap", "state": { "clap_state_b64": { "preset_asset": "gone.bin", "bytes": 5 } } }), "gone.bin is missing"),
        (serde_json::json!({ "type_id": "x", "format": "clap", "state": lost.state }), "not in the preset"),
    ] {
        let err = read(serde_json::json!([eq, bad])).unwrap_err().to_string();
        assert!(err.contains("effect 2") && err.contains(why), "{err}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn rack_presets_written_before_the_plugin_format_was_stored_still_load() {
    let (mut manifest, _) = PresetManifest::new_rack("Old", &[]).unwrap();
    let state = serde_json::json!({ "format": "vst3", "plugin_id": "ABCD", "vst3_component_b64": "AAEC", "vst3_controller_b64": "" });
    // (a native effect's own state may use any name: only a plugin's state naming that very
    // plugin makes it one)
    let native_state = serde_json::json!({ "format": "vst3", "plugin_id": "other" });
    manifest.state = serde_json::json!({ "inserts": [
        { "type_id": "native.fx.eq", "display_name": "EQ", "state": native_state, "bypass": false, "mix": 1.0 },
        { "type_id": "ABCD", "display_name": "Big Verb", "state": state, "bypass": true, "mix": 0.5 },
    ] });
    let file = rawdawg_project::preset::PresetFile { manifest, assets: vec![], revision: String::new() };
    let inserts = file.rack_inserts().unwrap();
    assert_eq!((inserts[0].format, &inserts[0].state, inserts[0].state_version), (PluginFormat::Native, &native_state, 1));
    assert_eq!((inserts[1].format, inserts[1].type_id.as_str(), &inserts[1].state), (PluginFormat::Vst3, "ABCD", &state));
    assert!(inserts[1].bypass && inserts[1].mix == 0.5);
}
