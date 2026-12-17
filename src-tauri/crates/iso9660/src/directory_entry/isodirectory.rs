// SPDX-License-Identifier: (MIT OR Apache-2.0)

use std::{fmt, str};

use time::OffsetDateTime;

use crate::parse::{DirectoryEntryHeader, FileFlags};
use crate::{DirectoryEntry, FileRef, ISO9660Reader, ISOError, Result};

pub struct ISODirectory<T: ISO9660Reader> {
    pub(crate) header: DirectoryEntryHeader,
    pub identifier: String,
    // True when this directory's child identifiers are Joliet (UCS-2) encoded.
    pub(crate) joliet: bool,
    // True for a High Sierra volume (6-byte date / offset-24 flags records).
    pub(crate) high_sierra: bool,
    // True when child names should be resolved from Rock Ridge `NM` entries.
    pub(crate) rock_ridge: bool,
    // SUSP bytes to skip at the start of each System Use area (`LEN_SKP`).
    pub(crate) susp_skip: usize,
    file: FileRef<T>,
}

impl<T: ISO9660Reader> Clone for ISODirectory<T> {
    fn clone(&self) -> ISODirectory<T> {
        ISODirectory {
            header: self.header.clone(),
            identifier: self.identifier.clone(),
            joliet: self.joliet,
            high_sierra: self.high_sierra,
            rock_ridge: self.rock_ridge,
            susp_skip: self.susp_skip,
            file: self.file.clone(),
        }
    }
}

impl<T: ISO9660Reader> fmt::Debug for ISODirectory<T> {
    fn fmt(&self, fmt: &mut fmt::Formatter) -> fmt::Result {
        fmt.debug_struct("ISOFile")
            .field("header", &self.header)
            .field("identifier", &self.identifier)
            .finish()
    }
}

impl<T: ISO9660Reader> ISODirectory<T> {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        header: DirectoryEntryHeader,
        mut identifier: String,
        file: FileRef<T>,
        joliet: bool,
        high_sierra: bool,
        rock_ridge: bool,
        susp_skip: usize,
    ) -> ISODirectory<T> {
        if &identifier == "\u{0}" {
            identifier = ".".to_string();
        } else if &identifier == "\u{1}" {
            identifier = "..".to_string();
        }

        ISODirectory {
            header,
            identifier,
            joliet,
            high_sierra,
            rock_ridge,
            susp_skip,
            file,
        }
    }

    pub fn block_count(&self) -> u32 {
        self.header.extent_length.div_ceil(2048)
    }

    pub fn read_entry_at(
        &self,
        block: &mut [u8; 2048],
        buf_block_num: &mut Option<u64>,
        offset: u64,
    ) -> Result<(DirectoryEntry<T>, Option<u64>)> {
        let mut block_num = offset / 2048;
        let mut block_pos = (offset % 2048) as usize;

        if buf_block_num != &Some(block_num) {
            let lba = self.header.extent_loc as u64 + block_num;
            let count = self.file.read_at(block, lba)?;

            if count != 2048 {
                *buf_block_num = None;
                return Err(ISOError::ReadSize(2048, count));
            }

            *buf_block_num = Some(block_num);
        }

        let record = block.get(block_pos..).unwrap_or_default();
        let (header, mut identifier, system_use) =
            DirectoryEntryHeader::parse(record, self.joliet, self.high_sierra)?;
        // The record must at least hold its fixed fields and its own name.
        if (header.length as usize) < 33 + record[32] as usize {
            return Err(ISOError::InvalidFs("Damaged directory record"));
        }
        block_pos += header.length as usize;

        // Rock Ridge supplies POSIX names via `NM` entries in the System Use area.
        if self.rock_ridge {
            if let Some(name) =
                crate::rock_ridge::alternate_name(&system_use, self.susp_skip, &self.file)
            {
                identifier = name;
            }
        }

        let entry = DirectoryEntry::new(
            header,
            identifier,
            self.file.clone(),
            self.joliet,
            self.high_sierra,
            self.rock_ridge,
            self.susp_skip,
        )?;

        // All bytes after the last directory entry are zero.
        if block_pos >= (2048 - 33) || block[block_pos] == 0 {
            block_num += 1;
            block_pos = 0;
        }

        let next_offset = if block_num < self.block_count() as u64 {
            Some(2048 * block_num + block_pos as u64)
        } else {
            None
        };

        Ok((entry, next_offset))
    }

    // Whether the block at `offset` starts with no record.
    fn is_blank(&self, block: &mut [u8; 2048], buf_block_num: &mut Option<u64>, offset: u64) -> bool {
        let block_num = offset / 2048;
        if *buf_block_num != Some(block_num) {
            *buf_block_num = None;
            if !matches!(self.file.read_at(block, self.header.extent_loc as u64 + block_num), Ok(2048)) {
                return false;
            }
            *buf_block_num = Some(block_num);
        }
        block[0] == 0
    }

    pub fn contents(&self) -> ISODirectoryIterator<'_, T> {
        ISODirectoryIterator {
            directory: self,
            block: [0; 2048],
            block_num: None,
            next_offset: Some(0),
            failures: 0,
        }
    }

    pub fn time(&self) -> OffsetDateTime {
        self.header.time
    }

    /// An entry in the readable part of a damaged directory is still found; the
    /// damage is only reported when the entry is not.
    pub fn find(&self, identifier: &str) -> Result<Option<DirectoryEntry<T>>> {
        let mut damage = None;
        for entry in self.contents() {
            let entry = match entry {
                Ok(entry) => entry,
                Err(e) => {
                    damage.get_or_insert(e);
                    continue;
                }
            };
            if entry
                .header()
                .file_flags
                .contains(FileFlags::ASSOCIATEDFILE)
            {
                continue;
            }
            if entry.identifier().eq_ignore_ascii_case(identifier) {
                return Ok(Some(entry));
            }
        }

        damage.map_or(Ok(None), Err)
    }
}

pub struct ISODirectoryIterator<'a, T: ISO9660Reader> {
    directory: &'a ISODirectory<T>,
    next_offset: Option<u64>,
    block: [u8; 2048],
    block_num: Option<u64>,
    // Bad blocks in a row, so a damaged length cannot walk the whole image.
    failures: u32,
}

const MAX_BAD_BLOCKS: u32 = 16;

impl<'a, T: ISO9660Reader> Iterator for ISODirectoryIterator<'a, T> {
    type Item = Result<DirectoryEntry<T>>;

    fn next(&mut self) -> Option<Result<DirectoryEntry<T>>> {
        let mut offset = self.next_offset?;
        // Unused blocks at the end of a directory are zero filled.
        while offset >= 2048 && offset % 2048 == 0 && self.directory.is_blank(&mut self.block, &mut self.block_num, offset) {
            offset += 2048;
            self.next_offset = (offset / 2048 < self.directory.block_count() as u64).then_some(offset);
            self.next_offset?;
        }
        match self
            .directory
            .read_entry_at(&mut self.block, &mut self.block_num, offset)
        {
            Ok((entry, next_offset)) => {
                self.next_offset = next_offset;
                self.failures = 0;
                Some(Ok(entry))
            }
            Err(err) => {
                // Records never cross a block, so the next one starts clean.
                let next = offset / 2048 + 1;
                self.failures += 1;
                self.next_offset = (next < self.directory.block_count() as u64
                    && self.failures < MAX_BAD_BLOCKS)
                    .then_some(next * 2048);
                Some(Err(err))
            }
        }
    }
}
