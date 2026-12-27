# Results

- [Stage 2: live updates](#stage-2-live-updates)
- [Stage 1: indexer and search](#stage-1-indexer-and-search)

All of this was measured on one PC: Intel Core i5-14600KF (14 cores, 20 threads), 32 GB RAM, Windows
11 Home 22631, Microsoft Defender on. C: is a 475 GB NVMe SSD, D: a 931 GB hard disk, both NTFS.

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
| 10x faster than Windows Search | at worst 28x, median 67x, against its quickest kind of query; at worst 557x against "text anywhere in the name", which is what RustySeek does | **met** by the search engine; to be repeated with the window in stage 4 |
| Results within 20 ms of a keystroke, 1 million files | slowest of 2,700 keystrokes 3.8 ms; 11.9 ms when limited to 4 threads | **met** |
| the same with 2 threads or 1 | slowest 21.5 ms and 42.8 ms; 99% within 14.2 ms and 27.7 ms | **missed** |
| First index of 1 million NTFS files in under 10 s on an SSD | C: with 1.80 million files and 0.64 million folders in 14.7 to 19.0 s, so 8.2 to 10.5 s per million files | **met, narrowly**, in the two runs from a normal terminal (8.2 and 8.9 s); a first run started from inside a packaged desktop app took 10.5 s |
| the same without administrator rights | 58 s for the 2.2 million entries of C:, about 26 s per million | **missed** |
| Under 150 MB RAM with 1 million files | 67 to 79 MB | **met**; the 4.1 million entries of this PC, read from the file tables, take 250 MB |
| Window visible within 50 ms of the hotkey | | stage 4 |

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
- RustySeek was timed inside its own process, Windows Search across processes. The comparison that
  counts, from key press to screen, is only possible in stage 4.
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
