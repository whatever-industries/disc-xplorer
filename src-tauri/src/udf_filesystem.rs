use std::collections::HashSet;
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::Path;
use crate::{listing, DiscEntry};
use iso9660::{DirectoryEntry, ISO9660};

const SECTOR_RAW: u64 = 2352;
const SECTOR_LOGICAL: u64 = 2048;

const TAG_AVDP: u16 = 2;
const TAG_PD: u16 = 5;
const TAG_LVD: u16 = 6;
const TAG_TERM: u16 = 8;
const TAG_LVID: u16 = 9;
const TAG_FSD: u16 = 256;
const TAG_FID: u16 = 257;
const TAG_ALLOC_EXTENT: u16 = 258;
const TAG_FILE_ENTRY: u16 = 261;
const TAG_EXT_FILE_ENTRY: u16 = 266;
const ALLOC_EXTENT_HEADER: usize = 24;

const FILE_TYPE_VAT: u8 = 248;

// Limits that only a damaged disc reaches.
const MAX_BAD_SECTORS: u32 = 16;
const MAX_DIRECTORY: usize = 256 * 1024 * 1024;
const MAX_DESCRIPTOR_SECTORS: u64 = 1024;

type Extent = (Option<(u64, u16)>, u64);

pub struct UdfFs {
    file: File,
    track_offset: u64,
    user_data_offset: u64,
    partition_start: u64,
    partition_blocks: u64,
    pub volume_name: String,
    pub udf_version: String,
    root_icb_lbn: u32,
    root_icb_part_ref: u16,
    // Metadata partition (UDF 2.50+): meta_lbn_offset is the starting physical LBN
    // of the metadata file data. meta_logical(x) = phys(partition_start + meta_lbn_offset + x).
    meta_lbn_offset: u64,
    meta_part_ref: u16, // u16::MAX = no metadata partition
    // Virtual Allocation Table (UDF 1.x on CD-R): vat[virtual_lbn] = physical_lbn in partition.
    vat: Vec<u32>,
    vat_part_ref: u16, // u16::MAX = no VAT
}

fn sector_size(user_data_offset: u64) -> u64 {
    if user_data_offset == 0 { SECTOR_LOGICAL } else { SECTOR_RAW }
}

fn read_physical_sector(
    file: &mut File,
    track_offset: u64,
    user_data_offset: u64,
    lba: u64,
) -> Result<[u8; 2048], String> {
    let pos = track_offset + lba * sector_size(user_data_offset) + user_data_offset;
    file.seek(SeekFrom::Start(pos)).map_err(|e| format!("UDF seek: {e}"))?;
    let mut buf = [0u8; 2048];
    file.read_exact(&mut buf).map_err(|e| format!("UDF read: {e}"))?;
    Ok(buf)
}

fn tag_id(s: &[u8]) -> u16 {
    if s.len() < 2 { return 0; }
    u16::from_le_bytes([s[0], s[1]])
}

// True when the block at `offset` starts with an allocation extent descriptor
// tag whose checksum is valid. An unreadable block also counts, so a doubtful
// case is left to the normal UDF reader.
fn alloc_extent_tag_at(file: &File, offset: u64) -> bool {
    let mut tag = [0u8; 16];
    let read = file.try_clone().and_then(|mut f| {
        f.seek(SeekFrom::Start(offset))?;
        f.read_exact(&mut tag)
    });
    if read.is_err() { return true; }
    let checksum = tag.iter().enumerate()
        .filter(|&(i, _)| i != 4)
        .fold(0u8, |sum, (_, &b)| sum.wrapping_add(b));
    tag_id(&tag) == TAG_ALLOC_EXTENT && checksum == tag[4]
}

fn le16(b: &[u8], o: usize) -> u16 {
    if o + 2 > b.len() { return 0; }
    u16::from_le_bytes([b[o], b[o + 1]])
}

fn le32(b: &[u8], o: usize) -> u32 {
    if o + 4 > b.len() { return 0; }
    u32::from_le_bytes(b[o..o + 4].try_into().unwrap_or([0; 4]))
}

fn le64(b: &[u8], o: usize) -> u64 {
    if o + 8 > b.len() { return 0; }
    u64::from_le_bytes(b[o..o + 8].try_into().unwrap_or([0; 8]))
}

// OSTA CS0 → UTF-8. Byte 0 is the compression type (8 = Latin-1, 16 = UTF-16 BE).
fn cs0_to_string(bytes: &[u8]) -> String {
    if bytes.is_empty() { return String::new(); }
    match bytes[0] {
        16 => {
            let words: Vec<u16> = bytes[1..]
                .chunks_exact(2)
                .map(|c| u16::from_be_bytes([c[0], c[1]]))
                .collect();
            String::from_utf16_lossy(&words).to_owned()
        }
        8 => bytes[1..].iter().map(|&b| b as char).collect(),
        _ => String::from_utf8_lossy(bytes).into_owned(),
    }
}

// ECMA-167 timestamp (12 bytes) → "YYYY-MM-DD HH:MM:SS"
fn udf_timestamp(b: &[u8]) -> String {
    if b.len() < 12 { return String::new(); }
    let year = le16(b, 2);
    let (month, day, hour, min, sec) = (b[4], b[5], b[6], b[7], b[8]);
    format!("{year}-{month:02}-{day:02} {hour:02}:{min:02}:{sec:02}")
}

// BCD-encoded UDF revision (e.g. 0x0260) → "UDF 2.60"
fn format_udf_version(rev: u16) -> String {
    let major = (rev >> 8) as u8;
    let minor_bcd = (rev & 0xFF) as u8;
    let minor = (minor_bcd >> 4) as u32 * 10 + (minor_bcd & 0x0F) as u32;
    format!("UDF {}.{:02}", major, minor)
}

pub fn is_udf_disc(path: &Path, track_offset: u64, user_data_offset: u64) -> bool {
    let Ok(mut f) = File::open(path) else { return false };
    let pos = track_offset + 256 * sector_size(user_data_offset) + user_data_offset;
    if f.seek(SeekFrom::Start(pos)).is_err() { return false }
    let mut tag = [0u8; 16];
    if f.read_exact(&mut tag).is_err() { return false }
    // Tag Identifier must be 2 (AVDP).
    if u16::from_le_bytes([tag[0], tag[1]]) != TAG_AVDP { return false; }
    // Tag Checksum: sum of all tag bytes except byte 4, mod 256, must equal byte 4.
    // This is a strong discriminator (1-in-256 false-positive rate) without relying
    // on the Tag Location field, which some BD-ROM/PS4 implementations write differently.
    let checksum: u8 = tag.iter().enumerate()
        .filter(|&(i, _)| i != 4)
        .map(|(_, &b)| b)
        .fold(0u8, |acc, b| acc.wrapping_add(b));
    checksum == tag[4]
}

// One entry of a directory.
struct Fid {
    name: String,
    is_dir: bool,
    // The file was erased but its entry remains, which packet-written media
    // allows for. Its ICB is often zeroed, leaving only the name.
    deleted: bool,
    icb_lbn: u32,
    part_ref: u16,
}

