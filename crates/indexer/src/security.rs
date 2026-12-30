//! The permissions behind the security IDs in the index.

use std::fs::File;

use rustyseek_ntfs::record::{Record, Reference, StandardInformation};
use rustyseek_win::Permissions;

/// The attribute that holds a file's dates and its security ID.
const STANDARD_INFORMATION: u32 = 0x10;

/// Finds out what permissions a security ID of an NTFS drive stands for. Needs administrator rights.
pub struct SecurityReader {
    volume: File,
    buffer: Vec<u8>,
}

impl SecurityReader {
    /// As long as this exists, Windows cannot eject the drive.
    pub fn open(volume_id: &str) -> std::io::Result<Self> {
        // The largest records there are have 4 KB.
        Ok(Self { volume: rustyseek_win::open_volume(volume_id)?, buffer: vec![0; 4096 + 64] })
    }

    /// The permissions of the folder with this record number, if they still are those with this
    /// security ID. An ID never gets another meaning.
    ///
    /// The folder is opened by its number and not by its path. Whoever may delete a folder could put
    /// another one in its place that everybody may list, and all others with the same ID would seem to be
    /// open too.
    pub fn read(&mut self, record: u32, security_id: u32) -> Option<Permissions> {
        let folder = self.folder(record, security_id)?;
        let permissions = rustyseek_win::folder_permissions(&self.volume, folder.to_raw()).ok()??;
        // They may have been changed in between.
        (self.folder(record, security_id)? == folder).then_some(permissions)
    }

    /// `None` if this is not a folder with that ID.
    fn folder(&mut self, number: u32, security_id: u32) -> Option<Reference> {
        let place = rustyseek_win::read_file_record(&self.volume, number, &mut self.buffer).ok()??;
        let record = Record::open_live(&mut self.buffer[place]).ok()??;
        let information = record.attributes().map_while(Result::ok).find(|attribute| attribute.kind == STANDARD_INFORMATION)?;
        let is_same = StandardInformation::parse(information.value()?).ok()?.security_id == security_id;
        (record.is_dir && is_same).then_some(Reference { number: number.into(), sequence: record.sequence })
    }
}
