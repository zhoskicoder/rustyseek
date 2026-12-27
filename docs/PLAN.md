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
| `ntfs` | boot sector and MFT parsing | forbidden |
| `indexer` | parallel MFT pipeline, parallel folder scan, progress | forbidden |
| `win` | every Windows API call | allowed, each block documented |
| `cli` | the `rsk` command | forbidden |

The MFT parser runs with admin rights on data from any USB stick somebody plugs in, so it is
safe Rust only and is tested against deliberately corrupted images.

## Stages

1. **Indexer CLI** - drive detection, MFT reader, folder scan, index, search, benchmark.
2. **Live updates** - USN journal for NTFS, change watching elsewhere, drives plugged in later.
3. **Service** - background service, restricted pipe, per-user permission filtering.
4. **UI** - hotkey window, results, browse mode, themes, apps and Windows settings.
5. **Installer** - install, clean uninstall, final benchmark.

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
