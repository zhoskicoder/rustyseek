//! Follows an NTFS drive through its change journal. Needs administrator rights.

use std::fs::File;
use std::io;
use std::path::Path;
use std::time::{Duration, Instant};

use rustyseek_core::Journal as Position;
use rustyseek_ntfs::journal::{PAGE, parse, reason};
use rustyseek_ntfs::mft::Mft;
use rustyseek_ntfs::record::Reference;
use rustyseek_ntfs::{Error, ReadAt};
use rustyseek_win::{FolderWatch, Journal, JournalInfo, explain, wait};

use super::records::{Changes, Updater};
use super::{Context, End, Pace, Shared};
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
    cluster_size: u64,
    buffer: Vec<u8>,
}

impl Volume {
    fn open(id: &str) -> Result<Self, Error> {
        let raw = Unbuffered(rustyseek_win::open_volume(id)?);
        let boot = Mft::locate(&raw)?.boot;
        Ok(Self { file: rustyseek_win::open_volume(id)?, raw, cluster_size: boot.cluster_size, buffer: vec![0; boot.record_size + 64] })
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

    fn clusters(&mut self, start: u64, count: u64) -> Result<Vec<u8>, Error> {
        const IMPOSSIBLE: Error = Error::Damaged("impossible position on the disk");
        let mut bytes = vec![0; (count * self.cluster_size) as usize];
        self.raw.read_exact_at(start.checked_mul(self.cluster_size).ok_or(IMPOSSIBLE)?, &mut bytes)?;
        Ok(bytes)
    }

    fn folder_date(&mut self, folder: Reference) -> Result<Option<u64>, Error> {
        match rustyseek_win::folder_date(&self.file, folder.to_raw()) {
            // Not even an administrator may open some folders. Then the date in the record must do.
            Err(error) if error.kind() == io::ErrorKind::PermissionDenied => Ok(None),
            result => Ok(result?),
        }
    }
}

/// Whether the journal still has everything that happened after `position`.
fn continues(info: &JournalInfo, position: &Position) -> bool {
    info.id == position.id && (info.first_usn..=info.next_usn).contains(&position.next_usn)
}

/// Keeps an index up to date until something ends it. The index must have been read from the file
/// table and know its position in the journal.
pub(super) fn follow(volume: &str, index: &Shared, context: &Context) -> End {
    match run(volume, index, context) {
        Ok(end) => end,
        // The journal has moved on faster than it was read, or has been replaced by another one.
        // If it is gone altogether, that counts as a failure, and other ways are tried.
        Err(error) if matches!(error.raw_os_error(), Some(1181 | 87)) => {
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
    let journal = Journal::open(volume, reason::RELEVANT)?;
    let info = journal.info()?;
    let Some(start) = index.read(|index| index.meta.journal) else {
        return Ok(End::Behind("its change journal has not been used so far".into()));
    };
    if !continues(&info, &start) {
        return Ok(End::Behind("too much has changed since it was last followed".into()));
    }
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

    let mut buffer = vec![0; BUFFER / 8];
    let (mut position, mut saved) = (start.next_usn, start.next_usn);
    let mut pause = FIRST_PAUSE;
    let mut is_current = false;
    let mut pace = Pace::new();
    let end = loop {
        let (looked_at, began) = (crate::unix_now(), Instant::now());
        let mut changes = Changes::default();
        let mut has_more = true;
        while has_more && changes.len() < MOST_FILES {
            let (next, lines) = read(&journal, info.id, position, &mut buffer)?;
            lines.iter().for_each(|change| changes.add(change));
            // An empty answer can still move on, past entries that do not matter.
            has_more = next > position && !lines.is_empty();
            position = next;
        }
        if !changes.is_empty() {
            pause = FIRST_PAUSE;
        }
        let (started, mut log) = (Instant::now(), context.log());
        if (!changes.is_empty() || updater.is_unsettled()) && updater.update(index, changes, position, &mut log).is_err() {
            return Ok(End::Behind("the index was full".into()));
        }
        context.report(log, started.elapsed());
        if has_more {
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
        if position - saved > info.max_size as i64 / 2 && !updater.is_unsettled() {
            saved = position;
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
