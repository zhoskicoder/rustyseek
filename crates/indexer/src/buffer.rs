//! Memory for reads that bypass the file cache.

use std::fs::File;
use std::io;

use rustyseek_ntfs::ReadAt;

/// The strictest alignment any drive asks for.
const ALIGNMENT: usize = 4096;

/// A byte buffer that begins at a multiple of [`ALIGNMENT`].
pub struct AlignedBuffer {
    storage: Vec<u8>,
    start: usize,
}

impl AlignedBuffer {
    pub fn new(length: usize) -> Self {
        let storage = vec![0; length + ALIGNMENT];
        // The vector is never resized, so its address stays the same.
        let start = storage.as_ptr().align_offset(ALIGNMENT);
        Self { storage, start }
    }

    /// The first `length` bytes.
    pub fn bytes(&mut self, length: usize) -> &mut [u8] {
        &mut self.storage[self.start..self.start + length]
    }
}

/// A file or volume opened without buffering. Reads into unaligned memory go through a
/// temporary buffer.
pub struct Unbuffered(pub File);

impl ReadAt for Unbuffered {
    fn read_exact_at(&self, offset: u64, buffer: &mut [u8]) -> io::Result<()> {
        if buffer.as_ptr().align_offset(ALIGNMENT) == 0 {
            return self.0.read_exact_at(offset, buffer);
        }
        let mut aligned = AlignedBuffer::new(buffer.len());
        let bytes = aligned.bytes(buffer.len());
        self.0.read_exact_at(offset, bytes)?;
        buffer.copy_from_slice(bytes);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn buffers_are_aligned() {
        for length in [512, 4096, 1 << 20] {
            let mut buffer = AlignedBuffer::new(length);
            let bytes = buffer.bytes(length);
            assert_eq!((bytes.len(), bytes.as_ptr() as usize % ALIGNMENT), (length, 0));
        }
    }
}
