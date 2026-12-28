# Implementation plan: a finished recording is never dropped

Status: implemented on branch `fix/lost-recordings` (2026-12-24) · Issues #203, #204, #268 ·
Requirements: IO-03, IO-04; no specification text changes · No ADR: no new decision (recording and
project persistence stay exclusive; the project stays the owner of what goes into it)

## Goal

Stop puts what was recorded into the project. Before, the take was taken out of the app's state,
applied as one edit, and reported as recorded whether or not the project had accepted that edit. For
audio, the take's files were deleted as well.

## Scope

Changes: what happens between the end of a take and its place in the project, for audio and MIDI;
which kept takes the next open offers; one field of a take's journal (`clip_id`). Untouched: the
engine, the recorder, the recorded files, the alignment of takes, the project format.

## Design

1. A take that ended goes into a queue (`RecordState::finished`) and leaves it when it is placed
   (`App::place_finished_takes`: when a take ends, every UI frame, and before anything asks whether a
   recording session is on).
2. While another edit's drag is open the takes wait. The quantize preview can stay open for as long
   as the user likes, so it steps aside instead: its notes go back, the take goes in, and the dialog
   previews again on its next frame.
3. The edit is made from the project as it is then: a new track, channel or pattern where the take's
   own was deleted; the pattern as long again as it was recorded at when notes lie past its end.
4. An audio take's files are what brings it back, so they stay in `recovery/takes` until the project
   that has the clip is saved (Save or Save As), or its unsaved work is given up. A clip placed and
   not saved is in memory, and at best in an autosave. The next open brings a take whose files are
   there back on the "Recovered" track, finished or not, unless the project has its clip already.
   - While autosaves of the opened project are offered, one of them may replace the project: the
     takes go in once that offer is answered, into the version the user goes on with.
   - A take's journal holds the id of its clip from the start of the recording, and the clip is made
     with that id: a project has the take when it has that clip. Samples do not tell: two takes can
     have the same ones. A journal without it (from before) gets one when its take comes back.
   - The "Recovered" track is made in the same edit as the first take that goes on it.
   - Giving up unsaved work deletes the files of what this session recorded. A take an earlier
     session left is kept, and offered again: nobody has chosen to lose it.
   - A project opened with the app (`rawdawg <project>`) gets its takes back like one opened later.
5. A never-saved project's working folder is not deleted while such a take is in it, and recovering
   that project after a crash recovers its take too.
6. A track that is gone is no longer armed.
7. A MIDI take the project refuses (its channel was deleted, and the mixer has no room for a new
   one's strip) is kept with the reason (`RecordState::refused`), and a window says so. The user makes
   room and clicks **Try again**, or **Discard…**, which asks. Nothing is tried on its own, and the
   takes after it do not wait for it. An attempt only reads the take, so the next one starts from what
   was recorded (review 6526477501: the first made a Song take's times relative to its clip, and the
   second put it a bar early). (An audio take has its files: design 4.)

## Invariants

- The status line says "Recorded" only for a take that is in the project.
- An audio take's WAV is deleted only once a saved project has its clip, or the user gave up the
  work it was in.
- A take is in the project at most once, and a take that is not in it adds nothing to it.
- Save, Save As, Open, New and Close wait while a finished take is not in the project yet.
- A take goes in where it was played, whatever number of attempts it took.
- A MIDI take leaves the app's memory only when the project has it, or the user discarded it.
- A take goes in as one undo step, and never among the notes of a pattern or channel it was not
  recorded on.

## Failure model

The track, channel or pattern deleted, or the pattern shortened, while recording; another project
opened with a track armed; a drag or the quantize preview open when the take ends; the take's file
cannot be imported into the project's folder; the project refuses a take's edit (it is full); a crash after the take ended and before it was placed;
a never-saved project saved, closed or replaced while its working folder holds a take that could not
be placed; a crash while recording into a never-saved project; a crash after the take was placed and
before the project was saved, with autosaves from before or after it, whichever way their offer is
answered; an open that fails while such a take is in the open project.

## Accepted limitations

- A MIDI take waiting for a drag to end, or for room in the project, is in memory only: a crash in
  that time loses it, as a crash during the recording does.
- An audio take that cannot be imported is tried again on the next open, not in the same session.
- Taking over another window's lock does not look for left takes (that window may still be
  recording); the next open does.
