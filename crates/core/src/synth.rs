//! Made-up volumes for tests and for benchmarks at sizes a PC may not have.

use crate::index::{Builder, Key, NewEntry, Skip, Source, VolumeIndex, VolumeMeta, flag};

/// SplitMix64: a small, fast generator whose output depends only on the seed.
pub struct Random(u64);

impl Random {
    pub fn new(seed: u64) -> Self {
        Self(seed)
    }

    pub fn number(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// A number from 0 to `limit - 1`.
    pub fn below(&mut self, limit: usize) -> usize {
        (self.number() % limit as u64) as usize
    }

    pub fn pick<'a, T: ?Sized>(&mut self, items: &[&'a T]) -> &'a T {
        items[self.below(items.len())]
    }
}

const WORDS: &[&str] = &[
    "report", "invoice", "budget", "project", "meeting", "notes", "photo", "summer", "backup", "system", "driver", "update", "config",
    "service", "client", "server", "module", "network", "display", "audio", "video", "texture", "shader", "engine", "player", "level",
    "sound", "music", "track", "album", "cover", "design", "sketch", "draft", "final", "copy", "archive", "data", "table", "index",
    "cache", "setting", "profile", "user", "account", "license", "manual", "guide", "readme", "install", "setup", "package", "library",
    "helper", "util", "common", "core", "test", "example", "sample", "template", "theme", "icon", "button", "window", "dialog", "menu",
    "panel", "editor", "viewer", "document", "letter", "contract", "receipt", "travel", "family", "birthday", "school", "homework",
    "lecture", "thesis", "chapter", "figure", "chart", "resource", "string", "locale", "language", "english", "russian", "font", "color",
    "image", "render", "export", "import", "filter", "search", "query", "result", "history", "session",
];
const CYRILLIC: &[&str] = &[
    "отчёт",
    "договор",
    "документы",
    "фото",
    "работа",
    "проект",
    "заявление",
    "счёт",
    "музыка",
    "видео",
    "учёба",
    "реферат",
    "смета",
    "план",
    "письмо",
    "архив",
    "загрузки",
    "справка",
    "паспорт",
    "резюме",
];
const COMMON_FILES: &[&str] = &[
    "index.js",
    "package.json",
    "README.md",
    "LICENSE",
    "__init__.py",
    "utils.py",
    "main.rs",
    "index.d.ts",
    "mod.rs",
    "desktop.ini",
    "Thumbs.db",
    "manifest.json",
    "styles.css",
    "config.xml",
    "strings.xml",
    "Makefile",
    "setup.py",
    "types.ts",
    "index.html",
    "test.js",
    "resources.resx",
    "AssemblyInfo.cs",
    "CMakeLists.txt",
    ".gitignore",
];
const EXTENSIONS: &[&str] = &[
    "txt", "pdf", "docx", "xlsx", "jpg", "png", "mp3", "mp4", "dll", "exe", "js", "ts", "py", "rs", "h", "cpp", "cs", "json", "xml",
    "html", "css", "log", "ini", "dat", "bin", "zip", "mui", "sys", "cat", "manifest", "uasset", "meta",
];

/// A file name with roughly the mix found on a developer's PC. Lengths average about 31 bytes, as
/// measured on a real system drive with 2.2 million entries.
pub fn file_name(random: &mut Random) -> String {
    let extension = random.pick(EXTENSIONS);
    let (a, b, c) = (random.pick(WORDS), random.pick(WORDS), random.pick(WORDS));
    match random.below(100) {
        0..14 => random.pick(COMMON_FILES).to_string(),
        14..26 => format!("{a}.{extension}"),
        26..41 => format!("{a}_{b}{}.{extension}", random.below(400)),
        41..51 => format!("{}{}{}{}.{extension}", a[..1].to_uppercase(), &a[1..], b[..1].to_uppercase(), &b[1..]),
        51..69 => format!("{:016x}{:016x}{:08x}.{extension}", random.number(), random.number(), random.number() as u32),
        69..73 => format!("IMG_2024{:02}{:02}_{:06}.jpg", 1 + random.below(12), 1 + random.below(28), random.below(240_000)),
        73..76 => format!("{} {} {}.docx", random.pick(CYRILLIC), random.pick(CYRILLIC), random.below(3000)),
        76..85 => format!("{a}-{b}-{c}.{}.{}.{:08x}.{extension}", random.below(30), random.below(30), random.number() as u32),
        _ => format!(
            "amd64_microsoft-windows-{a}-{b}_31bf3856ad364e35_10.0.22621.{}_none_{:016x}.{extension}",
            random.below(5000),
            random.number()
        ),
    }
}

pub fn folder_name(random: &mut Random) -> String {
    match random.below(10) {
        0..5 => random.pick(WORDS).to_string(),
        5..7 => format!("{}-{}", random.pick(WORDS), random.below(200)),
        7 => random.pick(CYRILLIC).to_string(),
        8 => format!("{}.{}.{}", random.below(20), random.below(20), random.below(200)),
        _ => format!("{:032x}", random.number() as u128 * 0x1_0000_0001),
    }
}

/// A volume with exactly `entries` files and folders besides the root; one in eight is a folder.
pub fn volume(entries: usize, seed: u64) -> VolumeIndex {
    const NOW: u32 = 1_798_000_000;
    let mut random = Random::new(seed);
    let root = Key { number: 5, sequence: 5 };
    let mut builder = Builder::new(root);
    builder.reserve(entries);
    let mut folders = vec![root];
    for i in 0..entries {
        // Prefer recent folders, which gives a realistic mix of depths.
        let recent = folders.len().min(400);
        let parent =
            if random.below(4) == 0 { folders[random.below(folders.len())] } else { folders[folders.len() - 1 - random.below(recent)] };
        let key = Key { number: 100 + i as u32, sequence: 1 };
        let is_folder = i % 8 == 0;
        let name = if is_folder { folder_name(&mut random) } else { file_name(&mut random) };
        let mut flags = if is_folder { flag::DIR } else { 0 };
        if random.below(40) == 0 {
            flags |= flag::HIDDEN;
        }
        let size = if is_folder { 0 } else { random.number() >> (30 + random.below(34)) };
        let modified = NOW - (random.number() >> (36 + random.below(20))) as u32;
        // On a real drive too, many folders share a few permissions.
        let security = 256 + i as u32 / 8 % 500;
        builder
            .push(NewEntry { name: name.as_bytes(), parent, key, size, modified, flags, security })
            .expect("synthetic volumes stay far below the limits");
        if is_folder {
            folders.push(key);
        }
    }
    let meta = VolumeMeta {
        label: "Synthetic".into(),
        ..VolumeMeta::new(format!("synthetic {entries}/{seed}"), "S:\\", "none", Source::Mft, NOW as i64)
    };
    builder.finish(meta, Skip::default()).0
}

#[cfg(test)]
mod tests {
    #[test]
    fn names_are_as_long_as_real_ones() {
        let volume = super::volume(50_000, 1);
        let average = volume.name_bytes() as f64 / volume.len() as f64 - 1.0;
        assert!((29.0..33.0).contains(&average), "{average}");
        assert_eq!(volume.len() - 1, 50_000);
    }
}
