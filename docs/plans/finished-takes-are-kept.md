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
   that project after a crash recovers its take too. Nobody opens that folder by hand, so a take left in
   it is offered (review 6569786979):
   - When the session is done with the project (New, Open, a close, the recovery of another one), the
     project as it is goes into the folder as an autosave: with its tempo and its tracks, the take has a
     place. Where that cannot be written, the newest autosave there is stays instead. The lock goes.
   - The next start offers every never-saved project whose folder holds such a take, lock or not, with
     what the project has and that a recording is not in it yet. **Recover** opens both, **Not now**
     asks again at the next start, and only **Discard** deletes them.
   - Save As copies such takes into the new project's `recovery/takes`, on the save's own thread, and
     the next open of it brings them in. All go or none; when they do not, the never-saved project's
     folder stays and is offered as above. A saved project's folder keeps its own, as Save As leaves it
     as it was. Not from a folder that another window holds: it may be recording there.
   - Only the window that holds a never-saved project's folder writes into it or deletes it
     (`App::holds`: its own lock is on it). That the folder is in the per-user area says nothing: it can
     be open here read-only while its owner records (review 6570783414). So a window that does not hold
     it imports, relinks and records no audio, and says to use Save As first (`App::working_dir`, review
     6572885127): what it put there would be deleted with the folder.
   - Which folder it is does not depend on the path it was opened by. A folder of the per-user area is told
     by its identity in the file system and goes by its name there from then on (`App::project_dir`), for
     the lock, for what may be written, and for clearing up. By a link it was taken for a saved project,
     and a second window recorded into it (review 6574113004). A link in the area is no such folder: a
     project opened by one goes by the folder it leads to, and is a saved one, which nothing deletes
     (review 6574531692). The offer at the start passes over it too.
   - Lying in the per-user area does not make a folder ours to delete: a saved project can be mounted
     there, and New deleted it (review 6577347864). rawDAWg marks each folder it makes for a never-saved
     project with a file `never-saved` (`lock::WORKING_MARK`), and only a marked folder is ever deleted
     (`ProjectLock::end_working`).
   - The mark is for that one folder. It holds the folder's name, its number in the file system and the time
     it was made. A backup has the file too, but it is another folder, and New deleted one that had the
     same name (review 6578706738). The number alone does not do, as a deleted folder's goes to a later
     one. A marked folder is also on the file system of the area it was made in. One that is not is
     mounted, and may be a snapshot, which has the same number and time.
   - By another path only a marked folder is taken for a never-saved project's, and in the area only one
     with such a name (the project's id).
   - The folders that rawDAWg made before there was a mark are still offered after a crash. They are
     never deleted: the autosaves go, a recording goes once it is saved or discarded, the lock goes, and
     the rest stays there. **Discard** says so, with the path.
   - The session ends with such a project in one step (`App::end_never_saved`, for New, Open, a close, a
     recovery and Save As): the files of its placed takes, its autosaves and the folder go, or the folder
     stays for a take, and only then is the lock let go. All of it only if the folder is still ours
     (reviews 6572885127 and 6572903175).
   - For other windows that is one step, because the locks of these folders change hands under one OS
     file lock beside them, `folders.lock` (`ProjectLock::acquire_working`, `acquire_left`,
     `end_working`). Of two windows that want a folder, one gets it; one that is being deleted is
     recovered by nobody, and one that is gone is not made again. The locks of saved projects are as
     before (issue #47).
   - That goes for every folder that lies in the area, by whichever path it is reached and whether or not it
     has the mark (`ProjectLock::acquire_beside`, `lock::folder_in`: by its identity). The mark says what may
     be deleted, and a folder can lack it: an earlier rawDAWg made it, or the file system does not tell when.
     By another path such a folder is opened as a saved project, and its lock was then taken without the
     guard: the window that had it by its own path could be ending it, and let go of the other one's lock
     (review 6580571279). Replace in Save As takes the lock the same way.
   - So does who may write into it (`App::not_ours`). By another path a folder without the mark is open as a
     saved project, also read-only while another window holds it, and that one could import and record into it
     (review 6580609466). Now a window that does not hold such a folder imports, records, autosaves and saves
     nothing there, and says to use Save As. Nor does it clear up there when it is done: its own takes and
     autosaves stay when another window has taken the folder over (`ProjectLock::clear_up`), also
     when that happens while this one opens the same project again. A project that Save As puts into the area is
     treated like the others there (`ProjectLock::guarded_in`, review 6580925238).
   - A saved project that is mounted in the area still opens as a saved one by its own
     path. While another window holds it, it takes nothing in, as above.
   - The folder is deleted only when it is certain that no recording is in it
     (`capture_writer::scan_left`, review 6571584047). A journal that cannot be read or understood,
     beside a file with sound, may be one, and so may a folder that cannot be listed. All of it stays
     then, as for a take that could not be placed; Save As copies none of it; the next start offers it,
     and **Recover** says which file could not be read.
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
- An audio take that is not in a project is offered, or comes in, in the app: by the next start for a
  never-saved project, by the next open for a saved one. Until then its files stay.
- No window changes or deletes a never-saved project's folder that another one holds. (A recording
  under way when another window takes the folder over is written to its end there.)
- A never-saved project's folder is recovered whole or deleted, never both, and by one window.
- Only a folder that rawDAWg itself made for a never-saved project is deleted, and it can tell.
- What cannot be read is never taken for nothing.
- A MIDI take leaves the app's memory only when the project has it, or the user discarded it.
- A take goes in as one undo step, and never among the notes of a pattern or channel it was not
  recorded on.

## Failure model

The track, channel or pattern deleted, or the pattern shortened, while recording; another project
opened with a track armed; a drag or the quantize preview open when the take ends; the take's file
cannot be imported into the project's folder; the project refuses a take's edit (it is full); a crash after the take ended and before it was placed;
a never-saved project saved, closed or replaced while its working folder holds a take that could not
be placed (that disk full as well); a Save As that cannot copy the take; a journal cut short, empty or
unreadable, or the folder of the takes; a never-saved project open read-only in a second window, or
taken over by it, at any moment, also while this one saves or deletes it, and whichever path it was
opened by; a saved project that is linked or mounted in the area of the never-saved ones, under any
name; a backup of a never-saved project's folder, by its own path or mounted in the area, also in its old
place and under its old name; two windows that recover,
discard or open the same one at once; a crash while recording into a never-saved project; a crash after the take was placed and
before the project was saved, with autosaves from before or after it, whichever way their offer is
answered; an open that fails while such a take is in the open project.

## Accepted limitations

- A MIDI take waiting for a drag to end, or for room in the project, is in memory only: a crash in
  that time loses it, as a crash during the recording does.
- A take whose journal cannot be read does not come in by itself: its start, its length and its clip are
  in there. The app says where it is, for the user to import the WAV beside it, and offers the project
  until it is discarded.
- While another window deletes a folder, one that wants a never-saved project's folder waits for it, up
  to 5 seconds, and then says that the other one is busy. When it is this one that wanted to delete, the
  folder stays, and the next start offers it.
- Where the per-user area has no OS file locks (some network homes), two windows can still get one
  folder in the same instant, as before. An older rawDAWg does not know of `folders.lock` either.
- A folder of a never-saved project from before the mark stays on the disk once the project is saved or
  discarded, with its media, until the user deletes it. It is not offered again. So does one that was put
  back from a backup or moved to another disk with the whole area, and every one on a file system that does
  not tell when a folder was made (some network homes).
- The folder is deleted with everything in it. What the user puts or mounts inside a folder that rawDAWg made
  is not looked at.
- An autosave asks who holds the folder just before it is written, not while. One written in the instant
  of a take-over is one more autosave there.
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
| `a_recording_left_by_new_open_or_a_close_is_offered_at_the_next_start` | design 5: a second start of the app for each way to leave the project, one with no room for the project; what the offer says; Not now, Recover (at the tempo it was recorded at), Save As, and nothing left to offer; Discard |
| `save_as_takes_a_recording_that_could_not_be_placed_along` | design 5: from a never-saved and a saved project; the next start with the copy; a placed take, and a folder another window holds |
| `a_recording_that_does_not_get_into_the_copy_is_offered_at_the_next_start` | design 5: the copy of the take fails |
| `a_never_saved_project_that_another_window_holds_is_left_as_it_is` | every file of the folder before and after an import, a recording, an autosave and then Save As, New, Open, a close, giving up the work and recovering another project, with a take in it and without; the same after the folder was taken over, with an autosave and a placed take of this window in it; a recording under way then; Discard after another window took the offered project; all of it also for a folder without the mark, opened by a link, where Save changes nothing either |
| `a_never_saved_project_is_let_go_and_deleted_in_one_step_for_every_other_window` | another window that is just taking the folder over, or only looks, for each way to leave; Recover, Discard and Open of a project that another window discarded; a folder opened or taken over, which goes with that window, or is gone by then, by its path, a link to it, to its `project.json` or to the area, also at startup; saved projects by a link |
| `a_folder_of_the_never_saved_area_is_taken_the_same_way_however_it_is_reached` | a folder with the mark and without it, opened by another path, also at startup, taken over, and chosen for Replace, while another window is at it; the same project opened again, and one that Save As put there, taken over by another window |
| `a_saved_project_stays_one_by_whichever_link_it_is_opened` | a saved project with a recording that a crash left, opened by its path, a link, a link in the area, a link to that, and a folder in a linked one; left by New, Open, a close and Save As: the project, that recording and its journal stay (Save As takes them along); a link in the area is not offered at the start |
| `a_saved_project_that_the_never_saved_area_shows_too_is_never_deleted` | a saved project with a recording that a crash left, that is also a folder of the area, under a name of its own or one like a never-saved project's; or a backup of one with a copy of the mark; opened by either path, also at startup, and offered; left by New, Open, a close, Save As, Recover then New, and Discard: every file of the project stays, and the recording unless it was saved or discarded |
| `a_saved_project_mounted_in_the_never_saved_area_is_never_deleted` | the same with a real bind mount (HL-15) |
| `lock.rs`: `of_two_windows_that_want_a_left_folder_one_gets_it`, `a_left_folder_is_recovered_whole_or_deleted_and_never_both`, `a_working_folder_is_ended_only_by_the_one_who_has_it` | hundreds of races of two threads that stand for two live processes; taken over, let go, a busy guard, a saved project; a folder without the mark, with that of another, or a copy with its own name in the place of the first |
| `lock.rs`: `a_folder_in_the_area_changes_hands_in_one_way_by_every_path` | the reviewer's order: taken over by another path while the window that has it is ending it, with the mark and without it, where it stays and where it goes; let go while another one is at it; a folder elsewhere with the same name needs no guard; what a session clears up there waits for the guard, and is left once the folder is another window's |
| `lock.rs`: `the_mark_is_for_the_one_folder_it_was_written_for` | another name, number, time and file system; the device number of all of it changed by a restart |
| `a_recording_whose_journal_cannot_be_read_is_never_deleted_with_its_project` | a journal cut short, empty, and unreadable, for Save As, New, Open and a close: the WAV, what is said, the offer, Recover, Save As again, and the journal back; what keeps nothing |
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

After review 6569786979 (a take a never-saved project leaves is offered), 14 mutations, all caught.

After reviews 6570783414 (a folder another window holds) and 6571584047 (a journal that cannot be read),
12 mutations, all caught, one of them only after a case was added (a folder taken over during Save As).

After reviews 6572885127 (a window that does not hold the folder, or no longer) and 6572903175 (let go and
deleted in one step), 16 mutations, all caught, two of them only after cases were added (a folder opened
or taken over, there or gone meanwhile).

After review 6574113004 (a folder opened by another path), 5 mutations, all caught.

After review 6574531692 (a saved project opened by a link in the area), 5 mutations, all caught.

After review 6577347864 (a saved project mounted in the area), 12 mutations, all caught, one of them only after
a case was added (the autosaves of a project that is discarded).

After review 6578706738 (a backup with a copy of the mark), 9 mutations, all caught.

After reviews 6580571279, 6580609466 and 6580925238 (a folder without the mark, by another path; what goes by
where a folder lies), 18 mutations, all caught.

Not run: such a folder through a link or a mount on Windows.

Not run: a recording from a real input device or MIDI keyboard (HW-01, MIDI-01, E2E-03).