// The entries of a directory, and whether any part of it was unreadable.
//
// FID layout per UDF spec (ECMA-167 Table 14.4 + UDF File Version Number):
// [0-15] tag, [16-17] File Version Number (always 1),
// [18] File Characteristics, [19] L_FI,
// [20-35] ICB long_ad (ExtLen[4], LBN[4], PartRef[2], ImpUse[6]),
// [36-37] L_IU, [38+L_IU .. 38+L_IU+L_FI] file identifier
// Size = ((38 + L_IU + L_FI) + 3) & !3
fn parse_fids(data: &[u8]) -> (Vec<Fid>, bool) {
    let mut fids = Vec::new();
    let mut damaged = false;
    let mut pos = 0usize;
    while pos + 38 <= data.len() {
        let l_fi = data[pos + 19] as usize;
        let name_start = pos + 38 + le16(data, pos + 36) as usize;
        let name_end = name_start + l_fi;
        if le16(data, pos) != TAG_FID || name_end > data.len() {
            // Unused space is zero filled. Anything else is damage: carry on
            // from the next entry whose tag checks out.
            if data[pos..].iter().all(|&b| b == 0) { break; }
            damaged = true;
            let next = (pos + 4..data.len().saturating_sub(37)).step_by(4).find(|&p| {
                let tag = &data[p..p + 16];
                le16(tag, 0) == TAG_FID
                    && tag.iter().enumerate().filter(|&(i, _)| i != 4).fold(0u8, |sum, (_, &b)| sum.wrapping_add(b)) == tag[4]
            });
            match next { Some(p) => pos = p, None => break }
            continue;
        }
        let characteristics = data[pos + 18];
        let is_parent = characteristics & 0x08 != 0;
        if !is_parent && l_fi > 0 {
            fids.push(Fid {
                name: cs0_to_string(&data[name_start..name_end]),
                is_dir: characteristics & 0x02 != 0,
                deleted: characteristics & 0x04 != 0,
                icb_lbn: le32(data, pos + 24),
                part_ref: le16(data, pos + 28),
            });
        }
        pos = name_end.next_multiple_of(4);
    }
    (fids, damaged)
}

impl UdfFs {
    pub fn new(file: File, track_offset: u64, user_data_offset: u64) -> Result<Self, String> {
        let mut udf = UdfFs {
            file,
            track_offset,
            user_data_offset,
            partition_start: 0,
            partition_blocks: 0,
            volume_name: String::new(),
            udf_version: "UDF".to_string(),
            root_icb_lbn: 0,
            root_icb_part_ref: 0,
            meta_lbn_offset: 0,
            meta_part_ref: u16::MAX,
            vat: Vec::new(),
            vat_part_ref: u16::MAX,
        };
        udf.init()?;
        Ok(udf)
    }

    fn phys(&mut self, lba: u64) -> Result<[u8; 2048], String> {
        read_physical_sector(&mut self.file, self.track_offset, self.user_data_offset, lba)
    }

    // Physical-partition-relative read.
    fn logical(&mut self, lbn: u64) -> Result<[u8; 2048], String> {
        read_physical_sector(&mut self.file, self.track_offset, self.user_data_offset,
            self.partition_start + lbn)
    }

    // Metadata-partition-relative read.
    fn meta_logical(&mut self, lbn: u64) -> Result<[u8; 2048], String> {
        read_physical_sector(&mut self.file, self.track_offset, self.user_data_offset,
            self.partition_start + self.meta_lbn_offset + lbn)
    }

    // Virtual-partition read: translate virtual LBN through VAT, then read physical partition.
    fn virtual_logical(&mut self, virtual_lbn: u64) -> Result<[u8; 2048], String> {
        let phys_lbn = if (virtual_lbn as usize) < self.vat.len() {
            self.vat[virtual_lbn as usize] as u64
        } else {
            virtual_lbn
        };
        self.logical(phys_lbn)
    }

    // Dispatch a sector read based on partition reference number.
    fn read_sector_for_part(&mut self, lbn: u64, part_ref: u16) -> Result<[u8; 2048], String> {
        if !self.vat.is_empty() && part_ref == self.vat_part_ref {
            self.virtual_logical(lbn)
        } else if self.meta_part_ref != u16::MAX && part_ref == self.meta_part_ref {
            self.meta_logical(lbn)
        } else {
            self.logical(lbn)
        }
    }

    // Read `length` bytes from contiguous sectors in the physical partition.
    fn logical_bytes(&mut self, start_lbn: u64, length: u64) -> Result<Vec<u8>, String> {
        let mut out = Vec::new();
        let mut rem = length;
        let mut lbn = start_lbn;
        while rem > 0 {
            let sec = self.logical(lbn)?;
            let n = rem.min(2048) as usize;
            out.extend_from_slice(&sec[..n]);
            rem -= n as u64;
            lbn += 1;
        }
        Ok(out)
    }

    // Returns (icb_flags, info_len, l_ea_offset, l_ad_offset, alloc_base)
    // ECMA-167 Table 9 (FE):  L_EA@168, L_AD@172, data@176
    // ECMA-167 Table 16 (EFE): Reserved between Checkpoint and EA-ICB is 12 bytes (not 8),
    // placing L_EA@208, L_AD@212, data@216.
    fn fe_layout(fe: &[u8; 2048]) -> (u16, u64, usize, usize, usize) {
        if tag_id(fe) == TAG_EXT_FILE_ENTRY {
            (le16(fe, 34), le64(fe, 56), 208, 212, 216)
        } else {
            (le16(fe, 34), le64(fe, 56), 168, 172, 176)
        }
    }

