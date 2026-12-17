// Xbox XDVDFS (Xbox DVD Filesystem) reader.
//
// Used by all Original Xbox game discs. Identified by the ASCII magic
// "MICROSOFT*XBOX*MEDIA" at the start of the volume descriptor.
//
// The XDVDFS partition begins at a fixed byte offset within the image.
// Sector numbers within the partition are 0-based and 2048 bytes each.
// The volume descriptor is always at partition sector 32 (byte +65536).
// Sectors 0-31 of the partition are reserved/unused.
//
// Common image layouts (probed automatically):
//   xiso (extracted game data):  partition at byte 0       → magic at byte 65536
//   Full DVD dump (32-sec pad):  partition at byte 65536   → magic at byte 131072
//
// Volume descriptor (sector 32 of partition, all fields little-endian):
//   bytes 0-19:     magic "MICROSOFT*XBOX*MEDIA"
//   bytes 20-23:    root directory sector (u32 LE, relative to partition)
//   bytes 24-27:    root directory table size (u32 LE, bytes)
//   bytes 28-35:    volume timestamp (FILETIME, u64 LE)
//   bytes 2028-2047: magic repeat "MICROSOFT*XBOX*MEDIA"
//
// Directory table: binary search tree (case-insensitive ASCII ordering).
// Tree root is at offset 0 within the table. Each node:
//   bytes 0-1:   left subtree DWORD offset (u16 LE; 0xFFFF = none)
//   bytes 2-3:   right subtree DWORD offset (u16 LE; 0xFFFF = none)
//   bytes 4-7:   starting sector (u32 LE, partition-relative)
//   bytes 8-11:  file size in bytes (u32 LE; for dirs: total table bytes)
//   byte  12:    attributes (0x10 = directory; 0x20 = archive/normal)
//   byte  13:    filename length N
//   bytes 14..14+N: filename (ASCII)
//   padding:     0xFF bytes to next 4-byte boundary

use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;
use crate::DiscEntry;

const XDVDFS_MAGIC: &[u8] = b"MICROSOFT*XBOX*MEDIA";
const SECTOR_SIZE: u64 = 2048;
const VOL_DESC_SECTOR: u64 = 32;

const DE_LEFT_OFF: usize = 0;
const DE_RIGHT_OFF: usize = 2;
const DE_SECTOR_OFF: usize = 4;
const DE_SIZE_OFF: usize = 8;
const DE_ATTR_OFF: usize = 0x0C;
const DE_NAMELEN_OFF: usize = 0x0D;
const DE_NAME_OFF: usize = 0x0E;

const ATTR_DIRECTORY: u8 = 0x10;
const NO_SUBTREE: u16 = 0xFFFF;

fn le_u16(buf: &[u8], off: usize) -> u16 {
    u16::from_le_bytes([buf[off], buf[off + 1]])
}

fn le_u32(buf: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]])
}

// ── Detection ─────────────────────────────────────────────────────────────────

// Returns the absolute byte offset of XDVDFS partition sector 0, or None.
// Probed offsets:
//   0               — xiso (extracted game-only image)
//   32 * 2048       — some full dumps with 32-sector pad
//   64 * 2048       — full dump + 32-sector Xbox pad
//   0x30600 * 2048  — XGD1/XGD2 retail Redump dump (XDVDFS after DVD-Video zone)
//   0x02080000      — XGD3 (Xbox 360 Game Disc 3)
//   0x0FD90000      — Xbox 360 / global offset used by extract-xiso
fn probe_for_magic<F: Read + Seek>(reader: &mut F, track_offset: u64) -> Option<u64> {
    for &fs_start in &[0u64, 32 * SECTOR_SIZE, 64 * SECTOR_SIZE, 0x30600 * SECTOR_SIZE, 0x02080000, 0x0FD90000] {
        let vol_off = track_offset + fs_start + VOL_DESC_SECTOR * SECTOR_SIZE;
        if reader.seek(SeekFrom::Start(vol_off)).is_err() { continue; }
        let mut buf = [0u8; 20];
        if reader.read_exact(&mut buf).is_err() { continue; }
        if buf == *XDVDFS_MAGIC {
            return Some(track_offset + fs_start);
        }
    }
    None
}

