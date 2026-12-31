# Implementation plan: what an export replaces, and what it says it lacks

Status: implemented on branch `fix/exports` (2026-12-31) · Issues #102, #106, #110 (#101 stays open) ·
Requirements: IO-06; no specification text changes · No ADR: no format or interface changes

## Scope

Changes: how the files of an audio export (the mix, and with **Stems** one file per strip) get their
names, and which plugins and media files an export reports as left out. Untouched: rendering, the file
formats, MIDI export, and `render_project_to_wav`, the bare renderer that `xtask` uses.

## Design

1. An export writes all its files under temporary names beside the ones they replace, and gives them
   their names at the end (`Publication`). Files of an earlier export are set aside until then, and
   come back when a step fails.
2. For that last step it holds every folder in which a file changes (`publish_lock::HeldFolders`),
   from the check of the destinations to the end of the commit or the rollback. Another export that
   needs one of the folders waits, whether it runs in this window, in another one or from the command
   line, and can be cancelled meanwhile. All folders are taken or none, so two exports never wait for
   each other. On Linux the folder itself is locked (`flock`), on Windows a file in it that only one
   program can have open and that goes when it is closed. The system lets go when a process ends.
3. What is left out is worked out from the plan the render plays (`left_out`): the notes and audio
   clips that start or sound in the chosen range of the chosen pattern or song, followed through the
   mixer as far as mute, solo, bypass and the sends let them, to the mix (and to the stems, when those
   are written). A missing plugin or media file is named when that path meets it.

## Invariants

- After any number of exports to the same files, the mix and the stems that are there are all from one
  export: the last one that reported success.
- An export that fails or is cancelled changes no file that was there, whoever wrote it.
- A complete file is never reported as incomplete because of something it was not to play.
- A plugin or a media file that a note or clip of the export needs, and that is not there, is named.

## Failure model

Two exports at once, with the same or overlapping destinations, from one or more processes of one or
more users; one that fails or is cancelled at any step while the other waits; a process that is killed
while it holds the folders; a destination that is a link; a folder known under two names.

## Accepted limitations

- A file system that has no such locks (some network folders), or on Windows a folder one may not write
  into (a link leads there), is written without them: two exports to it at once can still mix.
- An export removes the numbered stems that were there when it started and that the user agreed to
  replace. Stems that another export adds after that, for strips this one does not have, stay.
- An instrument plugin without a note in the range, and an effect plugin with nothing playing into it,
  are not named, though a plugin could make sound by itself.
- Volume is not looked at: a strip turned all the way down counts as heard.

## Verification

| Test | What it covers |
|---|---|
| `two_exports_to_the_same_files_leave_the_whole_of_one_of_them` | two exports in one process, the first held at its last step: it goes through, or gives up; a third is cancelled while it waits, and one to another folder is not held up |
| `a_render_waits_while_another_process_puts_its_files_in_the_same_folders` | the same with the program as the second process |
| `a_folder_is_held_by_one_at_a_time_and_nothing_is_left_in_it` | all folders or none; one folder under two names |
| `a_render_names_only_what_it_was_to_play` | pattern and song, ranges at the edges of a note and a clip, mute, solo, bypass, sends, stems |
| `a_render_names_the_plugins_and_files_it_had_to_leave_out`, `a_render_that_left_sounds_out_says_which_and_exits_3` | what is needed and not there is named; the exit code |

Not run: exports to a network folder; the Windows lock outside CI.
