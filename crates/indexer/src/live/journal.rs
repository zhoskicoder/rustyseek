//! Follows an NTFS drive through its change journal. Needs administrator rights.

use std::fs::File;
use std::io;
use std::path::Path;
use std::time::{Duration, Instant};

use rustyseek_core::{Journal as Position, Track, VolumeIndex};
use rustyseek_ntfs::Error;
use rustyseek_ntfs::boot::Boot;
use rustyseek_ntfs::journal::{PAGE, parse, reason};
use rustyseek_ntfs::mft::Mft;
use rustyseek_ntfs::record::Reference;
use rustyseek_ntfs::runs::Run;
use rustyseek_win::{FolderWatch, Journal, JournalInfo, Links, explain, wait};

use super::records::{Changes, Updater};
use super::{Context, End, Pace, Shared};
use crate::Progress;
use crate::buffer::Unbuffered;
use crate::mft::Records;

/// What is on the disk can be older than what NTFS has in memory, but not by more than this. The
/// dates of folders take the longest, about an hour.
const MOST_DELAY: Duration = Duration::from_secs(4_000);
/// How much of the journal to look through for the beginning of that time. It is also limited to a
/// quarter of the journal, or else the position could be overwritten before the scan is done.
const MOST_REPLAY: i64 = 8 << 20;
/// Bytes per read of the journal.
const BUFFER: usize = 1 << 20;
/// What Windows says if the next entry is not there any more, or if it is from an earlier journal.
const OVERWRITTEN: i32 = 1181;
const REPLACED: i32 = 87;
/// Files per update, which limits the memory needed to catch up.
const MOST_FILES: usize = 50_000;

/// How long to wait before looking again without being told to. The last entry about a change can
/// come a little after Windows reports the change, and files that were just changing have to be
/// read again. The pause doubles each time.
const FIRST_PAUSE: Duration = Duration::from_millis(20);
const LONGEST_PAUSE: Duration = Duration::from_secs(1);

/// The dates of folders are checked in steps, so that changes do not have to wait for that.
const STEP: Duration = Duration::from_millis(1);
const STEP_PAUSE: Duration = Duration::from_millis(10);
/// When the program ends, this is how long it takes for the rest of them. What is left then comes
/// up again after the next start.
const LAST_STEP: Duration = Duration::from_secs(1);

/// Where to continue after a scan of the file table that begins now: a little before the present,
/// so that nothing is missed that has not reached the disk yet.
pub(crate) fn position_for_scan(volume: &str) -> io::Result<Position> {
    let journal = Journal::open(volume, reason::RELEVANT)?;
    let info = journal.info()?;
    let since = crate::file_time_now().saturating_sub(MOST_DELAY.as_nanos() as u64 / 100);
    let most = MOST_REPLAY.min(info.max_size as i64 / 4);
    let mut position = info.first_usn.max((info.next_usn - most) / PAGE * PAGE);
    let mut buffer = vec![0; BUFFER / 8];
    while position < info.next_usn {
        let (next, changes) = read(&journal, info.id, position, &mut buffer)?;
        if let Some(change) = changes.iter().find(|change| change.time >= since) {
            return Ok(Position { id: info.id, next_usn: change.usn });
        }
        if next <= position {
            break;
        }
        position = next;
    }
    Ok(Position { id: info.id, next_usn: info.next_usn.min(position) })
}

type Changed = Vec<rustyseek_ntfs::journal::Change>;

fn read(journal: &Journal, id: u64, position: i64, buffer: &mut [u64]) -> io::Result<(i64, Changed)> {
    let (next, length) = journal.read(id, position, buffer)?;
    let lines = &bytemuck::cast_slice::<u64, u8>(buffer)[8..length.max(8)];
    Ok((next, parse(lines).map_err(io::Error::other)?))
}

/// The files of a volume as NTFS sees them now.
struct Volume {
    file: File,
    raw: Unbuffered,
    boot: Boot,
    buffer: Vec<u8>,
}

