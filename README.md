# RustySeek

Press Alt+Space, type, and find any file on any drive of your Windows PC. No web results, ads, account
or telemetry. Written in Rust.

<p align="center">
  <img src="media/window.webp" width="840" alt="The RustySeek window: 'report' is typed letter by letter, and with each letter the list of files gets shorter. Then 'ext:pdf' leaves only PDF files, and a table shows all results."><br>
  <sub>There is also <a href="media/rustyseek.mp4">a short film</a> about it, from the time before it had a window.</sub>
</p>

Measured on one PC while little else was going on. How, what happens on a busy one, and what
the rare exceptions were, is in [docs/RESULTS.md](docs/RESULTS.md):

| | |
|---|---|
| From a keystroke to the finished picture of the results, 1 million files | 5.5 ms (median), at most 14 ms in 29 of 30 runs |
| The same while other programs keep all processors busy | 6.6 ms (median), 22 ms at worst |
| From Alt+Space to the window on the screen | 16 ms (median), at most 31 ms in 29 of 30 runs |
| Against Windows Search, 14 words | 28x faster for the closest word, 67x in the median (search engines only) |
| New, changed and deleted files are found | after 0.3 to 1.5 ms (median) |
| First index of an SSD with 1.8 million files | 14 to 19 s |
| Memory with 1 million files | 77 MB for the service and 27 MB for the window |

**Status: an early version.** It has been tested thoroughly, but only on one PC with Windows 11. It is installed and
running there. Updating and removing it have not been tried for real yet, only step by step in a test folder.

## Install

