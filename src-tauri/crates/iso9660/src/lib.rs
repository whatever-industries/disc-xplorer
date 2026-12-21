// SPDX-License-Identifier: (MIT OR Apache-2.0)

#![cfg_attr(feature = "nightly", feature(read_initializer, specialization))]

extern crate time;
#[macro_use]
extern crate bitflags;
extern crate nom;

use std::collections::HashSet;
use std::result;

pub use directory_entry::{
    DirectoryEntry, ISODirectory, ISODirectoryIterator, ISOFile, ISOFileReader,
};
pub use error::ISOError;
pub(crate) use fileref::FileRef;
pub use fileref::ISO9660Reader;
use parse::{DirectoryEntryHeader, VolumeDescriptor};

pub type Result<T> = result::Result<T, ISOError>;

mod directory_entry;
mod error;
mod fileref;
mod parse;
mod rock_ridge;

/// Which name space of an ISO 9660 volume to traverse. A single physical disc can
/// expose the same files under several name spaces simultaneously.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum NameSpace {
    /// Primary volume descriptor (8.3-style ISO 9660 / Joliet-less names).
    Iso,
    /// Joliet supplementary descriptor (UCS-2 long names).
    Joliet,
    /// Primary tree with Rock Ridge (`NM`) POSIX names applied.
    RockRidge,
}

// Discs carry a handful; a damaged set can lack its terminator.
const MAX_DESCRIPTORS: u64 = 128;

/// Room for all 65,535 folders a path table can number, at the longest names.
pub const MAX_PATH_TABLE_SECTORS: u64 = 8448;

/// The full path and extent of every folder in a Type-L path table, root first,
/// and whether the table is damaged.
pub fn parse_path_table(data: &[u8], root: u32) -> (Vec<(String, u32)>, bool) {
    // Path table records are 1-indexed; index 1 is the root.
    let mut names: Vec<String> = vec![String::new(), "/".to_string()];
    let mut parents: Vec<u16> = vec![0, 1];
    let mut extents: Vec<u32> = vec![0, root];

    let mut p = 0;
    let mut first = true;
    while p + 8 <= data.len() {
        let len_di = data[p] as usize;
        if len_di == 0 { break; }
        let extent = u32::from_le_bytes([data[p + 2], data[p + 3], data[p + 4], data[p + 5]]);
        let parent = u16::from_le_bytes([data[p + 6], data[p + 7]]);
        let name_start = p + 8;
        if name_start + len_di > data.len() { break; }
        if first {
            // Record 1 is the root, already seeded above.
            first = false;
        } else {
            let raw = &data[name_start..name_start + len_di];
            names.push(String::from_utf8_lossy(raw).into_owned());
            parents.push(parent);
            extents.push(extent);
        }
        p = name_start + len_di + (len_di & 1);
    }

    // Resolve each directory's full path by walking parent links.
    let mut out = Vec::new();
    let mut damaged = false;
    for idx in 1..names.len() {
        let mut parts: Vec<&str> = Vec::new();
        let mut cur = idx;
        while cur > 1 {
            parts.push(&names[cur]);
            cur = parents[cur] as usize;
            // Damaged parents can form a loop, or name a folder that isn't there.
            if cur == 0 || cur >= names.len() || parts.len() > 128 {
                damaged = true;
                break;
            }
        }
        parts.reverse();
        let full = if parts.is_empty() { "/".to_string() } else { format!("/{}", parts.join("/")) };
        out.push((full, extents[idx]));
    }
    (out, damaged)
}

pub struct ISO9660<T: ISO9660Reader> {
    _file: FileRef<T>,
    pub root: ISODirectory<T>,
    // Root of the Joliet (UCS-2) name space, when the disc carries a Joliet
    // supplementary volume descriptor.
    pub joliet_root: Option<ISODirectory<T>>,
    // Primary root configured to resolve Rock Ridge names, when SUSP/Rock Ridge
    // is present on the volume.
    rr_root: Option<ISODirectory<T>>,
    primary: VolumeDescriptor,
}

macro_rules! primary_prop_str {
    ($name:ident) => {
        pub fn $name(&self) -> &str {
            if let VolumeDescriptor::Primary { $name, .. } = &self.primary {
                &$name
            } else {
                unreachable!()
            }
        }
    };
}