impl Volume {
    fn open(id: &str) -> Result<Self, Error> {
        let raw = Unbuffered(rustyseek_win::open_volume(id)?);
        let boot = Mft::locate(&raw)?.boot;
        Ok(Self { file: rustyseek_win::open_volume(id)?, raw, boot, buffer: vec![0; boot.record_size + 64] })
    }
}

impl Records for Volume {
    fn record(&mut self, number: u32) -> Result<Option<Vec<u8>>, Error> {
        match rustyseek_win::read_file_record(&self.file, number, &mut self.buffer) {
            Ok(place) => Ok(place.map(|place| self.buffer[place].to_vec())),
            // The table has never been that long.
            Err(error) if error.raw_os_error() == Some(87) => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    fn clusters(&mut self, run: Run, most: usize) -> Result<Vec<u8>, Error> {
        self.boot.read(&self.raw, run, most)
    }

    fn folder_date(&mut self, folder: Reference) -> Result<Option<u64>, Error> {
        match rustyseek_win::folder_date(&self.file, folder.to_raw()) {
            // Not even an administrator may open some folders. Then the date in the record must do.
            Err(error) if error.kind() == io::ErrorKind::PermissionDenied => Ok(None),
            result => Ok(result?),
        }
    }

    fn links(&mut self, file: Reference) -> Option<Links> {
        rustyseek_win::links(&self.file, file.to_raw()).ok().flatten()
    }
}

/// Whether the journal still has everything that happened after `position`.
fn continues(info: &JournalInfo, position: &Position) -> bool {
    info.id == position.id && (info.first_usn..=info.next_usn).contains(&position.next_usn)
}

/// Reads on in a journal from where an index left off.
struct Reader {
    journal: Journal,
    /// What the journal was like when this began.
    info: JournalInfo,
    position: i64,
    buffer: Vec<u64>,
}

impl Reader {
    /// `None` if the journal no longer has everything that happened after `start`.
    fn open(volume: &str, start: &Position) -> io::Result<Option<Self>> {
        let journal = Journal::open(volume, reason::RELEVANT)?;
        let info = journal.info()?;
        Ok(continues(&info, start).then(|| Self { journal, info, position: start.next_usn, buffer: vec![0; BUFFER / 8] }))
    }

    /// What has happened since the last time, or a part of it, and whether there is more. Whatever
    /// is added meanwhile is left for the next time, so that this comes to an end.
    fn next(&mut self) -> io::Result<(Changes, bool)> {
        let info = self.journal.info()?;
        if info.id != self.info.id {
            return Err(io::Error::from_raw_os_error(REPLACED));
        }
        let mut changes = Changes::default();
        let mut has_more = self.position != info.next_usn;
        while has_more && changes.len() < MOST_FILES {
            let (next, lines) = read(&self.journal, info.id, self.position, &mut self.buffer)?;
            lines.iter().for_each(|change| changes.add(change));
            // An answer without entries still moves on, past those that do not matter.
            has_more = next > self.position && next < info.next_usn;
            self.position = next;
        }
        Ok((changes, has_more))
    }
}

/// Completes a scan of the file table with what has happened since it began. Until then the index
/// is a mixture of different moments: files can be missing, or be there without their folder. That
/// also applies to files that NTFS had not written to the disk yet.
pub(crate) fn complete(volume: &str, index: VolumeIndex, progress: &Progress) -> VolumeIndex {
    /// Enough for tens of thousands of files, even on a hard disk.
    const LIMIT: Duration = Duration::from_secs(20);
    let Ok(records) = Volume::open(volume) else { return index };
    let mut reader = index.meta.journal.and_then(|start| Reader::open(volume, &start).ok().flatten());
    let index = Shared::new(index);
    index.write(|index| index.track(Track::Records));
    let next = || {
        let reader = reader.as_mut().ok_or(io::ErrorKind::Unsupported)?;
        let (changes, has_more) = reader.next()?;
        Ok((changes, reader.position, has_more))
    };
    if let Some(time) = Updater::new(records).catch_up(&index, next, LIMIT, || progress.is_stopped()) {
        index.has_all_until(time);
    }
    index.into_inner()
}

/// Keeps an index up to date until something ends it. The index must have been read from the file
/// table and know its position in the journal.
pub(super) fn follow(volume: &str, index: &Shared, context: &Context) -> End {
    match run(volume, index, context) {
        Ok(end) => end,
        // The journal has moved on faster than it was read, or has been replaced by another one.
        // If it is gone altogether, that counts as a failure, and other ways are tried.
        Err(error) if matches!(error.raw_os_error(), Some(OVERWRITTEN | REPLACED)) => {
            End::Behind(format!("its change journal has a gap ({})", explain(&error)))
        }
        Err(error) => End::Failed(explain(&error)),
    }
}

fn run(volume: &str, index: &Shared, context: &Context) -> io::Result<End> {
    // Rings when something on the drive changes. What it was is for the journal to say, so it does
    // not matter how much fits.
    let mut bell = FolderWatch::new(Path::new(volume), 4096)?;
    bell.ask()?;
    let Some(start) = index.read(|index| index.meta.journal) else {
        return Ok(End::Behind("its change journal has not been used so far".into()));
    };
    let Some(mut reader) = Reader::open(volume, &start)? else {
        return Ok(End::Behind("too much has changed since it was last followed".into()));
    };
    let records = Volume::open(volume).map_err(|error| match error {
        Error::Io(error) => error,
        other => io::Error::other(other.to_string()),
    })?;
    let mut updater = Updater::new(records);
    updater.check_unreadable(index);
    let check_dates = |updater: &mut Updater<Volume>, now, limit| {
        let (started, mut log) = (Instant::now(), context.log());
        let has_more = updater.check_dates(index, now, limit, &mut log);
        context.report(log, started.elapsed());
        has_more
    };

    let mut saved = start.next_usn;
    let mut pause = FIRST_PAUSE;
    let mut is_current = false;
    let mut pace = Pace::new();
    let end = loop {
        let (looked_at, began) = (crate::unix_now(), Instant::now());
        // While there is much to be read, new changes can wait.
        let (changes, has_more) = if updater.has_unread() { (Changes::default(), true) } else { reader.next()? };
        if !changes.is_empty() {
            pause = FIRST_PAUSE;
        }
        let (started, mut log) = (Instant::now(), context.log());
        if (!changes.is_empty() || updater.is_due()) && updater.update(index, changes, reader.position, &mut log).is_err() {
            return Ok(End::Behind("the index was full".into()));
        }
        context.report(log, started.elapsed());
        if has_more || updater.has_unread() {
            if let Some(end) = context.interruption(Duration::ZERO) {
                break end;
            }
            continue;
        }
        if !updater.is_unsettled() {
            index.has_all_until(looked_at);
        }
        // Only steady work is paced: neither catching up nor what follows.
        if is_current {
            pace.updated(began.elapsed());
        } else {
            is_current = true;
            context.is_current(index);
        }
        let has_dates = check_dates(&mut updater, Some(Instant::now()), STEP);
        index.tidy();
        // A saved index is only of use while the journal goes back that far.
        if reader.position - saved > reader.info.max_size as i64 / 2 && !updater.is_unsettled() {
            saved = reader.position;
            context.save(index);
        }

        let has_rung = {
            let mut events = context.interruptions();
            events.push(bell.event());
            let limit = if has_dates { STEP_PAUSE } else { pause };
            wait(&events, Some(limit.max(pace.rest())))?.map(|first| first + 1 == events.len())
        };
        let rest = match has_rung {
            Some(true) => {
                bell.news()?;
                bell.ask()?;
                pause = FIRST_PAUSE;
                pace.rest()
            }
            Some(false) => Duration::ZERO,
            None => {
                pause = (pause * 2).min(LONGEST_PAUSE);
                continue;
            }
        };
        if let Some(end) = context.interruption(rest) {
            break end;
        }
    };
    if matches!(end, End::Stopped) {
        check_dates(&mut updater, None, LAST_STEP);
    }
    Ok(end)
}

#[cfg(test)]
mod tests {
    use std::fs::{self, File};
    use std::io::Write;
    use std::os::windows::fs::MetadataExt;
    use std::path::PathBuf;
    use std::process::Command;
    use std::time::SystemTime;

    use super::*;

    /// A file on the system drive, whose journal can be read without administrator rights.
    struct Subject {
        path: PathBuf,
        /// The number of its record.
        number: u32,
    }

    impl Subject {
        fn new(name: &str) -> Self {
            let path = std::env::temp_dir().join(format!("rustyseek-subject-{}-{name}", std::process::id()));
            fs::write(&path, b"1").unwrap();
            let output = Command::new("fsutil").args(["file", "queryfileid"]).arg(&path).output().unwrap();
            let text = String::from_utf8_lossy(&output.stdout).into_owned();
            let digits = text.split("0x").nth(1).unwrap_or_else(|| panic!("no number in {text}")).trim();
            Self { path, number: u128::from_str_radix(digits, 16).unwrap() as u32 }
        }

        fn open(&self) -> File {
            File::options().write(true).open(&self.path).unwrap()
        }

        fn stream(&self) -> PathBuf {
            format!("{}:stream", self.path.display()).into()
        }

        /// What the index stores about it.
        fn facts(&self) -> (u64, u64, u32) {
            let data = fs::metadata(&self.path).unwrap();
            (data.file_size(), data.last_write_time(), data.file_attributes() & 0x406)
        }
    }

    impl Drop for Subject {
        fn drop(&mut self) {
            let _ = fs::remove_file(&self.path);
        }
    }

    fn present() -> Position {
        let info = Journal::open(r"C:\", reason::RELEVANT).unwrap().info().unwrap();
        Position { id: info.id, next_usn: info.next_usn }
    }

    #[test]
    fn whatever_changes_the_facts_about_a_file_is_noticed() {
        let subject = Subject::new("facts");
        let attrib = |change: &str| assert!(Command::new("attrib").arg(change).arg(&subject.path).status().unwrap().success());
        type Step<'a> = (&'a str, &'a dyn Fn());
        let steps: [Step; 9] = [
            ("overwritten", &|| subject.open().write_all(b"2").unwrap()),
            ("made longer", &|| subject.open().write_all(b"longer").unwrap()),
            ("made shorter", &|| subject.open().set_len(2).unwrap()),
            ("hidden", &|| attrib("+h")),
            ("shown", &|| attrib("-h")),
            ("dated", &|| subject.open().set_modified(SystemTime::now() - Duration::from_secs(1_000)).unwrap()),
            // Browsers do that to downloads.
            ("given another stream", &|| fs::write(subject.stream(), b"1").unwrap()),
            ("overwritten in that", &|| File::options().write(true).open(subject.stream()).unwrap().write_all(b"2").unwrap()),
            ("made longer in that", &|| File::options().append(true).open(subject.stream()).unwrap().write_all(b"3").unwrap()),
        ];
        for (what, step) in steps {
            subject.open().set_modified(SystemTime::now() - Duration::from_secs(100_000)).unwrap();
            let (before, start) = (subject.facts(), present());
            step();
            assert_ne!(subject.facts(), before, "{what}");
            let mut reader = Reader::open(r"C:\", &start).unwrap().unwrap();
            let mut is_noticed = false;
            while {
                let (changes, has_more) = reader.next().unwrap();
                is_noticed |= changes.mentions(subject.number);
                has_more
            } {}
            assert!(is_noticed, "the journal is not asked for what happens when a file is {what}");
        }
    }

    #[test]
    fn a_position_that_does_not_fit_the_journal_is_recognised() {
        let Position { id, next_usn } = present();
        let open = |id, next_usn| Reader::open(r"C:\", &Position { id, next_usn }).unwrap();
        assert!(open(id, 0).is_none() && open(id + 1, next_usn).is_none() && open(id, i64::MAX).is_none());
        // Another journal takes the place of this one.
        let mut reader = open(id, next_usn).unwrap();
        reader.next().unwrap();
        reader.info.id += 1;
        assert_eq!(reader.next().err().unwrap().raw_os_error(), Some(REPLACED));
    }
}
