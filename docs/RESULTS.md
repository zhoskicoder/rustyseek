# Results

- [Stages 3 to 5: the app](#stages-3-to-5-the-app)
- [After stage 2: a search for bugs](#after-stage-2-a-search-for-bugs)
- [Stage 2: live updates](#stage-2-live-updates)
- [Stage 1: indexer and search](#stage-1-indexer-and-search)

All of this was measured on one PC: Intel Core i5-14600KF (14 cores, 20 threads), 32 GB RAM, Windows
11 Home 22631, Microsoft Defender on. C: is a 475 GB NVMe SSD, D: a 931 GB hard disk, both NTFS.

## Stages 3 to 5: the app

On 29 December 2026, on the same PC, while no monitor was switched on. The window asked the service through
their pipe, as it does when it is installed. But the files were made up, and the service had no administrator
rights. What is known from the [real installation](#installed) since then, and what is still open, is at the end.

### Targets

| Target | Measured | |
|---|---|---|
| Results within 20 ms of a keystroke, 1 million files | from the letter in the text box until the results are drawn: median 5.5 ms; at most 14 ms in 29 of 30 runs, 60 ms in the other one | **met**, with [rare exceptions](#on-a-busy-pc); a monitor with 60 Hz shows them up to 17 ms later |
| Window visible within 50 ms of the hotkey | from the message of Windows until the window is on the screen: median 16 ms; at most 31 ms in 29 of 30 runs, 64 ms in the other one | **met**, with [rare exceptions](#on-a-busy-pc) |
| Under 150 MB RAM with 1 million files | private memory: service 74 to 77 MB, window 24 to 27 MB; working sets: 79 to 82 MB and 58 to 59 MB | **met** |
| 10x faster than Windows Search | search engines only, see [stage 1](#against-windows-search) | **met** by the search engine |
| First index of 1 million NTFS files in under 10 s on an SSD | the service reads drives with the same code as `rsk index`, see [below](#on-real-drives) | not measured with the service |

How long Windows Search takes from a key to its own window was not measured, because what is typed there can be
sent to Microsoft. Its engine alone took 10 to 22 ms for names that begin with a word.

### Speed

`rustyseek --measure`, 30 runs with 1,000,000 made-up files, of which the user may see 939,330. Each run types
20 searches letter by letter and opens the window 25 times. Milliseconds, as the range over the runs:

| | Median | 95% within | Slowest |
|---|---|---|---|
| From a letter until the results are drawn | 5.0 to 5.8 | 7.6 to 9.0 | 9.4 to 59.6 |
| of that, the search in the service | 1.2 to 1.4 | 3.3 to 4.3 | 4.5 to 53.3 |
| of that, drawing | 2.6 to 2.9 | 3.3 to 4.4 | 3.5 to 7.5 |
| From the shortcut until the window is drawn | 5.1 to 9.5 | 5.6 to 47.5 | 6.3 to 49.1 |
| until it is on the screen | 15.4 to 16.3 | 16.3 to 62.2 | 16.3 to 63.9 |

Windows takes memory away from programs that are not used for a while. With all of it taken away twice a second,
letters and openings took hardly longer, because it was still in RAM. It can also move to the disk,
if other programs need the room. So the service looks at its index when the window opens after a pause: 0.3 s after
the shortcut, 61 of 75 MB were back before anything was typed. How long that takes from a disk was not tested.

### On a busy PC

The same measurement while other programs were busy:

| What else happens | Runs | From a letter until the results are drawn, median / slowest | From the shortcut until the window is on the screen, median / slowest |
|---|---|---|---|
| Little, as above | 30 | 5.0 to 5.8 / 59.6 ms | 15.4 to 16.3 / 64 ms |
| 24 threads keep all 20 processors busy | 4 | 6.6 / 22 ms | 16 / 23 ms |
| The graphics card is busy, and a video is being encoded | 11 | 5.3 to 6.0 / 52 ms | 16 / 62 ms |
| Three programs make and move windows all the time | 8 | 5.7 to 9.1 / 23 ms | 16 to 17 / 63 ms |

So single letters and openings miss the targets of 20 and 50 ms, mostly under heavy load. But in each of these runs,
95% of the letters were drawn within 15 ms. Even with little else going on, one run had a letter that took 60 ms, and
another one an opening that took 64 ms. Another program was downloading something at that time. What the search had to
wait for is not known, but it does not happen by itself: later, the slowest of 21,510 searches in a row took 2.4 ms
on a calm PC, and the slowest of 78,629 took 11 ms while programs were being built and tested. In the slowest openings
under load, the time went into the function of Windows that shows a window.

Two changes were needed to get here:

- **The search goes first.** It is split over all processors, and the part that is finished last decides how long it
  takes. These parts had to wait for their turn like any other program. With all processors busy, a letter took 59
  to 65 ms (median) and 282 ms at worst, and with the new version 6.6 and 22 ms (both in turns, four runs each).
  It was found because one of 1,520 letters had taken 742 ms on a PC that was otherwise calm.
- **Drawing does not wait for the graphics card.** At first, Direct2D drew directly into the window. That was fast
  most of the time, but now and then the window took 94, 291, 305 or 518 ms to open. Now it draws into a picture in
  memory, which is then copied. Both versions under the same load on the graphics card:

| | Before | Then |
|---|---|---|
| From the shortcut until the window is drawn, median / slowest | 30 / 47 ms | 7 / 11 ms |
| until it is on the screen | 31 / 61 ms | 16 / 16 ms |
| From a letter until the results are drawn | 9.6 / 18 ms | 5.5 / 11 ms |

### What trying it for real has found

Most tests use a window that nobody sees and note down what would have been opened, copied or said. So
everything was also tried with the real window, real keys and the real shell of Windows. All of this went
unnoticed in the tests, and has been fixed:

- While no monitor was on, the window stayed see-through, because Direct2D drew nothing.
- Screen readers got no announcements, although the call for them succeeded.
- When Windows was busy, icons stayed blank for ever. If the taskbar was late, the icon next to the clock was
  missing until the next start.
- If something could not be opened, the window just disappeared. The explanation came as a notification, and
  many people have those turned off.
- Hidden files such as `desktop.ini` came before documents. Something that had been opened once did not come
  first the next time. Two versions of a program in the start menu could not be told apart.
- A fault in a library that another program has added to the shell ended RustySeek without a trace. Now it
  starts again and writes down which library it was.
- In Arabic names, marking the letters that fit tore words apart whose letters are joined. And copied files from a
  Hebrew or Arabic Windows seemed to begin with two question marks.

One thing only came up while the instructions were written: in many games, Alt and Space are pressed together all
the time, and the window would have opened over them. Now games that fill the screen are left alone.

Running several copies of the tests at once found more: at first, 36 of 40 runs failed. Some of the tests were too
impatient, but others were right, for example when the window said that it was waiting for an answer until it was
opened again.

### With real files

The service followed a real folder with 3,160 files and folders. It normally takes only whole drives, so this was a
copy with a small change:

- New files were found after 0.4 ms (median), the slowest of 40 after 16 ms. Renamed files were found after
  0.3 ms, a moved folder with 20 files after 14 ms, and 39 deleted files were gone after 13 ms.
- When a folder was closed to the user, its files disappeared from the results and from all counts, and they
  came back when it was opened again.
- A minute of use at random, while 5,553 files and folders were made, renamed, moved, changed and deleted:
  the window always answered within 9 ms. Afterwards the index had exactly the 4,067 files and folders that
  were there, with their right sizes.

### Checks

- 430 automated tests pass, and one of them presses, clicks and types at random. It was repeated with 736
  other sequences. The tests of the window also pass with twelve copies running at once, and while their program is
  frozen again and again for up to 0.7 s.
- Opening, typing, scrolling and closing the window 300 times left the number of its handles, pictures and
  threads and its memory as they were.
- Every page was looked at, dark and light and in several sizes. That everything that can be clicked stands out
  from its background is part of the tests, also with three high-contrast themes.
- Ending the service while the window is open, damaged and endless messages, and programs that do not read the
  answers do no harm.
- The setup program was run without administrator rights: it changes nothing and says why. The steps of
  installing, updating and removing are tested in a temporary folder, with a failure at every step.

### Installed

Since 29 December 2026, RustySeek is installed on this PC. Eight hours later:

- The service was still the same process and had used 6 s of processor time. Nothing had crashed.
- C: and D: were up to date, with 3,118,166 files and folders, and nothing that could not be read.
- The service used 229 MB of private memory. The target of 150 MB is for 1 million files.
- 114 letters of six searches, typed by a test program without the window: the answer was there after 1.3 ms (median),
  95% within 5.5 ms. One took 54 ms, although the search itself never took longer than 7.7 ms.

This is the state of the service, not a complete test of the installation.

### Not tested

- Updating and removing RustySeek with administrator rights, several users, and "Run as administrator". Nor was
  the index of the installed service compared with the drives, or its first reading timed.
- The window on a monitor that is switched on, touch screens, Windows 10, ARM, and slow PCs.
- The notification next to the clock, because notifications are turned off on this PC.
- A real game. That RustySeek recognizes games has only been tested with a made-up list.

## After stage 2: a search for bugs

On 28 December 2026, on the same PC, one of three runs of `rsk index` as administrator said that 101
of 4.15 million items could not be read. The other two had no such items, so it was not the drive.
That led to a search through all of the code.

### Why files "could not be read"

Reading the file table takes 14 to 27 s, and other programs go on meanwhile. So the result is a
mixture of moments: a file can turn up whose folder did not exist yet when that part of the table was
read, and then there is no place for it. In a simulation of volumes that are in heavy use during the
scan, 60 of 200 scans had such files, although nothing was damaged. Now a scan is completed from the
change journal before it counts as done, and all 200 are exact. Files that were just being written
when they were read are read again. Which of the two it was in those 101 cases can no longer be found
out.

On a real NTFS volume the same thing happens. Four programs made folders with 24 files each, moved them
and deleted them, on a virtual disk with about 120,000 files, while it was indexed 25 times, three times
over. With the version from stage 2, 21 of these 75 scans had files that "could not be read". With the
new one, none did, and `rsk verify` found no unexplained difference afterwards. The new version took 0.96
to 1.16 s for a scan and the old one 0.86 to 1.04 s (medians).

### What else was wrong

All of this has been fixed, and nearly all of it has a test of its own.

- **Files missing, listed twice, or with old facts:** files that NTFS spreads over several records,
  such as those with very many names, were put together without checking, and could lose their size
  or some of their names. A drive that disappeared during a scan left an index with only a part of
  its files, and the last news from a drive that was pulled out were taken for deletions. Another
  card in the same reader was mistaken for the indexed one. A folder that became a link was listed
  with what is behind the link. A folder that somebody was given access to stayed empty.
- **Endless work:** `rsk watch` tried for ever to read a file table or a journal that cannot be read.
  A folder inside itself, as on some servers and damaged drives, was listed without end. One crafted
  record could have made `rsk watch` use many gigabytes. With thousands of new folders at once, the
  time grew with the square of their number.
- **Somebody else had to wait:** one drive that did not answer held up all others. `rsk search`
  waited for servers that cannot be reached. Marking text in the console stopped the updates. Ending
  the program or ejecting a drive had to wait until a new folder was read.
- **Other programs were disturbed:** without administrator rights, new folders were read at once, and
  Windows does not rename a folder while somebody has anything in it open. So programs that make a
  folder, fill it and rename it could fail. Now a new folder is read when nothing has happened in
  there for a second.
- **Safety:** two programs that saved the same index at the same time damaged it. An administrator
  trusted an index folder that somebody else had made. A crafted index file could crash the program
  later. A full disk went unnoticed while a list was written to a file.
- **Searching:** names that were only similar were mixed with exact matches, `size:>1,000kb` was not
  understood, and quotation marks got lost on the way from the shell.

### What the tests on drives found

All of this has been fixed as well, except where it says otherwise.

- **ReFS keeps quiet about some deletions.** If something is deleted while any program has it open, such as
  a virus scanner, ReFS never says so. NTFS always does: of 400 files that were deleted while the next one
  was being read, ReFS reported 240 and NTFS all. So on ReFS the folders in which something happens are now
  compared with the drive. A single file that is deleted like this in a folder where nothing else happens
  can still be listed until the next scan.
- **The same file twice, on FAT32 and exFAT.** These do not sort their folders. A file that was deleted and
  made again while its folder was being listed could be found at its old place and at its new one.
- **A drive that is pulled out during a scan** and connected again within seconds could be saved with a note
  that some items could not be read. Now such a scan does not count, and the old index stays.
- **Old files under a name in use again.** If a folder was renamed, another one got its name at once, and
  Windows was late with the second half of the news, files of the first one stayed under the old name.
- **A moved folder, on a busy FAT32 drive.** Windows reports a move in two parts. While all four disks were
  kept busy, up to 122 ms passed between them on FAT32, and RustySeek only waited for 20. Then the files in
  the folder could not be found for 1.1 s, after 3 of 864 moves. Now it waits for 200 ms, and it did not
  happen again in the same 864 moves.
- **A new label of a drive** was only noticed after connecting it again.
- **Ejecting right after writing** can be refused, but by Windows itself: right after many changes it refused
  2 of 3 times without RustySeek, and 3 of 3 times with it. Three seconds later it never did, in 9 attempts.

### What is new

- `*.pdf` and `img_????.jpg` for whole names, `kind:picture` and other kinds, `!draft` for names
  without a word, and `D:` for a drive.
- Accents need not be typed: `resume` finds `Résumé.pdf`, and `отчет` finds `Отчёт.docx`.
- The saved index has a new format, so `rsk index` has to be run once after the update.

### Speed

The version from stage 2 and the new one in turns, three runs each, on a quiet PC:

| | Stage 2 | Now |
|---|---|---|
| Keystroke with 1 million made-up files, median | 0.47 to 0.56 ms | 0.52 to 0.58 ms |
| 95% within | 2.3 to 2.5 ms | 2.6 to 2.9 ms |
| slowest of 2,700 | 4.3 to 5.6 ms | 4.9 to 5.8 ms |
| Private memory with 1 million files | 77 to 79 MB | 79 to 80 MB |
| 4 million files, one run: median / 95% / slowest | 3.2 / 8.2 / 17.6 ms | 3.1 / 9.2 / 16.6 ms |
| One change in memory | 0.62 microseconds | 0.60 microseconds |
| Reading a made-up file table of 300,000 files | 0.18 to 0.19 s | 0.18 to 0.19 s |
| Taking in 20,000 new folders | 535 ms | 54 ms |

- Searching without accents costs 5 to 10% in the median.
- While the PC was busy, the slowest search of a run took 5 to 33 ms with the new version, so once
  longer than the target of 20 ms, and 4 to 15 ms with the old one, but 2 s in one run.
- Without administrator rights, what is in a new folder is found 1.0 s after nothing happens in there
  any more, instead of a few milliseconds. What is in a moved folder is found at its new place after
  0.1 ms, instead of being read again first. Both measured with 1,000 files in a small folder tree.

### On real drives

As administrator, with the new version:

| | C:, NVMe SSD | D:, hard disk |
|---|---|---|
| Files and folders | 1.9 million | 1.7 million |
| Reading the file table | 17.6 and 18.3 s | 22.0 and 33.0 s |
| Items that could not be read | none | none |
| Compared with the actual folders by `rsk verify` | no unexplained difference, in every run | no unexplained difference |

- While other programs kept the PC busy, reading C: took 20.8 to 32.5 s, against 21.1 to 27.2 s with the
  version from stage 2. Nothing was unreadable in any of the six runs.
- `rsk watch` followed both drives for over two minutes while test files were created and deleted: 202,459
  changes on C:, 266 on D:. The comparison afterwards had no unexplained difference in 1,894,589 entries.
- With C: followed by its journal, new files were found after 0.25 ms (median), 95% within 2.2 ms; the
  slowest of 200 took 577 ms. 10,000 new files were right 29 ms later. It was up to date 14.9 s after the
  start, used 135 MB of private memory and, when left alone, 0.08% of one core.

How soon a search was right after a change, on virtual disks with four file systems, one after the other
on a quiet PC. 100 single changes of each kind, as median / 95% within / slowest:

| | NTFS, by its journal | exFAT | FAT32 | ReFS |
|---|---|---|---|---|
| a file was written | 0.02 / 0.03 / 1.1 ms | 1.1 / 1.4 / 3.7 ms | 0.03 / 1.4 / 1.6 ms | 1.0 / 1.4 / 1.4 ms |
| a file was enlarged | 0.04 / 1.4 / 29 ms | 0.03 / 0.03 / 0.07 ms | 1.1 / 1.3 / 3.4 ms | 1.1 / 1.4 / 1.6 ms |
| a file was renamed | 0.04 / 1.4 / 1.5 ms | 0.04 / 1.4 / 1.5 ms | 0.04 / 1.4 / 2.8 ms | 0.04 / 1.2 / 1.4 ms |
| a file was deleted | 1.2 / 1.5 / 1.6 ms | 1.1 / 1.5 / 3.4 ms | 1.1 / 1.5 / 2.8 ms | 1.1 / 1.5 / 8.3 ms |
| 3,000 files in a new folder | 2.9 ms | 1,022 ms | 1,008 ms | 1,026 ms |
| their folder was moved | 9.8 ms | 0.2 ms | 0.4 ms | 3.6 ms |
| all of them were deleted | 1.3 ms | 12 ms | 1.2 ms | 781 ms |

With all four busy at the same time, single changes took up to 1.0 s in an earlier run.

### Checks

- 273 automated tests pass, 119 more than before. Three of them take longer: 30,000 simulated NTFS
  volumes, half of them with a disk that lags behind what NTFS has in memory, and 380 real folders
  are changed at random and followed. The 380 folders also pass on virtual disks with NTFS, exFAT, FAT32
  and ReFS.
- Each of these four disks was also connected, changed, disconnected, relabelled and ejected while `rsk watch`
  was running, NTFS and exFAT were formatted as well, and all but ReFS were checked with `chkdsk`. None of the
  22 comparisons with the drives had an unexplained difference.
- NTFS and exFAT were pulled out during a scan in 16 rounds, and 27 more times connected again at once. No
  incomplete index was saved.
- 31 more mistakes were built into copies of the code on purpose. One went unnoticed at first. Now
  the tests notice all of them.

### Not tested

- Real USB drives and ejecting them, network drives, BitLocker, disks with 4 KB sectors, Windows 10,
  and PCs with fewer or slower cores. The changes for network drives follow from what Microsoft
  documents.

## Stage 2: live updates

Measured on 27 December 2026 with the release build. `rsk bench live` keeps the index of the real
drive C: up to date while it creates, changes, renames and deletes files of its own. It searches for
them again and again until every result is right, so the times include the search. Each kind of
change was made 200 times, at random moments. An administrator sees 2.46 million files and folders
on C:, a normal user 2.27 million.

| | Change journal, as administrator | Watching folders, as a normal user |
|---|---|---|
| Up to date after the first start | 14.2 s, up to 19.4 s in other runs | 5.1 s; 20.9 s when Windows has not cached the folders |
| after another start | 0.3 s; 0.7 s with 9,700 changes to catch up on | the same as the first |
| **Results are right after** | median / 95% / slowest | median / 95% / slowest |
| a file was written | 0.3 / 2.1 / 96 ms | 1.5 / 2.1 / 38 ms |
| enlarged | 0.4 / 2.4 / 139 ms | 1.5 / 2.0 / 7 ms |
| renamed | 0.5 / 2.0 / 54 ms | 0.6 / 2.0 / 17 ms |
| deleted | 0.4 / 2.1 / 21 ms | 0.3 / 1.8 / 4 ms |
| 10,000 files were created, in 1.6 and 2.1 s | 190 ms, 4 to 151 ms in other runs | 12 ms, 66 ms in an earlier run |
| their folder was moved | 2 ms, up to 20 ms in other runs | 13 ms, up to 165 ms in earlier runs |
| they were deleted, in 0.9 and 1.7 s | 2 ms, up to 15 ms in other runs | 8 ms |
| **Costs** | | |
| Longest time a search had to wait for a change | 0.2 ms, 5.0 ms in another run | 20 ms |
| Processor time when left alone, on all cores together | at most 0.08% of one core | at most 0.16% of one core |
| Memory for all of this | 192 MB private | 172 MB private |

- The slowest cases have a reason: after larger updates RustySeek rests for up to 0.2 s, so that it
  needs no more than about a tenth of one core.
- On a busy PC it can take longer: while other programs kept it busy, single changes were found up to
  3.1 s late. In such moments the test got no processor time at all. A pause of 20 ms took 1.5 s, and
  renaming one file 2.4 s.
- Changes in memory only, with `rsk bench edits --files 1000000`: 0.65 microseconds each, 9.9 MB of
  memory on top of 64.9 MB, and searches afterwards take 0.28 instead of 0.24 ms (median).

### Checks

- As administrator, `rsk watch` followed C: and D: while a program was built, 6,700 files were copied,
  a repository was cloned and deleted, and another program made 20,000 random changes. The index of
  C: took in 49,890 changes. After that, `rsk verify` compared all 2,470,271 entries with the drive:
  no unexplained difference. 53 had another size or date than Windows says, nearly all of them files
  in use.
- The same as a normal user, by watching the folders of C:: 46,617 changes, 2,277,182 entries, no
  unexplained difference.
- Virtual disks with NTFS, exFAT, FAT32 and ReFS were connected and disconnected while `rsk watch` was
  running. Random changes were made on each of them, also while nobody was watching. The NTFS disk
  got a change journal, lost it, and had more changes than its journal could hold. `chkdsk` got the
  drives when it asked for them. `rsk verify` found no difference afterwards, on any of them.
- Windows was asked to remove these disks as if they were being ejected. RustySeek let go of them at
  once. Windows removed them in 8 of 10 cases, within 1.3 s, and refused twice. It also refuses
  without RustySeek: 8 times out of 8 right after many changes. On a quiet NTFS disk it never did,
  in 42 attempts, whichever of the connections that RustySeek needs were open.
- 154 automated tests pass. In two of them, which take longer, 30,000 simulated NTFS volumes and 300
  real folders are changed at random and followed. The simulated ones change while they are being
  read, reuse file numbers, fail to be read, and lose the program in the middle of its work.
- 59 typical mistakes were built into copies of the code on purpose, one at a time, to see whether
  the tests notice. 14 went unnoticed at first. Now 2 do, which cost time but do not make the index
  wrong: reading files that have just been deleted, and noticing a new drive a few seconds late.
- All 47 `unsafe` blocks are in `crates/win`, each with its justification, and 3 more in its tests.

### What the tests on drives found

- **Dates of folders were too old.** A folder's date changes with its contents, but NTFS writes the
  new one into the file table only when some program closes the folder, or up to an hour later, and
  the change journal does not mention it. RustySeek now asks for it a little later. `rsk verify` had
  overlooked this, because it compared with the listing of the folder above, which is late in the
  same way: on C:, for 27 of 583,971 folders. Now it asks each folder itself.
- **Saving the index held up updates** for up to 4.1 s on a busy PC, because RustySeek waited until
  the disk had everything. It no longer does, and needs 0.1 to 0.2 s, or up to 0.9 s on a busy PC.
  Searches go on meanwhile. Should the power fail before the disk has everything, checksums tell
  that the file is damaged, and the drive is scanned again.
- **A drive that was unplugged and came right back was ignored** for 9 s. Now it takes at most 0.2 s.

### Not tested

- Real USB drives and ejecting them, network drives, BitLocker, disks with 4 KB sectors, Windows 10.
- PCs with fewer or slower cores.
- Saving the index while Windows is still busy recording that all folders of a drive were accessed,
  as described at the end of [Indexing](#indexing). RustySeek now waits a minute before it saves.

## Stage 1: indexer and search

Measured on 26 December 2026 with the release build, on an otherwise idle PC. Both drives together
hold 3.9 million files and folders. Reading their file tables was measured the same evening, as
administrator.

### Targets

| Target | Measured | |
|---|---|---|
| 10x faster than Windows Search | at worst 28x, median 67x, against its quickest kind of query; at worst 557x against "text anywhere in the name", which is what RustySeek does | **met** by the search engine |
| Results within 20 ms of a keystroke, 1 million files | slowest of 2,700 keystrokes 3.8 ms; 11.9 ms when limited to 4 threads | **met** |
| the same with 2 threads or 1 | slowest 21.5 ms and 42.8 ms; 99% within 14.2 ms and 27.7 ms | **missed** |
| First index of 1 million NTFS files in under 10 s on an SSD | C: with 1.80 million files and 0.64 million folders in 14.7 to 19.0 s, so 8.2 to 10.5 s per million files | **met, narrowly**, in the two runs from a normal terminal (8.2 and 8.9 s); a first run started from inside a packaged desktop app took 10.5 s |
| the same without administrator rights | 58 s for the 2.2 million entries of C:, about 26 s per million | **missed** |
| Under 150 MB RAM with 1 million files | 67 to 79 MB | **met**; the 4.1 million entries of this PC, read from the file tables, take 250 MB |
| Window visible within 50 ms of the hotkey | | see [stages 3 to 5](#stages-3-to-5-the-app) |

### Keystrokes

`rsk bench` types 20 searches one letter at a time and runs every step 15 times. One measurement
covers reading the query, searching, and building the paths of the first 100 results. It does not
include the pipe between service and window, or drawing.

| Files and folders | Threads | Median ms | 95% | 99% | Slowest |
|---|---|---|---|---|---|
| 1,000,000 made-up | 20 | 0.41 | 1.91 | 2.48 | 3.81 |
| | 4 | 0.68 | 4.24 | 7.15 | 11.90 |
| | 2 | 1.17 | 7.72 | 14.15 | 21.52 |
| | 1 | 2.24 | 14.80 | 27.72 | 42.75 |
| 3,897,489 real, both drives | 20 | 0.34 | 5.38 | 5.83 | 6.81 |

- With 2 threads one keystroke missed the target: `notep`. It has few exact matches, so names with
  a typing mistake are searched for as well. With 1 thread, `documnet`, `scre` and `ext:` missed it
  too; the last is an unfinished filter that lists everything.
- Limiting the threads imitates fewer cores, not slower ones. An old PC will be slower than this.
- One fix, to the handling of invalid dates, came after these measurements. Repeating them with it
  gave the same picture: slowest 3.8 ms, 12.3 ms with 4 threads, 21.6 ms with 2.
- Browsing everything shows the first page of any order within 8 ms, but jumping two million rows
  down a list sorted by name takes 1 s, because each page is sorted afresh. The window will need to
  keep the order.

### Against Windows Search

`bench/compare-windows-search.ps1` asks Windows Search through its own SQL interface, without the
delays of the Start menu, for the first 100 names that begin with a word ("prefix") or contain it
("substring"). Milliseconds, median of 7 runs, 15 for RustySeek:

| Word | RustySeek | Prefix | Substring | Faster by |
|---|---|---|---|---|
| report | 0.28 | 13.8 | 157 | 49x / 557x |
| readme | 0.23 | 14.8 | 187 | 65x / 823x |
| photo | 0.18 | 12.0 | 142 | 67x / 790x |
| config | 0.39 | 14.5 | 311 | 38x / 807x |
| setup | 0.26 | 14.3 | 169 | 55x / 645x |
| license | 0.29 | 13.9 | 226 | 48x / 773x |
| test | 0.65 | 18.2 | 551 | 28x / 854x |
| image | 0.30 | 13.4 | 280 | 45x / 947x |
| document | 0.18 | 14.6 | 165 | 79x / 894x |
| screenshot | 0.13 | 13.7 | 187 | 107x / 1463x |
| notes | 0.14 | 11.6 | 143 | 84x / 1025x |
| main | 0.27 | 21.8 | 227 | 80x / 837x |
| фото | 0.10 | 9.9 | 136 | 98x / 1351x |
| отчёт | 0.11 | 10.3 | 127 | 91x / 1123x |

- Windows Search covers only part of this PC, so it had far fewer files to look through.
- RustySeek was timed inside its own process, Windows Search across processes.
- Earlier builds missed the target: first for 13 of the 14 words, then, with both drives indexed
  and the PC busy, for 2. Keeping track of three-letter sequences instead of only pairs fixed that.
  The final build has not been measured on a busy PC.

### Indexing

| | Time | Peak memory |
|---|---|---|
| Made-up NTFS file table, 1 million files, 977 MB, SSD, not cached | 0.67 s at first, median of 5 runs 0.60 s | 94 MB |
| C: from its real file table, 3.0 GB, 2.44 million entries | 14.7, 15.9, 17.0 and 19.0 s | 224 to 259 MB for both drives together |
| D: from its real file table, hard disk, 1.66 million entries | 25.3 and 30.9 s | |
| C: by listing folders, 2.24 million entries | 58 s and 29 s at first, 6 to 8 s when Windows has them cached | 209 to 239 MB |
| D: by listing folders, hard disk, 1.65 million entries | 13.4 and 7.9 minutes at first, 6 s when cached | 113 to 119 MB |
| Saving the index, 116 MB for C: | 0.1 to 0.3 s, but up to 11 s right after listing folders | |
| Loading both indexes at start | 0.08 to 0.17 s | |

The table of C: is read at about 190 MB/s, however many requests are made at once, and processing
it adds almost nothing. Ordinary files on the same SSD are read at 1,200 to 1,500 MB/s, and the
made-up table at 1,600 MB/s. So something slows down raw reads of the drive on this PC. What it is
has not been found.

The slow saves have a cause outside RustySeek. Windows on this PC records when each folder was last
accessed. Listing the 584,000 folders of C: made it write about 1 GB, and new files had to wait for
that. Telling Windows not to record the access works, but needs a right that a normal user has for
less than a third of the folders. Reading the file table, as the finished service will do, avoids
the problem.

### Checks

- 92 automated tests pass. They include damaged file tables and index files, bad sectors, hard
  links, junctions, very long paths, and a comparison of the search with a plain one on random data.
- `rsk verify` compared both saved indexes with the drives: 3.9 million entries, no unexplained
  difference. 211 folders could not be opened, so what is in them is unknown.
- The same comparison for the indexes read from the real file tables, as administrator: 4.1 million
  entries, no unexplained difference, 18 folders that even an administrator could not list. An
  earlier run reported 3 folder dates; the index was right and Windows' own listing was out of date,
  so `verify` no longer counts that as an error.
- The index folder `C:\ProgramData\RustySeek` could be opened by administrators and the system only;
  a normal user was refused. `rsk clear` removed it.
- Started from inside a packaged (MSIX) desktop app, D: refused raw reads with Windows error 50, and
  `rsk` listed its folders instead, as intended. From a normal terminal the same drive worked. Such
  apps also show their programs a private copy of `AppData`, so tests belong in a normal terminal.
- All 26 `unsafe` blocks are in `crates/win`, each with its justification.

### Not tested

- USB drives, FAT32, exFAT, ReFS, network drives, BitLocker, disks with 4 KB sectors, Windows 10.
  This PC has none of them.
- Real PCs with fewer or slower cores.
