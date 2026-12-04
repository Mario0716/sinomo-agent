//! Sequential reads from an immutable loose file on Linux. A filesystem may
//! report the entire file as data. Its ordinary bytes remain authoritative.

use std::fs::File;
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::FileExt;

#[derive(Debug)]
pub(super) struct ExtentCursor {
    position: u64,
    end: u64,
    hole: bool,
}

impl ExtentCursor {
    pub(super) fn new(position: u64) -> Self {
        Self {
            position,
            end: position,
            hole: false,
        }
    }

    pub(super) fn read(&mut self, file: &File, buffer: &mut [u8]) -> io::Result<usize> {
        if buffer.is_empty() {
            return Ok(0);
        }
        if self.position == self.end {
            self.next_extent(file)?;
        }
        let len = buffer
            .len()
            .min(usize::try_from(self.end - self.position).unwrap_or(usize::MAX));
        let read = if self.hole {
            buffer[..len].fill(0);
            len
        } else {
            file.read_at(&mut buffer[..len], self.position)?
        };
        self.position += read as u64;
        Ok(read)
    }

    fn next_extent(&mut self, file: &File) -> io::Result<()> {
        let position = i64::try_from(self.position).map_err(|_| io::ErrorKind::InvalidInput)?;
        let seek = |whence| {
            // SAFETY: file owns the live descriptor. All data reads use pread,
            // independent of the descriptor position changed by these queries.
            let offset = unsafe { libc::lseek64(file.as_raw_fd(), position, whence) };
            if offset < 0 {
                Err(io::Error::last_os_error())
            } else {
                Ok(offset as u64)
            }
        };
        let extent = match seek(libc::SEEK_DATA) {
            Ok(data) if data > self.position => Ok((true, data)),
            Ok(_) => seek(libc::SEEK_HOLE).map(|end| (false, end)),
            Err(e) if e.raw_os_error() == Some(libc::ENXIO) => {
                // SEEK_DATA also returns ENXIO at EOF. Use the actual length,
                // so a short input cannot become an invented trailing hole.
                Ok((true, file.metadata()?.len().max(self.position)))
            }
            Err(e) => Err(e),
        };
        match extent {
            Ok((hole, end)) => {
                self.hole = hole;
                self.end = end;
            }
            Err(e)
                if matches!(
                    e.raw_os_error(),
                    Some(libc::EINVAL | libc::EOPNOTSUPP | libc::ENOSYS)
                ) =>
            {
                self.hole = false;
                self.end = u64::MAX;
            }
            Err(e) => return Err(e),
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    #[test]
    fn reads_inside_a_trailing_hole_stop_at_the_actual_eof() {
        let root = sinomo_testdir::TestDir::new("immutable-hole-eof");
        let path = root.join("blob");
        let file = File::create(&path).unwrap();
        file.set_len(1024 * 1024 + 3).unwrap();
        drop(file);
        for offset in [1024 * 1024, 2 * 1024 * 1024] {
            let file = File::open(&path).unwrap();
            let mut cursor = ExtentCursor::new(offset);
            let mut buffer = [0x55; 8];
            let n = cursor.read(&file, &mut buffer).unwrap();
            assert_eq!(n, if offset == 1024 * 1024 { 3 } else { 0 });
            assert_eq!(&buffer[..n], vec![0; n]);
            assert_eq!(cursor.read(&file, &mut buffer).unwrap(), 0);
        }
    }

    #[test]
    fn immutable_reader_reconstructs_data_between_holes_across_small_reads() {
        let root = sinomo_testdir::TestDir::new("immutable-data-islands");
        let path = root.join("blob");
        let file = File::create(&path).unwrap();
        file.write_all_at(b"first", 8191).unwrap();
        file.write_all_at(b"last", 128 * 1024).unwrap();
        file.set_len(192 * 1024).unwrap();
        file.sync_all().unwrap();
        drop(file);
        let mut expected = vec![0; 192 * 1024];
        expected[8191..8196].copy_from_slice(b"first");
        expected[128 * 1024..128 * 1024 + 4].copy_from_slice(b"last");
        let mut input = crate::streaming_file::StreamingFileReader::immutable(
            File::open(path).unwrap(),
            expected.len() as u64,
        );
        for part in expected.chunks(3001) {
            let mut buf = vec![0x55; part.len()];
            input.read_exact(&mut buf).unwrap();
            assert_eq!(buf, part);
        }
        assert_eq!(input.read(&mut [0]).unwrap(), 0);
    }
}
