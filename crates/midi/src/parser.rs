//! Raw MIDI 1.0 byte parsing with running status, plus per-device note identity.

use rawdawg_types::events::{EventKind, midi_message_to_kind};

/// Assigns stable note ids so overlapping equal pitches on one channel match FIFO.
#[derive(Debug, Default, Clone)]
pub struct NoteRegistry {
    /// (channel, pitch, note_id) for every sounding note, in press order.
    active: Vec<(u8, u8, u32)>,
    next_id: u32,
}

impl NoteRegistry {
    pub fn new() -> Self {
        Self { active: Vec::with_capacity(128), next_id: 1 }
    }
    /// Register a note-on and return its id.
    pub fn note_on(&mut self, channel: u8, pitch: u8) -> u32 {
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1).max(1);
        if self.active.len() < 1024 {
            self.active.push((channel, pitch, id));
        }
        id
    }
    /// Resolve a note-off to the oldest sounding note with that channel/pitch.
    pub fn note_off(&mut self, channel: u8, pitch: u8) -> Option<u32> {
        let i = self.active.iter().position(|(c, p, _)| *c == channel && *p == pitch)?;
        Some(self.active.remove(i).2)
    }
    /// Drain the sounding notes of `channel`, in press order.
    pub fn drain_channel(&mut self, channel: u8) -> Vec<(u8, u8, u32)> {
        let (ended, kept) = std::mem::take(&mut self.active).into_iter().partition(|(c, _, _)| *c == channel);
        self.active = kept;
        ended
    }
    /// Drain all sounding notes (device disconnect / disable).
    pub fn drain(&mut self) -> Vec<(u8, u8, u32)> {
        std::mem::take(&mut self.active)
    }
    pub fn active_count(&self) -> usize {
        self.active.len()
    }
}

/// Incremental parser for a byte stream from one device.
#[derive(Debug, Default, Clone)]
pub struct MidiParser {
    running_status: Option<u8>,
    data: [u8; 2],
    have: u8,
    in_sysex: bool,
    registry: NoteRegistry,
}

impl MidiParser {
    pub fn new() -> Self {
        Self { registry: NoteRegistry::new(), ..Default::default() }
    }

    pub fn registry_mut(&mut self) -> &mut NoteRegistry {
        &mut self.registry
    }

    fn data_len(status: u8) -> u8 {
        match status & 0xF0 {
            0xC0 | 0xD0 => 1,
            0x80..=0xB0 | 0xE0 => 2,
            _ => 0,
        }
    }

    /// Feed bytes; returns `(channel, kind)` for every complete channel message.
    ///
    /// All Sound Off (CC 120) and All Notes Off (CC 123) end the channel's notes: a note-off for
    /// each follows the message, as if their keys came up right after it. Whatever follows a
    /// note to its note-off (its rack channel, a take, the keys shown) so lets go of it, also
    /// when the device never sends one; if it does, at the key's own release, that note-off has
    /// no note left and is dropped, and cannot end a later note on the key (issue #163).
    pub fn feed(&mut self, bytes: &[u8]) -> Vec<(u8, EventKind)> {
        let mut out = Vec::new();
        for &b in bytes {
            if b == 0xF0 {
                self.in_sysex = true;
                continue;
            }
            if b == 0xF7 {
                self.in_sysex = false;
                continue;
            }
            if self.in_sysex {
                continue;
            }
            if b >= 0xF8 {
                continue; // realtime messages do not affect running status
            }
            if b >= 0x80 {
                if b >= 0xF0 {
                    // system common: cancels running status
                    self.running_status = None;
                    self.have = 0;
                    continue;
                }
                self.running_status = Some(b);
                self.have = 0;
                continue;
            }
            let Some(status) = self.running_status else { continue };
            let need = Self::data_len(status);
            if need == 0 {
                continue;
            }
            self.data[self.have as usize] = b;
            self.have += 1;
            if self.have == need {
                self.have = 0;
                let channel = status & 0x0F;
                let d1 = self.data[0];
                let d2 = if need == 2 { self.data[1] } else { 0 };
                let kind = match status & 0xF0 {
                    0x90 if d2 > 0 => {
                        let id = self.registry.note_on(channel, d1 & 0x7F);
                        Some(EventKind::NoteOn { note_id: id, pitch: d1 & 0x7F, velocity: f32::from(d2 & 0x7F) / 127.0 })
                    }
                    0x80 | 0x90 => self.registry.note_off(channel, d1 & 0x7F).map(|id| EventKind::NoteOff { note_id: id, pitch: d1 & 0x7F }),
                    0xA0 => {
                        // poly pressure applies to the newest sounding note of that pitch
                        let id = self.registry.active.iter().rev().find(|(c, p, _)| *c == channel && *p == (d1 & 0x7F)).map(|x| x.2);
                        id.and_then(|id| midi_message_to_kind(status, d1, d2, id))
                    }
                    _ => midi_message_to_kind(status, d1, d2, 0),
                };
                if let Some(k) = kind {
                    out.push((channel, k));
                    if matches!(k, EventKind::Control { cc: 120 | 123, .. }) {
                        out.extend(Self::note_offs(self.registry.drain_channel(channel)));
                    }
                }
            }
        }
        out
    }

    /// Release every sounding note (returns note-off events).
    pub fn release_all(&mut self) -> Vec<(u8, EventKind)> {
        Self::note_offs(self.registry.drain()).collect()
    }

