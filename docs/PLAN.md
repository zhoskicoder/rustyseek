# RustySeek: plan

Press Alt+Space, type, find any file on any disk. No web results, ads, account or telemetry.

## Targets

| Target | How it is measured |
|---|---|
| 10x faster than Windows Search | same PC, same words, top 100 results, `bench/compare-windows-search.ps1` |
| Results within 20 ms of a keystroke, 1 million files | `rustyseek --measure`, from the letter in the text box until the results are drawn, worst case reported; `rsk bench` for the search alone |
| Window visible within 50 ms of the hotkey | `rustyseek --measure`, from the message that Windows sends for the hotkey until the window is on the screen |
| First index of 1 million NTFS files under 10 s on an SSD | `rsk index C:` in an administrator terminal |
| Under 150 MB RAM with 1 million files | private bytes and working set of the service and the window |

## UI framework: Win32 + Direct2D/DirectWrite through the `windows` crate

- The window is created once at sign-in and hidden, so the hotkey only shows it.
- No browser engine or GPU toolkit in memory; the index needs most of the RAM budget.
- DirectWrite gives font fallback for every script, input methods and per-monitor DPI.
- Cost: list, theming and what screen readers say are written by hand, and the Windows calls need
  `unsafe`. Those calls live in one crate, `gui`, behind safe functions.
- It draws with the processor instead of the graphics card. That takes 1 to 5 ms for the whole window, even
  on a 4K screen, and saves the memory and the start of a graphics driver.
- It draws into a picture of its own in memory, which is then copied into the window. Direct2D can also
  draw into the window itself, but then it first reads back what is there and waits for the graphics card:
  15 ms after each opening, and up to half a second when that is busy. While no monitor was on, it even drew
  nothing at all.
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
                      one named pipe for each user, which only they can open
                      results filtered by what that user may list
