// SPDX-License-Identifier: (MIT OR Apache-2.0)

use std::cmp::min;
use std::fmt;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::str::FromStr;

use time::OffsetDateTime;

use super::DirectoryEntryHeader;
use crate::{FileRef, ISO9660Reader, Result};

#[derive(Clone)]
pub struct ISOFile<T: ISO9660Reader> {
    pub(crate) header: DirectoryEntryHeader,
    pub identifier: String,
    // File version; ranges from 1 to 32767
    pub version: u16,
    file: FileRef<T>,
}

impl<T: ISO9660Reader> fmt::Debug for ISOFile<T> {
    fn fmt(&self, fmt: &mut fmt::Formatter) -> fmt::Result {
        fmt.debug_struct("ISOFile")
            .field("header", &self.header)
            .field("identifier", &self.identifier)
            .field("version", &self.version)
            .finish()
    }
}

impl<T: ISO9660Reader> ISOFile<T> {
    pub(crate) fn new(
        header: DirectoryEntryHeader,
        mut identifier: String,
        file: FileRef<T>,
    ) -> Result<ISOFile<T>> {
        // Files (not directories) in ISO 9660 have a version number, which is
        // provided at the end of the identifier, seperated by ';'.
        // If not, assume 1.
        let version = match identifier.rfind(';') {
            // A damaged version must not cost the folder it is listed in.
            Some(idx) => match u16::from_str(&identifier[idx + 1..]) {
                Ok(version) => {
                    identifier.truncate(idx);
                    version
                }
                Err(_) => 1,
            },
            None => 1,
        };

        // Files without an extension have a '.' at the end
        if identifier.ends_with('.') {
            identifier.pop();
        }
        // Dreamcast cheat discs hold a real file named just "."
        if identifier.is_empty() {
            identifier = "(no name)".to_string();
        }

        Ok(ISOFile {
            header,
            identifier,
            version,
            file,
        })
    }

    pub fn size(&self) -> u32 {
        self.header.extent_length
    }

    /// Starting LBA of the file's data extent.
    pub fn extent_lba(&self) -> u32 {
        self.header.extent_loc
    }

    /// First LBA holding file data: an extended attribute record, when there is
    /// one, occupies the start of the extent.
    pub fn data_lba(&self) -> u64 {
        self.header.extent_loc as u64 + self.header.extended_attribute_record_length as u64
    }

    /// Read the raw CD-ROM XA payload (2336 bytes) of one absolute-LBA sector.
    /// Returns 0 when the underlying source isn't a Mode 2 raw image. See
    /// [`crate::ISO9660Reader::read_raw_sector`].
    pub fn read_raw_sector(&self, lba: u64, out: &mut [u8]) -> io::Result<usize> {
        self.file.read_raw_sector(lba, out)
    }

    /// Whole 2352-byte sector; see [`crate::ISO9660Reader::read_full_sector`].
    pub fn read_full_sector(&self, lba: u64, out: &mut [u8]) -> io::Result<usize> {
        self.file.read_full_sector(lba, out)
    }

    pub fn time(&self) -> OffsetDateTime {
        self.header.time
    }

    pub fn read(&self) -> ISOFileReader<T> {
        self.read_extent(self.data_lba(), self.size() as u64)
    }

    /// Read `size` bytes from `start_lba`, for callers that resolve a file's
    /// layout (several extents, interleaving) themselves.
    pub fn read_extent(&self, start_lba: u64, size: u64) -> ISOFileReader<T> {
        ISOFileReader {
            buf: [0; 2048],
            buf_lba: None,
            seek: 0,
            start_lba,
            size: size as usize,
            file: self.file.clone(),
        }
    }
}

pub struct ISOFileReader<T: ISO9660Reader> {
    buf: [u8; 2048],
    buf_lba: Option<u64>,
    seek: usize,
    start_lba: u64,
    size: usize,
    file: FileRef<T>,
}

impl<T: ISO9660Reader> Read for ISOFileReader<T> {
    #[cfg(feature = "nightly")]
    unsafe fn initializer(&self) -> std::io::Initializer {
        std::io::Initializer::nop()
    }

    fn read(&mut self, mut buf: &mut [u8]) -> io::Result<usize> {
        let mut seek = self.seek;
        while !buf.is_empty() && seek < self.size {
            let lba = self.start_lba + (seek as u64 / 2048);
            if self.buf_lba != Some(lba) {
                let count = self.file.read_at(&mut self.buf, lba)?;
                if count != self.buf.len() {
                    // Never expose bytes left in the buffer by the previous
                    // sector when an image ends partway through this one.
                    return Err(io::Error::new(io::ErrorKind::UnexpectedEof,
                        format!("Incomplete ISO sector at LBA {lba}: read {count} of {} bytes", self.buf.len())));
                }
                self.buf_lba = Some(lba);
            }

            let start = seek % 2048;
            let end = min(self.size - (seek / 2048) * 2048, 2048);
            seek += buf.write(&self.buf[start..end]).unwrap();
        }

        let bytes = seek - self.seek;
        self.seek = seek;
        Ok(bytes)
    }
}

impl<T: ISO9660Reader> Seek for ISOFileReader<T> {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        let seek = match pos {
            SeekFrom::Start(pos) => pos as i64,
            SeekFrom::End(pos) => self.size as i64 + pos,
            SeekFrom::Current(pos) => self.seek as i64 + pos,
        };

        if seek < 0 {
            Err(io::Error::new(io::ErrorKind::InvalidInput, "Invalid seek"))
        } else {
            self.seek = seek as usize;
            Ok(seek as u64)
        }
    }
}