Download `rustyseek-setup.exe` from the [releases](https://github.com/zhoskicoder/rustyseek/releases) and start it.
It needs a 64-bit PC with Windows 10 version 1809 or later, and nothing else. It is not signed, so Windows
warns that it does not know who made it.

Or build it yourself. That needs Windows 10 or 11, Rust 1.91 or later, and the Visual Studio Build Tools with the Windows
SDK.

```powershell
git clone https://github.com/zhoskicoder/rustyseek
cd rustyseek
powershell -ExecutionPolicy Bypass -File package.ps1
.\dist\rustyseek-setup.exe
```

This is what the setup program does:

- It puts the programs into `C:\Program Files\RustySeek`, with an entry in the start menu.
- It installs a service. Only that has the rights to read the file tables of your drives. It keeps its
  index in `C:\ProgramData\RustySeek`, which only administrators can open.
- It lets the window start with Windows, so that Alt+Space works. You can turn that off in the options.

To remove RustySeek, use the list of installed apps in the Windows settings. That takes away all of this,
and what RustySeek has remembered for you. The program that does it cannot delete itself while it is
running, so it moves itself to `C:\Windows\Temp` and is deleted there when Windows starts the next time.
From there nobody gets into the folders of other people. So for everybody else who has used RustySeek on
this PC, two small text files stay in `AppData\Local\RustySeek`. That includes you, if somebody else has
to type their administrator password.

`rustyseek-setup.exe --quiet` installs without questions, and with `--uninstall --quiet` it removes
everything. The exit code is 0 if all went well.

## Use

| Key | |
|---|---|
| Alt+Space | shows and hides the window |
| Enter | opens |
| Ctrl+Enter | shows in the folder |
| Ctrl+Shift+Enter | runs as administrator |
| Ctrl+C, Ctrl+Shift+C | copies the path, or the file itself |
| Alt+Enter | shows the properties |
| Tab | shows all results in a table, sorted by name, size, date or drive |
| Ctrl+F, Ctrl+S, Ctrl+1 to 7 | filter, sort, kinds of files |
| Ctrl+H | shows or leaves out hidden and system files |
| Ctrl+D | drives, how far each of them is, and what could not be read |
| F1 | help |

Everything can also be done with the mouse. If another program has taken Alt+Space, RustySeek says so and
uses another combination, which you can change in the options. While a game fills the screen, the shortcut
does nothing, because there Alt and Space are often pressed together by accident. If something cannot be
opened, the window comes back and tells you why.

Apps and Windows settings are found too, the settings by their English and Russian names. What you open
comes first the next time; you can turn that off, and let RustySeek forget everything. Colors follow
Windows, including high contrast. If you forget to switch the keyboard layout, RustySeek understands you
anyway: `кузщке` finds `report`, if both layouts are set up in Windows.

### What you can type

| Type | To find |
|---|---|
| `annual report` | names containing both words, in any order |
| `"annual report"` | names containing exactly this text |
| `*.pdf`, `img_????.jpg` | names that look exactly like this: `*` is any text, `?` is one character |
| `documents\rep` | names starting with `rep` in a folder whose name ends with `documents` |
| `C:\Program Files\Common` | the same from the drive on; a whole path can be pasted, with or without quotation marks |
| `!draft`, `!ext:tmp` | names without this |
| `ext:pdf,docx` | files of these types |
| `kind:picture` | folders, files, pictures, videos, music, documents, archives or programs |
| `size:>100mb`, `size:1mb..5mb` | files by size (1 MB = 1024 KB) |
| `modified:today`, `modified:2024-06`, `modified:7d` | files by date |
| `disk:D`, `D:`, `disk:Backup` | files on a drive, by letter or label |

Accents need not be typed: `resume` finds `Résumé.pdf` and `отчет` finds `Отчёт.docx`, even if the
file comes from a Mac, which stores accents differently. If you do type them, names that have them
come first. Small typing mistakes are forgiven when there are few exact matches.

## Safety and privacy

- **Nothing leaves your PC.** There is no code for the internet in RustySeek. The button "Website" in the
  options opens your browser.
- **Your files are never changed.** Files and drives are opened for reading only. RustySeek writes its
  index, your options and what you have opened, and nothing else.
- **You see only what you may see.** The service knows the names of all files, but it shows a file only
  to those who may list every folder on the way to it. Even the number of results counts only those. Each
  user talks to the service through a pipe of their own, which nobody else can open.
- **Crashes are not reported to anybody.** RustySeek starts again by itself, and what went wrong is written
  to `crash.txt` in `%LOCALAPPDATA%\RustySeek`. It can contain part of a file name or of what you typed, so
  look through it before you show it to somebody.
- **Little that is unsafe.** The parsers that read raw data from drives, the index, the service and the
  setup program are written in safe Rust, which the compiler enforces. `unsafe` is only allowed in the two
  crates that call Windows, `win` and `gui`, and each use says why it is sound.

## Command line

`cargo build --release` also makes `target\release\rsk.exe`, which needs neither the service nor the
window. It builds an index of its own.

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

Best run `rsk index` and `rsk watch` in an **administrator** terminal. There they read the NTFS file
table, as the service does, which is far quicker and also finds files in folders you cannot open. Without
administrator rights they have to list every folder, which takes many minutes on a hard disk and has a
side effect described under [Limits](#limits). An index made without administrator rights goes to
`%LOCALAPPDATA%\RustySeek`. Put filters containing `<` or `>` in quotes, or PowerShell will take them for
redirection.

## How it keeps up to date

- **NTFS drives:** Windows keeps a change journal. RustySeek reads on from where it stopped, so a start
  takes moments, and nothing that happened in between is missed. If a drive has no journal, RustySeek
  does not create one.
- **All other drives:** RustySeek asks Windows to report changes in all folders. What happened before the
  start is unknown, so the drive is listed again each time. Until that is done, searches use the index
  from last time.
- When Windows wants to eject, lock or format a drive, RustySeek closes everything on it at once. If
  the drive is still there 10 seconds later, following it goes on.

More about how it works is in [docs/PLAN.md](docs/PLAN.md).

## Test and measure

```powershell
cargo test --workspace                                # all tests but the long ones
cargo test --workspace -- --ignored                   # those, up to five minutes
cargo clippy --workspace --all-targets --all-features # lints, including "every unsafe block is explained"
.\target\release\rsk.exe verify                       # compare the index with the actual folders
.\target\release\rsk.exe bench                        # every keystroke of 20 typical searches
.\target\release\rsk.exe bench --files 1000000        # the same with a million made-up files
.\target\release\rsk.exe bench mft --files 1000000    # read a made-up NTFS file table (writes 1 GB to TEMP, then deletes it)
.\target\release\rsk.exe bench live                   # how soon changes are found (makes 10,000 files in TEMP, then deletes them)
powershell -ExecutionPolicy Bypass -File bench\compare-windows-search.ps1
```

The window can be tried without installing anything, with files that do not exist:

```powershell
.\target\release\rustyseek-service.exe --console --made-up 1000000
```

and in another terminal `.\target\release\rustyseek.exe`. With `--measure result.txt` it measures itself.

## Limits

- Files are found by name, size and date, not by what is in them.
- Network drives are not in the window, only in `rsk index --network`. The service cannot sign in to them
  for you.
- Sizes and dates of files in use can lag behind, because Windows reports them, and updates what a
  folder says about them, only when the last program closes the file. `rsk verify` lists such files.
- Changes made by another operating system, such as Linux on the same PC, are not in the journal of
  Windows. They are only found when the drive is read again.
- On drives that are not NTFS, what is in a new folder is found once nothing has happened in there for a
  second, or after 10 seconds. If RustySeek looked into it earlier, Windows would keep other programs from
  renaming it. In a folder with case-sensitive names, two names that differ only in capitals can be mixed
  up. If somebody changes who may open a folder, that is noticed within 10 minutes; on NTFS at once.
- If Windows is set to record when folders were last accessed, listing them makes it write that
  date for each one. On the test PC, where this is on, listing C: without administrator rights caused
  about 1 GB of writes, and afterwards other programs waited up to 10 seconds to create a file. Reading the
  NTFS file table, as the service does, does not have this effect.
- ReFS does not report everything that is deleted. A file that is deleted while another program has it
  open, in a folder where nothing else happens, can stay in the list until the drive is read again.
- Windows can refuse to eject a drive right after many changes, with or without RustySeek. Trying again
  after a few seconds helps.
- Drives without a letter are skipped, because their files cannot be opened.
- Windows does not start programs whose path is longer than 259 characters. Documents can be opened, if
  their program can do that.
- Only the first 32 words of a search count, and a search ends after 2 seconds with what it has found by
  then. That takes many millions of files or a very slow PC, and RustySeek says so.
- FAT32, exFAT and ReFS have been tested on virtual disks only. Not tested yet: real USB drives,
  network drives, BitLocker, disks with 4 KB sectors and Windows 10.

## License

[MIT](LICENSE). The libraries in RustySeek and their licenses are in [assets/LICENSES.txt](assets/LICENSES.txt).
