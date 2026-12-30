//! Drives that do not exist, to try and to measure the window without anybody's files.

use std::collections::HashMap;

use rustyseek_core::{Catalog, DirId, VolumeIndex, synth};
use rustyseek_win::Token;
use rustyseek_wire::{Drive, State};

use crate::talk::Source;
use crate::viewer::{Files, Permits};

pub struct MadeUp(pub Vec<VolumeIndex>);

impl MadeUp {
    pub fn new(entries: usize) -> Self {
        Self(vec![synth::volume(entries, 1)])
    }
}

impl Files for MadeUp {
    fn with(&self, action: &mut dyn FnMut(&Catalog<&VolumeIndex>)) {
        action(&Catalog { volumes: self.0.iter().collect() });
    }
}

impl Source for MadeUp {
    fn drives(&self) -> Vec<Drive> {
        let drive = |index: &VolumeIndex| Drive {
            mount: index.meta.mount.clone(),
            label: index.meta.label.clone(),
            file_system: index.meta.file_system.clone(),
            state: State::Current,
            entries: 0,
            unreadable: index.meta.unreadable.len() as u32,
        };
        self.0.iter().map(drive).collect()
    }

    fn changes(&self) -> u64 {
        0
    }

    fn permits(&self, _: Token) -> Box<dyn Permits> {
        Box::new(MostlyOpen)
    }
}

/// One of 500 folders is closed, with everything below it, so that it takes as long as on a real PC to
/// leave out what is not to be seen.
struct MostlyOpen;

impl Permits for MostlyOpen {
    fn by_id(&self, _: &str, ids: &HashMap<u32, Vec<u32>>) -> HashMap<u32, Option<bool>> {
        ids.keys().map(|id| (*id, Some(*id != 300))).collect()
    }

    fn by_record(&self, _: &str, folders: &[(DirId, u32)]) -> HashMap<DirId, Option<bool>> {
        folders.iter().map(|(dir, _)| (*dir, Some(true))).collect()
    }

    fn by_path(&self, folders: &[(DirId, Vec<u8>)]) -> HashMap<DirId, Option<bool>> {
        folders.iter().map(|(dir, _)| (*dir, Some(true))).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::talk::Talk;
    use rustyseek_wire::{Reply, Request, Search, VERSION};

    #[test]
    fn made_up_files_can_be_found() {
        let source = MadeUp::new(20_000);
        let mut talk = Talk::new(source.permits(Token::own().unwrap()));
        talk.answer(Request::Hello { version: VERSION }, &source);
        let Reply::Found(found) = talk.answer(Request::Search(Search { text: "report".into(), limit: 10, ..Search::default() }), &source)
        else {
            panic!()
        };
        let Reply::Status { drives, .. } = talk.answer(Request::Status, &source) else { panic!() };
        // Some are closed, and with them everything below.
        assert!(found.total > 100 && (15_000..20_000).contains(&drives[0].entries), "{} of {}", found.total, drives[0].entries);
    }
}
