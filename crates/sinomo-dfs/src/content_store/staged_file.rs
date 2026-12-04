//! Sequential output to a new, exclusively owned content file. Layout is
//! physical only. Hashes, receipts and quotas use the complete logical stream.

use sinomo_core::storage::io_trace;
#[cfg(target_os = "linux")]
use sinomo_core::storage::streaming_file::release_file_pages;
use std::fs::File;
use std::io::{self, Seek, SeekFrom};

const ZERO_BLOCK: [u8; 4096] = [0; 4096];
const WRITE_WINDOW: u64 = 64 * 1024 * 1024;

pub(super) struct StagedFile {
    file: File,
    position: u64,
    data_end: u64,
}

impl StagedFile {
    pub(super) fn new(file: File) -> Self {
        Self {
            file,
            position: 0,
            data_end: 0,
        }
    }

    pub(super) fn append(&mut self, mut bytes: &[u8]) -> io::Result<()> {
        while !bytes.is_empty() {
            let room = WRITE_WINDOW - self.position % WRITE_WINDOW;
            let count = bytes.len().min(room as usize);
            self.append_window(&bytes[..count])?;
            bytes = &bytes[count..];
            #[cfg(target_os = "linux")]
            if count as u64 == room {
                let start = self.position - WRITE_WINDOW;
                if self.data_end > start {
                    io_trace::sync_data(&self.file)?;
                    release_file_pages(&self.file, start, WRITE_WINDOW);
                }
            }
        }
        Ok(())
    }

    fn append_window(&mut self, bytes: &[u8]) -> io::Result<()> {
        // Coalesce adjacent data blocks into a single write. Delay seeking
        // across any number of zero chunks until data follows the hole.
        let base = self.position;
        let end = base
            .checked_add(bytes.len() as u64)
            .ok_or(io::ErrorKind::FileTooLarge)?;
        let mut data = 0;
        for (i, block) in bytes.chunks(ZERO_BLOCK.len()).enumerate() {
            if block == &ZERO_BLOCK[..block.len()] {
                let start = i * ZERO_BLOCK.len();
                self.write_data(base + data as u64, &bytes[data..start])?;
                data = start + block.len();
            }
        }
        self.write_data(base + data as u64, &bytes[data..])?;
        self.position = end;
        Ok(())
    }

    fn write_data(&mut self, offset: u64, bytes: &[u8]) -> io::Result<()> {
        if bytes.is_empty() {
            return Ok(());
        }
        if self.data_end != offset {
            self.file.seek(SeekFrom::Start(offset))?;
        }
        io_trace::write_all(&mut self.file, bytes)?;
        self.data_end = offset + bytes.len() as u64;
        Ok(())
    }

    /// Set the length of a trailing hole before the caller's durability barrier.
    pub(super) fn finish(self) -> io::Result<File> {
        if self.position != self.data_end {
            self.file.set_len(self.position)?;
        }
        Ok(self.file)
    }
}

#[cfg(test)]
mod tests {
    use super::super::{LocalContentStore, content_hash};
    use super::*;
    use std::io::Read;

    #[test]
    fn quarantine_reopen_binding_and_ranges_preserve_holes_and_identity() {
        let root = sinomo_testdir::TestDir::new("staged-hole-layout");
        let store = LocalContentStore::new(&root).unwrap();
        // Unaligned producer boundaries, interior data islands and a trailing hole.
        let mut bytes = vec![0; 5 * 1024 * 1024 + 17];
        bytes[5111..5150].fill(0xd1);
        bytes[3 * 1024 * 1024 + 1] = 0xf3;
        let hash = content_hash(&bytes);
        let mut stage = store
            .begin_quarantined_blob_ingest(bytes.len() as u64, Some(&hash))
            .unwrap();
        for part in bytes.chunks(19_007) {
            stage.write_chunk(part).unwrap();
        }
        let blob = stage.finish_quarantined().unwrap();
        assert_eq!(blob.content_hash, hash);
        // The local filesystem can report dense extents even for sparse files.
        // Compare with a hole created on this same backing volume.
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::fs::MetadataExt;
            let control = File::create(root.join("sparse-control")).unwrap();
            control.set_len(bytes.len() as u64).unwrap();
            if control.metadata().unwrap().blocks() == 0 {
                let stat = blob.synced_file.path().metadata().unwrap();
                assert!(stat.blocks() * 512 < stat.len() / 2);
            }
        }
        for _ in 0..2 {
            let mut actual = Vec::new();
            blob.open_reader()
                .unwrap()
                .read_to_end(&mut actual)
                .unwrap();
            assert_eq!(actual, bytes);
        }
        let manifest = store.bind_quarantined_blob("sparse", "v1", blob).unwrap();
        assert_eq!(manifest.size_bytes, bytes.len() as u64);
        assert_eq!(manifest.content_hash, hash);
        drop(store);
        let store = LocalContentStore::new(&root).unwrap();
        for (start, len) in [
            (0, 17),
            (5108, 70),
            (3 * 1024 * 1024 - 10, 32),
            (bytes.len() - 7, 1024),
        ] {
            assert_eq!(
                store.read_blob_range(&hash, start as u64, len).unwrap(),
                bytes[start..(start + len).min(bytes.len())]
            );
        }
    }

    #[test]
    fn dense_stage_crosses_write_window_with_large_and_fragmented_appends() {
        let root = sinomo_testdir::TestDir::new("dense-stage-window");
        let path = root.join("content");
        let mut stage = StagedFile::new(File::create(&path).unwrap());
        let bytes = vec![0xdb; WRITE_WINDOW as usize + 137];
        stage.append(&bytes[..13]).unwrap();
        stage.append(&bytes[13..]).unwrap();
        stage.append(&[]).unwrap();
        stage.append(&[0; 17]).unwrap();
        stage.finish().unwrap().sync_all().unwrap();
        let file = File::open(path).unwrap();
        let mut hasher = blake3::Hasher::new();
        let size = io::copy(&mut &file, &mut hasher).unwrap();
        let expected = blake3::Hasher::new()
            .update(&bytes)
            .update(&[0; 17])
            .finalize();
        assert_eq!(size, bytes.len() as u64 + 17);
        assert_eq!(hasher.finalize(), expected);
    }
}