- A take is known by the clip it was placed as. When an autosave has that clip no longer (deleted, or
  cut and pasted, which makes a new one) and the crash came before a save, the take comes back beside
  what was made of it.
- Takes that fail while they are written (#162) and takes over 4 GiB (#165) are separate issues.

## Verification

UI tests that drive the real app (`crates/app/src/ui/tests.rs`); audio takes go through the real
capture writer, fed by a mock input.

| Test | What it covers |
|---|---|
| `an_audio_take_whose_track_was_deleted_goes_on_a_new_track` | design 3 and 6 |
| `takes_that_end_during_a_drag_go_in_when_it_ends` | the wait, New refused meanwhile, a refused take kept |
| `an_audio_take_that_cannot_be_imported_is_kept_and_offered_on_the_next_open` | design 4 |
| `save_as_leaves_a_never_saved_projects_folder_that_still_holds_a_recording` | the only copy is not deleted |
| `a_never_saved_projects_recording_outlives_new_and_comes_back_with_its_recovery` | the same for New; a recovered never-saved project brings its recording back |
| `a_recording_that_was_never_saved_comes_back_whatever_is_done_with_an_older_autosave` | a placed take, a crash, an autosave from before it: all three answers, a second crash, then Save |
| `a_recording_that_the_recovered_autosave_has_is_not_brought_back_twice` | an autosave from after it, recovered or not |
| `of_two_recordings_with_the_same_samples_the_one_that_was_not_saved_comes_back` | which clip is the take's; journals from before; crash after crash, then Save |
| `a_recovered_recording_that_is_discarded_is_offered_again_and_a_new_one_is_not` | giving up work by New and Open; an open that fails; a project opened with the app |
| `a_recording_made_while_autosaves_are_offered_is_not_taken_for_a_left_one` | a take being recorded, or placed, when the offer is answered; a lock taken over |
| `an_unfinished_recording_without_audio_adds_no_track_on_open` | #268 |
| `a_midi_take_goes_in_while_the_quantize_preview_is_on` | the preview steps aside, comes back, and Cancel restores the notes |
| `a_midi_take_past_the_end_of_a_shortened_pattern_makes_it_long_enough_again` | length, and one Undo |
| `a_midi_take_whose_channel_or_pattern_was_deleted_gets_a_new_one` | both modes |
| `a_song_take_that_was_refused_goes_in_where_it_was_played` | design 7: a take of bar two, refused twice; the song position of its note and controller |
| `a_midi_take_the_project_refuses_is_kept_until_there_is_room_or_it_is_discarded` | design 7 in both modes: 128 strips, refused again, another take meanwhile, room made; discarded |

Mutations, each alone, all 16 caught: the arm kept for a deleted track; no new track; a refused audio
take reported and deleted; no wait for a drag; no retry each frame; the session over while a take
waits; the preview left open; the pattern not made longer; the channel not checked; the notes sent to
another pattern; finished takes not offered on open; the working folder deleted with a take in it;
every recovery counted as placed; an empty "Recovered" track; the folder deleted by New; no take
recovered with a never-saved project.

After the review of 2026-12-26 (files kept until the project is saved), 17 more, all caught, four of
them only after a test was added: files deleted when the clip is placed; takes brought back before the
offer is answered, not after it, not with a recovered autosave, not at startup; the track made before
the takes; a take of this session taken for a left one; a take placed twice; its files not deleted by
Save when the autosave had the clip; a recovered take not marked as one; files kept by Save and by
Save As; recovered takes deleted by New and by Open; files forgotten by an open that fails; a take in
the replaced version lost; the status line without the count.

After the review of 2026-12-27 (a take is known by its clip), 4 mutations, all caught.

After the review of 2026-12-28 (a refused MIDI take is kept), 8 mutations, all caught, one of them only after a case was added (the deletion undone).

After review 6526477501 (a refused Song take keeps its times), 4 mutations, all caught.

Not run: a recording from a real input device or MIDI keyboard (HW-01, MIDI-01, E2E-03).