pub fn is_xdvdfs_disc(path: &Path, track_offset: u64) -> bool {
    let Ok(mut f) = File::open(path) else { return false };
    probe_for_magic(&mut f, track_offset).is_some()
}

pub fn is_xdvdfs_reader<F: Read + Seek>(reader: &mut F, track_offset: u64) -> bool {
    probe_for_magic(reader, track_offset).is_some()
}

// ── Internal entry type ───────────────────────────────────────────────────────

struct XEntry {
    name: String,
    is_dir: bool,
    sector: u32,
    size: u32,
}

// The entry at `offset`, unless the table is damaged there.
fn entry_at(table: &[u8], offset: usize) -> Option<XEntry> {
    let name_len = *table.get(offset + DE_NAMELEN_OFF)? as usize;
    let name = table.get(offset + DE_NAME_OFF..offset + DE_NAME_OFF + name_len)?;
    if name.is_empty() { return None; }
    Some(XEntry {
        name: String::from_utf8_lossy(name).into_owned(),
        is_dir: table[offset + DE_ATTR_OFF] & ATTR_DIRECTORY != 0,
        sector: le_u32(table, offset + DE_SECTOR_OFF),
        size: le_u32(table, offset + DE_SIZE_OFF),
    })
}

// A subtree link as a table offset. Nothing can link back to the root at 0.
fn subtree(table: &[u8], at: usize) -> Option<usize> {
    let link = le_u16(table, at);
    (link != NO_SUBTREE && link != 0).then_some(link as usize * 4)
}

// Every entry, in order, and whether the tree is damaged. The tree can be as
// deep as the folder has files, so it is walked without recursion or a limit.
fn list_dir_table(table: &[u8]) -> (Vec<XEntry>, bool) {
    let mut entries = Vec::new();
    let mut damaged = false;
    let mut seen = std::collections::HashSet::new();
    let mut stack = vec![(0usize, false)];
    while let Some((offset, left_done)) = stack.pop() {
        if left_done {
            entries.extend(entry_at(table, offset));
            continue;
        }
        // Some mastered Xbox discs represent an empty directory with a sector of
        // 0xFF filler. Do not expose that padding as a 255-character child whose
        // sector and size are both 0xFFFF_FFFF.
        let fixed = table.get(offset..offset + DE_NAME_OFF);
        if offset == 0 && fixed.is_none_or(|f| f.iter().all(|&b| b == 0xFF)) { break; }
        if entry_at(table, offset).is_none() || !seen.insert(offset) {
            damaged = true;
            continue;
        }
        stack.extend(subtree(table, offset + DE_RIGHT_OFF).map(|o| (o, false)));
        stack.push((offset, true));
        stack.extend(subtree(table, offset + DE_LEFT_OFF).map(|o| (o, false)));
    }
    if damaged {
        // Entries are packed from the start of each sector, so the ones a broken
        // link cut off can still be read in storage order.
        for start in (0..table.len()).step_by(SECTOR_SIZE as usize) {
            let end = (start + SECTOR_SIZE as usize).min(table.len());
            let mut offset = start;
            while let Some(e) = entry_at(&table[..end], offset) {
                if e.name.chars().any(|c| c.is_control() || matches!(c, '/' | '\u{FFFD}')) { break; }
                offset += (DE_NAME_OFF + e.name.len()).next_multiple_of(4);
                if seen.insert(offset - (DE_NAME_OFF + e.name.len()).next_multiple_of(4)) { entries.push(e); }
            }
        }
    }
    (entries, damaged)
}

fn find_node(table: &[u8], target: &str) -> Option<XEntry> {
    let wanted = target.to_ascii_uppercase();
    let mut offset = 0;
    // A path through an intact tree is never longer than the table has entries.
    for _ in 0..table.len() / DE_NAME_OFF + 1 {
        let Some(e) = entry_at(table, offset) else { break };
        let link = match wanted.cmp(&e.name.to_ascii_uppercase()) {
            std::cmp::Ordering::Equal => return Some(e),
            std::cmp::Ordering::Less => DE_LEFT_OFF,
            std::cmp::Ordering::Greater => DE_RIGHT_OFF,
        };
        let Some(next) = subtree(table, offset + link) else { break };
        offset = next;
    }
    // Damaged, or sorted some other way: look at every entry.
    list_dir_table(table).0.into_iter().find(|e| e.name.eq_ignore_ascii_case(target))
}

