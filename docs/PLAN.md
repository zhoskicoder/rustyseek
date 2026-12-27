# RustySeek: plan

Press Alt+Space, type, find any file on any disk. No web results, ads, account or telemetry.

## Targets

| Target | How it is measured |
|---|---|
| 10x faster than Windows Search | same PC, same words, top 100 results, `bench/compare-windows-search.ps1` |
| Results within 20 ms of a keystroke, 1 million files | `rsk bench`, every prefix of every query, worst case reported |
| Window visible within 50 ms of the hotkey | stage 4, timed from hotkey message to first presented frame |
| First index of 1 million NTFS files under 10 s on an SSD | `rsk index C:` in an administrator terminal |
| Under 150 MB RAM with 1 million files | `rsk stats`, private bytes and working set |

## UI framework: Win32 + Direct2D/DirectWrite through the `windows` crate

- The window is created once at sign-in and hidden, so the hotkey only shows it.
- No browser engine or GPU toolkit in memory; the index needs most of the RAM budget.
- DirectWrite gives font fallback for every script, input methods and per-monitor DPI.
- Cost: list, theming and UI Automation (accessibility) are written by hand, and the
  Windows calls need `unsafe`. Those calls live in one crate behind safe functions.
- Runners-up: egui (safe API, quicker to write, heavier, needs bundled fonts for CJK) and
  `windows-reactor` (WinUI 3 from Microsoft, still a preview, needs the Windows App Runtime).

## Architecture

```
  rustyseek-service (LocalSystem)               rustyseek.exe (normal user)
  ------------------------------                --------------------------
  raw volume -> MFT parser  \                   hotkey, window, theme
  folder scan               -> in-memory index  query box, virtualized list
  USN journal / watchers    /   |               opens files as the user
                                |
                      named pipe, ACL = signed-in user only
                      results filtered by what that user may list
```

| Crate | Job | `unsafe` |
|---|---|---|
| `core` | index layout, query parser, search, ranking, save/load | forbidden |
| `ntfs` | boot sector, MFT and change journal parsing | forbidden |
| `indexer` | parallel MFT pipeline, parallel folder scan, live updates | forbidden |
| `win` | every Windows API call | allowed, each block documented |
| `cli` | the `rsk` command | forbidden |

The MFT parser runs with admin rights on data from any USB stick somebody plugs in, so it is
safe Rust only and is tested against deliberately corrupted images.

## Stages

1. **Indexer CLI** (done) - drive detection, MFT reader, folder scan, index, search, benchmark.
2. **Live updates** (done) - USN journal for NTFS, change watching elsewhere, drives plugged in later.
3. **Service** - background service, restricted pipe, per-user permission filtering.
4. **UI** - hotkey window, results, browse mode, themes, apps and Windows settings.
5. **Installer** - install, clean uninstall, final benchmark.

## How live updates work

News about a change only says where to look. What is there now is read from the drive and replaces
what the index knew. So it does no harm if changes are looked at late, together with others, or
twice, or if the drive has moved on in the meantime.

- **NTFS with a change journal:** the journal gives the numbers of the files that changed, and NTFS
  is asked for their records. The files are read at slightly different moments, so what they say may
  not fit together. Whatever does not is looked at again. The position in the journal is saved with
  the index, and only once everything before it is in the index. One thing needs a question of its
  own: the date of a folder changes with its contents, but NTFS can take an hour to write it into
  the folder's record, and the journal never mentions it.
- **All other drives:** Windows reports paths. What was removed or renamed is taken out of the index
  in that order, and the rest is looked up. If more happens than Windows can report, the drive is
  scanned again, but not over and over.
- **Memory:** new entries are added at the end, and the rows of deleted ones stay until there are
  many. They are then dropped in a copy, while searches go on.
- **Searches** wait for a change for a few milliseconds at most, because large updates are made in
  small steps.

## Permission rule (stage 3)

A result is shown only if the signed-in user may list every folder on its path. The index
stores each folder's NTFS security ID, so the service can work this out once per distinct
security descriptor instead of once per file. Totals are counted after filtering, so a count
never hints at hidden files. The saved index holds every file name on the PC, so it is
readable by SYSTEM and Administrators only.

## Limits worth knowing

- RustySeek finds files by name, size and date. It does not read file contents.
- It does not turn off the Windows Search service; Outlook and Explorer's own box use it.
- Alt+Space is also the classic window-menu shortcut and the default of some launchers.
  If another program has taken it, RustySeek will say so and let you choose another.
