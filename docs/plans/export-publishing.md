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
2. Where each file goes is worked out once (`Destination`): a link is followed to the file it names,
   whether that is there or not, as another export may just have it set aside (review 6574113011). The
   file is written there, put back there, and the link stays. So an earlier stem that is a link on the way
   to a new one is no leftover to set aside (review 6574466776), by whichever path it is reached. Nor is a folder that is called like a
   stem, or a link to one: a stem can lead through it (review 6577347888).
   The files of the earlier export are told by their names, with the rule that names the new ones
   (`offline::is_stem_file`, `stem_prefix`): the strip's number, two digits or, from strip 100 on, three, up
   to the most strips a mixer can have. With a rule of its own the dialog passed over the strips from 100
   on, and their old files stayed without a word (review 6578706769).
   A link into a folder that is
   not there, or in a circle, is an error, and nothing is changed.
   For that last step it holds every folder in which a file changes, and those of the links that
   lead there (`publish_lock::HeldFolders`), from the check of the destinations to the end of the commit or the rollback. Another export that
   needs one of the folders waits, whether it runs in this window, in another one or from the command
   line, and can be cancelled meanwhile. All folders are taken or none, so two exports never wait for
   each other. On Linux the folder itself is locked (`flock`), on Windows a file in it,
   `rawdawg-export.lock`, that only one program can have open. An export makes it and it goes when it is
   closed; one that is there already is not the export's, so it is only opened, and stays as it is
   (review 6571584095). The system lets go when a process ends.
   Two outputs that would be one file are refused, before the render and again under that lock. Their
   folders are told apart like the lock does, by their identity in the file system
   (`rawdawg_project::place`, which the preset library uses too; so is a link on the way to an output,
   review 6575195531), as a bind mount shows a folder under a
   second path that no link explains (review 6572903255). A folder still to be made is known by the
   nearest one that is there and the names below it.
3. What is left out is worked out from the plan the render plays (`left_out`): the notes and audio
   clips that start or sound in the chosen range of the chosen pattern or song, followed through the
   mixer as far as mute, solo, bypass and the sends let them, to the mix (and to the stems, when those
   are written). A missing plugin or media file is named when that path meets it. A sidechain send is
   not heard where it goes: it counts only when an effect there listens to it (its sidechain switch is on
   at some time of the render, by itself or by automation, and it is not bypassed) and something plays
   on that strip for the effect to work on.

## Invariants

- After any number of exports to the same files, the mix and the stems that are there are all from one
  export: the last one that reported success.
- An export that fails or is cancelled changes no file that was there, whoever wrote it.
- An export that succeeds has written every file it names: no two of them are one.
- An export never deletes or changes a file that is neither its own nor one it replaces.
- A complete file is never reported as incomplete because of something it was not to play.
- A plugin or a media file that a note or clip of the export needs, and that is not there, is named.

## Failure model

Two exports at once, with the same or overlapping destinations, from one or more processes of one or
more users; one that fails or is cancelled at any step while the other waits; a process that is killed
while it holds the folders; a destination that is a link, a link to a link, or a link by way of a link to a folder, also while its file is set aside by another export or
gone; a folder known under two names, by a link
or a mount; a file of
the user's with the name of the Windows lock.

## Accepted limitations

- A file system that has no such locks (some network folders), or on Windows a folder one may not write
  into (a link leads there), is written without them: two exports to it at once can still mix.
- An export removes the numbered stems that were there when it started and that the user agreed to
  replace. Stems that another export adds after that, for strips this one does not have, stay.
- An instrument plugin without a note in the range, and an effect plugin with nothing playing into it,
  are not named, though a plugin could make sound by itself.
- A file of that name that another program keeps open makes an export on Windows wait until it is
  closed, or the export is cancelled.
- A plugin that is not there is not taken to listen to a sidechain: it is named, what keys it is not.
- Volume is not looked at: a strip turned all the way down counts as heard.

## Verification

