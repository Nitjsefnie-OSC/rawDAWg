//! What an offline render had to do without, of what it was asked to render.
//!
//! A plan is compiled for the whole project: both schedules, every clip, every strip. A sound the
//! chosen pattern, song or range never plays is missing from the project, not from the file. So this
//! follows the signal as the engine does: from the notes and clips of the range, through what mute
//! and solo let pass, to the mix (and to the stems, when they are wanted).

use crate::assets::ProjectAssetCache;
use crate::commands::TransportMode;
use crate::plan::{MISSING_EFFECT, MISSING_INSTRUMENT, Plan, missing_plugin};
use rawdawg_dsp::processor::Processor;
use rawdawg_project::{ClipContent, Project};
use rawdawg_types::AssetId;

/// What of a plan a render plays.
pub(crate) struct Range {
    pub mode: TransportMode,
    /// The frames the transport runs over: `start_frame` up to, not including, `end_frame`.
    pub start_frame: i64,
    pub end_frame: i64,
    /// Every strip's own signal is written too, not only the mix.
    pub stems: bool,
}

/// The plugins, then the media files, that the render had to leave out: a line each.
pub(crate) fn of(project: &Project, plan: &mut Plan, cache: &ProjectAssetCache, range: &Range) -> Vec<String> {
    let (start, end) = (range.start_frame, range.end_frame);
    let schedule = if range.mode == TransportMode::Pattern { &plan.pattern_schedule } else { &plan.song_schedule };
    let mut plays = vec![false; plan.channels.len()];
    // (a note that starts before the range is not played from its middle)
    for n in schedule.notes.iter().filter(|n| (start..end).contains(&n.on_frame)) {
        if let Some(p) = plays.get_mut(usize::from(n.channel_index)) {
            *p = true;
        }
    }
    let runs: Vec<bool> = (0..plan.mixer.len()).map(|mi| !plan.any_solo || plan.solo_mixer[mi] || plan.solo_feed[mi]).collect();
    let feeds: Vec<Vec<usize>> = (0..plan.mixer.len()).map(|mi| feeds(plan, mi)).collect();
    // where a strip's signal ends up in a file
    let mut heard = vec![false; plan.mixer.len()];
    for &mi in plan.mixer_order.iter().rev() {
        let written = (mi == plan.master_index || range.stems) && runs[mi] && !plan.mixer[mi].mute;
        heard[mi] = written || feeds[mi].iter().any(|&to| heard[to]);
    }
    // the strips something plays into
    let mut fed = vec![false; plan.mixer.len()];
    for (ch, plays) in plan.channels.iter().zip(&mut plays) {
        *plays &= !ch.mute && runs[ch.mixer_index] && heard[ch.mixer_index];
        fed[ch.mixer_index] |= *plays;
    }
    let mut files = Vec::new();
    for clip in project.clips.iter().filter(|c| range.mode == TransportMode::Song && !c.muted) {
        let ClipContent::Audio { asset_id, .. } = &clip.content else { continue };
        let Some(track) = project.tracks.iter().find(|t| t.id == clip.track_id && !t.mute) else { continue };
        let strip = track.mixer_id.and_then(|m| plan.mixer.iter().position(|s| s.id == m)).unwrap_or(plan.master_index);
        let node = plan.audio_clips.iter().find(|n| n.clip_id == clip.id);
        let (from, to) = node.map_or_else(|| span(project, plan, clip), |n| (n.start_frame, n.start_frame + n.len_frames));
        if from >= end || to <= start || !runs[strip] || !heard[strip] {
            continue;
        }
        fed[strip] = true;
        if node.is_none() && !cache.is_empty(asset_id) {
            files.push(cache.why_silent(asset_id, "sample").unwrap_or_else(|| format!("audio file {} could not be played", cache.name_of(asset_id))));
        }
    }
    for &mi in &plan.mixer_order {
        if fed[mi] {
            feeds[mi].iter().for_each(|&to| fed[to] = true);
        }
    }
    let mut plugins = Vec::new();
    for (mi, strip) in plan.mixer.iter_mut().enumerate().filter(|(mi, _)| fed[*mi] && heard[*mi]) {
        for (ii, insert) in strip.inserts.iter_mut().enumerate().filter(|(_, i)| !i.bypass) {
            if Processor::type_id(&*insert.processor) == MISSING_EFFECT {
                let instance = &project.mixer.channels[mi].inserts[ii];
                plugins.push(missing_plugin(instance, &format!("{} / {}", strip.name, instance.display_name)));
            } else if let Some(c) = insert.processor.as_any_mut().downcast_mut::<rawdawg_effects::convolution::Convolution>() {
                files.extend(c.ir_asset_id().and_then(AssetId::from_hex).and_then(|id| lacks_sample(cache, &id)));
            }
        }
    }
    for (ci, ch) in plan.channels.iter_mut().enumerate().filter(|(ci, _)| plays[*ci]) {
        if Processor::type_id(&*ch.processor) == MISSING_INSTRUMENT {
            plugins.push(missing_plugin(&project.channels[ci].instrument, &ch.name));
            continue;
        }
        let instrument = ch.processor.as_any_mut();
        if let Some(s) = instrument.downcast_mut::<rawdawg_sampler::Sampler>() {
            files.extend(s.patch().asset_id.as_ref().and_then(|id| lacks_sample(cache, id)));
        } else if let Some(s) = instrument.downcast_mut::<rawdawg_sampler::Sf2Player>() {
            files.extend(s.patch().asset_id.as_ref().filter(|_| s.font().is_none()).and_then(|id| cache.why_silent(id, "SoundFont")));
        }
    }
    let mut lines: Vec<String> = Vec::new();
    for line in plugins.into_iter().map(|p| format!("plugin {p}")).chain(files) {
        if !lines.contains(&line) {
            lines.push(line);
        }
    }
    lines
}