impl<T: ISO9660Reader> ISO9660<T> {
    pub fn new(mut reader: T) -> Result<ISO9660<T>> {
        let mut buf: [u8; 2048] = [0; 2048];
        let mut root = None;
        let mut joliet = None;
        let mut primary = None;
        let mut high_sierra = false;

        // Skip the "system area"
        let mut lba = 16;

        // Read volume descriptors
        while lba < 16 + MAX_DESCRIPTORS {
            let descriptor = match reader.read_at(&mut buf, lba) {
                Ok(2048) => VolumeDescriptor::parse(&buf),
                Ok(count) => Err(ISOError::ReadSize(2048, count)),
                Err(e) => Err(e.into()),
            };
            let descriptor = match descriptor {
                Ok(descriptor) => descriptor,
                // Damage after the primary descriptor costs an optional view,
                // not the whole disc.
                Err(_) if primary.is_some() => break,
                Err(e) => return Err(e),
            };
            match &descriptor {
                Some(VolumeDescriptor::Primary {
                    logical_block_size,
                    root_directory_entry,
                    root_directory_entry_identifier,
                    high_sierra: hs,
                    ..
                }) => {
                    // CD-i (Green Book) stores block size as LE=0, BE=2048;
                    // accept 0 as equivalent to 2048.
                    if *logical_block_size != 2048 && *logical_block_size != 0 {
                        return Err(ISOError::InvalidFs("Block size not 2048"));
                    }

                    high_sierra = *hs;
                    root = Some((
                        root_directory_entry.clone(),
                        root_directory_entry_identifier.clone(),
                    ));
                    primary = descriptor;
                }
                Some(VolumeDescriptor::Supplementary {
                    joliet: true,
                    logical_block_size,
                    root_directory_entry,
                    root_directory_entry_identifier,
                }) => {
                    if *logical_block_size == 2048 || *logical_block_size == 0 {
                        joliet = Some((
                            root_directory_entry.clone(),
                            root_directory_entry_identifier.clone(),
                        ));
                    }
                }
                Some(VolumeDescriptor::VolumeDescriptorSetTerminator) => break,
                _ => {}
            }

            lba += 1;
        }

        let file = FileRef::new(reader);

        let (root, primary) = match (root, primary) {
            (Some(root), Some(primary)) => (root, primary),
            _ => {
                return Err(ISOError::InvalidFs("No primary volume descriptor"));
            }
        };

        // Joliet is an ISO 9660 extension, never High Sierra.
        let joliet_root =
            joliet.map(|j| ISODirectory::new(j.0, j.1, file.clone(), true, false, false, 0));

        // Detect Rock Ridge / SUSP by inspecting the System Use area of the
        // primary root's "." record. When present, expose a second view of the
        // primary tree that resolves POSIX `NM` names. Rock Ridge postdates High
        // Sierra, so only probe for it on ISO 9660 volumes.
        let rr_root = if high_sierra {
            None
        } else {
            read_root_dot_system_use(&file, &root.0)
                .as_deref()
                .and_then(rock_ridge::susp_skip)
                .map(|skip| ISODirectory::new(root.0.clone(), root.1.clone(), file.clone(), false, false, true, skip))
        };

        Ok(ISO9660 {
            root: ISODirectory::new(root.0, root.1, file.clone(), false, high_sierra, false, 0),
            joliet_root,
            rr_root,
            _file: file,
            primary,
        })
    }

    pub fn open(&self, path: &str) -> Result<Option<DirectoryEntry<T>>> {
        self.open_view(path, NameSpace::Iso)
    }

    /// Resolve `path` against the requested name space. Falls back to the primary
    /// tree when the requested name space is not present on the volume.
    ///
    /// A folder no directory lists, such as one hidden on purpose or one whose
    /// parent is damaged, still opens if the path table names it.
    pub fn open_view(&self, path: &str, ns: NameSpace) -> Result<Option<DirectoryEntry<T>>> {
        let found = Self::walk(self.root_dir(ns), path);
        if ns != NameSpace::Iso || matches!(found, Ok(Some(_))) {
            return found;
        }
        let path: String = path.split('/').filter(|s| !s.is_empty()).flat_map(|s| ["/", s]).collect();
        // The deepest folder first: what it lacks, its parents lack too.
        for (dir, lba) in self.path_table().into_iter().skip(1).rev() {
            let Some(rest) = path.get(dir.len()..) else { continue };
            if !path[..dir.len()].eq_ignore_ascii_case(&dir) || !(rest.is_empty() || rest.starts_with('/')) {
                continue;
            }
            if let Some(entry) = self.directory_at(lba).and_then(|d| Self::walk(&d, rest).ok().flatten()) {
                return Ok(Some(entry));
            }
        }
        found
    }

    /// Folders the path table names that can't be reached from the root, as
    /// full paths. Folders inside one of them are not repeated.
    pub fn unlisted_directories(&self) -> Vec<String> {
        let mut seen = HashSet::new();
        self.mark_reachable(self.root.clone(), &mut seen);
        let mut unlisted = Vec::new();
        for (path, lba) in self.path_table().into_iter().skip(1) {
            if seen.contains(&lba) { continue; }
            if let Some(dir) = self.directory_at(lba) {
                self.mark_reachable(dir, &mut seen);
                unlisted.push(path);
            }
        }
        unlisted
    }

