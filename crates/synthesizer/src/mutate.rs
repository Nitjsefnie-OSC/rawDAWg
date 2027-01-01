//! Deterministic randomization, evolution and breeding (SYN-03/SYN-04, DSP.md §4).
//!
//! A candidate is a pure function of (parent, seed, chaos, locks). Chaos tiers:
//! low perturbs a few continuous parameters in their perceptual (normalized)
//! domain; mid also reshapes waveforms, envelopes, modulation and unison; high
//! may replace generator topology within the layer/cost limits. Locked
//! categories/parameters are never touched; a locked layer structure is kept.

use crate::audition::{AuditionSpec, Rejection, SoundFeatures, validate_candidate};
use crate::params::{self, DESCRIPTORS, ParamBlock};
use crate::patch::{Generator, Layer, Locks, MAX_LAYERS, MAX_MOD_ROUTES, ModRoute, ModSource, ModTarget, Patch};
use rawdawg_dsp::processor::Processor;
use rawdawg_dsp::rng::DeterministicRng;
use rawdawg_dsp::wavetable::CYCLE_LEN;
use rawdawg_types::ParamId;
use rawdawg_types::params::{ParamCategory, ParamDescriptor, ParamMapping};

/// The version of the algorithm below, stamped on every sound it generates (`mutate_once`,
/// `breed`; stored with the sound and with presets). Bumped whenever the same inputs (parent,
/// seed, chaos, locks) can give another sound; a sound keeps the version it was made with.
/// Which candidates `mutate` refuses is no part of it: a sound records the seed and the chaos of
/// the attempt that made it, not those it was asked with.
/// A test pins what this version decides (`the_algorithm_decides_what_its_version_says`).
///
/// 1: rawDAWg up to 0.4. 2: per-oscillator Transpose (ADR 0015): a new layer's fifth is a
/// transposition instead of coarse tuning, and the four transposition parameters are among the
/// parameters a mutation picks from. 3: Breed keeps the active parent's tuning and vibrato while
/// Pitch is locked (issue #131), and its graph's node parameters in every locked category.
/// 4: a structural change that would lose a locked wave or parameter is left out (issue #132).
/// 5: Breed blends the modulation routes both parents have and takes any other whole or not at
/// all, instead of joining the source of one with the target of another (issue #133).
/// 6: a child of parents with different voice counts has one of theirs, not 1 (issue #124).
/// 7: the time of a Delay node in the voice graph stays within the 500 ms it can play (issue #123).
pub const ALGORITHM_VERSION: u32 = 7;
/// Bounded candidate attempts before falling back to a smaller mutation.
pub const MAX_ATTEMPTS: u32 = 8;

#[derive(Clone, Debug, PartialEq)]
pub struct MutationSpec {
    pub seed: u64,
    /// 0..100.
    pub chaos: f32,
    pub locks: Locks,
    /// Validate by offline audition (always true in the app; tests may skip for speed).
    pub audition: Option<AuditionSpec>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct MutationResult {
    pub patch: Patch,
    pub features: Option<SoundFeatures>,
    /// Attempts consumed (1 = first candidate accepted).
    pub attempts: u32,
    /// Chaos actually used (reduced on fallback).
    pub chaos_used: f32,
}

fn mutable_descriptors(patch: &Patch, locks: &Locks) -> Vec<&'static ParamDescriptor> {
    DESCRIPTORS
        .iter()
        .filter(|d| !d.flags.read_only && !d.flags.hidden && !locks.is_param_locked(d))
        .filter(|d| match params::decode(d.id.0) {
            Some(ParamBlock::Layer { layer, .. }) => layer < patch.layers.len(),
            Some(ParamBlock::Gen { layer, offset }) => patch.layers.get(layer).is_some_and(|l| gen_offset_applies(l.generator.kind_index(), offset)),
            Some(ParamBlock::Mod { route, .. }) => route < patch.mod_routes.len(),
            // how the keys are played is the player's, not the sound's: a child keeps its parent's
            // arpeggiator (SYN-11), and the seeds of sounds made before it existed give them again
            Some(ParamBlock::Arp) => false,
            Some(ParamBlock::Global) => !matches!(d.id.0, params::MAX_VOICES | params::VOICE_MODE),
            _ => true,
        })
        .collect()
}

fn gen_offset_applies(kind: usize, offset: u32) -> bool {
    match kind {
        2 => offset <= params::G_FM_ALGORITHM,
        3 => matches!(offset, params::G_ADD_STRETCH | params::G_ADD_DETUNED),
        4 => (params::G_GRAIN_SIZE..=params::G_GRAIN_WINDOW).contains(&offset),
        5 => offset >= params::G_PLUCK_DAMPING,
        _ => false,
    }
}

/// Safe normalized ranges for a few parameters where the full range is unmusical at random.
fn safe_range(d: &ParamDescriptor) -> (f32, f32) {
    match d.id.0 {
        params::MASTER_GAIN => (d.to_normalized(-18.0), d.to_normalized(-6.0)),
        params::FILTER_CUTOFF => (d.to_normalized(120.0), 1.0),
        params::FILTER_RESONANCE => (0.0, d.to_normalized(8.0)),
        params::AMP_ATTACK | params::FENV_ATTACK => (0.0, d.to_normalized(2.0)),
        params::AMP_RELEASE | params::FENV_RELEASE => (d.to_normalized(0.02), d.to_normalized(4.0)),
        params::AMP_DECAY | params::FENV_DECAY => (d.to_normalized(0.01), d.to_normalized(4.0)),
        params::PORTAMENTO => (0.0, d.to_normalized(0.3)),
        _ => match params::decode(d.id.0) {
            Some(ParamBlock::Layer { offset: params::L_LEVEL, .. }) => (d.to_normalized(-18.0), d.to_normalized(3.0)),
            Some(ParamBlock::Layer { offset: params::L_COARSE, .. }) => (d.to_normalized(36.0), d.to_normalized(60.0)), // -12..+12 st
            Some(ParamBlock::Lfo { offset: params::LFO_RATE, .. }) => (0.0, d.to_normalized(12.0)),
            Some(ParamBlock::Gen { offset: params::G_GRAIN_DENSITY, .. }) => (d.to_normalized(8.0), d.to_normalized(120.0)),
            _ => (0.0, 1.0),
        },
    }
}

fn perturb(d: &ParamDescriptor, current: f32, amount: f32, rng: &mut DeterministicRng) -> f32 {
    let (lo, hi) = safe_range(d);
    match d.mapping {
        ParamMapping::Toggle => {
            if rng.chance(f64::from(amount) * 0.5) {
                if current >= 0.5 { 0.0 } else { 1.0 }
            } else {
                current
            }
        }
        ParamMapping::Discrete { steps } => {
            if rng.chance(f64::from(amount)) {
                let span = ((steps as f32 - 1.0) * amount).max(1.0);
                let cur = d.to_physical(current) as f32;
                let next = (cur + (rng.bipolar_f32() * span).round()).clamp(0.0, steps as f32 - 1.0);
                d.to_normalized(f64::from(next)).clamp(lo, hi)
            } else {
                current
            }
        }
        _ => {
            let delta = rng.gaussian() as f32 * 0.3 * amount;
            (current + delta).clamp(lo.min(hi), hi.max(lo))
        }
    }
}