```

| Crate | Job | `unsafe` |
|---|---|---|
| `core` | index layout, query parser, search, ranking, save/load | forbidden |
| `ntfs` | boot sector, MFT and change journal parsing | forbidden |
| `indexer` | parallel MFT pipeline, parallel folder scan, live updates | forbidden |
| `win` | the Windows functions for drives, permissions, the service, the pipe and the setup | allowed, each block documented |
| `wire` | the messages between window and service | forbidden |
| `service` | the background service: drives, permissions, answers | forbidden |
| `gui` | one window with a text box, drawing, menus, icons, opening files | allowed, each block documented |
| `app` | the window program: what is shown, and what keys and clicks do | forbidden |
| `setup` | installs, updates and removes everything | forbidden |
| `resources` | icon, version and manifest of the programs, at build time | forbidden |
| `cli` | the `rsk` command | forbidden |

The MFT parser runs with admin rights on data from any USB stick somebody plugs in, so it is
safe Rust only and is tested against deliberately corrupted images.

## Stages

1. **Indexer CLI** (done) - drive detection, MFT reader, folder scan, index, search, benchmark.
2. **Live updates** (done) - USN journal for NTFS, change watching elsewhere, drives plugged in later.
3. **Service** (done) - background service, restricted pipe, per-user permission filtering.
4. **UI** (done) - hotkey window, results, browse mode, themes, apps and Windows settings.
5. **Installer** (done) - install, update, clean uninstall, final benchmark.

## How live updates work

News about a change only says where to look. What is there now is read from the drive and replaces
what the index knew. So it does no harm if changes are looked at late, together with others, or
twice, or if the drive has moved on in the meantime.

- **NTFS with a change journal:** the journal gives the numbers of the files that changed, and NTFS
  is asked for their records. The files are read at slightly different moments, so what they say may
  not fit together. Whatever does not is looked at again. The position in the journal is saved with
  the index, and only once everything before it is in the index. One thing needs a question of its
  own: the date of a folder changes with its contents, but NTFS can take an hour to write it into
  the folder's record, and the journal never mentions it. Files with very many names or pieces get a
  second look half a minute later, because NTFS keeps a list for them that can only be read from the
  disk, and is written there with a delay.
- **All other drives:** Windows reports paths. What was removed is taken out of the index and what
  was renamed or moved gets its new place, in the order of the news. The rest is looked up. A new
  folder is not looked into until nothing has happened in there for a second, because Windows refuses
  to rename a folder while somebody has anything in it open, and many programs make a folder, fill
  it and rename it at once. If more happens than Windows can report, the drive is scanned again, but
  not over and over. ReFS says nothing about files that are deleted while somebody has them open. So
  there, every folder in which something happens is compared with the index once things have calmed down.
  Its change journal would tell more, but Windows leaves it off on new drives.
- **A scan is not a snapshot.** Other programs go on while the file table is read, so what was read
  first may not fit what was read last. With a change journal, everything that has changed since the
  beginning of the scan is looked at again before the index counts as complete.
- **Memory:** new entries are added at the end, and the rows of deleted ones stay until there are
  many. They are then dropped in a copy, while searches go on.
- **Searches** wait for a change for a few milliseconds at most, because large updates are made in
  small steps.

## How the service works

- It runs as LocalSystem, because only that can read the file tables, but gives up all rights except four:
  to look at the permissions of folders that are closed to it, to pass through folders, to find out who is
  signed in, and to learn who is at the other end of a pipe.
- For everybody who is signed in there is a pipe with their number in its name. Only they can open it, not
  over the network, and not to pose as the service. Its name is one that only administrators can use, so
  no other program can take it before the service does. The window in turn checks that the pipe belongs to
  the system before it says anything.
- Neither side trusts the other: a message that is too long, damaged or out of turn ends the connection,
  and somebody who does not read the answers is disconnected. Only the first 32 words of a search count, and
  it ends after 2 seconds, because the index cannot change meanwhile. How long a search takes tells nothing
  about files that the user may not see, because those are left out before anything else is looked at.
- A search is split over all processors, and the part that is finished last decides how long it takes. If other
  programs keep them all busy, some part nearly always has to wait. So threads that answer somebody go before
  those of other programs, and so does whoever changes the index while searches wait for that. They need a few
  milliseconds each time. Reading the drives waits its turn like everything else.
- When the window opens after a pause, the service looks at all parts of the index that searches need. If Windows has
  moved them from memory to the disk, they are back sooner than the user has typed the first letter.
- A search never waits for a drive while the index is locked. Which folders the user may list is found out
  before, without the lock, and remembered.
- Only NTFS gives every set of permissions a number. On other drives the service has to ask for each folder
  by its path, and somebody could exchange folders between the question and the answer. So the answer counts
  only when everything that happened until then is in the index, and only if neither the folder nor one
  above it has moved since the question. Until then the folder stays hidden.
- If it ends by mistake, Windows starts it again. If Windows has given up, the window may start it, but
  nobody except administrators may stop or change it.

## How the window works

- It is made once and then only shown and hidden. Nothing in its thread waits for the service, a drive or
  the shell: questions, icons, saving and opening each have threads of their own.
- An answer counts only if it belongs to the last question. Enter pressed before the results are there waits
  for them, so it never opens a result for the letters before. A click means the line that is on the screen,
  and the second click of a double click never hits something that has only just appeared there.
- Lists of millions of files are kept in the service, and the window asks for the lines it shows. When files
  change, the selection stays with its file, also if the user goes on while the new list is on its way.
- Every key, button and menu entry is one command, so there is only one place where something happens.
- What has been opened before gets a bonus that grows with how often and how recently that was. Once is
  enough to come before apps and files that match equally well, but no number of times puts a match in the
  middle of a name before one at its beginning.
- While a game fills the screen, the shortcut does nothing. In many games Alt and Space are ordinary keys.
  Full-screen films, browsers and terminals do not count. To tell them apart, RustySeek asks Windows whether
  something has the screen for itself, and looks up the program in front in the list of games that Windows
  keeps for each user.
- The window hides as soon as something is opened. If that fails, it comes back and says why.
- The letters that fit are bold and have another color. Where they are joined with others, as in Arabic, or
  where a sign belongs to the letter before it, only the color changes. Windows puts each weight together for itself
  and would tear the word apart.
- Other programs are not always ready. So an icon that the shell does not have yet is asked for again, and
  the icon next to the clock is tried for three minutes, because the taskbar can be late when somebody
  signs in.
- Windows passes announcements on to screen readers only for objects that a program provides itself, and not
  for ordinary windows. So there is an object for nothing else.
- After a crash it writes down what went wrong, on this PC only, and starts again. That includes faults in
  the libraries that other programs add to the shell, which run inside this one when it opens a menu or
  asks for an icon. Then the note says which library it was. Only when Windows itself ends the program at
  once, as after damaged memory, nothing can be done.

## How the setup program works

- It contains the other programs. Every step can be repeated, so a second attempt repairs what an interrupted
  one has left.
- All new files are written next to the old ones before anything is stopped, because that is what fails most
  easily. Then they change places, all or none. If a later step of an update fails, they change back and the
  version from before goes on. If the first installation fails, everything is undone.
- A program that is running can be moved, but not deleted. That is true for the setup program itself when it
  removes everything. So it moves to a folder in `Windows\Temp` that only administrators can open, and
  Windows deletes it there at the next start.
- It removes only what it knows. A file that somebody has put into its folder stays, with its folder. The
  index is deleted only if nobody but administrators could have changed its folder.
- What a user has chosen and opened is removed by the window, with the rights of that user. A program with
  administrator rights should not delete anything in a place that others can redirect.
- It starts the window with the rights and the variables of whoever is signed in. The administrator who
  installs it can be somebody else, and everything opened from the window would inherit theirs. It also lets
  that window take the keyboard, which Windows allows only to a program that has just been clicked.

## Permission rule

A result is shown only if the signed-in user may list every folder on its path. The index
stores each folder's NTFS security ID, so the service can work this out once per distinct
security descriptor instead of once per file. Totals are counted after filtering, so a count
never hints at hidden files. The saved index holds every file name on the PC, so it is
readable by SYSTEM and Administrators only.

## Limits worth knowing

- RustySeek finds files by name, size and date. It does not read file contents.
- It does not turn off the Windows Search service; Outlook and Explorer's own box use it.
- Whoever tries out the service without installing it, in a normal terminal, has a pipe whose name any
  program could take. The installed service does not have this weakness.
- Alt+Space is also the classic window-menu shortcut and the default of some launchers.
  If another program has taken it, RustySeek says so, uses another one, and lets you choose. It does not take
  it back later by itself, because by then you are used to the other one.
- Files whose folder a user may not list are not shown, even if they could open them by their full path.

## Ideas

- **Reading less of the file table.** On the test PC, 14.5% of the file table of C: is unused in stretches of
  at least 1,024 records. Skipping them could save up to 4 of 18 s for the first index. It is only safe
  with a change journal, which tells what was put there meanwhile.