    /// Whether any folder or file of the volume starts in `sectors`. None when
    /// the volume holds more than `limit` entries before one is found.
    pub fn uses_sectors(&self, sectors: std::ops::Range<u32>, limit: usize) -> Option<bool> {
        let mut seen = HashSet::from([self.root.header.extent_loc]);
        let mut stack = vec![self.root.clone()];
        let mut count = 0;
        while let Some(dir) = stack.pop() {
            if sectors.contains(&dir.header.extent_loc) { return Some(true); }
            for entry in dir.contents().flatten() {
                count += 1;
                if count > limit { return None; }
                match entry {
                    DirectoryEntry::Directory(child) => if seen.insert(child.header.extent_loc) { stack.push(child); },
                    DirectoryEntry::File(file) => if file.header.extent_length > 0 && sectors.contains(&file.header.extent_loc) { return Some(true); },
                }
            }
        }
        Some(false)
    }

    fn mark_reachable(&self, from: ISODirectory<T>, seen: &mut HashSet<u32>) {
        seen.insert(from.header.extent_loc);
        let mut stack = vec![from];
        while let Some(dir) = stack.pop() {
            for entry in dir.contents().flatten() {
                if let DirectoryEntry::Directory(child) = entry {
                    if seen.insert(child.header.extent_loc) { stack.push(child); }
                }
            }
        }
    }

    // The path table, root first. High Sierra lays its records out differently.
    fn path_table(&self) -> Vec<(String, u32)> {
        let VolumeDescriptor::Primary { path_table_size, path_table_loc, high_sierra: false, .. } = self.primary else {
            return Vec::new();
        };
        let mut data = Vec::new();
        let mut block = [0; 2048];
        for i in 0..(path_table_size as u64).div_ceil(2048).min(MAX_PATH_TABLE_SECTORS) {
            if !matches!(self._file.read_at(&mut block, path_table_loc as u64 + i), Ok(2048)) { break; }
            data.extend_from_slice(&block);
        }
        data.truncate(path_table_size as usize);
        parse_path_table(&data, self.root.header.extent_loc).0
    }

    // The folder stored at `lba`, if its first record says it is one.
    fn directory_at(&self, lba: u32) -> Option<ISODirectory<T>> {
        let mut probe = self.root.clone();
        probe.header.extent_loc = lba;
        probe.header.extent_length = 2048;
        match probe.read_entry_at(&mut [0; 2048], &mut None, 0) {
            Ok((DirectoryEntry::Directory(dir), _)) if dir.identifier == "." && dir.header.extent_loc == lba => Some(dir),
            _ => None,
        }
    }

    fn walk(start: &ISODirectory<T>, path: &str) -> Result<Option<DirectoryEntry<T>>> {
        // TODO: avoid clone()
        let mut entry = DirectoryEntry::Directory(start.clone());
        for segment in path.split('/').filter(|x| !x.is_empty()) {
            let parent = match entry {
                DirectoryEntry::Directory(dir) => dir,
                _ => return Ok(None),
            };

            entry = match parent.find(segment)? {
                Some(entry) => entry,
                None => return Ok(None),
            };
        }

        Ok(Some(entry))
    }

    /// The directory to start traversal from for the requested name space.
    /// Falls back to the primary tree when the requested name space is absent.
    pub fn root_dir(&self, ns: NameSpace) -> &ISODirectory<T> {
        match ns {
            NameSpace::Iso => &self.root,
            NameSpace::Joliet => self.joliet_root.as_ref().unwrap_or(&self.root),
            NameSpace::RockRidge => self.rr_root.as_ref().unwrap_or(&self.root),
        }
    }

    /// Whether the disc carries a Joliet supplementary volume descriptor.
    pub fn has_joliet(&self) -> bool {
        self.joliet_root.is_some()
    }

    /// Whether the disc carries Rock Ridge / SUSP extensions.
    pub fn has_rock_ridge(&self) -> bool {
        self.rr_root.is_some()
    }

    pub fn block_size(&self) -> u16 {
        2048 // XXX
    }

    primary_prop_str!(volume_identifier);
    primary_prop_str!(volume_set_identifier);
    primary_prop_str!(publisher_identifier);
    primary_prop_str!(data_preparer_identifier);
    primary_prop_str!(application_identifier);
    primary_prop_str!(copyright_file_identifier);
    primary_prop_str!(abstract_file_identifier);
    primary_prop_str!(bibliographic_file_identifier);
}

// Read the System Use area of a directory's "." record (the first record in the
// directory's extent). Used to probe for the SUSP `SP` indicator on the root.
fn read_root_dot_system_use<T: ISO9660Reader>(
    file: &FileRef<T>,
    root: &DirectoryEntryHeader,
) -> Option<Vec<u8>> {
    let mut buf = [0u8; 2048];
    if file.read_at(&mut buf, root.extent_loc as u64).ok()? != 2048 {
        return None;
    }
    DirectoryEntryHeader::parse(&buf, false, false).ok().map(|(_, _, su)| su)
}