/// Mutate a waveform cycle in the spectral domain (harmonic scaling/tilt) and time domain.
fn mutate_cycle(cycle: &[f32], amount: f32, rng: &mut DeterministicRng) -> Vec<f32> {
    let mut h = crate::sculpt::analyze(cycle);
    let n = h.magnitude.len();
    // random harmonic scaling with a smooth tilt and a few accents
    let tilt = rng.bipolar_f32() * amount * 1.5;
    for k in 1..n.min(256) {
        let kf = k as f32;
        let scale = 2f32.powf(tilt * (kf.log2() / 8.0)) * (1.0 + rng.bipolar_f32() * amount * 0.6).max(0.05);
        h.magnitude[k] = (h.magnitude[k] * scale).min(1.5);
    }
    for _ in 0..((amount * 6.0) as usize) {
        let k = 1 + rng.below(24) as usize;
        if k < n {
            h.magnitude[k] = (h.magnitude[k] + rng.unit_f32() * amount * 0.8).min(1.5);
        }
    }
    if rng.chance(f64::from(amount) * 0.5) {
        for k in 1..n.min(64) {
            h.phase[k] += rng.bipolar_f32() * amount * std::f32::consts::PI;
        }
    }
    let mut out = crate::sculpt::synthesize(&h);
    // light time-domain fold at high amounts for new character
    if amount > 0.5 && rng.chance(0.5) {
        let drive = 1.0 + (amount - 0.5) * 4.0;
        for s in &mut out {
            let x = *s * drive;
            let t = (x + 1.0).rem_euclid(4.0);
            *s = if t < 2.0 { t - 1.0 } else { 3.0 - t };
        }
    }
    // peak-normalize so levels stay comparable
    let peak = rawdawg_dsp::math::peak(&out).max(1e-3);
    for s in &mut out {
        *s = (*s / peak * 0.95).clamp(-1.0, 1.0);
    }
    out
}

/// Whether layer `index` may get another generator: not while its wave is locked, as a category
/// or by one parameter of the generator it has.
fn generator_is_free(index: usize, locks: &Locks) -> bool {
    !locks.is_category_locked(ParamCategory::Wave)
        && !locks.params.iter().any(|id| match params::decode(*id) {
            Some(ParamBlock::Gen { layer, .. }) => layer == index,
            Some(ParamBlock::Layer { layer, offset }) => layer == index && matches!(offset, params::L_WAVE | params::L_PULSE_WIDTH | params::L_WT_POSITION),
            _ => false,
        })
}

/// Whether layer `index` may be removed: not while waves are locked, nor while a parameter of it
/// or of a layer after it is, which would move to another number, away from its lock.
fn layer_is_removable(index: usize, locks: &Locks) -> bool {
    !locks.is_category_locked(ParamCategory::Wave)
        && !locks.params.iter().any(|id| matches!(params::decode(*id), Some(ParamBlock::Gen { layer, .. } | ParamBlock::Layer { layer, .. }) if layer >= index))
}

/// Produce one deterministic candidate (no validation).
pub fn mutate_once(parent: &Patch, seed: u64, chaos: f32, locks: &Locks) -> Patch {
    let chaos = if chaos.is_finite() { chaos.clamp(0.0, 100.0) } else { 35.0 };
    if chaos <= 0.0 {
        return parent.clone();
    }
    let amount = chaos / 100.0;
    let mut rng = DeterministicRng::new(seed, 0x5EED);
    let mut p = parent.clone();
    let topology_free = !locks.is_category_locked(ParamCategory::Topology);
    let wave_free = !locks.is_category_locked(ParamCategory::Wave);

    // High chaos: structural changes first so parameter passes apply to the new structure. A
    // change that a lock forbids is drawn and left out, so the rest of the seed stays the same.
    if amount > 0.7 && topology_free {
        if rng.chance(0.35) && p.layers.len() > 1 {
            let i = rng.below(p.layers.len() as u32) as usize;
            if layer_is_removable(i, locks) {
                p.layers.remove(i);
            }
        } else if rng.chance(0.4) && p.layers.len() < MAX_LAYERS {
            let kind = rng.below(6) as usize;
            let mut l = Layer::with_generator(Generator::default_of_kind(kind));
            l.level_db = -6.0;
            // the octave in the coarse tuning, the fifth in the transposition (ADR 0015)
            (l.coarse_semitones, l.transpose_semitones) = [(0, 0), (0, 0), (0, 0), (12, 0), (-12, 0), (0, 7)][rng.below(6) as usize];
            p.layers.push(l);
        }
        for (i, l) in p.layers.iter_mut().enumerate() {
            if rng.chance(0.3) {
                let kind = rng.below(6) as usize;
                if kind != l.generator.kind_index() && generator_is_free(i, locks) {
                    l.generator = match (kind, &l.generator) {
                        // keep the editable wave when converting to a granular source
                        (4, Generator::Wavetable { cycle, .. }) => Generator::Granular { settings: Default::default(), source: cycle.clone() },
                        _ => Generator::default_of_kind(kind),
                    };
                }
            }
        }
    }
    // Mid chaos: modulation routes and unison.
    if amount > 0.35 && !locks.is_category_locked(ParamCategory::Modulation) {
        let n_new = rng.below(1 + (amount * 3.0) as u32) as usize;
        for _ in 0..n_new {
            if p.mod_routes.len() >= MAX_MOD_ROUTES {
                break;
            }
            let source = ModSource::from_index(rng.below(ModSource::ALL.len() as u32) as usize);
            let target = ModTarget::from_index(rng.below(ModTarget::ALL.len() as u32) as usize);
            if target == ModTarget::Pitch && locks.is_category_locked(ParamCategory::Pitch) {
                continue;
            }
            p.mod_routes.push(ModRoute { source, target, depth: rng.bipolar_f32() * amount * 0.6, enabled: true });
        }
        for (i, lfo) in p.lfos.iter_mut().enumerate() {
            if rng.chance(0.4) {
                lfo.depth = (lfo.depth + rng.unit_f32() * amount).clamp(0.0, 1.0);
                lfo.rate_hz = (lfo.rate_hz * 2f32.powf(rng.bipolar_f32() * 3.0 * amount)).clamp(0.05, 12.0);
                lfo.shape = crate::patch::LfoShape::from_index(rng.below(5) as usize);
                lfo.per_voice = i % 2 == 1;
            }
        }
    }
    // Waveform reshaping (Wave category).
    if amount > 0.2 && wave_free {
        for l in &mut p.layers {
            if !rng.chance(0.8) {
                continue;
            }
            match &mut l.generator {
                Generator::Wavetable { cycle, frames, .. } => {
                    *cycle = mutate_cycle(cycle, amount, &mut rng);
                    for f in frames.iter_mut() {
                        *f = mutate_cycle(f, amount, &mut rng);
                    }
                }
                Generator::Granular { source, .. } => *source = mutate_cycle(source, amount, &mut rng),
                Generator::Additive(a) => {
                    for k in 0..a.amplitudes.len() {
                        a.amplitudes[k] = (a.amplitudes[k] * (1.0 + rng.bipolar_f32() * amount) + if rng.chance(0.1) { rng.unit_f32() * amount } else { 0.0 }).clamp(0.0, 1.0);
                    }
                }
                _ => {}
            }
        }
    }
    // Modular graph node parameters (topology is never changed by mutation; locked nodes stay).
    if !p.graph.is_empty() {
        crate::graph::mutate_params(&mut p.graph, amount, &mut rng, &|c| locks.is_category_locked(c));
    }
    // Continuous/discrete parameter perturbation through the descriptors.
    let mut synth = crate::synth::Synth::new(p.clone());
    let candidates = mutable_descriptors(&p, locks);
    let count = if amount < 0.35 { 1 + (amount * 12.0) as usize } else { (candidates.len() as f32 * amount * 0.5) as usize + 3 };
    let mut picked: Vec<usize> = Vec::new();
    for _ in 0..count.min(candidates.len()) {
        let i = rng.below(candidates.len() as u32) as usize;
        if !picked.contains(&i) {
            picked.push(i);
        }
    }
    for i in picked {
        let d = candidates[i];
        if let Some(cur) = synth.param(d.id) {
            let n = perturb(d, cur, amount, &mut rng);
            synth.set_param(d.id, n);
        }
    }
    let mut out = synth.patch().clone();
    out.mutation.seed = seed;
    out.mutation.chaos = chaos;
    out.mutation.locks = locks.clone();
    out.mutation.algorithm_version = ALGORITHM_VERSION;
    // keep the default safety: never above 0 dB master unless the parent already was
    if locks.is_category_locked(ParamCategory::Safety) {
        out.master_db = out.master_db.min(parent.master_db.max(-10.0));
    }
    out
}