    // A directory's contents. Damage costs the sectors it covers, not the whole
    // folder: an unreadable sector is left zeroed and noted, and the entries
    // after it are found again by `parse_fids`.
    fn read_directory(&mut self, fe: &[u8; 2048], fe_part_ref: u16) -> Result<Vec<u8>, String> {
        if Self::fe_layout(fe).0 & 7 == 3 {
            return Ok(Self::embedded(fe)?.to_vec());
        }
        let mut extents = Vec::new();
        if let Err(e) = self.alloc_extents(fe, fe_part_ref, &mut extents) {
            if extents.is_empty() { return Err(e); }
            listing::damaged(e);
        }
        let mut out = Vec::new();
        let (mut readable, mut failed) = (false, 0);
        'extents: for (location, length) in extents {
            for block in 0..length.div_ceil(SECTOR_LOGICAL) {
                let sector = match location {
                    Some((lbn, part_ref)) => self.read_sector_for_part(lbn + block, part_ref),
                    None => Ok([0; SECTOR_LOGICAL as usize]),
                };
                let count = (length - block * SECTOR_LOGICAL).min(SECTOR_LOGICAL) as usize;
                match sector {
                    Ok(sector) => {
                        (readable, failed) = (true, 0);
                        out.extend_from_slice(&sector[..count]);
                    }
                    Err(e) => {
                        failed += 1;
                        if failed > MAX_BAD_SECTORS {
                            if !readable { return Err(e); }
                            break 'extents;
                        }
                        listing::damaged(e);
                        out.resize(out.len() + count, 0);
                    }
                }
                if out.len() > MAX_DIRECTORY {
                    listing::damaged("UDF: directory is implausibly large");
                    break 'extents;
                }
            }
        }
        Ok(out)
    }

    // Data stored inside the file entry itself.
    fn embedded(fe: &[u8; 2048]) -> Result<&[u8], String> {
        let (_, _, l_ea_off, l_ad_off, alloc_base) = Self::fe_layout(fe);
        let start = alloc_base + le32(fe, l_ea_off) as usize;
        fe.get(start..(start + le32(fe, l_ad_off) as usize).min(2048))
            .ok_or_else(|| "UDF: embedded data starts past the file entry".to_string())
    }

    // Read a file through the physical partition only. Used to load the VAT,
    // before VAT translation is available.
    fn read_alloc_bytes_logical(&mut self, fe: &[u8; 2048]) -> Result<Vec<u8>, String> {
        let (icb_flags, info_len, l_ea_off, l_ad_off, alloc_base) = Self::fe_layout(fe);
        let alloc_type = icb_flags & 0x0007;
        if alloc_type == 3 { return Ok(Self::embedded(fe)?.to_vec()); }
        let l_ad = le32(fe, l_ad_off) as usize;
        let ad_start = alloc_base + le32(fe, l_ea_off) as usize;

        let ad_size: usize = if alloc_type == 0 { 8 } else { 16 };
        let mut out = Vec::new();
        let mut off = ad_start;
        let ad_end = (ad_start + l_ad).min(2048);

        while off + ad_size <= ad_end && (out.len() as u64) < info_len {
            let len_raw = le32(fe, off);
            let ext_len = (len_raw & 0x3FFF_FFFF) as u64;
            let ext_lbn = le32(fe, off + 4) as u64;
            let ext_type = (len_raw >> 30) & 0x3;
            if ext_type == 0 && ext_len > 0 {
                let to_read = ext_len.min(info_len - out.len() as u64);
                let data = self.logical_bytes(ext_lbn, to_read)?;
                out.extend_from_slice(&data);
            }
            off += ad_size;
        }
        Ok(out)
    }

    // Stream a FE's file data to dest, dispatching sector reads by part_ref.
    fn copy_alloc_to_file(&mut self, fe: &[u8; 2048], fe_part_ref: u16, dest: &mut dyn Write) -> Result<(), String> {
        let (icb_flags, info_len, ..) = Self::fe_layout(fe);
        if icb_flags & 0x0007 == 3 {
            let data = Self::embedded(fe)?;
            if info_len > data.len() as u64 {
                return Err("UDF: embedded file data is shorter than the file size".into());
            }
            return dest.write_all(&data[..info_len as usize]).map_err(|e| format!("Write: {e}"));
        }

        // Validate the allocation chain before opening the output.
        let mut extents = Vec::new();
        self.alloc_extents(fe, fe_part_ref, &mut extents)?;

        for (location, mut remaining) in extents {
            let mut block = 0;
            while remaining > 0 {
                let sector = match location {
                    Some((lbn, part_ref)) => self.read_sector_for_part(lbn + block, part_ref)?,
                    None => [0; SECTOR_LOGICAL as usize],
                };
                let count = remaining.min(SECTOR_LOGICAL) as usize;
                dest.write_all(&sector[..count]).map_err(|e| format!("Write: {e}"))?;
                remaining -= count as u64;
                block += 1;
            }
        }
        Ok(())
    }

    // Where a file's data is, following chained descriptors. A file entry can
    // point to a descriptor block before listing any of its data. Both
    // unrecorded extent types represent zero-filled data and have no location.
    // On an error, `extents` still holds the ones before it.
    fn alloc_extents(&mut self, fe: &[u8; 2048], fe_part_ref: u16, extents: &mut Vec<Extent>) -> Result<(), String> {
        let (icb_flags, info_len, l_ea_off, l_ad_off, alloc_base) = Self::fe_layout(fe);
        let alloc_type = icb_flags & 0x0007;
        let l_ea = le32(fe, l_ea_off) as usize;
        let l_ad = le32(fe, l_ad_off) as usize;
        let ad_start = alloc_base.checked_add(l_ea).ok_or("UDF: invalid file entry allocation length")?;
        let ad_end = ad_start.checked_add(l_ad).ok_or("UDF: invalid file entry allocation length")?;
        let mut descriptors = fe.get(ad_start..ad_end).ok_or("UDF: allocation data extends past the file entry")?;

        let ad_size = match alloc_type {
            0 => 8,
            1 => 16,
            _ => return Err(format!("UDF: unsupported allocation descriptor format {alloc_type}")),
        };
        let mut continuation;
        let mut visited = HashSet::new();
        let mut remaining = info_len;

        while remaining > 0 {
            let Some((descriptor, rest)) = descriptors.split_at_checked(ad_size) else {
                return Err(format!("UDF: allocation descriptors cover {} of {info_len} file bytes", info_len - remaining));
            };
            descriptors = rest;
            let len_raw = le32(descriptor, 0);
            let ext_len = (len_raw & 0x3FFF_FFFF) as usize;
            let lbn = le32(descriptor, 4) as u64;
            let ext_type = (len_raw >> 30) & 0x3;
            let extent_part_ref = if alloc_type == 0 { fe_part_ref } else { le16(descriptor, 8) };
            if ext_type == 3 {
                if !(ALLOC_EXTENT_HEADER..=SECTOR_LOGICAL as usize).contains(&ext_len) {
                    return Err(format!("UDF: invalid allocation extent length {ext_len} at LBN {lbn}"));
                }
                if !visited.insert((extent_part_ref, lbn)) {
                    return Err(format!("UDF: allocation extent loop at LBN {lbn}"));
                }
                continuation = self.read_sector_for_part(lbn, extent_part_ref)?;
                if tag_id(&continuation) != TAG_ALLOC_EXTENT {
                    return Err(format!("UDF: expected allocation extent descriptor at LBN {lbn}"));
                }
                let descriptor_bytes = le32(&continuation, 20) as usize;
                if descriptor_bytes > ext_len - ALLOC_EXTENT_HEADER {
                    return Err(format!("UDF: allocation descriptors extend past the extent at LBN {lbn}"));
                }
                descriptors = &continuation[ALLOC_EXTENT_HEADER..ALLOC_EXTENT_HEADER + descriptor_bytes];
            } else if ext_len > 0 {
                let length = (ext_len as u64).min(remaining);
                let location = (ext_type == 0).then_some((lbn, extent_part_ref));
                extents.push((location, length));
                remaining -= length;
            }
        }
        Ok(())
    }

    // Scan backward from end of disc for a File Entry with file type 248 (VAT ICB).
    // Returns the track-relative physical LBA if found.
    fn find_vat_icb_lba(&mut self) -> Option<u64> {
        let file_size = self.file.metadata().ok()?.len();
        let ss = sector_size(self.user_data_offset);
        if file_size <= self.track_offset { return None; }
        let track_sectors = (file_size - self.track_offset) / ss;
        let scan_start = track_sectors.saturating_sub(256);
        for i in (scan_start..track_sectors).rev() {
            if let Ok(sec) = read_physical_sector(&mut self.file, self.track_offset, self.user_data_offset, i) {
                let t = tag_id(&sec);
                // FileType is at ICBTag offset 11, which is FE offset 27.
                if (t == TAG_FILE_ENTRY || t == TAG_EXT_FILE_ENTRY) && sec[27] == FILE_TYPE_VAT {
                    return Some(i);
                }
            }
        }
        None
    }

    // use_header: true for UDF 2.01+ (VAT has L_HD/L_IU header), false for 1.02/1.50 (flat array).
    fn load_vat(&mut self, use_header: bool) -> Result<(), String> {
        let vat_lba = match self.find_vat_icb_lba() {
            Some(lba) => lba,
            None => return Ok(()),
        };

        let vat_fe = self.phys(vat_lba)?;
        let t = tag_id(&vat_fe);
        if t != TAG_FILE_ENTRY && t != TAG_EXT_FILE_ENTRY { return Ok(()); }

        // VAT FE lives at a physical sector; its short_ad extents are partition-relative.
        let vat_data = self.read_alloc_bytes_logical(&vat_fe)?;
        if vat_data.len() < 4 { return Ok(()); }

        if use_header {
            // UDF 2.01+: VAT starts with L_HD (2) + L_IU (2) + header fields.
            let l_hd = le16(&vat_data, 0) as usize;
            if l_hd < 4 || l_hd > vat_data.len() { return Ok(()); }

            let entry_count = (vat_data.len() - l_hd) / 4;
            self.vat = (0..entry_count).map(|i| le32(&vat_data, l_hd + i * 4)).collect();

            // LV identifier dstring at offset 4 (128 bytes); MinimumUDFReadRevision at 144.
            if l_hd >= 132 {
                let cs0_len = vat_data[4 + 127] as usize;
                if cs0_len > 0 && cs0_len <= 127 {
                    let name = cs0_to_string(&vat_data[4..4 + cs0_len]);
                    if !name.is_empty() { self.volume_name = name; }
                }
            }
            if l_hd >= 146 {
                let min_rev = le16(&vat_data, 144);
                if min_rev != 0 { self.udf_version = format_udf_version(min_rev); }
            }
        } else {
            // UDF 1.02/1.50: VAT is a flat sequence of Uint32 physical LBNs, no header.
            let entry_count = vat_data.len() / 4;
            self.vat = (0..entry_count).map(|i| le32(&vat_data, i * 4)).collect();
        }

        Ok(())
    }

    fn init(&mut self) -> Result<(), String> {
        // Anchor Volume Descriptor Pointer is always at LBA 256.
        let avdp = self.phys(256)?;
        if tag_id(&avdp) != TAG_AVDP {
            return Err("No UDF AVDP at LBA 256".to_string());
        }
        let mut part_start: Option<u64> = None;
        let mut fsd_lbn: Option<u32> = None;
        let mut fsd_part_ref: u16 = 0;
        let mut vol_name = String::new();
        let mut lvd_sec: Option<[u8; 2048]> = None;
        let mut lvid_lba: u64 = 0;

        // The reserve sequence is a second copy, for when the main one is damaged.
        for extent in [16, 24] {
            if part_start.is_some() && fsd_lbn.is_some() { break; }
            let vds_sectors = u64::from(le32(&avdp, extent)).div_ceil(2048).min(MAX_DESCRIPTOR_SECTORS);
            let vds_lba = le32(&avdp, extent + 4) as u64;
            for i in 0..vds_sectors {
                let Ok(sec) = self.phys(vds_lba + i) else { continue };
                match tag_id(&sec) {
                    TAG_TERM => break,
                    TAG_PD => {
                        // PartitionStartingLocation at offset 188 (ECMA-167 3/10.5)
                        part_start = Some(le32(&sec, 188) as u64);
                        self.partition_blocks = le32(&sec, 192) as u64;
                    }
                    TAG_LVD => {
                        // LogicalVolumeIdentifier: 128-byte dstring at offset 84
                        let cs0_len = sec[84 + 127] as usize;
                        if cs0_len > 0 && cs0_len <= 127 {
                            vol_name = cs0_to_string(&sec[84..84 + cs0_len]);
                        }
                        // LogicalVolumeContentsUse long_ad at offset 248: LBN at 252, PartRef at 256
                        fsd_lbn = Some(le32(&sec, 252));
                        fsd_part_ref = le16(&sec, 256);
                        // IntegritySequenceExtent at offset 432: length at 432, location at 436
                        lvid_lba = le32(&sec, 436) as u64;
                        lvd_sec = Some(sec);
                    }
                    _ => {}
                }
            }
        }

        self.partition_start = part_start.ok_or("UDF: no Partition Descriptor found")?;
        self.volume_name = vol_name;
        let fsd_lbn = fsd_lbn.ok_or("UDF: no Logical Volume Descriptor found")?;

        // ── Partition Maps ────────────────────────────────────────────────────────
        // Scan for Type 2 partition maps: "*UDF Metadata Partition" and "*UDF Virtual Partition".
        if let Some(ref lvd) = lvd_sec {
            let map_table_len = le32(lvd, 264) as usize;
            let num_pms = le32(lvd, 268) as usize;
            let pm_area_end = (440 + map_table_len).min(2048);
            let mut pm_off = 440usize;
            let mut pm_idx: u16 = 0;

            while pm_off + 2 <= pm_area_end && (pm_idx as usize) < num_pms {
                let pm_type = lvd[pm_off];
                let pm_len = lvd[pm_off + 1] as usize;
                if pm_len < 2 { break; }

                if pm_type == 2 && pm_off + 36 <= pm_area_end {
                    // EntityID identifier string starts at pm_off + 5 (after type(1)+len(1)+reserved(2)+flags(1))
                    let id_end = (pm_off + 5 + 23).min(pm_area_end);
                    let ident = &lvd[pm_off + 5..id_end];

                    if ident.starts_with(b"*UDF Metadata Partition") {
                        // MetadataFileLocation is at pm_off + 40 (after type+len+reserved+EntityID+VSN+PN)
                        if pm_off + 44 <= pm_area_end {
                            let meta_file_icb = le32(lvd, pm_off + 40);
                            if let Ok(meta_fe) = self.logical(meta_file_icb as u64) {
                                let ftag = tag_id(&meta_fe);
                                if ftag == TAG_FILE_ENTRY || ftag == TAG_EXT_FILE_ENTRY {
                                    let (icb_flags, info_len, l_ea_off, l_ad_off, alloc_base) =
                                        Self::fe_layout(&meta_fe);
                                    let alloc_type = icb_flags & 0x0007;
                                    let l_ea = le32(&meta_fe, l_ea_off) as usize;
                                    let l_ad = le32(&meta_fe, l_ad_off) as usize;
                                    if alloc_type == 0 || alloc_type == 1 {
                                        let ad_start = alloc_base + l_ea;
                                        let ad_end = (ad_start + l_ad).min(2048);
                                        let ad_size = if alloc_type == 0 { 8usize } else { 16 };
                                        if ad_start + ad_size <= ad_end {
                                            let lbn_off = ad_start + 4;
                                            self.meta_lbn_offset = le32(&meta_fe, lbn_off) as u64;
                                            self.meta_part_ref = pm_idx;
                                        } else if info_len > 0 {
                                            // l_ad=0 but file has data: scan entire disc for FSD.
                                            // The metadata file area start = physical FSD lba - partition_start - fsd_lbn.
                                            let fsd_lbn_hint = fsd_lbn as u64;
                                            for probe in 0u64..131072 {
                                                if let Ok(sec) = self.phys(probe) {
                                                    if tag_id(&sec) == TAG_FSD {
                                                        let probe_part_rel = probe.saturating_sub(self.partition_start);
                                                        self.meta_lbn_offset = probe_part_rel.saturating_sub(fsd_lbn_hint);
                                                        self.meta_part_ref = pm_idx;
                                                        break;
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    } else if ident.starts_with(b"*UDF Virtual Partition") {
                        self.vat_part_ref = pm_idx;
                    }
                }

                pm_off += pm_len;
                pm_idx += 1;
            }
        }

        // ── LVID version detection ────────────────────────────────────────────────
        // Read LVID before loading VAT so we know which VAT format to expect.
        if lvid_lba > 0 {
            if let Ok(lvid) = self.phys(lvid_lba) {
                if tag_id(&lvid) == TAG_LVID {
                    // LVID ImplementationUse starts at offset 80 + 8 * NumberOfPartitions.
                    let n_part = le32(&lvid, 72) as usize;
                    let l_iu = le32(&lvid, 76) as usize;
                    let iu_start = n_part.saturating_mul(8).saturating_add(80);
                    // MinimumUDFReadRevision is at ImplementationUse + 40.
                    if iu_start <= 2048 - 46 && l_iu >= 46 {
                        let min_rev = le16(&lvid, iu_start + 40);
                        if min_rev != 0 {
                            self.udf_version = format_udf_version(min_rev);
                        }
                    }
                }
            }
        }

        // ── Virtual Allocation Table ──────────────────────────────────────────────
        // UDF 2.01+ VAT has a header (L_HD, LV identifier, revision).
        // UDF 1.02/1.50 VAT is a flat Uint32 array with no header.
        if self.vat_part_ref != u16::MAX {
            let use_header = !matches!(
                self.udf_version.as_str(),
                "UDF 1.02" | "UDF 1.50" | "UDF"
            );
            let _ = self.load_vat(use_header); // best-effort; proceed even without VAT
        }

        // ── File Set Descriptor ───────────────────────────────────────────────────
        let fsd_primary = self.read_sector_for_part(fsd_lbn as u64, fsd_part_ref)?;
        let fsd = if tag_id(&fsd_primary) == TAG_FSD {
            fsd_primary
        } else if fsd_lbn != 0 {
            let fsd_lbn0 = self.read_sector_for_part(0, fsd_part_ref)?;
            if tag_id(&fsd_lbn0) == TAG_FSD {
                fsd_lbn0
            } else {
                return Err("UDF: File Set Descriptor not found".to_string());
            }
        } else {
            return Err("UDF: File Set Descriptor not found".to_string());
        };

        // RootDirectoryICB long_ad at offset 400: LBN at 404, PartRef at 408.
        self.root_icb_lbn = le32(&fsd, 404);
        self.root_icb_part_ref = le16(&fsd, 408);
        Ok(())
    }

    fn list_dir_at(&mut self, icb_lbn: u32, part_ref: u16) -> Result<Vec<DiscEntry>, String> {
        let fe = self.read_sector_for_part(icb_lbn as u64, part_ref)?;
        let tag = tag_id(&fe);
        if tag != TAG_FILE_ENTRY && tag != TAG_EXT_FILE_ENTRY {
            return Err(format!("UDF: LBN {icb_lbn} has tag {tag}, expected file entry"));
        }
        let mut entries = Vec::new();
        for fid in self.read_fids(&fe, part_ref)? {
            let info = self.read_entry_info(fid.icb_lbn, fid.part_ref);
            // An erased file's entry is usually gone; a current file's is not.
            if !fid.deleted {
                if let Err(e) = &info { listing::damaged(format!("{}: {e}", fid.name)); }
            }
            let (size_bytes, modified) = info.unwrap_or_default();
            entries.push(DiscEntry {
                is_xa: false,
                deleted: fid.deleted,
                name: fid.name,
                is_dir: fid.is_dir,
                lba: fid.icb_lbn,
                size: if fid.is_dir { 0 } else { size_bytes },
                size_bytes,
                modified,
            });
        }
        Ok(entries)
    }

    fn read_fids(&mut self, fe: &[u8; 2048], part_ref: u16) -> Result<Vec<Fid>, String> {
        let data = self.read_directory(fe, part_ref)?;
        let (mut fids, damaged) = parse_fids(&data);
        if damaged { listing::damaged("UDF: damaged directory"); }
        listing::rename_deleted(&mut fids, |f| (&mut f.name, f.deleted));
        Ok(fids)
    }

    fn read_entry_info(&mut self, icb_lbn: u32, part_ref: u16) -> Result<(u64, String), String> {
        let fe = self.read_sector_for_part(icb_lbn as u64, part_ref)?;
        if !matches!(tag_id(&fe), TAG_FILE_ENTRY | TAG_EXT_FILE_ENTRY) {
            return Err("UDF: damaged file entry".into());
        }
        let size = le64(&fe, 56);
        let modified = udf_timestamp(&fe[84..96]);
        Ok((size, modified))
    }

    fn resolve(&mut self, path: &str) -> Result<(u32, u16), String> {
        let mut lbn = self.root_icb_lbn;
        let mut part_ref = self.root_icb_part_ref;
        for seg in path.split('/').filter(|s| !s.is_empty()) {
            let result = self.find_in_dir(lbn, part_ref, seg)?;
            lbn = result.0;
            part_ref = result.1;
        }
        Ok((lbn, part_ref))
    }

    fn find_in_dir(&mut self, dir_lbn: u32, dir_part_ref: u16, name: &str) -> Result<(u32, u16), String> {
        let fe = self.read_sector_for_part(dir_lbn as u64, dir_part_ref)?;
        let tag = tag_id(&fe);
        if tag != TAG_FILE_ENTRY && tag != TAG_EXT_FILE_ENTRY {
            return Err(format!("UDF: '{name}' not found (not a directory)"));
        }
        if let Some(fid) = self.read_fids(&fe, dir_part_ref)?.into_iter().find(|f| f.name.eq_ignore_ascii_case(name)) {
            return Ok((fid.icb_lbn, fid.part_ref));
        }
        Err(format!("UDF: '{name}' not found"))
    }

    pub fn list_directory(&mut self, dir_path: &str) -> Result<Vec<DiscEntry>, String> {
        let (lbn, part_ref) = self.resolve(dir_path)?;
        self.list_dir_at(lbn, part_ref)
    }

    pub fn extract_file(&mut self, file_path: &str, dest_path: &str) -> Result<(), String> {
        crate::entry_tools::write_to_path(dest_path, |out| self.copy_file_to(file_path, out))
    }

    // Some DVD-ROM bridge discs store the full byte count in a single UDF
    // short allocation descriptor, overwriting the extent-type bits. A file of
    // 1-2 GiB then reads as type 1, 2-3 GiB as type 2, and 3-4 GiB as type 3,
    // a pointer to further allocation descriptors. Only
    // recover when the ISO 9660 entry independently describes the same file
    // at the same location and length. Ordinary sparse extents keep their
    // normal meaning, and either view can still expose files unique to it.
    fn oversized_bridge_extent(&self, path: &str, fe: &[u8; 2048], part_ref: u16) -> Option<(u64, u64)> {
        if self.track_offset != 0 || self.user_data_offset != 0 || part_ref != 0
            || self.meta_part_ref != u16::MAX || self.vat_part_ref != u16::MAX || fe[27] != 5
        {
            return None;
        }
        let (flags, size, ea_offset, ad_offset, base) = Self::fe_layout(fe);
        if flags & 7 != 0 || le32(fe, ad_offset) != 8 || !(0x4000_0000..=0xFFFF_FFFF).contains(&size) {
            return None;
        }
        let start = base.checked_add(le32(fe, ea_offset) as usize)?;
        let descriptor = fe.get(start..start.checked_add(8)?)?;
        if u64::from(le32(descriptor, 0)) != size {
            return None;
        }
        let lbn = u64::from(le32(descriptor, 4));
        if lbn + size.div_ceil(SECTOR_LOGICAL) > self.partition_blocks {
            return None;
        }
        let lba = self.partition_start + lbn;
        let offset = lba * SECTOR_LOGICAL;
        if offset + size > self.file.metadata().ok()?.len() {
            return None;
        }
        // Type 3 is also how a correctly mastered file points to more
        // allocation descriptors. If one is really there, it is not an overflow.
        if le32(descriptor, 0) >> 30 == 3 && alloc_extent_tag_at(&self.file, offset) {
            return None;
        }

        let iso = ISO9660::new(self.file.try_clone().ok()?).ok()?;
        let entry = iso.open(path).ok()??;
        let header = entry.header();
        if !matches!(&entry, DirectoryEntry::File(_)) || header.file_flags.bits() & 0x80 != 0
            || header.extended_attribute_record_length != 0 || header.file_unit_size != 0
            || header.interleave_gap_size != 0 || u64::from(header.extent_loc) != lba
            || u64::from(header.extent_length) != size
        {
            return None;
        }
        Some((offset, size))
    }

    pub(crate) fn copy_file_to(&mut self, file_path: &str, dest: &mut dyn Write) -> Result<(), String> {
        let (lbn, part_ref) = self.resolve(file_path)?;
        let fe = self.read_sector_for_part(lbn as u64, part_ref)?;
        let tag = tag_id(&fe);
        if tag != TAG_FILE_ENTRY && tag != TAG_EXT_FILE_ENTRY {
            return Err(format!("UDF: '{file_path}' is not a file entry"));
        }

        if let Some((offset, size)) = self.oversized_bridge_extent(file_path, &fe, part_ref) {
            self.file.seek(SeekFrom::Start(offset)).map_err(|e| format!("UDF seek: {e}"))?;
            let copied = io::copy(&mut (&mut self.file).take(size), dest).map_err(|e| format!("UDF copy: {e}"))?;
            if copied != size {
                return Err(format!("UDF: image ended after {copied} of {size} file bytes"));
            }
            return Ok(());
        }
        self.copy_alloc_to_file(&fe, part_ref, dest)
    }

}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio_export::TempDir;
    use std::fs::OpenOptions;

    const BLOCK_SIZE: usize = SECTOR_LOGICAL as usize;
    const PARTITION_START: usize = 270;
    const FIRST_CONTINUATION: u32 = 3;
    const SECOND_CONTINUATION: u32 = 4;
    const FIRST_DATA: u32 = 5;
    const SECOND_DATA: u32 = 6;

    fn descriptor(kind: u32, length: u32, lbn: u32) -> [u8; 16] {
        let mut descriptor = [0; 16];
        descriptor[..4].copy_from_slice(&((kind << 30) | length).to_le_bytes());
        descriptor[4..8].copy_from_slice(&lbn.to_le_bytes());
        descriptor
    }

    fn write_descriptors(block: &mut [u8], long: bool, descriptors: &[[u8; 16]]) -> u32 {
        let size = if long { 16 } else { 8 };
        for (slot, descriptor) in block.chunks_exact_mut(size).zip(descriptors) {
            slot.copy_from_slice(&descriptor[..size]);
        }
        (size * descriptors.len()) as u32
    }

    fn write_image(
        path: &Path,
        long: bool,
        file_size: u64,
        file_descriptors: &[[u8; 16]],
        continuation_descriptors: &[&[[u8; 16]]],
    ) {
        let mut image = vec![0; (PARTITION_START + 7) * BLOCK_SIZE];
        let mut blocks: Vec<_> = image.chunks_exact_mut(BLOCK_SIZE).collect();
        blocks[256][0..2].copy_from_slice(&TAG_AVDP.to_le_bytes());
        blocks[256][4] = TAG_AVDP as u8;
        blocks[256][16..20].copy_from_slice(&(3 * BLOCK_SIZE as u32).to_le_bytes());
        blocks[256][20..24].copy_from_slice(&257u32.to_le_bytes());
        blocks[257][0..2].copy_from_slice(&TAG_PD.to_le_bytes());
        blocks[257][188..192].copy_from_slice(&(PARTITION_START as u32).to_le_bytes());
        blocks[257][192..196].copy_from_slice(&7u32.to_le_bytes());
        blocks[258][0..2].copy_from_slice(&TAG_LVD.to_le_bytes());
        blocks[259][0..2].copy_from_slice(&TAG_TERM.to_le_bytes());
        blocks[PARTITION_START][0..2].copy_from_slice(&TAG_FSD.to_le_bytes());
        blocks[PARTITION_START][404..408].copy_from_slice(&1u32.to_le_bytes());

        // Embed the root directory's single entry in its file entry.
        let root = &mut blocks[PARTITION_START + 1];
        root[0..2].copy_from_slice(&TAG_FILE_ENTRY.to_le_bytes());
        root[34] = 3;
        root[56..64].copy_from_slice(&48u64.to_le_bytes());
        root[172..176].copy_from_slice(&48u32.to_le_bytes());
        let fid = &mut root[176..224];
        fid[0..2].copy_from_slice(&TAG_FID.to_le_bytes());
        fid[19] = 8;
        fid[24..28].copy_from_slice(&2u32.to_le_bytes());
        fid[38..46].copy_from_slice(b"\x08BIG.BIN");

        let entry = &mut blocks[PARTITION_START + 2];
        let (tag, ad_start) = if long { (TAG_EXT_FILE_ENTRY, 216) } else { (TAG_FILE_ENTRY, 176) };
        entry[0..2].copy_from_slice(&tag.to_le_bytes());
        entry[27] = 5;
        entry[34] = u8::from(long);
        entry[56..64].copy_from_slice(&file_size.to_le_bytes());
        let length = write_descriptors(&mut entry[ad_start..], long, file_descriptors);
        entry[ad_start - 4..ad_start].copy_from_slice(&length.to_le_bytes());

        for (offset, descriptors) in continuation_descriptors.iter().enumerate() {
            let block = &mut blocks[PARTITION_START + FIRST_CONTINUATION as usize + offset];
            block[0..2].copy_from_slice(&TAG_ALLOC_EXTENT.to_le_bytes());
            let length = write_descriptors(&mut block[ALLOC_EXTENT_HEADER..], long, descriptors);
            block[20..24].copy_from_slice(&length.to_le_bytes());
        }
        blocks[PARTITION_START + FIRST_DATA as usize].fill(0xa5);
        blocks[PARTITION_START + SECOND_DATA as usize].fill(0x5a);
        std::fs::write(path, image).unwrap();
    }

    fn extract(image: &Path, output: &Path) -> Result<(), String> {
        crate::extract_single_file(
            image.to_string_lossy().into_owned(),
            "/BIG.BIN".into(),
            output.to_string_lossy().into_owned(),
            Some("UDF".into()),
        )
    }

    const ROOT: usize = (PARTITION_START + 1) * BLOCK_SIZE;
    const FID: usize = ROOT + 176;

    // An image with one small file, changed by `damage`.
    fn damaged(damage: impl FnOnce(&mut [u8])) -> (TempDir, std::path::PathBuf) {
        let temp = TempDir::create(&std::env::temp_dir()).unwrap();
        let iso = temp.0.join("disc.iso");
        write_image(&iso, false, 4, &[descriptor(0, 4, FIRST_DATA)], &[]);
        let mut image = std::fs::read(&iso).unwrap();
        damage(&mut image);
        std::fs::write(&iso, image).unwrap();
        (temp, iso)
    }

    fn names(iso: &Path) -> (Vec<String>, bool) {
        let mut udf = UdfFs::new(File::open(iso).unwrap(), 0, 0).unwrap();
        let (list, damage) = listing::watch(|| udf.list_directory("/").unwrap());
        (list.into_iter().map(|e| e.name).collect(), damage.is_some())
    }

    #[test]
    fn a_deleted_file_never_stands_in_for_the_current_one() {
        let (temp, iso) = damaged(|image| {
            // An erased entry with the same name, ahead of the real one.
            image.copy_within(FID..FID + 48, FID + 48);
            image[FID + 18] = 4;
            image[FID + 24..FID + 28].copy_from_slice(&1u32.to_le_bytes());
            image[ROOT + 56..ROOT + 64].copy_from_slice(&96u64.to_le_bytes());
            image[ROOT + 172..ROOT + 176].copy_from_slice(&96u32.to_le_bytes());
        });
        assert_eq!(names(&iso), (vec!["BIG (deleted).BIN".into(), "BIG.BIN".into()], false));
        let output = temp.0.join("output.bin");
        extract(&iso, &output).unwrap();
        assert_eq!(std::fs::read(&output).unwrap(), [0xa5; 4]);
    }

    #[test]
    fn entries_after_a_damaged_one_are_still_found() {
        let (_temp, iso) = damaged(|image| {
            image.copy_within(FID..FID + 48, FID + 48);
            let tag = &mut image[FID + 48..FID + 64];
            tag[4] = 0;
            tag[4] = tag.iter().fold(0u8, |sum, &b| sum.wrapping_add(b));
            image[FID..FID + 48].fill(0x77);
            image[ROOT + 56..ROOT + 64].copy_from_slice(&96u64.to_le_bytes());
            image[ROOT + 172..ROOT + 176].copy_from_slice(&96u32.to_le_bytes());
        });
        assert_eq!(names(&iso), (vec!["BIG.BIN".into()], true));
    }

    #[test]
    fn the_reserve_volume_descriptors_are_used_when_the_main_ones_are_damaged() {
        let (_temp, iso) = damaged(|image| {
            image.copy_within(257 * BLOCK_SIZE..260 * BLOCK_SIZE, 261 * BLOCK_SIZE);
            image[257 * BLOCK_SIZE..260 * BLOCK_SIZE].fill(0);
            let anchor = &mut image[256 * BLOCK_SIZE..];
            anchor[24..28].copy_from_slice(&(3 * BLOCK_SIZE as u32).to_le_bytes());
            anchor[28..32].copy_from_slice(&261u32.to_le_bytes());
        });
        assert_eq!(names(&iso).0, ["BIG.BIN"]);
    }

    #[test]
    fn extracts_udf_file_from_chained_descriptors() {
        let temp = TempDir::create(&std::env::temp_dir()).unwrap();
        let iso = temp.0.join("chained.iso");
        let output = temp.0.join("output.bin");
        let first = [descriptor(3, BLOCK_SIZE as u32, FIRST_CONTINUATION)];
        let continuation = [
            descriptor(0, BLOCK_SIZE as u32, FIRST_DATA),
            descriptor(1, BLOCK_SIZE as u32, FIRST_DATA),
            descriptor(3, BLOCK_SIZE as u32, SECOND_CONTINUATION),
        ];
        let tail = [descriptor(2, BLOCK_SIZE as u32, 0), descriptor(0, BLOCK_SIZE as u32, SECOND_DATA)];
        let mut expected = vec![0xa5; BLOCK_SIZE];
        expected.resize(3 * BLOCK_SIZE, 0);
        expected.extend_from_slice(&[0x5a; 13]);

        for long in [false, true] {
            write_image(&iso, long, expected.len() as u64, &first, &[&continuation, &tail]);
            extract(&iso, &output).unwrap();
            assert_eq!(std::fs::read(&output).unwrap(), expected);
        }
    }

    #[test]
    fn files_over_four_gibibytes_list_their_real_size() {
        let temp = TempDir::create(&std::env::temp_dir()).unwrap();
        let iso = temp.0.join("large.iso");
        write_image(&iso, false, 4_620_158_976, &[descriptor(0, BLOCK_SIZE as u32, FIRST_DATA)], &[]);
        let mut fs = UdfFs::new(File::open(&iso).unwrap(), 0, 0).unwrap();
        assert_eq!(fs.list_directory("/").unwrap()[0].size_bytes, 4_620_158_976);
    }

    #[test]
    fn incomplete_or_cyclic_udf_chain_does_not_replace_output() {
        let temp = TempDir::create(&std::env::temp_dir()).unwrap();
        let iso = temp.0.join("incomplete.iso");
        let output = temp.0.join("output.bin");
        let first = [descriptor(3, BLOCK_SIZE as u32, FIRST_CONTINUATION)];
        let data = descriptor(0, BLOCK_SIZE as u32, FIRST_DATA);
        std::fs::write(&output, b"existing output").unwrap();

        write_image(&iso, false, (2 * BLOCK_SIZE) as u64, &first, &[&[data]]);
        assert!(extract(&iso, &output).unwrap_err().contains("cover 2048 of 4096 file bytes"));
        assert_eq!(std::fs::read(&output).unwrap(), b"existing output");

        write_image(&iso, false, (2 * BLOCK_SIZE) as u64, &first, &[&[data, first[0]]]);
        assert!(extract(&iso, &output).unwrap_err().contains("allocation extent loop"));
        assert_eq!(std::fs::read(&output).unwrap(), b"existing output");
    }

    fn iso_record(name: &[u8], lba: u32, size: u32, flags: u8) -> Vec<u8> {
        let mut record = vec![0; (33 + name.len()).next_multiple_of(2)];
        record[0] = record.len() as u8;
        record[2..6].copy_from_slice(&lba.to_le_bytes());
        record[6..10].copy_from_slice(&lba.to_be_bytes());
        record[10..14].copy_from_slice(&size.to_le_bytes());
        record[14..18].copy_from_slice(&size.to_be_bytes());
        record[18..25].copy_from_slice(&[104, 2, 13, 0, 0, 0, 0]);
        record[25] = flags;
        record[28] = 1;
        record[31] = 1;
        record[32] = name.len() as u8;
        record[33..33 + name.len()].copy_from_slice(name);
        record
    }

    #[test]
    fn oversized_udf_bridge_extent_requires_matching_contiguous_iso_record() {
        // The overflowed length can land in any extent type: 1 and 2 read as
        // unrecorded extents, 3 as a pointer to more allocation descriptors.
        for kind in 1..=3 {
            oversized_bridge_extent_case(kind);
        }
    }

    fn oversized_bridge_extent_case(kind: u32) {
        let file_size: u32 = (kind << 30) + 13;
        let rejected = if kind == 3 { "invalid allocation extent length 13" } else { "cover 13 of" };
        const ROOT_LBA: u32 = 24;
        let temp = TempDir::create(&std::env::temp_dir()).unwrap();
        let image = temp.0.join("bridge.iso");
        let output = temp.0.join("output.bin");
        let lba = PARTITION_START as u32 + FIRST_DATA;
        let offset = u64::from(lba) * SECTOR_LOGICAL;
        write_image(&image, false, u64::from(file_size), &[descriptor(kind, 13, FIRST_DATA)], &[]);
        let mut file = OpenOptions::new().write(true).open(&image).unwrap();
        let size_blocks = u64::from(file_size).div_ceil(SECTOR_LOGICAL);
        file.set_len(offset + size_blocks * SECTOR_LOGICAL).unwrap();
        file.seek(SeekFrom::Start(257 * SECTOR_LOGICAL + 192)).unwrap();
        let partition_blocks = FIRST_DATA + size_blocks as u32;
        file.write_all(&partition_blocks.to_le_bytes()).unwrap();

        let fixture = include_bytes!("../crates/iso9660/test.iso");
        let mut descriptors = fixture[16 * BLOCK_SIZE..18 * BLOCK_SIZE].to_vec();
        let volume_blocks = lba + size_blocks as u32;
        descriptors[80..84].copy_from_slice(&volume_blocks.to_le_bytes());
        descriptors[84..88].copy_from_slice(&volume_blocks.to_be_bytes());
        let root = iso_record(&[0], ROOT_LBA, BLOCK_SIZE as u32, 2);
        descriptors[156..156 + root.len()].copy_from_slice(&root);
        file.seek(SeekFrom::Start(16 * SECTOR_LOGICAL)).unwrap();
        file.write_all(&descriptors).unwrap();

        let mut records = root;
        records.extend(iso_record(&[1], ROOT_LBA, BLOCK_SIZE as u32, 2));
        file.seek(SeekFrom::Start(u64::from(ROOT_LBA) * SECTOR_LOGICAL)).unwrap();
        file.write_all(&records).unwrap();
        let record_start = u64::from(ROOT_LBA) * SECTOR_LOGICAL + records.len() as u64;
        std::fs::write(&output, b"existing output").unwrap();
        for (iso_lba, size, flags) in [(lba + 1, file_size, 0), (lba, file_size - 1, 0), (lba, file_size, 0x80)] {
            file.seek(SeekFrom::Start(record_start)).unwrap();
            file.write_all(&iso_record(b"BIG.BIN;1", iso_lba, size, flags)).unwrap();
            assert!(extract(&image, &output).unwrap_err().contains(rejected));
            assert_eq!(std::fs::read(&output).unwrap(), b"existing output");
        }
        file.seek(SeekFrom::Start(record_start)).unwrap();
        file.write_all(&iso_record(b"BIG.BIN;1", lba, file_size, 0)).unwrap();

        if kind == 3 {
            // A real allocation extent descriptor at the target makes the
            // type-3 extent a genuine pointer, even with a matching ISO record.
            let mut tag = [0u8; 16];
            tag[..2].copy_from_slice(&TAG_ALLOC_EXTENT.to_le_bytes());
            tag[2] = 2;
            tag[12..16].copy_from_slice(&FIRST_DATA.to_le_bytes());
            tag[4] = tag.iter().fold(0u8, |sum, &b| sum.wrapping_add(b));
            file.seek(SeekFrom::Start(offset)).unwrap();
            file.write_all(&tag).unwrap();
            assert!(extract(&image, &output).unwrap_err().contains(rejected));
            assert_eq!(std::fs::read(&output).unwrap(), b"existing output");
            file.seek(SeekFrom::Start(offset)).unwrap();
            file.write_all(&[0xa5; 16]).unwrap();
        }

        // Inspect the normal streaming entry point without copying a GiB of
        // sparse fixture data in CI.
        struct CheckPrefix;
        impl Write for CheckPrefix {
            fn write(&mut self, data: &[u8]) -> io::Result<usize> {
                assert_eq!(data[..32], [0xa5; 32]);
                Err(io::Error::other("verified file data"))
            }
            fn flush(&mut self) -> io::Result<()> { Ok(()) }
        }
        let err = crate::dispatch_single_file(
            image.to_string_lossy().into_owned(), "/big.bin".into(), Some("UDF".into()),
            &mut crate::entry_tools::Output::Stream(&mut CheckPrefix),
        ).unwrap_err();
        assert!(err.contains("verified file data"), "{err}");

        file.set_len(offset + u64::from(file_size) - 1).unwrap();
        assert!(extract(&image, &output).unwrap_err().contains(rejected));
        assert_eq!(std::fs::read(&output).unwrap(), b"existing output");
    }

    #[test]
    #[ignore = "requires the Rainbow Six 3 (Europe) ISO via DX_IMG and scratch directory via DX_SCRATCH"]
    fn udf_bridge_real_disc() {
        use sha2::{Digest, Sha256};

        // Reference lengths and SHA-256 from 7-Zip's independent ISO 9660 view.
        let files = [
            ("vokes0_p.img", 1_383_759_888, "68cbc8e2d1ca7e2b17940b1f3a08f83342e1170566e019b17a1e86f648afba78"),
            ("vokes1_p.img", 1_175_478_416, "e3ba6bb01100775a77d02866d99fc19e191aa665d6249ae7e63ca61b70443962"),
            ("vokes2_p.img", 1_446_644_096, "9ab31a6db18326d296a9bac88dd370c043fd5e51735960438d71e423a8838cad"),
        ];
        let image = std::env::var("DX_IMG").unwrap();
        let scratch = std::env::var_os("DX_SCRATCH").unwrap();
        let output = TempDir::create(Path::new(&scratch)).unwrap();
        let verify = |path: &Path, size, sha256| {
            let mut digest = Sha256::new();
            assert_eq!(io::copy(&mut File::open(path).unwrap(), &mut digest).unwrap(), size);
            assert_eq!(format!("{:x}", digest.finalize()), sha256);
            println!("{}: {size} bytes, SHA-256 {sha256}", path.file_name().unwrap().to_string_lossy());
        };

        let (name, size, sha256) = files[0];
        let single = output.0.join("single.img");
        crate::extract_single_file(image.clone(), format!("/{name}"), single.to_string_lossy().into_owned(), Some("UDF 1.02".into())).unwrap();
        verify(&single, size, sha256);

        let fs = UdfFs::new(File::open(image).unwrap(), 0, 0).unwrap();
        let tree = output.0.join("tree");
        crate::extract_dir_tree(fs, &mut Default::default(), "/", &tree.to_string_lossy()).unwrap();
        for (name, size, sha256) in files {
            verify(&tree.join(name), size, sha256);
        }
    }

    #[test]
    #[ignore = "requires The Operative: No One Lives Forever (Europe) PS2 ISO via DX_IMG and scratch directory via DX_SCRATCH"]
    fn udf_bridge_real_disc_type3_overflow() {
        use sha2::{Digest, Sha256};

        // 3.66 GiB, so the overflowed length reads as a type-3 extent. Reference
        // SHA-256 from 7-Zip's ISO 9660 view and from a direct read of the extent.
        const NAME: &str = "LITH_PS2.REZ";
        const SIZE: u64 = 3_930_056_704;
        const SHA256: &str = "1e6c026f2059c61042e91918127c10d30b513a79b9ccfa31e7dbda662c1d9661";
        let image = std::env::var("DX_IMG").unwrap();
        let scratch = std::env::var_os("DX_SCRATCH").unwrap();
        let output = TempDir::create(Path::new(&scratch)).unwrap();
        let verify = |path: &Path| {
            let mut digest = Sha256::new();
            assert_eq!(io::copy(&mut File::open(path).unwrap(), &mut digest).unwrap(), SIZE);
            assert_eq!(format!("{:x}", digest.finalize()), SHA256);
            println!("{}: {SIZE} bytes, SHA-256 {SHA256}", path.display());
        };

        let single = output.0.join("single.rez");
        crate::extract_single_file(image.clone(), format!("/{NAME}"), single.to_string_lossy().into_owned(), Some("UDF 1.02".into())).unwrap();
        verify(&single);
        std::fs::remove_file(&single).unwrap();

        let fs = UdfFs::new(File::open(image).unwrap(), 0, 0).unwrap();
        let tree = output.0.join("tree");
        crate::extract_dir_tree(fs, &mut Default::default(), "/", &tree.to_string_lossy()).unwrap();
        verify(&tree.join(NAME));
    }
}