/// Why sample `id`, which has to be in memory as a whole, is not there; `None` when it is.
fn lacks_sample(cache: &ProjectAssetCache, id: &AssetId) -> Option<String> {
    use crate::assets::AssetResolver;
    if cache.sample(id).is_some() {
        return None;
    }
    Some(cache.why_silent(id, "sample").unwrap_or_else(|| format!("sample {} is too long to be loaded", cache.name_of(id))))
}

/// The strips that strip `mi` plays into: by its output and its sends, a sidechain included, as far
/// as mute and solo let it (`Engine::render_block`, `run_sends`).
fn feeds(plan: &Plan, mi: usize) -> Vec<usize> {
    let strip = &plan.mixer[mi];
    let audible = !plan.any_solo || plan.solo_mixer[mi];
    let feeding = |to: usize| plan.solo_feed[mi] && plan.solo_feed[to];
    let sends = strip.sends.iter().filter(|s| {
        let to = s.target_index;
        (!strip.mute || s.pre_fader) && (audible || feeding(to) || (s.sidechain && plan.solo_feed[mi] && plan.solo_mixer[to]))
    });
    let output = strip.output_index.filter(|&to| !strip.mute && (audible || feeding(to)));
    sends.map(|s| s.target_index).chain(output).filter(|&to| to != mi).collect()
}

/// The frames an audio clip that is not in the plan would have played: by what the project knows of
/// its file, else by its length on the playlist.
fn span(project: &Project, plan: &Plan, clip: &rawdawg_project::Clip) -> (i64, i64) {
    let rate = plan.sample_rate;
    let from = plan.tempo.tick_to_frame(clip.start_tick, rate);
    let ClipContent::Audio { asset_id, source_offset_frames, source_length_frames, playback_rate, .. } = &clip.content else { return (from, from) };
    let file = project.assets.iter().find(|a| a.id == *asset_id).and_then(|a| Some((a.original_rate_hz?, a.frames?)));
    match file {
        Some((file_rate, frames)) => {
            let step = (playback_rate * f64::from(file_rate) / rate.as_f64()).max(1e-6);
            let length = (*source_length_frames).min(frames.saturating_sub(*source_offset_frames)) as f64;
            (from, from + (length / step).ceil().max(1.0) as i64)
        }
        None => (from, plan.tempo.tick_to_frame(clip.end_tick(), rate)),
    }
}