// ── Filesystem ────────────────────────────────────────────────────────────────

pub struct XDVDFSFs<F: Read + Seek> {
    file: F,
    fs_start: u64,   // absolute byte offset of XDVDFS partition sector 0
    root_sector: u32,
    root_size: u32,
}

impl<F: Read + Seek> XDVDFSFs<F> {
    pub fn new(mut file: F, track_offset: u64) -> Result<Self, String> {
        let fs_start = probe_for_magic(&mut file, track_offset)
            .ok_or_else(|| "Not an XDVDFS disc".to_string())?;
        let vol_off = fs_start + VOL_DESC_SECTOR * SECTOR_SIZE;
        file.seek(SeekFrom::Start(vol_off))
            .map_err(|e| format!("Seek error: {e}"))?;
        let mut vol = [0u8; 2048];
        file.read_exact(&mut vol)
            .map_err(|e| format!("Read error: {e}"))?;
        let root_sector = le_u32(&vol, 0x14);
        let root_size = le_u32(&vol, 0x18);
        Ok(XDVDFSFs { file, fs_start, root_sector, root_size })
    }

    fn read_dir_table(&mut self, sector: u32, size: u32) -> Result<Vec<u8>, String> {
        const MAX_DIR_TABLE: u32 = 4 * 1024 * 1024;
        if size > MAX_DIR_TABLE {
            return Err(format!("Directory table size {size} exceeds 4 MiB limit"));
        }
        let read_size = ((size as u64 + SECTOR_SIZE - 1) / SECTOR_SIZE * SECTOR_SIZE) as usize;
        let offset = self.fs_start + sector as u64 * SECTOR_SIZE;
        // 0xFF is the filler an unreadable sector would otherwise hold.
        let mut buf = vec![0xFFu8; read_size];
        let mut error = None;
        let mut readable = buf.is_empty();
        for (i, sector) in buf.chunks_exact_mut(SECTOR_SIZE as usize).enumerate() {
            let read = self.file.seek(SeekFrom::Start(offset + i as u64 * SECTOR_SIZE))
                .and_then(|_| self.file.read_exact(sector));
            match read {
                Ok(()) => readable = true,
                Err(e) => { sector.fill(0xFF); error.get_or_insert(format!("Read error: {e}")); }
            }
        }
        if let Some(e) = error {
            if !readable { return Err(e); }
            crate::listing::damaged(e);
        }
        buf.truncate(size as usize);
        Ok(buf)
    }

    fn resolve_dir(&mut self, path: &str) -> Result<(u32, u32), String> {
        let parts: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
        let mut sector = self.root_sector;
        let mut size = self.root_size;
        for part in parts {
            let table = self.read_dir_table(sector, size)?;
            let e = find_node(&table, part)
                .ok_or_else(|| format!("Directory not found: {part}"))?;
            if !e.is_dir {
                return Err(format!("Not a directory: {part}"));
            }
            sector = e.sector;
            size = e.size;
        }
        Ok((sector, size))
    }

    pub fn list_directory(&mut self, dir_path: &str) -> Result<Vec<DiscEntry>, String> {
        let (sector, size) = self.resolve_dir(dir_path)?;
        let table = self.read_dir_table(sector, size)?;
        let (entries, damaged) = list_dir_table(&table);
        if damaged { crate::listing::damaged("Damaged XDVDFS directory"); }
        Ok(entries.into_iter().map(|e| DiscEntry {
            is_xa: false,
            deleted: false,
            name: e.name,
            is_dir: e.is_dir,
            lba: e.sector,
            size: if e.is_dir { 0 } else { e.size.into() },
            size_bytes: e.size.into(),
            modified: String::new(),
        }).collect())
    }

    pub fn extract_file(&mut self, file_path: &str, dest_path: &str) -> Result<(), String> {
        crate::entry_tools::write_to_path(dest_path, |out| self.copy_file_to(file_path, out))
    }

