# Results of stage 1

Measured on 26 December 2026 with the release build, on an otherwise idle PC:
Intel Core i5-14600KF (14 cores, 20 threads), 32 GB RAM, Windows 11 Home 22631, Microsoft Defender
on. C: is a 475 GB NVMe SSD, D: a 931 GB hard disk, both NTFS. Together they hold 3.9 million files
and folders. Reading the file tables of both drives was measured the same evening, as administrator.

## Targets

| Target | Measured | |
|---|---|---|
| 10x faster than Windows Search | at worst 28x, median 67x, against its quickest kind of query; at worst 557x against "text anywhere in the name", which is what RustySeek does | **met** by the search engine; to be repeated with the window in stage 4 |
| Results within 20 ms of a keystroke, 1 million files | slowest of 2,700 keystrokes 3.8 ms; 11.9 ms when limited to 4 threads | **met** |
| the same with 2 threads or 1 | slowest 21.5 ms and 42.8 ms; 99% within 14.2 ms and 27.7 ms | **missed** |
| First index of 1 million NTFS files in under 10 s on an SSD | C: with 1.80 million files and 0.64 million folders in 14.7 to 19.0 s, so 8.2 to 10.5 s per million files | **met, narrowly**, in the two runs from a normal terminal (8.2 and 8.9 s); a first run started from inside a packaged desktop app took 10.5 s |
| the same without administrator rights | 58 s for the 2.2 million entries of C:, about 26 s per million | **missed** |
| Under 150 MB RAM with 1 million files | 67 to 79 MB | **met**; the 4.1 million entries of this PC, read from the file tables, take 250 MB |
| Window visible within 50 ms of the hotkey | | stage 4 |

## Keystrokes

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

## Against Windows Search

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

## Indexing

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

## Checks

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

## Not tested

- USB drives, FAT32, exFAT, ReFS, network drives, BitLocker, disks with 4 KB sectors, Windows 10.
  This PC has none of them.
- Real PCs with fewer or slower cores.
