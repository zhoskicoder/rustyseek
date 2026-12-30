//! Speed and memory measurements.

use std::fs::{File, OpenOptions};
use std::io::BufWriter;
use std::os::windows::fs::OpenOptionsExt;
use std::path::Path;
use std::time::{Duration, Instant};

use rustyseek_core::synth::{self, Random};
use rustyseek_core::{Catalog, Options, Query, Source, VolumeMeta};
use rustyseek_indexer::mft::{self, Settings};
use rustyseek_indexer::{Progress, Unbuffered, unix_now};
use rustyseek_ntfs::image::{self, ImageWriter, Layout, ROOT, RecordWriter};
use rustyseek_ntfs::record::{DATA, FILE_NAME, Reference, STANDARD_INFORMATION};
use rustyseek_ntfs::runs::Run;
use rustyseek_win::WindowsZone;

use crate::args::Args;
use crate::show::{Out, bytes, count, millis};
use crate::{data, live};

const HELP: &str = "\
rsk bench                       Time searches on your own index
  --files COUNT                   use COUNT made-up files instead
  --threads COUNT                 limit the number of threads, to imitate a smaller PC
  --words FILE                    time the lines of a text file; prints CSV: query,found,milliseconds
rsk bench mft --files COUNT     Write a made-up NTFS file table to a temporary file on the
                                system drive, then time reading and indexing it
rsk bench edits --files COUNT   Time changes to an index of COUNT made-up files, in memory only
rsk bench live                  Follow the drive with the temporary folder, create, rename and
                                delete files there, and time how long searches take to notice
  --folders                       watch folders instead of the change journal
  --rounds COUNT                  files to try one at a time (default 100)
  --burst COUNT                   files to create at once (default 10,000)
  --idle SECONDS                  how long to measure the processor time while doing nothing
";

/// Typical searches: common and rare words, two words, other scripts, filters, paths and typos.
const TYPED: &[&str] = &[
    "report",
    "invoice 2024",
    "readme.md",
    "photo",
    "setup.exe",
    "config.json",
    "screenshot",
    "notepad",
    "budget",
    "main.rs",
    "отчёт",
    "документы",
    "ext:pdf",
    "size:>100mb",
    "modified:today",
    "ext:jpg modified:2024",
    "users\\doc",
    "reprot",
    "documnet",
    "zzzzqqqq",
];

const RUNS: usize = 15;

pub fn run(mut args: Args, out: &mut Out) -> Result<(), String> {
    if args.flag("--help") {
        out.line(HELP);
        return Ok(());
    }
    if args.first_is("live") {
        return live::bench_live(args, out);
    }
    let files = args.number("--files")?;
    if files == Some(0) {
        return Err("--files needs a number of at least 1".into());
    }
    if let Some(threads) = args.number("--threads")? {
        rayon::ThreadPoolBuilder::new().num_threads(threads).build_global().map_err(|e| e.to_string())?;
    }
    let words = args.value("--words")?;
    match args.text()?.as_str() {
        "" => {}
        "mft" => return bench_mft(files.unwrap_or(1_000_000), out),
        "edits" => {
            live::bench_edits(files.unwrap_or(1_000_000), out);
            return Ok(());
        }
        other => return Err(format!("unknown benchmark '{other}'")),
    }
    let catalog = match files {
        Some(n) => Catalog { volumes: vec![synth::volume(n, 1)] },
        None => data::load()?,
    };
    match words {
        Some(file) => time_words(&catalog, Path::new(&file), out),
        None => {
            time_keystrokes(&catalog, out);
            Ok(())
        }
    }
}

/// What happens after each keystroke: read the query, search, and prepare the first 100 results.
fn keystroke(catalog: &Catalog, text: &str) -> (Duration, u64) {
    let started = Instant::now();
    let query = Query::parse(text, unix_now(), &WindowsZone);
    let results = catalog.search(&query, &Options { now: unix_now() as u32, ..Options::default() });
    for hit in &results.hits {
        std::hint::black_box(catalog.volume(hit).path(hit.entry));
    }
    (started.elapsed(), results.total + results.similar)
}

fn time_keystrokes(catalog: &Catalog, out: &mut Out) {
    out.line(&format!(
        "{} files and folders, {} threads, {RUNS} runs of every keystroke",
        count(catalog.len() as u64),
        rayon::current_num_threads()
    ));
    out.line(&format!("{:<26}{:>12}{:>12}{:>12}{:>16}", "typed one key at a time", "found", "median ms", "slowest ms", "slowest at"));
    let mut all = Vec::new();
    for typed in TYPED {
        let mut row = Vec::new();
        let mut slowest = (Duration::ZERO, "");
        let mut found = 0;
        for end in typed.char_indices().map(|(at, c)| at + c.len_utf8()) {
            let prefix = &typed[..end];
            keystroke(catalog, prefix); // not measured
            for _ in 0..RUNS {
                let (time, hits) = keystroke(catalog, prefix);
                found = hits;
                row.push(time);
                slowest = slowest.max((time, prefix));
            }
        }
        row.sort_unstable();
        out.line(&format!("{typed:<26}{:>12}{:>12}{:>12}{:>16}", count(found), millis(row[row.len() / 2]), millis(slowest.0), slowest.1));
        out.flush();
        all.extend(row);
    }
    all.sort_unstable();
    let at = |share: f64| millis(all[((all.len() - 1) as f64 * share) as usize]);
    out.line(&format!(
        "All {} searches: median {} ms, 95% within {} ms, 99% within {} ms, slowest {} ms",
        count(all.len() as u64),
        at(0.5),
        at(0.95),
        at(0.99),
        at(1.0)
    ));
    let memory = rustyseek_win::memory();
    let heap: usize = catalog.volumes.iter().map(|v| v.heap_bytes()).sum();
    out.line(&format!(
        "Memory: {} index, {} private, {} working set",
        bytes(heap as u64),
        bytes(memory.private as u64),
        bytes(memory.working_set as u64)
    ));
}