    pub(crate) fn copy_file_to(&mut self, file_path: &str, out: &mut dyn Write) -> Result<(), String> {
        let (dir, name) = split_path(file_path);
        let (dir_sector, dir_size) = self.resolve_dir(dir)?;
        let table = self.read_dir_table(dir_sector, dir_size)?;
        let e = find_node(&table, name)
            .ok_or_else(|| format!("File not found: {file_path}"))?;
        if e.is_dir { return Err(format!("Not a file: {file_path}")); }

        self.write_file_data(e.sector, e.size, out)
    }

    fn write_file_data(&mut self, sector: u32, size: u32, out: &mut dyn Write) -> Result<(), String> {
        let mut remaining = size as u64;
        let mut s = sector as u64;
        while remaining > 0 {
            let offset = self.fs_start + s * SECTOR_SIZE;
            self.file.seek(SeekFrom::Start(offset))
                .map_err(|e| format!("Seek error: {e}"))?;
            let mut buf = [0u8; 2048];
            self.file.read_exact(&mut buf)
                .map_err(|e| format!("Read error at sector {s}: {e}"))?;
            let n = remaining.min(2048) as usize;
            out.write_all(&buf[..n])
                .map_err(|e| format!("Write error: {e}"))?;
            remaining = remaining.saturating_sub(2048);
            s += 1;
        }
        Ok(())
    }
}

fn split_path(path: &str) -> (&str, &str) {
    let path = path.trim_start_matches('/');
    match path.rfind('/') {
        Some(i) => (&path[..i], &path[i + 1..]),
        None => ("", path),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A table whose entries link to the next one only, as deep as it is long.
    fn chain(names: &[String], link: usize) -> Vec<u8> {
        let mut table = vec![0xFF; (names.len() * 24).next_multiple_of(SECTOR_SIZE as usize)];
        for (i, name) in names.iter().enumerate() {
            let e = &mut table[i * 24..i * 24 + 24];
            if i + 1 < names.len() { e[link..link + 2].copy_from_slice(&((i as u16 + 1) * 6).to_le_bytes()); }
            e[DE_SECTOR_OFF..DE_SECTOR_OFF + 4].copy_from_slice(&(i as u32).to_le_bytes());
            e[DE_ATTR_OFF] = 0x20;
            e[DE_NAMELEN_OFF] = name.len() as u8;
            e[DE_NAME_OFF..DE_NAME_OFF + name.len()].copy_from_slice(name.as_bytes());
        }
        table
    }

    fn names(n: usize) -> Vec<String> { (0..n).map(|i| format!("FILE{i:04}")).collect() }

    #[test]
    fn a_tree_of_any_depth_is_read_in_full() {
        for link in [DE_LEFT_OFF, DE_RIGHT_OFF] {
            let mut wanted = names(3000);
            if link == DE_LEFT_OFF { wanted.reverse(); }
            let table = chain(&wanted, link);
            let (entries, damaged) = list_dir_table(&table);
            assert!(!damaged);
            assert_eq!(entries.iter().map(|e| &e.name).collect::<Vec<_>>(), names(3000).iter().collect::<Vec<_>>());
            for (i, name) in wanted.iter().enumerate().step_by(97) {
                assert_eq!(find_node(&table, &name.to_lowercase()).unwrap().sector, i as u32);
            }
            assert!(find_node(&table, "MISSING").is_none());
        }
    }

    #[test]
    fn entries_behind_a_broken_link_are_still_found() {
        let wanted = names(60);
        for broken in [0x7FFFu16, 6, 601] {
            let mut table = chain(&wanted, DE_RIGHT_OFF);
            table[30 * 24 + DE_RIGHT_OFF..][..2].copy_from_slice(&broken.to_le_bytes());
            let (entries, damaged) = list_dir_table(&table);
            assert!(damaged, "{broken}");
            assert_eq!(entries.len(), 60, "{broken}");
            assert_eq!(find_node(&table, "FILE0050").unwrap().sector, 50, "{broken}");
        }
    }

    #[test]
    fn all_ff_directory_sector_is_empty() {
        let table = vec![0xFF; SECTOR_SIZE as usize];
        let (entries, damaged) = list_dir_table(&table);
        assert!(entries.is_empty() && !damaged);
    }
}
