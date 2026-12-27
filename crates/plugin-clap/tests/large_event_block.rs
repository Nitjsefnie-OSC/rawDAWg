//! A host block with thousands of events: the exported CLAP plugin translates, sorts and plays
//! them without allocating on the audio thread (AGENTS.md: no heap allocation in the audio
//! callback), in the order the host sent them.

use clack_host::events::event_types::*;
use clack_host::prelude::*;
use rawdawg_clap::{RawdawgEntry, SYNTH_CLAP_ID};
use rawdawg_rt::alloc_guard::{GuardAllocator, measure_rt};
use rawdawg_synthesizer::params;

#[global_allocator]
static GLOBAL: GuardAllocator = GuardAllocator;

struct Shared;
impl<'a> SharedHandler<'a> for Shared {
    fn request_restart(&self) {}
    fn request_process(&self) {}
    fn request_callback(&self) {}
}
struct Host;
impl HostHandlers for Host {
    type Shared<'a> = Shared;
    type MainThread<'a> = ();
    type AudioProcessor<'a> = ();
}

const SR: f64 = 48_000.0;
const BLOCK: u32 = 512;
/// Far more than the sort's stack scratch holds, below the plugin's per-block cap (4096).
const EVENTS: u32 = 2_000;

/// One block of `events` through the synth: (allocations in `process`, left output).
fn render(events: &EventBuffer) -> (u64, Vec<f32>) {
    let entry = PluginEntry::load_from_clack::<RawdawgEntry>(c"/test").unwrap();
    let info = HostInfo::new("test", "rawDAWg", "https://github.com/rawdawg-audio/rawDAWg", "0.1.0").unwrap();
    let id = std::ffi::CString::new(SYNTH_CLAP_ID).unwrap();
    let mut instance = PluginInstance::<Host>::new(|_| Shared, |_| (), &entry, &id, &info).unwrap();
    let config = PluginAudioConfiguration { sample_rate: SR, min_frames_count: 1, max_frames_count: BLOCK };
    let mut audio = instance.activate(|_, _| (), config).unwrap().start_processing().unwrap();
    let (mut ol, mut or) = (vec![0.0f32; BLOCK as usize], vec![0.0f32; BLOCK as usize]);
    let mut sent = EventBuffer::with_capacity(64);
    let allocs = {
        let mut in_ports = AudioPorts::with_capacity(0, 0);
        let mut out_ports = AudioPorts::with_capacity(2, 1);
        let ins = in_ports.with_input_buffers::<[AudioPortBuffer<std::iter::Empty<InputChannel<f32>>, std::iter::Empty<InputChannel<f64>>>; 0], _, _, _>([]);
        let mut outs =
            out_ports.with_output_buffers([AudioPortBuffer { latency: 0, channels: AudioPortBufferType::f32_output_only([ol.as_mut_slice(), or.as_mut_slice()].into_iter()) }]);
        let input = InputEvents::from_buffer(events);
        let mut output = OutputEvents::from_buffer(&mut sent);
        let (ok, allocs) = measure_rt(|| audio.process(&ins, &mut outs, &input, &mut output, None, None).is_ok());
        assert!(ok);
        allocs
    };
    instance.deactivate(audio.stop_processing());
    (allocs, ol)
}

/// A note, then the synth's filter cutoff at each `(frame, value)`: in time order, as a CLAP host
/// must send them.
fn block(cutoffs: &[(u32, f64)]) -> EventBuffer {
    assert!(cutoffs.is_sorted_by_key(|(at, _)| *at));
    let mut events = EventBuffer::with_capacity(cutoffs.len() + 1);
    events.push(&NoteOnEvent::new(0, Pckn::new(0u16, 0u16, 69u16, 1u32), 0.9));
    for (at, value) in cutoffs {
        events.push(&ParamValueEvent::new(*at, ClapId::new(params::FILTER_CUTOFF), Pckn::match_all(), *value));
    }
    events
}

#[test]
fn a_block_of_thousands_of_events_is_played_in_order_without_allocating() {
    // about four cutoffs on every frame. The last of each frame is the one that counts: closed in
    // the first half of the block, open in the second; the others say the opposite
    let (closed, open) = (0.0, 1.0);
    let frames: Vec<u32> = (0..EVENTS).map(|i| i * BLOCK / EVENTS).collect();
    let last = |k: usize| frames.get(k + 1) != Some(&frames[k]);
    let cutoffs: Vec<(u32, f64)> = (0..frames.len()).map(|k| (frames[k], if (frames[k] < BLOCK / 2) == last(k) { closed } else { open })).collect();
    let counting: Vec<(u32, f64)> = (0..frames.len()).filter(|k| last(*k)).map(|k| cutoffs[k]).collect();
    assert_eq!(counting.len(), BLOCK as usize);

    let (allocs, out) = render(&block(&cutoffs));
    assert_eq!(allocs, 0, "the audio thread allocated or freed {allocs} times");
    assert!(out.iter().all(|s| s.is_finite()));
    // every cutoff was applied, in the order sent: it sounds as with only those that count
    let (_, expected) = render(&block(&counting));
    assert_eq!(out, expected);
    let peak = |out: &[f32]| out.iter().fold(0.0f32, |p, s| p.max(s.abs()));
    let (first, second) = out.split_at(BLOCK as usize / 2);
    assert!(peak(first) < 0.01 && peak(second) > 0.1, "closed ({}), then open ({})", peak(first), peak(second));
}