/// One line per query, for the comparison with Windows Search.
fn time_words(catalog: &Catalog, file: &Path, out: &mut Out) -> Result<(), String> {
    let text = std::fs::read_to_string(file).map_err(|e| format!("cannot read {}: {e}", file.display()))?;
    out.line("query,found,milliseconds");
    for word in text.trim_start_matches('\u{feff}').lines().map(str::trim).filter(|l| !l.is_empty()) {
        keystroke(catalog, word);
        let mut runs: Vec<_> = (0..RUNS).map(|_| keystroke(catalog, word)).collect();
        runs.sort_unstable();
        let (time, found) = runs[RUNS / 2];
        // As in every table of this kind, so that a comma or quotation mark in it does no harm.
        let word = if word.contains([',', '"']) { format!("\"{}\"", word.replace('"', "\"\"")) } else { word.into() };
        out.line(&format!("{word},{found},{:.3}", time.as_secs_f64() * 1000.0));
    }
    Ok(())
}

/// Writes a file table with `files` files and folders, reads it back without the file cache, and
/// checks that everything was found.
fn bench_mft(files: usize, out: &mut Out) -> Result<(), String> {
    struct Temporary(std::path::PathBuf);
    impl Drop for Temporary {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }
    let path = Temporary(std::env::temp_dir().join(format!("rustyseek-bench-{}.img", std::process::id())));
    let started = Instant::now();
    write_image(&path.0, files).map_err(|e| format!("cannot write {}: {e}", path.0.display()))?;
    let size = std::fs::metadata(&path.0).map_or(0, |m| m.len());
    out.line(&format!("Wrote a made-up file table of {} in {:.1} s", bytes(size), started.elapsed().as_secs_f64()));
    out.flush();

    const NO_BUFFERING: u32 = 0x2000_0000;
    let open = || OpenOptions::new().read(true).custom_flags(NO_BUFFERING).open(&path.0).map(Unbuffered);
    let meta = VolumeMeta::new("bench", "X:\\", "NTFS", Source::Mft, unix_now());
    let before = rustyseek_win::memory();
    let mut times = Vec::new();
    for _ in 0..5 {
        let started = Instant::now();
        let index = mft::scan(open, meta.clone(), Settings::for_drive(Some(false)), &Progress::default()).map_err(|e| e.to_string())?;
        times.push(started.elapsed());
        if index.len() - 1 != files || !index.meta.unreadable.is_empty() {
            return Err(format!("expected {files} files but found {}", index.len() - 1));
        }
    }
    let first = times[0];
    times.sort_unstable();
    let peak = rustyseek_win::memory().peak_working_set.saturating_sub(before.working_set);
    out.line(&format!(
        "Read and indexed {} files: first run {:.2} s, median of 5 {:.2} s ({}/s), {} extra memory at the peak",
        count(files as u64),
        first.as_secs_f64(),
        times[2].as_secs_f64(),
        bytes((size as f64 / times[2].as_secs_f64()) as u64),
        bytes(peak as u64)
    ));
    Ok(())
}

fn write_image(path: &Path, files: usize) -> std::io::Result<()> {
    const FIRST: u64 = 24;
    let mut random = Random::new(1);
    let out = BufWriter::with_capacity(1 << 20, File::create(path)?);
    let layout = Layout { pieces: 8, ..Layout::default() };
    let mut writer = ImageWriter::new(out, FIRST + files as u64, layout)?;
    let mut folders = vec![ROOT];
    for i in 0..files as u64 {
        let parent = folders[folders.len() - 1 - random.below(folders.len().min(400))];
        let is_folder = i % 8 == 0;
        let me = Reference { number: FIRST + i, sequence: 1 };
        let mut record = RecordWriter::new(layout.record_size, me.number as u32, 1, true, is_folder, None);
        record.resident(
            STANDARD_INFORMATION,
            None,
            &image::standard_information(133_500_000_000_000_000 + random.number() % 1_000_000_000_000_000, 0x20, 300),
        );
        let name = if is_folder { synth::folder_name(&mut random) } else { synth::file_name(&mut random) };
        record.resident(FILE_NAME, None, &image::file_name(parent, &name, 1));
        if is_folder {
            folders.push(me);
        } else {
            let size = random.number() >> (34 + random.below(30));
            record.non_resident(
                DATA,
                0,
                size,
                &[Run { start: Some(1 + random.number() % 1_000_000), clusters: size.div_ceil(4096).max(1) }],
            );
        }
        writer.put(me.number, &record.finish())?;
    }
    let out = writer.finish()?;
    out.into_inner().map_err(|e| e.into_error())?.sync_all()
}