    fn note_offs(ended: Vec<(u8, u8, u32)>) -> impl Iterator<Item = (u8, EventKind)> {
        ended.into_iter().map(|(c, p, id)| (c, EventKind::NoteOff { note_id: id, pitch: p }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_note_on_off_with_running_status() {
        let mut p = MidiParser::new();
        let evs = p.feed(&[0x90, 60, 100, 64, 90, 0x80, 60, 0]);
        assert_eq!(evs.len(), 3);
        assert!(matches!(evs[0].1, EventKind::NoteOn { note_id: 1, pitch: 60, .. }));
        assert!(matches!(evs[1].1, EventKind::NoteOn { note_id: 2, pitch: 64, .. }));
        assert!(matches!(evs[2].1, EventKind::NoteOff { note_id: 1, pitch: 60 }));
        assert_eq!(p.registry.active_count(), 1);
    }

    #[test]
    fn velocity_zero_is_note_off_and_overlapping_pitches_match_fifo() {
        let mut p = MidiParser::new();
        let evs = p.feed(&[0x91, 60, 100, 0x91, 60, 100, 0x91, 60, 0, 0x91, 60, 0]);
        assert!(matches!(evs[2].1, EventKind::NoteOff { note_id: 1, .. }));
        assert!(matches!(evs[3].1, EventKind::NoteOff { note_id: 2, .. }));
        assert_eq!(evs[2].0, 1);
        assert!(p.feed(&[0x91, 60, 0]).is_empty(), "stray note-off without a sounding note is dropped");
    }

    #[test]
    fn sysex_and_realtime_bytes_are_skipped_without_breaking_running_status() {
        let mut p = MidiParser::new();
        let evs = p.feed(&[0x90, 60, 100, 0xF8, 62, 100, 0xF0, 0x7E, 0x7F, 0x09, 0x01, 0xF7, 64, 100]);
        assert_eq!(evs.len(), 3);
        assert!(matches!(evs[2].1, EventKind::NoteOn { pitch: 64, .. }));
        // system common cancels running status
        let evs = p.feed(&[0xF2, 0x00, 0x00, 65, 100]);
        assert!(evs.is_empty());
    }

    #[test]
    fn controllers_bend_pressure() {
        let mut p = MidiParser::new();
        let evs = p.feed(&[0xB0, 64, 127, 0xE0, 0x00, 0x60, 0xD0, 64, 0x90, 60, 100, 0xA0, 60, 50, 0xC0, 5]);
        assert!(matches!(evs[0].1, EventKind::Control { cc: 64, value } if (value - 1.0).abs() < 1e-6));
        assert!(matches!(evs[1].1, EventKind::PitchBend { value } if value > 0.4 && value < 0.6));
        assert!(matches!(evs[2].1, EventKind::ChannelPressure { .. }));
        assert!(matches!(evs[4].1, EventKind::NotePressure { note_id: 1, .. }));
        assert_eq!(evs.len(), 5, "program change produces no engine event");
    }

    /// Issue #163: after All Notes Off alone, every release of a key was one note behind.
    #[test]
    fn all_notes_off_and_all_sound_off_end_the_channels_notes() {
        for cc in [120u8, 123] {
            let message = |k: &EventKind| matches!(k, EventKind::Control { cc: c, .. } if *c == cc);
            let mut p = MidiParser::new();
            p.feed(&[0x90, 64, 100, 0x90, 60, 100, 0x91, 60, 100, 0x90, 60, 100]); // ids 1 to 4
            // the message, then a note-off for each of its channel's notes, in press order
            let evs = p.feed(&[0xB0, cc, 0]);
            assert!(message(&evs[0].1), "CC {cc}: {evs:?}");
            let offs: Vec<_> = evs[1..].iter().map(|(c, k)| if let EventKind::NoteOff { note_id, pitch } = k { (*c, *note_id, *pitch) } else { panic!("{k:?}") }).collect();
            assert_eq!(offs, [(0, 1, 64), (0, 2, 60), (0, 4, 60)], "CC {cc}");
            // the key pressed again and let go: its release ends that note
            let evs = p.feed(&[0x90, 60, 100, 0x80, 60, 0]);
            assert!(matches!(evs[..], [(0, EventKind::NoteOn { note_id: 5, .. }), (0, EventKind::NoteOff { note_id: 5, pitch: 60 })]), "CC {cc}: {evs:?}");
            // the keys that were down when the message came are let go: nothing is left to end
            assert!(p.feed(&[0x80, 64, 0, 0x80, 60, 0, 0x80, 60, 0]).is_empty(), "CC {cc}");
            // channel 2 was not addressed: its note lasts to its own release
            let evs = p.feed(&[0x81, 60, 0]);
            assert!(matches!(evs[..], [(1, EventKind::NoteOff { note_id: 3, pitch: 60 })]), "CC {cc}: {evs:?}");
            // and with no note held the message comes alone
            let evs = p.feed(&[0xB0, cc, 0]);
            assert!(evs.len() == 1 && message(&evs[0].1), "CC {cc}: {evs:?}");
        }
        // the other controllers end nothing: the pedal, Reset All Controllers
        let mut p = MidiParser::new();
        p.feed(&[0x90, 60, 100]);
        assert_eq!(p.feed(&[0xB0, 64, 0, 0xB0, 121, 0]).len(), 2);
        assert!(matches!(p.feed(&[0x80, 60, 0])[..], [(0, EventKind::NoteOff { note_id: 1, .. })]));
    }

    #[test]
    fn release_all_on_disconnect() {
        let mut p = MidiParser::new();
        p.feed(&[0x90, 60, 100, 0x90, 64, 100]);
        let offs = p.release_all();
        assert_eq!(offs.len(), 2);
        assert!(offs.iter().all(|(_, k)| k.is_note_off()));
        assert_eq!(p.registry.active_count(), 0);
    }
}