/// Mutate with bounded validation attempts; falls back to smaller chaos, then to the parent.
pub fn mutate(parent: &Patch, spec: &MutationSpec) -> MutationResult {
    if spec.chaos <= 0.0 {
        return MutationResult { patch: parent.clone(), features: None, attempts: 0, chaos_used: 0.0 };
    }
    let mut chaos = spec.chaos;
    for attempt in 1..=MAX_ATTEMPTS {
        let seed = spec.seed.wrapping_add(u64::from(attempt - 1) * 0x9E37);
        let candidate = mutate_once(parent, seed, chaos, &spec.locks);
        if candidate.validate().is_ok() {
            match &spec.audition {
                None => return MutationResult { patch: candidate, features: None, attempts: attempt, chaos_used: chaos },
                Some(a) => match validate_candidate(&candidate, a) {
                    Ok(f) => return MutationResult { patch: candidate, features: Some(f), attempts: attempt, chaos_used: chaos },
                    Err(Rejection::Silent) | Err(Rejection::TooLoud) | Err(Rejection::NonFinite) | Err(Rejection::Invalid(_)) => {}
                },
            }
        }
        chaos *= 0.6;
    }
    MutationResult { patch: parent.clone(), features: None, attempts: MAX_ATTEMPTS, chaos_used: 0.0 }
}

/// Deterministic descendant `index` of `parent` at `generation`.
pub fn evolve(parent: &Patch, base_seed: u64, generation: u32, index: u32, chaos: f32, locks: &Locks, audition: Option<AuditionSpec>) -> MutationResult {
    let seed = rawdawg_dsp::rng::mix64(base_seed ^ (u64::from(generation) << 32) ^ u64::from(index));
    mutate(parent, &MutationSpec { seed, chaos, locks: locks.clone(), audition })
}

/// Layer `index` of a child, taken from the other parent. What is locked stays the active
/// parent's; where the active parent has no layer, a locked tuning is in tune with the note.
fn inherited_layer(other: &Layer, active: Option<&Layer>, index: usize, locks: &Locks) -> Layer {
    let alone = |l: Layer| crate::synth::Synth::new(Patch { layers: vec![l], ..Patch::default() });
    // from the active layer, so that a locked value is exactly the same, take over the unlocked ones
    let own = active.cloned().unwrap_or_else(|| Layer { coarse_semitones: 0, transpose_semitones: 0, fine_cents: 0.0, ..other.clone() });
    let theirs = alone(other.clone());
    let mut child = alone(Layer { generator: other.generator.clone(), ..own });
    for d in DESCRIPTORS.iter().filter(|d| !locks.is_param_locked(d)) {
        if let Some(ParamBlock::Layer { layer, offset }) = params::decode(d.id.0)
            && layer == index
        {
            let id = ParamId(params::layer_param(0, offset));
            if let Some(v) = theirs.param(id) {
                child.set_param(id, v);
            }
        }
    }
    let mut layer = Layer { generator: other.generator.clone(), ..child.patch().layers[0].clone() };
    // a layer is taken only where the active parent has none of its kind, so its generator has no
    // tuning of the active parent's to keep
    let tuning_locked = |offset| DESCRIPTORS.iter().any(|d| d.id.0 == params::gen_param(index as u32, offset) && locks.is_param_locked(d));
    match &mut layer.generator {
        Generator::Fm(s) if tuning_locked(params::G_FM_RATIO1) => (s.operators[0].ratio, s.operators[0].detune_cents) = (1.0, 0.0),
        Generator::Additive(s) if tuning_locked(params::G_ADD_STRETCH) => s.stretch = 0.0,
        Generator::Granular { settings, .. } if tuning_locked(params::G_GRAIN_SPREAD) => settings.pitch_spread_semitones = 0.0,
        _ => {}
    }
    layer
}

/// The modulation routes of a child of `a` (the active parent) and `b`. A route is what it joins:
/// one that both parents have, the same source to the same target wherever it stands in their
/// lists, is blended; any other is taken whole or left out. A child never has a route that
/// neither parent has (issue #133).
fn bred_routes(a: &[ModRoute], b: &[ModRoute], locks: &Locks, rng: &mut DeterministicRng) -> Vec<ModRoute> {
    if locks.is_category_locked(ParamCategory::Modulation) {
        return a.to_vec();
    }
    // vibrato is part of the pitch: while it is locked, the routes to Pitch are the active parent's
    let held = |r: &ModRoute| r.target == ModTarget::Pitch && locks.is_category_locked(ParamCategory::Pitch);
    let locked = |i: usize, offset| locks.params.contains(&params::mod_param(i as u32, offset));
    // a route left out moves those after it to another number, away from their locks
    let removable = |i: usize| !locks.params.iter().any(|id| matches!(params::decode(*id), Some(ParamBlock::Mod { route, .. }) if route >= i));
    let mut others: Vec<ModRoute> = b.iter().filter(|r| !held(r)).copied().collect();
    let mut child = Vec::with_capacity(MAX_MOD_ROUTES);
    for (i, own) in a.iter().enumerate() {
        if held(own) {
            child.push(*own);
        } else if let Some(k) = others.iter().position(|r| r.source == own.source && r.target == own.target) {
            let other = others.remove(k);
            let (t, switch) = (rng.unit_f32(), rng.chance(0.5));
            child.push(ModRoute {
                depth: if locked(i, params::MOD_DEPTH) { own.depth } else { own.depth + (other.depth - own.depth) * t },
                enabled: if switch && !locked(i, params::MOD_ENABLED) { other.enabled } else { own.enabled },
                ..*own
            });
        } else if rng.chance(0.5) || !removable(i) {
            child.push(*own);
        }
    }
    for other in others {
        if rng.chance(0.5) && child.len() < MAX_MOD_ROUTES {
            child.push(other);
        }
    }
    child
}

/// Blend two parents. `a` is the active parent whose locks are honored and whose
/// structure wins when the parents are incompatible.
pub fn breed(a: &Patch, b: &Patch, seed: u64, locks: &Locks) -> Patch {
    let mut rng = DeterministicRng::new(seed, 0xB4EED);
    let pitch_locked = locks.is_category_locked(ParamCategory::Pitch);
    let mut child = a.clone();
    let mut synth_a = crate::synth::Synth::new(a.clone());
    let synth_b = crate::synth::Synth::new(b.clone());
    // per-layer structure: same kind → blend; different → pick a parent's layer
    for i in 0..child.layers.len() {
        let Some(lb) = b.layers.get(i) else { continue };
        let la = &child.layers[i];
        let compatible = la.generator.kind_index() == lb.generator.kind_index();
        if !compatible {
            if rng.chance(0.5) && !locks.is_category_locked(ParamCategory::Topology) && generator_is_free(i, locks) {
                child.layers[i] = inherited_layer(lb, a.layers.get(i), i, locks);
            }
            continue;
        }
        if !locks.is_category_locked(ParamCategory::Wave) {
            let t = rng.unit_f32();
            match (&mut child.layers[i].generator, &lb.generator) {
                (Generator::Wavetable { cycle, .. }, Generator::Wavetable { cycle: cb, .. }) => {
                    *cycle = blend_cycles(cycle, cb, t);
                }
                (Generator::Granular { source, .. }, Generator::Granular { source: sb, .. }) => *source = blend_cycles(source, sb, t),
                (Generator::Additive(x), Generator::Additive(y)) => {
                    for (k, amp) in x.amplitudes.iter_mut().enumerate() {
                        if let Some(yb) = y.amplitudes.get(k) {
                            *amp = *amp + (yb - *amp) * t;
                        }
                    }
                }
                _ => {}
            }
        }
    }
    if !locks.is_category_locked(ParamCategory::Topology) && b.layers.len() > child.layers.len() && rng.chance(0.5) {
        for l in b.layers.iter().skip(child.layers.len()) {
            if child.layers.len() < MAX_LAYERS {
                child.layers.push(inherited_layer(l, None, child.layers.len(), locks));
            }
        }
    }
    // modular graph: identical topology → blend node parameters, otherwise inherit one parent's graph
    if child.graph.same_topology(&b.graph) {
        let t = rng.unit_f32();
        let graphs = [&a.graph, &b.graph];
        crate::graph::morph_params(&graphs, &[1.0 - t, t], &mut child.graph);
        crate::graph::keep_params(&mut child.graph, Some(&a.graph), &|c| locks.is_category_locked(c));
    } else if !locks.is_category_locked(ParamCategory::Topology) && rng.chance(0.5) {
        child.graph = b.graph.clone();
        if pitch_locked {
            crate::graph::keep_params(&mut child.graph, None, &|c| c == ParamCategory::Pitch);
        }
    }
    // continuous parameters: lerp with a random t per parameter; discrete: pick a parent
    let _ = synth_a.set_patch(child.clone());
    for d in DESCRIPTORS.iter() {
        // a modulation route is inherited as a whole, below
        let inherited_apart = matches!(params::decode(d.id.0), Some(ParamBlock::Arp | ParamBlock::Mod { .. }));
        if d.flags.read_only || locks.is_param_locked(d) || inherited_apart {
            continue;
        }
        let (Some(va), Some(vb)) = (synth_a.param(d.id), synth_b.param(d.id)) else { continue };
        if (va - vb).abs() < 1e-6 {
            continue;
        }
        let v = match d.mapping {
            ParamMapping::Toggle | ParamMapping::Discrete { .. } => {
                if rng.chance(0.5) {
                    va
                } else {
                    vb
                }
            }
            _ => va + (vb - va) * rng.unit_f32(),
        };
        synth_a.set_param(d.id, v);
    }
    let mut out = synth_a.patch().clone();
    out.mod_routes = bred_routes(&a.mod_routes, &b.mod_routes, locks, &mut rng);
    out.mutation.seed = seed;
    out.mutation.locks = locks.clone();
    out.mutation.algorithm_version = ALGORITHM_VERSION;
    out.name = format!("{} × {}", a.name, b.name);
    out
}

