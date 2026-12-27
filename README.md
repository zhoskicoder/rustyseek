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
| First index of an SSD with 1.8 million files, as administrator | 15 to 19 s |
| Memory | 250 MB; 67 to 79 MB for 1 million files |

How this was measured, and what missed its target, is in [docs/RESULTS.md](docs/RESULTS.md).

**Status: early.** The indexer and the search engine work as a command-line tool, `rsk`. Live
updates, the background service, the Alt+Space window and the installer come next; see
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
.\target\release\rsk.exe clear                        # delete the saved index
```

Best run `rsk index` in an **administrator** terminal. There it reads the NTFS file table, which is
far quicker and also finds files in folders you cannot open. Without administrator rights it has to
list every folder, which takes many minutes on a hard disk and has a side effect described under
[Limits](#limits-of-this-stage).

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
cargo test --workspace                                # all tests
cargo clippy --workspace --all-targets --all-features # lints, including "every unsafe block is explained"
.\target\release\rsk.exe verify                       # compare the index with the actual folders
.\target\release\rsk.exe bench                        # every keystroke of 20 typical searches
.\target\release\rsk.exe bench --files 1000000        # the same with a million made-up files
.\target\release\rsk.exe bench mft --files 1000000    # read a made-up NTFS file table (writes 1 GB to TEMP, then deletes it)
powershell -ExecutionPolicy Bypass -File bench\compare-windows-search.ps1
```

## Safety

- Files and drives are opened for reading only. RustySeek writes its index and nothing else, apart
  from the temporary file of `rsk bench mft`.
- An index made as administrator names every file on the PC, so it goes to
  `C:\ProgramData\RustySeek`, which only administrators can open. An index made without
  administrator rights holds what you can see anyway and goes to `%LOCALAPPDATA%\RustySeek`.
- All `unsafe` code is in `crates/win`, one Windows call per block, each with the reason why it is
  sound. The other crates forbid it, including the parser that reads raw data from disks.

## Limits of this stage

- The index is a snapshot. Run `rsk index` again to pick up changes.
- Sizes and dates of files in use can lag a little behind, because Windows updates what a folder
  says about a file only when the last program closes it. `rsk verify` lists such files.
- An index made as administrator can only be searched as administrator until the service exists.
- Results are ranked by match and recency. Ranking by how often you open a file needs the window.
- Apps and Windows settings are not searched yet, only files and folders.
- If Windows is set to record when folders were last accessed, listing them makes it write that
  date for each one. On the test PC, where this is on, listing C: caused about 1 GB of writes, and
  afterwards other programs waited up to 10 seconds to create a file. Reading the NTFS file table,
  as administrator, does not have this effect. `fsutil behavior query disablelastaccess` shows the
  setting.
- Drives without a letter are skipped, because their files cannot be opened.
- Not tested yet: USB drives, FAT32, exFAT, ReFS, network drives, BitLocker and Windows 10.

## License

[MIT](LICENSE)
