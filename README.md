# RustySeek

Finds any file on any Windows disk by name, as fast as you type. No web results, ads, account or
telemetry. Written in Rust.

<p align="center">
  <a href="media/rustyseek.mp4"><img src="media/rustyseek.webp" width="300" alt="RustySeek in 23 seconds: 4.1 million files shrink to the one you mean while its name is typed"></a><br>
  <sub><a href="media/rustyseek.mp4">Watch with sound</a>. The bar and cards are drawn; the app window does not exist yet.</sub>
</p>

On one PC with 4.1 million files and folders:

| | |
|---|---|
| Searching every name | 0.3 to 5 ms |
| Against Windows Search, 14 words | 28x faster for the closest word, 67x in the median (search engines only) |
| New, changed and deleted files are found | after 0.3 to 1.5 ms (median), while `rsk watch` is running |
| First index of an SSD with 1.8 million files, as administrator | 14 to 19 s |
| Memory | 250 MB; 67 to 79 MB for 1 million files |

How this was measured, and what missed its target, is in [docs/RESULTS.md](docs/RESULTS.md).

**Status: early.** The indexer, the search engine and live updates work as a command-line tool,
`rsk`. The background service, the Alt+Space window and the installer come next; see
[docs/PLAN.md](docs/PLAN.md). There is no ready-made download yet.

## Build

Needs Windows 10 or 11, Rust 1.90 or later, and the Visual Studio Build Tools with the Windows SDK.

```powershell
git clone https://github.com/zhoskicoder/rustyseek
cd rustyseek
cargo build --release
```

The result is `target\release\rsk.exe`. It needs nothing else to run.

## Try it

```powershell
.\target\release\rsk.exe drives                       # what will be indexed, and how
.\target\release\rsk.exe index                        # index all internal and USB drives
.\target\release\rsk.exe shell                        # search as often as you like
.\target\release\rsk.exe search report ext:pdf
.\target\release\rsk.exe search "size:>1gb" --sort size
.\target\release\rsk.exe list --sort date -n 50       # browse everything, newest first
.\target\release\rsk.exe unreadable                   # what could not be read, and why
.\target\release\rsk.exe watch                        # search while the index is kept up to date
.\target\release\rsk.exe watch C: --log               # one drive, and tell about every change
.\target\release\rsk.exe clear                        # delete the saved index
```

Best run `rsk index` and `rsk watch` in an **administrator** terminal. There RustySeek reads the
NTFS file table, which is far quicker and also finds files in folders you cannot open. Without
administrator rights it has to list every folder, which takes many minutes on a hard disk and has a
side effect described under [Limits](#limits-of-this-stage).

### Live updates

`rsk watch` follows every internal and USB drive, including those plugged in while it is running.
Type to search; an empty line shows how far each drive is.

- **NTFS drives, as administrator:** Windows keeps a change journal. RustySeek reads on from where
  it stopped, so a start takes moments, and nothing that happened in between is missed. If a drive
  has no journal, RustySeek does not create one.
- **All other drives:** RustySeek asks Windows to report changes in all folders. What happened
  before the start is unknown, so the drive is listed again each time. Until that is done, searches
  use the index from last time.
- When Windows wants to eject, lock or format a drive, RustySeek closes everything on it at once. If
  the drive is still there 10 seconds later, following it goes on.

### Searching

| Type | To find |
|---|---|
| `annual report` | names containing both words, in any order |
| `"annual report"` | names containing exactly this text |
| `documents\rep` | names starting with `rep` in a folder whose name ends with `documents` |
| `ext:pdf,docx` | files of these types |
| `size:>100mb`, `size:1mb..5mb` | files by size (1 MB = 1024 KB) |
| `modified:today`, `modified:2024-06`, `modified:7d` | files by date |
| `disk:D`, `disk:Backup` | files on a drive, by letter or label |

Small typing mistakes are forgiven when there are few exact matches; `--exact` turns that off.
Put filters containing `<` or `>` in quotes, or PowerShell will take them for redirection.

## Test and measure

```powershell
cargo test --workspace                                # all tests but the two long ones
cargo test --workspace -- --ignored                   # those two, two to three minutes
cargo clippy --workspace --all-targets --all-features # lints, including "every unsafe block is explained"
.\target\release\rsk.exe verify                       # compare the index with the actual folders
.\target\release\rsk.exe bench                        # every keystroke of 20 typical searches
.\target\release\rsk.exe bench --files 1000000        # the same with a million made-up files
.\target\release\rsk.exe bench mft --files 1000000    # read a made-up NTFS file table (writes 1 GB to TEMP, then deletes it)
.\target\release\rsk.exe bench live                   # how soon changes are found (makes 10,000 files in TEMP, then deletes them)
.\target\release\rsk.exe bench edits --files 1000000  # changes to a made-up index in memory
powershell -ExecutionPolicy Bypass -File bench\compare-windows-search.ps1
```

## Safety

- Files and drives are opened for reading only. RustySeek writes its index and nothing else, apart
  from the temporary files of `rsk bench mft` and `rsk bench live`.
- An index made as administrator names every file on the PC, so it goes to
  `C:\ProgramData\RustySeek`, which only administrators can open. An index made without
  administrator rights holds what you can see anyway and goes to `%LOCALAPPDATA%\RustySeek`.
- All `unsafe` code is in `crates/win`, one Windows call per block, each with the reason why it is
  sound. The other crates forbid it, including the parsers that read raw data from disks.

## Limits of this stage

- The index is only kept up to date while `rsk watch` is running. The service will take that over.
- Sizes and dates of files in use can lag behind, because Windows reports them, and updates what a
  folder says about them, only when the last program closes the file. `rsk verify` lists such files.
  On drives that are followed by watching folders, the dates of folders can lag behind as well.
- Changes made by another operating system, such as Linux on the same PC, are not in the journal of
  Windows. Run `rsk index` after that.
- On drives that are followed by watching folders, moving a folder means reading it again, and in a
  folder with case-sensitive names, two names that differ only in capitals can be mixed up.
- An index made as administrator can only be searched as administrator until the service exists.
- Results are ranked by match and recency. Ranking by how often you open a file needs the window.
- Apps and Windows settings are not searched yet, only files and folders.
- If Windows is set to record when folders were last accessed, listing them makes it write that
  date for each one. On the test PC, where this is on, listing C: caused about 1 GB of writes, and
  afterwards other programs waited up to 10 seconds to create a file. That is why `rsk watch` saves
  an index made that way only after a minute. Reading the NTFS file table, as administrator, does
  not have this effect. `fsutil behavior query disablelastaccess` shows the setting.
- Drives without a letter are skipped, because their files cannot be opened.
- FAT32, exFAT and ReFS have been tested on virtual disks only. Not tested yet: real USB drives,
  network drives, BitLocker, disks with 4 KB sectors and Windows 10.

## License

[MIT](LICENSE)