fn blend_cycles(a: &[f32], b: &[f32], t: f32) -> Vec<f32> {
    (0..CYCLE_LEN).map(|i| a[i] + (b.get(i).copied().unwrap_or(0.0) - a[i]) * t).collect()
}

/// Parameter ids touched between two patches (for UI highlighting / tests).
pub fn changed_params(a: &Patch, b: &Patch) -> Vec<ParamId> {
    let sa = crate::synth::Synth::new(a.clone());
    let sb = crate::synth::Synth::new(b.clone());
    DESCRIPTORS.iter().filter(|d| sa.param(d.id).zip(sb.param(d.id)).is_some_and(|(x, y)| (x - y).abs() > 1e-6)).map(|d| d.id).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audition::{AuditionSpec, render_patch};

    /// An existing sound, made by version 1 of the algorithm, with a second layer.
    fn sound_made_by_version_1() -> Patch {
        let mut p = Patch::default();
        p.layers.push(Layer { transpose_semitones: 3, ..Layer::basic(rawdawg_dsp::oscillator::BasicWave::Saw) });
        p.mutation.algorithm_version = 1;
        p.mutation.seed = 77;
        p
    }

    #[test]
    fn new_sounds_carry_the_current_version_and_existing_sounds_keep_theirs() {
        let old = sound_made_by_version_1();
        // the sound keeps its version through saving, loading and editing
        let back = Patch::from_json(&old.to_json()).unwrap();
        assert_eq!(back.mutation.algorithm_version, 1);
        let mut synth = crate::synth::Synth::new(back);
        synth.set_param(ParamId(params::FILTER_CUTOFF), 0.4);
        assert_eq!(synth.patch().mutation.algorithm_version, 1, "an edit is not a mutation");
        // everything generated from it is stamped with the version that generated it
        let mut unlocked = Locks::default();
        unlocked.set_category(ParamCategory::Pitch, false);
        for seed in 0..20u64 {
            for locks in [Locks::default(), unlocked.clone()] {
                let child = mutate_once(&old, seed, 60.0, &locks);
                assert_eq!((child.mutation.algorithm_version, child.mutation.seed), (7, seed));
                assert_eq!(breed(&old, &child, seed, &locks).mutation.algorithm_version, 7);
            }
            let r = evolve(&old, 9, 1, seed as u32, 80.0, &Locks::default(), None);
            assert_eq!(r.patch.mutation.algorithm_version, 7, "evolve {seed}");
        }
        // chaos 0 changes nothing, so the sound stays what it was
        assert_eq!(mutate(&old, &spec(5, 0.0)).patch.mutation.algorithm_version, 1);
    }

    /// What the algorithm decided for one child, in terms no float rounding can change: layer
    /// kinds and tunings, modulation routes, and which parameters moved by more than 0.001.
    fn decisions(parent: &Patch, child: &Patch) -> String {
        use std::fmt::Write;
        let (a, b) = (crate::synth::Synth::new(parent.clone()), crate::synth::Synth::new(child.clone()));
        let mut s = String::new();
        for l in &child.layers {
            let _ = write!(s, "{}:{}:{}:{} ", l.generator.kind_index(), l.coarse_semitones, l.transpose_semitones, l.enabled);
        }
        for r in &child.mod_routes {
            let _ = write!(s, "{:?}>{:?} ", r.source, r.target);
        }
        for d in DESCRIPTORS.iter() {
            match (a.param(d.id), b.param(d.id)) {
                (Some(x), Some(y)) if (x - y).abs() > 1e-3 => {
                    let _ = write!(s, "{},", d.id.0);
                }
                (x, y) if x.is_some() != y.is_some() => {
                    let _ = write!(s, "~{},", d.id.0);
                }
                _ => {}
            }
        }
        s.push('\n');
        s
    }

    #[test]
    fn the_algorithm_decides_what_its_version_says() {
        let parent = sound_made_by_version_1();
        let mut pitch_free = Locks::default();
        pitch_free.set_category(ParamCategory::Pitch, false);
        let nothing_locked = Locks { categories: vec![], params: vec![] };
        let mut waves_locked = Locks::default();
        waves_locked.set_category(ParamCategory::Wave, true);
        let mut one_level_locked = pitch_free.clone();
        one_level_locked.set_param(params::layer_param(0, params::L_LEVEL), true);
        let mut all = String::new();
        for locks in [Locks::default(), pitch_free, nothing_locked, waves_locked, one_level_locked] {
            for chaos in [20.0, 60.0, 100.0] {
                for seed in 0..48u64 {
                    let child = mutate_once(&parent, seed, chaos, &locks);
                    all += &decisions(&parent, &child);
                    all += &decisions(&parent, &breed(&parent, &child, seed, &locks));
                    // (a mutation keeps the voice count, so this parent is given another)
                    let fewer_voices = Patch { max_voices: 8, ..child };
                    all += &decisions(&parent, &breed(&parent, &fewer_voices, seed, &locks));
                }
            }
        }
        // FNV-1a, 64 bits
        let hash = all.bytes().fold(0xcbf2_9ce4_8422_2325u64, |h, b| (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3));
        assert_eq!(
            (ALGORITHM_VERSION, hash),
            (7, 0x1840_33a7_9964_e84d),
            "the same seeds now give other sounds: bump ALGORITHM_VERSION, say what changed in its comment, and pin the new hash"
        );
    }

    #[test]
    fn a_new_layer_takes_its_fifth_as_a_transposition_and_its_octave_as_coarse_tuning() {
        let parent = Patch::default();
        let mut seen = std::collections::HashSet::new();
        for seed in 0..400u64 {
            let child = mutate_once(&parent, seed, 100.0, &Locks::default());
            if let Some(l) = child.layers.get(1) {
                assert_eq!(l.coarse_semitones % 12, 0, "seed {seed}");
                seen.insert((l.coarse_semitones, l.transpose_semitones));
            }
        }
        assert!(seen.contains(&(0, 7)) && seen.contains(&(12, 0)), "{seen:?}");
    }

    #[test]
    fn with_pitch_unlocked_transposition_varies_within_its_range() {
        let mut parent = Patch::default();
        parent.layers[0].transpose_semitones = -4;
        let mut locks = Locks::default();
        locks.set_category(ParamCategory::Pitch, false);
        let mut seen = std::collections::HashSet::new();
        for seed in 0..60u64 {
            let child = mutate_once(&parent, seed, 100.0, &locks);
            assert!(child.validate().is_ok(), "seed {seed}: {:?}", child.validate());
            seen.extend(child.layers.iter().map(|l| l.transpose_semitones));
        }
        assert!(seen.len() > 3, "transpositions seen: {seen:?}");
    }

    fn spec(seed: u64, chaos: f32) -> MutationSpec {
        MutationSpec { seed, chaos, locks: Locks::default(), audition: None }
    }

    #[test]
    fn same_seed_same_patch_and_chaos_zero_is_identity() {
        let parent = Patch::default();
        let a = mutate(&parent, &spec(7, 50.0)).patch;
        let b = mutate(&parent, &spec(7, 50.0)).patch;
        assert_eq!(a, b);
        let c = mutate(&parent, &spec(8, 50.0)).patch;
        assert_ne!(a, c);
        let z = mutate(&parent, &spec(7, 0.0));
        assert_eq!(z.patch, parent);
        assert_eq!(z.attempts, 0);
    }

    #[test]
    fn default_locks_preserve_root_pitch_safety_and_routing() {
        let mut parent = Patch::default();
        parent.layers[0].transpose_semitones = 7;
        let mut locks = Locks::default();
        locks.set_param(params::FILTER_CUTOFF, true);
        for seed in 0..60u64 {
            let child = mutate_once(&parent, seed, 100.0, &locks);
            assert!(child.validate().is_ok(), "seed {seed}: {:?}", child.validate());
            assert_eq!(child.tuning, parent.tuning, "seed {seed}: tuning locked");
            for (i, l) in child.layers.iter().enumerate() {
                if let Some(pl) = parent.layers.get(i) {
                    assert_eq!(l.coarse_semitones, pl.coarse_semitones, "seed {seed} layer {i} coarse");
                    assert_eq!(l.fine_cents, pl.fine_cents, "seed {seed} layer {i} fine");
                    assert_eq!(l.transpose_semitones, pl.transpose_semitones, "seed {seed} layer {i} transpose");
                }
                if let Generator::Fm(s) = &l.generator {
                    assert_eq!(s.operators[0].ratio, 1.0, "seed {seed}: carrier ratio is pitch-locked");
                }
            }
            assert_eq!(child.filter.cutoff_hz, parent.filter.cutoff_hz, "seed {seed}: per-param lock");
            assert!(child.master_db <= -6.0, "seed {seed}: safety keeps master bounded ({})", child.master_db);
            assert!(!child.mod_routes.iter().any(|r| r.target == ModTarget::Pitch), "seed {seed}: no pitch modulation routes while pitch is locked");
        }
    }

    #[test]
    fn thousand_seeds_stay_valid_and_finite() {
        let parent = Patch::default();
        let locks = Locks::default();
        for seed in 0..1000u64 {
            let chaos = (seed % 101) as f32;
            let child = mutate_once(&parent, seed, chaos, &locks);
            assert!(child.validate().is_ok(), "seed {seed} chaos {chaos}: {:?}", child.validate());
            assert!(child.layers.len() <= MAX_LAYERS);
            assert!(child.to_json().len() < 4_000_000);
        }
        // a sample of them must render finite audio
        for seed in (0..1000u64).step_by(97) {
            let child = mutate_once(&parent, seed, 80.0, &locks);
            let audition = render_patch(&child, &AuditionSpec { hold_seconds: 0.1, tail_seconds: 0.05, ..Default::default() }).unwrap();
            assert!(audition.is_finite(), "seed {seed}");
        }
    }

    #[test]
    fn default_chaos_mutations_differ_perceptibly_and_are_not_silent() {
        let parent = Patch::default();
        let aud = AuditionSpec { hold_seconds: 0.25, tail_seconds: 0.1, ..Default::default() };
        let parent_f = SoundFeatures::of(&render_patch(&parent, &aud).unwrap(), aud.sample_rate);
        let mut different = 0;
        let n = 30;
        for seed in 0..n {
            let r = mutate(&parent, &MutationSpec { seed, chaos: 35.0, locks: Locks::default(), audition: Some(aud) });
            let f = r.features.expect("validated candidate carries features");
            assert!(f.rms >= 0.003, "seed {seed}: silent candidate accepted");
            if f.distance(&parent_f) > 0.08 || !changed_params(&parent, &r.patch).is_empty() && f.distance(&parent_f) > 0.03 {
                different += 1;
            }
        }
        assert!(different * 10 >= n * 9, "only {different}/{n} default-chaos mutations differ perceptibly");
    }

    #[test]
    fn a_sound_panned_hard_to_either_side_can_be_randomized() {
        let aud = AuditionSpec { hold_seconds: 0.3, tail_seconds: 0.1, ..Default::default() };
        for pan in [-1.0, 1.0] {
            let mut parent = Patch::default();
            parent.layers[0].pan = pan;
            for seed in 0..30 {
                let r = mutate(&parent, &MutationSpec { seed, chaos: 35.0, locks: Locks::default(), audition: Some(aud) });
                assert!(r.chaos_used > 0.0, "pan {pan}, seed {seed}: no variation found");
                assert_ne!(r.patch, parent, "pan {pan}, seed {seed}");
                // the recorded seed and chaos give the sound again
                assert_eq!(mutate_once(&parent, r.patch.mutation.seed, r.patch.mutation.chaos, &Locks::default()), r.patch);
            }
        }
    }

    #[test]
    fn evolution_descendants_are_distinct_and_deterministic() {
        let parent = Patch::default();
        let locks = Locks::default();
        let gen1: Vec<Patch> = (0..9).map(|i| evolve(&parent, 42, 1, i, 35.0, &locks, None).patch).collect();
        let again: Vec<Patch> = (0..9).map(|i| evolve(&parent, 42, 1, i, 35.0, &locks, None).patch).collect();
        assert_eq!(gen1, again);
        for i in 0..9 {
            for j in (i + 1)..9 {
                assert_ne!(gen1[i], gen1[j], "descendants {i} and {j} identical");
            }
            assert_ne!(gen1[i], parent);
        }
        let gen2 = evolve(&gen1[3], 42, 2, 0, 35.0, &locks, None).patch;
        assert_ne!(gen2, gen1[3]);
    }

    #[test]
    fn breed_blends_and_honors_locks() {
        let a = Patch::default();
        let mut b = mutate_once(&a, 99, 60.0, &Locks::default());
        b.filter.cutoff_hz = 400.0;
        b.name = "B".into();
        let child = breed(&a, &b, 1, &Locks::default());
        assert!(child.validate().is_ok());
        assert!(child.filter.cutoff_hz <= 20_000.0 && child.filter.cutoff_hz >= 400.0);
        assert_eq!(child.tuning, a.tuning, "pitch lock from the active parent");
        let same = breed(&a, &b, 1, &Locks::default());
        assert_eq!(child, same, "deterministic");
        let mut locks = Locks::default();
        locks.set_param(params::FILTER_CUTOFF, true);
        let locked = breed(&a, &b, 2, &locks);
        assert_eq!(locked.filter.cutoff_hz, a.filter.cutoff_hz);
    }

    /// A parent with everything Breed can bring another tuning in with: an oscillator of another
    /// kind, more oscillators, vibrato, and a graph with a tuned oscillator.
    fn detuned_parent(kind: usize) -> Patch {
        let mut b = Patch::default();
        let mut l = Layer::with_generator(Generator::default_of_kind(kind));
        (l.coarse_semitones, l.transpose_semitones, l.fine_cents) = (-12, 5, 33.0);
        match &mut l.generator {
            Generator::Fm(s) => (s.operators[0].ratio, s.operators[0].detune_cents) = (1.5, 40.0),
            Generator::Additive(s) => (s.stretch, s.detuned) = (0.03, true),
            Generator::Granular { settings, .. } => settings.pitch_spread_semitones = 9.0,
            _ => {}
        }
        b.layers = vec![l.clone(), l];
        b.mod_routes = vec![
            ModRoute { source: ModSource::Velocity, target: ModTarget::Cutoff, depth: 0.5, enabled: true },
            ModRoute { source: ModSource::Lfo1, target: ModTarget::Pitch, depth: 0.7, enabled: true },
        ];
        b.graph = graph_with_oscillator(7.0);
        b
    }

    fn graph_with_oscillator(semitones: f32) -> crate::graph::Graph {
        use crate::graph::{Graph, Node, NodeKind, Scope, SubGraph};
        let mut g = Graph { voice: SubGraph::passthrough(Scope::Voice), ..Graph::default() };
        let mut osc = Node::new(g.voice.next_id(), NodeKind::Osc, 0.0, 0.0);
        (osc.params[1], osc.params[2]) = (semitones, semitones);
        g.voice.nodes.push(osc);
        g
    }

    /// Every pitch of a sound that the Pitch lock covers.
    fn tuning_of(p: &Patch) -> Vec<(i32, i32, f32, f32, f32)> {
        let of = |l: &Layer| match &l.generator {
            Generator::Fm(s) => (s.operators[0].ratio, s.operators[0].detune_cents),
            Generator::Additive(s) => (1.0, s.stretch),
            Generator::Granular { settings, .. } => (1.0, settings.pitch_spread_semitones),
            _ => (1.0, 0.0),
        };
        p.layers.iter().map(|l| (l.coarse_semitones, l.transpose_semitones, l.fine_cents, of(l).0, of(l).1)).collect()
    }

    fn vibrato(p: &Patch) -> Vec<ModRoute> {
        p.mod_routes.iter().filter(|r| r.target == ModTarget::Pitch).copied().collect()
    }

    fn graph_tuning(p: &Patch) -> Vec<(f32, f32)> {
        p.graph.voice.nodes.iter().filter(|n| n.kind == crate::graph::NodeKind::Osc).map(|n| (n.param(1), n.param(2))).collect()
    }

    #[test]
    fn breeding_with_pitch_locked_keeps_the_active_parents_tuning_and_vibrato() {
        let mut plain = Patch::default();
        plain.layers[0].fine_cents = 4.0;
        plain.layers[0].coarse_semitones = 12;
        let mut wobbly = plain.clone();
        wobbly.mod_routes = vec![
            ModRoute { source: ModSource::ModWheel, target: ModTarget::Pitch, depth: 0.1, enabled: true },
            ModRoute { source: ModSource::Lfo2, target: ModTarget::Cutoff, depth: 0.2, enabled: true },
        ];
        wobbly.graph = graph_with_oscillator(-5.0);
        let (mut swapped, mut added, mut inherited) = (0, 0, 0);
        for a in [&plain, &wobbly] {
            for kind in 0..6 {
                let b = detuned_parent(kind);
                for seed in 0..100u64 {
                    let child = breed(a, &b, seed, &Locks::default());
                    let at = format!("kind {kind}, seed {seed}");
                    assert!(child.validate().is_ok(), "{at}: {:?}", child.validate());
                    let t = tuning_of(&child);
                    assert_eq!(t[0], (12, 0, 4.0, 1.0, 0.0), "{at}: the first oscillator");
                    assert!(t[1..].iter().all(|x| *x == (0, 0, 0.0, 1.0, 0.0)), "{at}: an added oscillator plays the note: {t:?}");
                    assert_eq!(vibrato(&child), vibrato(a), "{at}: vibrato");
                    let own = if a.graph.is_empty() { (0.0, 0.0) } else { (-5.0, -5.0) };
                    assert!(graph_tuning(&child).iter().all(|x| *x == own), "{at}: graph {:?}", graph_tuning(&child));
                    swapped += usize::from(child.layers[0].generator.kind_index() != a.layers[0].generator.kind_index());
                    added += child.layers.len() - 1;
                    inherited += usize::from(a.graph.is_empty() && !child.graph.is_empty());
                }
            }
        }
        assert!(swapped > 200 && added > 200 && inherited > 100, "the other parent's structure still comes in: {swapped} {added} {inherited}");
    }

    #[test]
    fn breeding_keeps_the_active_graphs_parameters_in_every_locked_category() {
        use crate::graph::{Node, NodeKind};
        let with_nodes = |cutoff: f32, drive: f32| {
            let mut p = Patch { graph: graph_with_oscillator(0.0), ..Patch::default() };
            let mut filter = Node::new(p.graph.voice.next_id(), NodeKind::Filter, 0.0, 0.0);
            filter.params[1] = cutoff;
            p.graph.voice.nodes.push(filter);
            let mut shaper = Node::new(p.graph.voice.next_id(), NodeKind::Shaper, 0.0, 0.0);
            shaper.params[1] = drive;
            p.graph.voice.nodes.push(shaper);
            p
        };
        let (a, b) = (with_nodes(500.0, 2.0), with_nodes(5_000.0, 20.0));
        let mut locks = Locks::default();
        locks.set_category(ParamCategory::Filter, true);
        let mut blended = 0;
        for seed in 0..40u64 {
            let child = breed(&a, &b, seed, &locks);
            let value = |kind| child.graph.voice.nodes.iter().find(|n| n.kind == kind).unwrap().param(1);
            assert_eq!(value(NodeKind::Filter), 500.0, "seed {seed}: the filter is locked");
            blended += usize::from(value(NodeKind::Shaper) > 2.5);
        }
        assert!(blended > 20, "the rest is still blended: {blended}");

        // a node that stores fewer values than its kind has keeps the defaults of the others
        let mut g = a.graph.clone();
        let osc = g.voice.nodes.iter_mut().find(|n| n.kind == NodeKind::Osc).unwrap();
        osc.params.clear();
        let whole = Node::new(osc.id, NodeKind::Osc, 0.0, 0.0);
        crate::graph::keep_params(&mut g, None, &|c| c == ParamCategory::Pitch);
        assert_eq!(g.voice.nodes.iter().find(|n| n.kind == NodeKind::Osc).unwrap().params, whole.params);
    }

    #[test]
    fn breeding_with_pitch_unlocked_still_mixes_the_tunings() {
        let mut free = Locks::default();
        free.set_category(ParamCategory::Pitch, false);
        let (a, b) = (Patch::default(), detuned_parent(2));
        let children: Vec<Patch> = (0..100u64).map(|seed| breed(&a, &b, seed, &free)).collect();
        let count = |f: &dyn Fn(&Patch) -> bool| children.iter().filter(|c| f(c)).count();
        assert!(count(&|c| c.layers[0].coarse_semitones == -12) > 20);
        assert!(count(&|c| vibrato(c).iter().any(|r| r.depth == 0.7)) > 20);
        assert!(count(&|c| graph_tuning(c) == [(7.0, 7.0)]) > 20);
        // a single locked parameter holds as well
        free.set_param(params::LAYER_BASE + params::L_COARSE, true);
        for seed in 0..100u64 {
            assert_eq!(breed(&a, &b, seed, &free).layers[0].coarse_semitones, 0, "seed {seed}");
        }
    }

    /// Three oscillators with waves of their own, none of them a default one.
    fn drawn_waves() -> Patch {
        let drawn = |k: f32| (0..CYCLE_LEN).map(|i| (k * i as f32 * std::f32::consts::TAU / CYCLE_LEN as f32).sin() * 0.5).collect::<Vec<f32>>();
        let layers = vec![
            Layer::with_generator(Generator::Wavetable { cycle: drawn(3.0), frames: vec![], position: 0.0, remove_dc: true }),
            Layer::with_generator(Generator::Granular { settings: Default::default(), source: drawn(5.0) }),
            Layer::with_generator(Generator::Basic { wave: rawdawg_dsp::oscillator::BasicWave::Triangle, pulse_width: 0.3 }),
        ];
        Patch { layers, ..Patch::default() }
    }

    fn generators(p: &Patch) -> Vec<&Generator> {
        p.layers.iter().map(|l| &l.generator).collect()
    }

    #[test]
    fn locked_waves_survive_the_structural_changes_of_high_chaos() {
        let parent = drawn_waves();
        let mut locks = Locks::default();
        locks.set_category(ParamCategory::Wave, true);
        let mut added = 0;
        for seed in 0..200u64 {
            let child = mutate_once(&parent, seed, 100.0, &locks);
            assert!(child.layers.len() >= 3, "seed {seed}: an oscillator is gone");
            assert_eq!(generators(&child)[..3], generators(&parent)[..], "seed {seed}");
            added += child.layers.len() - 3;
            // the other parent's oscillators may join, not take the place of a locked wave
            let bred = breed(&parent, &detuned_parent(2), seed, &locks);
            assert_eq!(generators(&bred)[..3], generators(&parent)[..], "seed {seed}: bred");
        }
        assert!(added > 20, "oscillators are still added: {added}");
        // without the lock they do change
        let changed = (0..200u64).filter(|s| generators(&mutate_once(&parent, *s, 100.0, &Locks::default())) != generators(&parent)).count();
        assert!(changed > 150, "{changed}");
    }

    #[test]
    fn a_parameter_locked_on_one_oscillator_keeps_that_oscillator_where_it_is() {
        let mut parent = drawn_waves();
        parent.layers[1].level_db = -13.0;
        let second = |base: u32, stride: u32, offset: u32| base + stride + offset;
        let level = second(params::LAYER_BASE, params::LAYER_STRIDE, params::L_LEVEL);
        let grain = second(params::GEN_BASE, params::GEN_STRIDE, params::G_GRAIN_SIZE);
        for (id, holds_generator) in [(level, false), (grain, true)] {
            let mut locks = Locks::default();
            locks.set_param(id, true);
            let (mut replaced, mut third_removed, mut first_replaced) = (0, 0, 0);
            for seed in 0..300u64 {
                let child = mutate_once(&parent, seed, 100.0, &locks);
                // a removal in front of it would move it to another number, away from its lock
                assert!(child.layers.len() >= 2, "seed {seed}");
                assert_eq!(crate::synth::Synth::new(child.clone()).param(ParamId(id)), crate::synth::Synth::new(parent.clone()).param(ParamId(id)), "seed {seed}: locked");
                let kind = |i: usize| child.layers[i].generator.kind_index() != parent.layers[i].generator.kind_index();
                replaced += usize::from(kind(1));
                first_replaced += usize::from(kind(0));
                third_removed += usize::from(child.layers.len() == 2);
            }
            assert_eq!(replaced == 0, holds_generator, "a locked level lets the wave change, a locked grain size does not: {replaced}");
            assert!(third_removed > 10 && first_replaced > 30, "the others are free: {third_removed} {first_replaced}");
        }
        // the shape, the pulse width and the wavetable position belong to the generator too
        for (layer, offset) in [(2, params::L_WAVE), (2, params::L_PULSE_WIDTH), (0, params::L_WT_POSITION)] {
            let mut locks = Locks::default();
            locks.set_param(params::LAYER_BASE + layer as u32 * params::LAYER_STRIDE + offset, true);
            for seed in 0..100u64 {
                let child = mutate_once(&parent, seed, 100.0, &locks);
                assert_eq!(child.layers[layer].generator.kind_index(), parent.layers[layer].generator.kind_index(), "seed {seed}, parameter {offset}");
            }
        }
    }

    #[test]
    fn breeding_keeps_every_locked_parameter_of_an_oscillator_it_replaces() {
        // two oscillators that differ in every parameter, and in their generators
        let mut own = Layer::with_generator(Generator::default_of_kind(4));
        (own.level_db, own.pan, own.fine_cents, own.coarse_semitones, own.transpose_semitones) = (-13.0, -0.44, 7.0, 12, 3);
        (own.reset_phase, own.unison, own.unison_detune_cents, own.unison_spread) = (true, 5, 9.1, 0.8);
        let mut other = Layer::with_generator(Generator::default_of_kind(2));
        (other.enabled, other.level_db, other.pan, other.fine_cents, other.coarse_semitones, other.transpose_semitones) = (false, 3.0, 0.6, -30.0, -12, -5);
        (other.reset_phase, other.unison, other.unison_detune_cents, other.unison_spread) = (false, 2, 40.5, 0.1);
        let a = Patch { layers: vec![own], ..Patch::default() };
        let b = Patch { layers: vec![other], ..Patch::default() };
        let read = |p: &Patch, id: ParamId| crate::synth::Synth::new(p.clone()).param(id);
        let bred = |locks: &Locks| (0..60u64).map(|seed| breed(&a, &b, seed, locks)).collect::<Vec<_>>();
        let replaced = |children: &[Patch]| children.iter().filter(|c| c.layers[0].generator.kind_index() == 2).count();
        let pitch_free = || {
            let mut l = Locks::default();
            l.set_category(ParamCategory::Pitch, false);
            l
        };
        let unlocked = bred(&pitch_free());
        assert!(replaced(&unlocked) > 15, "{}", replaced(&unlocked));
        for c in unlocked.iter().filter(|c| c.layers[0].generator.kind_index() == 2) {
            // nothing of it is locked: it is the other sound's oscillator, level and pan included
            assert!((c.layers[0].level_db - 3.0).abs() < 0.01 && (c.layers[0].pan - 0.6).abs() < 0.01, "{:?}", c.layers[0]);
        }

        let mut checked = 0;
        for d in DESCRIPTORS.iter() {
            let of_generator = match params::decode(d.id.0) {
                Some(ParamBlock::Layer { layer: 0, offset }) if offset != params::L_KIND => matches!(offset, params::L_WAVE | params::L_PULSE_WIDTH | params::L_WT_POSITION),
                Some(ParamBlock::Gen { layer: 0, .. }) if read(&a, d.id).is_some() => true,
                _ => continue,
            };
            let mut locks = pitch_free();
            locks.set_param(d.id.0, true);
            let children = bred(&locks);
            for (seed, child) in children.iter().enumerate() {
                assert_eq!(read(child, d.id), read(&a, d.id), "{}, seed {seed}", d.name);
            }
            if of_generator {
                assert_eq!(replaced(&children), 0, "{} belongs to the generator", d.name);
            } else {
                assert!(replaced(&children) > 15, "{}: the rest of the oscillator is still free", d.name);
                assert!(unlocked.iter().any(|c| read(c, d.id) != read(&a, d.id)), "{} is lost without its lock", d.name);
            }
            checked += 1;
        }
        assert!(checked >= 17, "{checked}");

        // a category holds the same way: Mix is the level, the pan and the unison spread
        let mut mix = Locks::default();
        mix.set_category(ParamCategory::Mix, true);
        let children = bred(&mix);
        assert!(replaced(&children) > 15);
        for c in &children {
            for offset in [params::L_LEVEL, params::L_PAN, params::L_UNISON_SPREAD] {
                assert_eq!(read(c, ParamId(params::LAYER_BASE + offset)), read(&a, ParamId(params::LAYER_BASE + offset)), "parameter {offset}");
            }
        }
    }

    #[test]
    fn a_child_has_the_voice_count_of_one_of_its_parents() {
        // issue #124: it always had 1 when they differed
        let (a, b) = (Patch::default(), Patch { max_voices: 8, ..Patch::default() });
        let of = |locks: &Locks| {
            (0..100u64)
                .filter(|seed| {
                    let count = breed(&a, &b, *seed, locks).max_voices;
                    assert!(count == 32 || count == 8, "seed {seed}: {count}");
                    count == 32
                })
                .count()
        };
        assert!((30..=70).contains(&of(&Locks::default())), "{}", of(&Locks::default()));
        let mut locked = Locks::default();
        locked.set_param(params::MAX_VOICES, true);
        assert_eq!(of(&locked), 100, "a locked count is the active parent's");
    }

    fn with_routes(routes: &[ModRoute]) -> Patch {
        Patch { mod_routes: routes.to_vec(), ..Patch::default() }
    }

    const fn route(source: ModSource, target: ModTarget, depth: f32) -> ModRoute {
        ModRoute { source, target, depth, enabled: true }
    }

    #[test]
    fn a_child_has_only_modulation_routes_of_its_parents() {
        let mut free = Locks::default();
        free.set_category(ParamCategory::Pitch, false);
        let one = route(ModSource::Velocity, ModTarget::Cutoff, 0.8);
        let two = route(ModSource::ModWheel, ModTarget::Amp, -0.3);
        let three = ModRoute { enabled: false, ..route(ModSource::Lfo2, ModTarget::Pan, 0.6) };
        let vibrato = route(ModSource::Lfo1, ModTarget::Pitch, 0.2);
        // a route that shares only its source or only its target with another is another route
        let (same_source, same_target) = (route(ModSource::Velocity, ModTarget::Amp, 0.1), route(ModSource::Lfo2, ModTarget::Cutoff, -0.9));
        // nothing in common: one route against none, against another in the same place, and more of them
        for (own, other) in [
            (vec![one], vec![same_source, same_target]),
            (vec![one], vec![]),
            (vec![], vec![one]),
            (vec![one], vec![two]),
            (vec![one, two], vec![three, vibrato]),
            (vec![vibrato], vec![one, two, three]),
        ] {
            let (a, b) = (with_routes(&own), with_routes(&other));
            let children: Vec<Patch> = (0..200u64).map(|seed| breed(&a, &b, seed, &free)).collect();
            for (seed, c) in children.iter().enumerate() {
                for (i, r) in c.mod_routes.iter().enumerate() {
                    assert!(own.contains(r) || other.contains(r), "seed {seed}: neither parent has {r:?}");
                    assert!(!c.mod_routes[..i].contains(r), "seed {seed}: twice {r:?}");
                }
            }
            // each route is inherited by some children and left out of others
            for r in own.iter().chain(&other) {
                let n = children.iter().filter(|c| c.mod_routes.contains(r)).count();
                assert!((60..=140).contains(&n), "{r:?} in {n} of 200");
            }
        }
    }

    #[test]
    fn a_modulation_route_both_parents_have_is_blended_wherever_it_stands() {
        let shared = |depth, enabled| ModRoute { enabled, ..route(ModSource::Velocity, ModTarget::Cutoff, depth) };
        let (first, last) = (route(ModSource::ModWheel, ModTarget::Amp, 0.5), route(ModSource::Lfo2, ModTarget::Pan, 0.5));
        let a = with_routes(&[shared(-0.4, true), first]);
        let b = with_routes(&[last, shared(0.8, false)]);
        let (mut on, mut between) = (0, 0);
        for seed in 0..200u64 {
            let c = breed(&a, &b, seed, &Locks::default());
            let of: Vec<&ModRoute> = c.mod_routes.iter().filter(|r| r.source == ModSource::Velocity).collect();
            assert_eq!(of.len(), 1, "seed {seed}: {of:?}");
            assert!(of[0].target == ModTarget::Cutoff && (-0.4..=0.8).contains(&of[0].depth), "seed {seed}: {of:?}");
            on += usize::from(of[0].enabled);
            between += usize::from((-0.3..0.7).contains(&of[0].depth));
        }
        assert!((60..=140).contains(&on) && between > 120, "{on} {between}");

        // the same route twice in a parent is two routes: each is blended with one of the other's
        let a = with_routes(&[shared(0.1, true), shared(0.2, true)]);
        let b = with_routes(&[shared(0.1, true), shared(0.2, true), shared(0.9, true)]);
        for seed in 0..100u64 {
            let c = breed(&a, &b, seed, &Locks::default());
            let depths: Vec<f32> = c.mod_routes.iter().map(|r| r.depth).collect();
            assert!(depths == [0.1, 0.2] || depths == [0.1, 0.2, 0.9], "seed {seed}: {depths:?}");
        }
    }

    #[test]
    fn breeding_keeps_locked_modulation_in_its_place() {
        let own = [route(ModSource::Velocity, ModTarget::Cutoff, 0.8), route(ModSource::ModWheel, ModTarget::Amp, -0.3), route(ModSource::Lfo2, ModTarget::Pan, 0.6)];
        let other = [ModRoute { enabled: false, ..route(ModSource::ModWheel, ModTarget::Amp, 0.9) }, route(ModSource::Random, ModTarget::Resonance, 0.4)];
        let (a, b) = (with_routes(&own), with_routes(&other));
        for offset in [params::MOD_SOURCE, params::MOD_TARGET, params::MOD_DEPTH, params::MOD_ENABLED] {
            let mut locks = Locks::default();
            locks.set_param(params::mod_param(1, offset), true);
            let (mut third_gone, mut depth_blended, mut switched) = (0, 0, 0);
            for seed in 0..100u64 {
                let c = breed(&a, &b, seed, &locks);
                // a route left out in front of it would move it away from its lock
                assert_eq!(c.mod_routes[0], own[0], "seed {seed}");
                let r = c.mod_routes[1];
                assert!(r.source == own[1].source && r.target == own[1].target, "seed {seed}: {r:?}");
                assert!(offset != params::MOD_DEPTH || r.depth == own[1].depth, "seed {seed}: {r:?}");
                assert!(offset != params::MOD_ENABLED || r.enabled, "seed {seed}: {r:?}");
                third_gone += usize::from(!c.mod_routes.contains(&own[2]));
                depth_blended += usize::from(r.depth != own[1].depth);
                switched += usize::from(!r.enabled);
            }
            assert!(third_gone > 25, "a route after it is free: {third_gone}");
            assert_eq!(depth_blended == 0, offset == params::MOD_DEPTH, "{depth_blended}");
            assert_eq!(switched == 0, offset == params::MOD_ENABLED, "{switched}");
        }
        // a lock on a route without a counterpart keeps that route
        let mut locks = Locks::default();
        locks.set_param(params::mod_param(2, params::MOD_DEPTH), true);
        // and the whole category keeps the matrix
        let mut all = Locks::default();
        all.set_category(ParamCategory::Modulation, true);
        for seed in 0..100u64 {
            assert_eq!(breed(&a, &b, seed, &locks).mod_routes[2], own[2], "seed {seed}");
            assert_eq!(breed(&a, &b, seed, &all).mod_routes, own, "seed {seed}");
        }
    }

    #[test]
    fn bred_modulation_stays_within_the_limit_of_routes() {
        let full = |sources: [ModSource; 2]| {
            let routes: Vec<ModRoute> = sources.iter().flat_map(|s| ModTarget::ALL.iter().map(move |t| route(*s, *t, 0.5))).take(MAX_MOD_ROUTES).collect();
            with_routes(&routes)
        };
        let (a, b) = (full([ModSource::Velocity, ModSource::Random]), full([ModSource::Lfo1, ModSource::Lfo2]));
        assert_eq!((a.mod_routes.len(), b.mod_routes.len()), (MAX_MOD_ROUTES, MAX_MOD_ROUTES));
        let mut most = 0;
        for seed in 0..200u64 {
            let c = breed(&a, &b, seed, &Locks::default());
            assert!(c.validate().is_ok(), "seed {seed}: {:?}", c.validate());
            most = most.max(c.mod_routes.len());
        }
        assert_eq!(most, MAX_MOD_ROUTES);
    }

    #[test]
    fn locked_topology_keeps_layer_structure_at_high_chaos() {
        let mut parent = Patch::default();
        parent.layers.push(Layer::with_generator(Generator::Fm(Default::default())));
        let mut locks = Locks::default();
        locks.set_category(ParamCategory::Topology, true);
        for seed in 0..40u64 {
            let child = mutate_once(&parent, seed, 100.0, &locks);
            assert_eq!(child.layers.len(), 2, "seed {seed}");
            assert_eq!(child.layers[1].generator.kind_index(), 2, "seed {seed}");
        }
    }
}