| Test | What it covers |
|---|---|
| `two_exports_to_the_same_files_leave_the_whole_of_one_of_them` | two exports in one process, the first held at its last step: it goes through, or gives up; a third is cancelled while it waits, and one to another folder is not held up |
| `offline.rs`: `an_export_to_a_link_waits_for_the_one_that_has_its_file_set_aside` | two exports to one file by its path, a link and a link to that link (relative), each pair, the first stopped once it has the earlier file set aside, then through or undone; a link whose file is gone, two of those; a circle; a folder that is not there |
| `a_stem_that_is_a_link_is_written_through_and_stays_when_it_is_exported_again` | the stems of the first export as earlier files of the next: a link to another disk, by another of the stems that is a link too, by a link elsewhere, to a stem that is left over, and into a folder by links to it that are called like stems; the folder by a second path; undone at the last stem, then through twice; leftovers go, of a link the link only |
| `an_earlier_stem_of_a_strip_that_is_gone_goes_whatever_its_number`, `offline.rs`: `a_stem_is_known_by_its_name` | a mixer with as many strips as there can be, exported through the app, strip 100 deleted, exported again: the stems are those of the second export; files of the user's with another number or writing stay |
| `a_stem_kept_in_another_folder_by_links_is_exported_there_again_and_again` | the reviewer's chain through the app, which picks the earlier stems by their names: a stem that is a link into a folder by a link called `66-Storage.wav`, exported twice more; an earlier stem goes |
| `a_render_waits_while_another_process_puts_its_files_in_the_same_folders` | the same with the program as the second process |
| `a_folder_is_held_by_one_at_a_time_and_nothing_is_left_in_it` | all folders or none; one folder under two names |
| `an_export_whose_files_would_be_one_is_refused_before_it_starts`, `offline.rs`: `two_paths_to_one_folder_that_no_link_explains_are_one_folder` | the mix named like a stem: in a folder that is there or not, by case, `..`, a link to the folder or the file; a second path without a link (simulated) |
| `a_mix_and_a_stem_that_are_one_file_through_a_bind_mount_are_refused` | the program with a real bind mount, both ways round, also in a folder to be made (`cargo xtask verify --suite headless`, HL-14) |
| `a_stem_that_is_a_link_through_a_bind_mount_stays` | a stem that is a link to a link in the same folder by its other name, exported again, the earlier stems by either name (HL-14; the comparison alone also in `two_paths_to_one_folder_that_no_link_explains_are_one_folder`) |
| `a_file_that_has_the_name_of_the_lock_is_used_as_it_is_and_stays`, `a_file_with_the_name_of_the_folders_lock_outlives_every_export` | a file of the user's with that name, also read-only: one export at a time all the same, and its bytes after an export that went through and one that was cancelled |
| `a_render_names_only_what_it_was_to_play` | pattern and song, ranges at the edges of a note and a clip, mute, solo, bypass, sends, stems; a sidechain with nothing that listens, a compressor or gate that does or does not, bypassed, automated, on the master, under solo, with nothing to duck |
| `a_render_names_the_plugins_and_files_it_had_to_leave_out`, `a_render_that_left_sounds_out_says_which_and_exits_3` | what is needed and not there is named; the exit code |

For review 6571584095 (a file with the lock's name, sidechains nobody listens to), 14 mutations of what
runs on Linux, all caught.

For review 6572903255 (one folder through a mount), 9 mutations, all caught.

For review 6574113011 (a link whose file is set aside), 9 mutations, all caught.

For reviews 6574466776 and 6574531689 (a stem that is a link, exported again), 9 mutations, all caught, two of them
only after cases were added (a link by another stem, the folder by a second path).

For review 6575195531 (a link reached by the folder's other name), 7 mutations, all caught (one of
them, the export itself without the identity, by HL-14 only).

For review 6577347888 (a stem that leads through a link to a folder), 5 mutations, all caught, one of them only
after a case was added (a leftover link that leads nowhere).

For review 6578706769 (stems from strip 100 on), 9 mutations, all caught.

Not run: exports to a network folder; the Windows lock outside CI. HL-14 passes on the development machine; it is
`BLOCKED` in CI, where Ubuntu 24.04 lets no ordinary user mount a folder.
