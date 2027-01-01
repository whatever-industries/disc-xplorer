use std::collections::HashSet;
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use crate::{listing, DataTrack, DiscEntry};
use iso9660::{DirectoryEntry, ISO9660};

const SECTOR_LOGICAL: u64 = 2048;

const TAG_AVDP: u16 = 2;
const TAG_PD: u16 = 5;
const TAG_LVD: u16 = 6;
const TAG_TERM: u16 = 8;
const TAG_LVID: u16 = 9;
const TAG_FSD: u16 = 256;
const TAG_FID: u16 = 257;
const TAG_ALLOC_EXTENT: u16 = 258;
const TAG_INDIRECT_ENTRY: u16 = 259;
const TAG_TERMINAL_ENTRY: u16 = 260;
const TAG_FILE_ENTRY: u16 = 261;
const TAG_EXT_FILE_ENTRY: u16 = 266;
const ALLOC_EXTENT_HEADER: usize = 24;

const FILE_TYPE_VAT: u8 = 248;

// Limits that only a damaged disc reaches.
const MAX_BAD_SECTORS: u32 = 16;
const MAX_DIRECTORY: usize = 256 * 1024 * 1024;
const MAX_ICB_REVISIONS: u32 = 1024;
const MAX_DESCRIPTOR_SECTORS: u64 = 1024;

type Extent = (Option<(u64, u16)>, u64);

// UDF 1.50 §2.2.11: the original packet is partition-relative but
// its replacement is an absolute disc address.
struct SparingTable {
    part_ref: u16,
    packet: u64,
    replacements: std::collections::HashMap<u64, u64>,
}

impl SparingTable {
    fn translate(&self, part_ref: u16, lbn: u64) -> Option<u64> {
        if part_ref != self.part_ref { return None; }
        let offset = lbn % self.packet;
        self.replacements.get(&(lbn - offset)).map(|start| start + offset)
    }
}

// UDF 2.60 §2.2.13. The two metadata files can have different allocation
// chains. Their block numbers agree within the files, not on the medium.
#[derive(Default)]
struct MetadataFile {
    // Exclusive end in the file, start in the backing partition (None for a hole).
    runs: Vec<(u64, Option<u64>)>,
}

impl MetadataFile {
    fn block(&self, lbn: u64) -> Option<u64> {
        let i = self.runs.partition_point(|&(end, _)| end <= lbn);
        let (_, start) = *self.runs.get(i)?;
        let offset = if i == 0 { 0 } else { self.runs[i - 1].0 };
        Some(start? + (lbn - offset))
    }
}

pub struct UdfFs {
    file: File,
    track: DataTrack,
    read_limit: u64,
    partition_start: u64,
    partition_blocks: u64,
    pub volume_name: String,
    pub udf_version: String,
    root_icb_lbn: u32,
    root_icb_part_ref: u16,
    metadata: MetadataFile,
    mirror: MetadataFile,
    meta_part_ref: u16, // u16::MAX = no metadata partition
    // Virtual Allocation Table (UDF 1.50 and later): vat[virtual_lbn] = physical_lbn in partition.
    vat: Vec<u32>,
    vat_part_ref: u16, // u16::MAX = no VAT
    sparing: Option<SparingTable>,
}

fn tag_valid(block: &[u8]) -> bool {
    let checksum = block[..16].iter().enumerate()
        .filter(|&(i, _)| i != 4)
        .fold(0u8, |sum, (_, &b)| sum.wrapping_add(b));
    checksum == block[4]
}

fn descriptor_valid(block: &[u8], size: usize) -> bool {
    let end = 16 + usize::from(le16(block, 10));
    end == size && end <= block.len() && tag_valid(block)
        && crate::crc16_ccitt(&block[16..end]) == le16(block, 8)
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
    tag_id(&tag) == TAG_ALLOC_EXTENT && tag_valid(&tag)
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

pub(super) fn version(track: &DataTrack) -> Option<String> {
    UdfFs::probe(track).map(|result| match result {
        Ok(fs) => fs.udf_version,
        Err(_) => "UDF".into(),
    })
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

// The partition can span the full capacity of a partly recorded CD-R.
// Estimate the exclusive recorded end only when the drive reports no size.
fn recorded_end(mut low: u64, mut end: u64, mut readable: impl FnMut(u64) -> bool) -> u64 {
    if low < end && readable(end - 1) { return end; }
    while low < end {
        let mid = low + (end - low) / 2;
        // A scratch in the recorded area can fail just like a blank sector.
        // Confirm a miss nearby and beyond a short damaged run. The partition
        // length is a u32, so this costs at most 1 + 3 * 32 probes.
        let probes = [mid, mid + 1, mid + u64::from(MAX_BAD_SECTORS)];
        if let Some(lba) = probes.into_iter().find(|&lba| lba < end && readable(lba)) {
            low = lba + 1;
        } else {
            end = mid;
        }
    }
    end
}

impl UdfFs {
    // Detection and opening must try the same anchors. A damaged primary
    // still identifies a UDF volume, but accept a backup only if its location,
    // checksum, CRC and descriptor chain agree. AVDP 512 is a last resort for
    // an open sequential session (UDF 2.60 §6.11.2).
    pub(super) fn probe(track: &DataTrack) -> Option<Result<Self, String>> {
        let mut file = File::open(&track.bin_path).ok()?;
        // Block devices can report zero via stat. Reads below always seek
        // absolutely, so asking the device for its end position is safe.
        let len = file.seek(SeekFrom::End(0)).ok();
        Self::probe_file(track, file, len)
    }

    fn probe_file(track: &DataTrack, mut file: File, len: Option<u64>) -> Option<Result<Self, String>> {
        if track.user_data_offset.checked_add(SECTOR_LOGICAL)? > track.stride
            || (track.descramble && track.user_data_offset + SECTOR_LOGICAL > crate::RAW_SECTOR_SIZE)
        {
            return None;
        }
        let mut track = track.clone();
        if let Some(bytes) = len.filter(|&n| n != 0) {
            let available = bytes.checked_sub(track.track_offset)? / track.stride;
            if available == 0 { return None; }
            if track.sector_count == 0 || track.sector_count > available {
                track.sector_count = available;
            }
        }
        // The UDF reader uses track-relative sectors, even in a raw BIN.
        track.lba_offset = 0;
        let last = track.sector_count.checked_sub(1);
        // Keep an unknown recorded length distinct from the maximum safe
        // byte offset. Never search for a backup at an invented track end.
        let read_limit = if last.is_none() {
            (u64::MAX - track.track_offset) / track.stride
        } else {
            track.sector_count
        };
        let mut primary = None;
        let mut have_anchor = false;
        let anchors = [Some(256), last.and_then(|n| n.checked_sub(256)), last, Some(512)];
        for (index, lba) in anchors.into_iter().enumerate() {
            let Some(lba) = lba else { continue };
            if lba >= read_limit || (index == 3 && have_anchor) { continue; }
            let Some(anchor) = crate::read_track_logical(&mut file, &track, lba) else { continue };
            if tag_id(&anchor) != TAG_AVDP || !tag_valid(&anchor) { continue; }
            // Some PS2 mastering tools include the padding through the end
            // of the sector in the CRC, instead of stopping at byte 512.
            let valid = descriptor_valid(&anchor, 512) || descriptor_valid(&anchor, anchor.len());
            if lba != 256 && (!valid || u64::from(le32(&anchor, 12)) != lba) {
                continue;
            }
            have_anchor |= valid;
            // Keep the old tolerance for a nonstandard primary tag location
            // or CRC, but prefer a sound backup over a damaged primary.
            let mut fs = Self {
                file: file.try_clone().ok()?,
                track: track.clone(),
                read_limit,
                partition_start: 0,
                partition_blocks: 0,
                volume_name: String::new(),
                udf_version: "UDF".into(),
                root_icb_lbn: 0,
                root_icb_part_ref: 0,
                metadata: MetadataFile::default(),
                mirror: MetadataFile::default(),
                meta_part_ref: u16::MAX,
                vat: Vec::new(),
                vat_part_ref: u16::MAX,
                sparing: None,
            };
            let result = fs.init(&anchor).and_then(|()| {
                if lba != 256 {
                    fs.read_file_entry(fs.root_icb_lbn, fs.root_icb_part_ref)?;
                }
                Ok(fs)
            });
            if valid && result.is_ok() { return Some(result); }
            if lba == 256 { primary = Some(result); }
        }
        primary
    }

    fn phys(&mut self, lba: u64) -> Result<[u8; 2048], String> {
        if lba >= self.read_limit {
            return Err(format!("UDF: sector {lba} outside track"));
        }
        crate::read_track_logical(&mut self.file, &self.track, lba)
            .ok_or_else(|| format!("UDF: cannot read sector {lba}"))
    }

    fn logical(&mut self, lbn: u64) -> Result<[u8; 2048], String> {
        self.phys(self.partition_start + lbn)
    }

    // Both the metadata ICB and its extents use the underlying physical
    // or sparable partition, independent of the order of partition maps.
    fn metadata_sector(&mut self, lbn: u64) -> Result<[u8; 2048], String> {
        if let Some(table) = &self.sparing {
            if let Some(sector) = table.translate(table.part_ref, lbn) {
                return self.phys(sector);
            }
        }
        self.logical(lbn)
    }

    fn is_metadata(&self, part_ref: u16) -> bool {
        self.meta_part_ref != u16::MAX && part_ref == self.meta_part_ref
    }

    // Check the expected descriptor and its logical address before accepting
    // either copy. A readable sector can contain stale or silently damaged data.
    fn valid_descriptor(sec: &[u8; 2048], lbn: u64, expected: u16) -> bool {
        let tag = tag_id(sec);
        if u64::from(le32(sec, 12)) != lbn
            || !(tag == expected || (expected == TAG_FILE_ENTRY && tag == TAG_EXT_FILE_ENTRY))
        {
            return false;
        }
        let size = match tag {
            TAG_FSD | TAG_TERM => 512,
            TAG_INDIRECT_ENTRY => 52,
            TAG_TERMINAL_ENTRY => 36,
            TAG_FILE_ENTRY | TAG_EXT_FILE_ENTRY => {
                let (_, _, ea, ad, base) = Self::fe_layout(sec);
                base.saturating_add(le32(sec, ea) as usize).saturating_add(le32(sec, ad) as usize)
            }
            TAG_ALLOC_EXTENT => {
                // UDF §2.3.11 allows the CRC to cover the header alone.
                if descriptor_valid(sec, ALLOC_EXTENT_HEADER) { return true; }
                ALLOC_EXTENT_HEADER.saturating_add(le32(sec, 20) as usize)
            }
            _ => return false,
        };
        descriptor_valid(sec, size)
    }

    fn read_metadata(&mut self, lbn: u64, expected: Option<u16>) -> Result<[u8; 2048], String> {
        let primary = self.metadata.block(lbn);
        let mirror = self.mirror.block(lbn).filter(|&block| Some(block) != primary);
        for block in [primary, mirror].into_iter().flatten() {
            if let Ok(sec) = self.metadata_sector(block) {
                if expected.is_none_or(|tag| Self::valid_descriptor(&sec, lbn, tag)) {
                    return Ok(sec);
                }
            }
        }
        Err(format!("UDF: damaged or unmapped metadata block {lbn}"))
    }

    fn read_descriptor(&mut self, lbn: u64, part_ref: u16, expected: u16) -> Result<[u8; 2048], String> {
        if self.is_metadata(part_ref) {
            return self.read_metadata(lbn, Some(expected));
        }
        self.read_sector_for_part(lbn, part_ref)
    }

    // UDF §6.6. The FID always names the first ICB. In strategy 4096 each
    // revision occupies two blocks, a direct entry and a slot for its link.
    // Keep the original address for directory identity, but use the last
    // revision for both path lookup and file data.
    fn read_file_entry(&mut self, icb: u32, part_ref: u16) -> Result<[u8; 2048], String> {
        let mut lbn = u64::from(icb);
        let mut fe = self.read_descriptor(lbn, part_ref, TAG_FILE_ENTRY)?;
        if !matches!(tag_id(&fe), TAG_FILE_ENTRY | TAG_EXT_FILE_ENTRY) {
            return Err(format!("UDF: LBN {icb} has tag {}, expected file entry", tag_id(&fe)));
        }
        if le16(&fe, 20) != 4096 { return Ok(fe); }

        let identity = |entry: &[u8; 2048]| {
            let uid = if tag_id(entry) == TAG_EXT_FILE_ENTRY { 200 } else { 160 };
            (entry[27], le64(entry, uid))
        };
        let original = identity(&fe);
        // The count of preceding direct entries must increase at every hop.
        // This rejects cycles without allocating a visited set.
        for prior in 0..MAX_ICB_REVISIONS {
            if !Self::valid_descriptor(&fe, lbn, TAG_FILE_ENTRY)
                || !Self::valid_revision_tag(&fe, prior)
                || identity(&fe) != original || lbn + 1 >= self.partition_blocks
            {
                return Err(format!("UDF: invalid file revision at block {lbn}"));
            }
            let link = self.read_sector_for_part(lbn + 1, part_ref)?;
            if Self::icb_end(&link, lbn + 1) { return Ok(fe); }
            // A long_ad must name a recorded pair in the same partition.
            let next = u64::from(le32(&link, 40));
            if !Self::valid_descriptor(&link, lbn + 1, TAG_INDIRECT_ENTRY)
                || !Self::valid_revision_tag(&link, prior + 1) || link[27] != 3
                || u64::from(le32(&link, 36)) != 2 * SECTOR_LOGICAL
                || le16(&link, 44) != part_ref || next + 1 >= self.partition_blocks
            {
                return Err(format!("UDF: invalid indirect entry at block {}", lbn + 1));
            }
            let revision = self.read_sector_for_part(next, part_ref)?;
            if Self::icb_end(&revision, next) { return Ok(fe); }
            fe = revision;
            lbn = next;
        }
        Err(format!("UDF: too many file revisions at block {icb}"))
    }

    fn valid_revision_tag(entry: &[u8; 2048], prior: u32) -> bool {
        le32(entry, 16) == prior && le16(entry, 20) == 4096
            && le16(entry, 22) == 1 && le16(entry, 24) == 2
    }

    // An unrecorded slot (zero-filled in images) or a terminal entry can
    // end either side of a link. A read failure must never imply a blank.
    fn icb_end(entry: &[u8; 2048], lbn: u64) -> bool {
        entry.iter().all(|&b| b == 0)
            || (Self::valid_descriptor(entry, lbn, TAG_TERMINAL_ENTRY) && entry[27] == 11)
    }

    fn read_sector_for_part(&mut self, lbn: u64, part_ref: u16) -> Result<[u8; 2048], String> {
        if self.vat_part_ref != u16::MAX && part_ref == self.vat_part_ref {
            let physical = self.vat.get(lbn as usize).copied()
                .filter(|&block| block != u32::MAX && u64::from(block) < self.partition_blocks)
                .ok_or_else(|| format!("UDF: unmapped virtual block {lbn}"))?;
            return self.logical(u64::from(physical));
        }
        if self.is_metadata(part_ref) {
            return self.read_metadata(lbn, None);
        }
        if let Some(table) = &self.sparing {
            if let Some(sector) = table.translate(part_ref, lbn) {
                return self.phys(sector);
            }
        }
        self.logical(lbn)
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

    // FIDs can cross a sector boundary and several can share one sector.
    // Validate whole records, retaining good primary names even when another
    // record in the same sector needs the mirror.
    fn recover_directory(&mut self, data: &mut [u8], blocks: &[(usize, u64)]) {
        fn fid_size(bytes: &[u8]) -> Option<usize> {
            if bytes.len() < 38 || tag_id(bytes) != TAG_FID { return None; }
            Some((38 + le16(bytes, 36) as usize + bytes[19] as usize).next_multiple_of(4))
        }
        fn valid(bytes: &[u8], lbn: u64) -> Option<usize> {
            let size = fid_size(bytes)?;
            (u64::from(le32(bytes, 12)) == lbn && descriptor_valid(bytes, size)).then_some(size)
        }

        let mut pos = 0;
        let mut spare = Vec::new();
        let mut cached = None;
        let mut gap = false;
        let length = data.len();
        let block_end = |i: usize| blocks.get(i + 1).map_or(length, |&(offset, _)| offset);
        while pos < data.len() {
            let i = blocks.partition_point(|&(start, _)| start <= pos) - 1;
            let (_, lbn) = blocks[i];
            let mut size = valid(&data[pos..], lbn);
            if size.is_none() {
                spare.clear();
                for (j, &(offset, block)) in blocks.iter().enumerate().skip(i) {
                    let Some(addr) = self.mirror.block(block) else { break };
                    if cached.as_ref().is_none_or(|&(prev, _)| prev != addr) {
                        let Ok(sec) = self.metadata_sector(addr) else { break };
                        cached = Some((addr, sec));
                    }
                    if let Some((_, sec)) = &cached {
                        spare.extend_from_slice(&sec[pos.saturating_sub(offset)..block_end(j) - offset]);
                    }
                    if spare.len() >= 38 && fid_size(&spare).is_none_or(|n| spare.len() >= n) {
                        break;
                    }
                }
                size = valid(&spare, lbn);
                if let Some(n) = size {
                    data[pos..pos + n].copy_from_slice(&spare[..n]);
                } else {
                    // Only a trailing run of zeros is padding. Check each
                    // following block in both copies for surviving records.
                    let end = block_end(i);
                    if pos > 0 && data[pos..end].iter().all(|&b| b == 0)
                        && (self.mirror.runs.is_empty()
                            || spare.get(..end - pos).is_some_and(|s| s.iter().all(|&b| b == 0)))
                    {
                        pos = end;
                        gap = true;
                        continue;
                    }
                }
            }
            if gap || size.is_none() {
                listing::damaged("UDF: damaged directory in metadata partition");
            }
            let Some(size) = size else { break };
            gap = false;
            pos += size;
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
        let check_fids = extents.iter().all(|&(loc, _)| loc.is_some_and(|(_, part)| self.is_metadata(part)));
        let mut blocks = Vec::new();
        let (mut readable, mut failed) = (false, 0);
        'extents: for (location, length) in extents {
            for block in 0..length.div_ceil(SECTOR_LOGICAL) {
                let sector = match location {
                    Some((lbn, part_ref)) => {
                        if check_fids { blocks.push((out.len(), lbn + block)); }
                        self.read_sector_for_part(lbn + block, part_ref)
                    }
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
        if !blocks.is_empty() {
            self.recover_directory(&mut out, &blocks);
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
        let metadata_file = matches!(fe[27], 250 | 251);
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
                if metadata_file && (lbn >= self.partition_blocks || visited.len() >= MAX_DESCRIPTOR_SECTORS as usize) {
                    return Err("UDF: invalid metadata allocation chain".into());
                }
                if !(ALLOC_EXTENT_HEADER..=SECTOR_LOGICAL as usize).contains(&ext_len) {
                    return Err(format!("UDF: invalid allocation extent length {ext_len} at LBN {lbn}"));
                }
                if !visited.insert((extent_part_ref, lbn)) {
                    return Err(format!("UDF: allocation extent loop at LBN {lbn}"));
                }
                continuation = self.read_descriptor(lbn, extent_part_ref, TAG_ALLOC_EXTENT)?;
                if metadata_file && !Self::valid_descriptor(&continuation, lbn, TAG_ALLOC_EXTENT) {
                    return Err("UDF: damaged metadata allocation chain".into());
                }
                if tag_id(&continuation) != TAG_ALLOC_EXTENT {
                    return Err(format!("UDF: expected allocation extent descriptor at LBN {lbn}"));
                }
                let descriptor_bytes = le32(&continuation, 20) as usize;
                if descriptor_bytes > ext_len - ALLOC_EXTENT_HEADER {
                    return Err(format!("UDF: allocation descriptors extend past the extent at LBN {lbn}"));
                }
                descriptors = &continuation[ALLOC_EXTENT_HEADER..ALLOC_EXTENT_HEADER + descriptor_bytes];
            } else {
                // Metadata extents must describe whole blocks exactly. Never
                // clip an oversized mapping to make a damaged copy look valid.
                if metadata_file && (ext_type == 1 || ext_len == 0 || ext_len as u64 > remaining
                    || !(ext_len as u64).is_multiple_of(SECTOR_LOGICAL))
                {
                    return Err("UDF: invalid metadata allocation descriptor".into());
                }
                if ext_len == 0 { continue; }
                let length = (ext_len as u64).min(remaining);
                let location = (ext_type == 0).then_some((lbn, extent_part_ref));
                extents.push((location, length));
                remaining -= length;
            }
        }
        Ok(())
    }

    // UDF 1.50 §2.2.10 and UDF 2.60 §2.2.11. The file type distinguishes
    // the layouts even when the integrity descriptor is absent or stale.
    fn load_vat(&mut self, physical_ref: u16) -> Result<(), String> {
        let mut end = self.read_limit.min(self.partition_start + self.partition_blocks);
        if self.track.sector_count == 0 {
            end = recorded_end(self.partition_start, end, |sector| self.phys(sector).is_ok());
        }
        for lba in (end.saturating_sub(256).max(self.partition_start)..end).rev() {
            let Ok(fe) = self.phys(lba) else { continue };
            if !matches!(tag_id(&fe), TAG_FILE_ENTRY | TAG_EXT_FILE_ENTRY)
                || !matches!(fe[27], 0 | FILE_TYPE_VAT)
                || u64::from(le32(&fe, 12)) != lba - self.partition_start
            {
                continue;
            }
            let (_, size, ea, ad, base) = Self::fe_layout(&fe);
            let descriptor_size = base + le32(&fe, ea) as usize + le32(&fe, ad) as usize;
            if !(40..=listing::MAX_BLOCK).contains(&size) || size % 4 != 0
                || !descriptor_valid(&fe, descriptor_size)
            {
                continue;
            }
            // The VAT itself is physical. Reuse the ordinary file reader for
            // embedded data, fragmented extents and allocation continuations.
            let mut data = Vec::new();
            if self.copy_alloc_to_file(&fe, physical_ref, &mut data).is_err() {
                continue;
            }
            let entries = if fe[27] == 0 {
                // Type zero alone also means "unspecified". Require the full
                // 23-byte identifier, and exclude the EntityID and previous ICB.
                let (entries, tail) = data.split_at(data.len() - 36);
                if &tail[1..24] != b"*UDF Virtual Alloc Tbl\0" { continue; }
                self.udf_version = "UDF 1.50".into();
                entries
            } else {
                let header = usize::from(le16(&data, 0));
                if header != 152 + usize::from(le16(&data, 2)) || header >= data.len()
                    || header % 4 != 0
                {
                    continue;
                }
                let name_len = usize::from(data[131]);
                if (1..=127).contains(&name_len) {
                    let name = cs0_to_string(&data[4..4 + name_len]);
                    if !name.is_empty() { self.volume_name = name; }
                }
                let revision = le16(&data, 144);
                if revision != 0 { self.udf_version = format_udf_version(revision); }
                &data[header..]
            };
            self.vat = entries.as_chunks::<4>().0.iter().copied().map(u32::from_le_bytes).collect();
            return Ok(());
        }
        Err("UDF: no valid virtual allocation table found".into())
    }

    fn load_sparing(&mut self, map: &[u8], part_ref: u16) -> Result<SparingTable, String> {
        let packet = u64::from(le16(map, 40));
        let copies = map[42] as usize;
        let size = le32(map, 44) as usize;
        if packet == 0 || !(1..=4).contains(&copies) || !(56..=16 + u16::MAX as usize).contains(&size) {
            return Err("UDF: invalid sparable partition map".into());
        }
        let mut newest = None;
        'copies: for i in 0..copies {
            let start = le32(map, 48 + i * 4);
            let mut data = Vec::new();
            for block in 0..size.div_ceil(2048) {
                let Ok(sector) = self.phys(u64::from(start) + block as u64) else { break };
                data.extend_from_slice(&sector);
            }
            if data.len() < size || tag_id(&data) != 0 || le32(&data, 12) != start
                || !data[17..40].starts_with(b"*UDF Sparing Table")
            {
                continue;
            }
            let end = 56 + usize::from(le16(&data, 48)) * 8;
            let sequence = le32(&data, 52);
            if end > size || !descriptor_valid(&data, end)
                || newest.as_ref().is_some_and(|(seq, _)| *seq >= sequence)
            {
                continue;
            }
            let mut replacements = std::collections::HashMap::new();
            for entry in data[56..end].as_chunks::<8>().0 {
                let original = u64::from(le32(entry, 0));
                if original < 0xffff_fff0 {
                    let mapped = u64::from(le32(entry, 4));
                    if !original.is_multiple_of(packet) || mapped + packet > self.read_limit
                        || replacements.insert(original, mapped).is_some()
                    {
                        continue 'copies;
                    }
                }
            }
            newest = Some((sequence, SparingTable { part_ref, packet, replacements }));
        }
        newest.map(|(_, table)| table).ok_or_else(|| "UDF: no valid sparing table found".into())
    }

    fn metadata_file(&mut self, icb: u32, kind: u8, backing: u16) -> Option<MetadataFile> {
        let location = u64::from(icb);
        if location >= self.partition_blocks { return None; }
        let fe = self.metadata_sector(location).ok()?;
        let (flags, size, _, _, _) = Self::fe_layout(&fe);
        if fe[27] != kind || !Self::valid_descriptor(&fe, location, TAG_FILE_ENTRY)
            || flags & 7 != 0 || size == 0 || !size.is_multiple_of(SECTOR_LOGICAL)
            || size / SECTOR_LOGICAL > self.partition_blocks
        {
            return None;
        }
        let mut extents = Vec::new();
        self.alloc_extents(&fe, backing, &mut extents).ok()?;
        let mut file = MetadataFile::default();
        let mut end = 0;
        for (start, len) in extents {
            let blocks = len / SECTOR_LOGICAL;
            let block = start.map(|(lbn, _)| lbn);
            if block.is_some_and(|lbn| lbn + blocks > self.partition_blocks) { return None; }
            end += blocks;
            file.runs.push((end, block));
        }
        Some(file)
    }

    fn load_metadata(&mut self, index: u16, map: &[u8], backing: u16, fsd_lbn: u32) {
        let icb = le32(map, 40);
        let primary = self.metadata_file(icb, 250, backing);
        // With the duplication flag clear, only the file entries are
        // redundant. A valid mirror entry can still replace a lost primary.
        if primary.is_none() || map[58] & 1 != 0 {
            self.mirror = self.metadata_file(le32(map, 44), 251, backing).unwrap_or_default();
        }
        self.meta_part_ref = index;
        if let Some(file) = primary {
            self.metadata = file;
            return;
        }
        if !self.mirror.runs.is_empty() || u64::from(icb) >= self.partition_blocks { return; }

        // Preserve the old last resort for an entry missing its allocation
        // descriptors, but never guess in preference to an actual mirror.
        let Ok(fe) = self.metadata_sector(icb.into()) else { return };
        let (_, size, _, ad, _) = Self::fe_layout(&fe);
        if !matches!(tag_id(&fe), TAG_FILE_ENTRY | TAG_EXT_FILE_ENTRY)
            || fe[27] != 250 || size == 0 || le32(&fe, ad) != 0
        {
            return;
        }
        for lbn in u64::from(fsd_lbn)..131072.min(self.partition_blocks) {
            if self.metadata_sector(lbn).is_ok_and(|sec| Self::valid_descriptor(&sec, fsd_lbn.into(), TAG_FSD)) {
                let start = lbn - u64::from(fsd_lbn);
                let blocks = size.div_ceil(SECTOR_LOGICAL).min(self.partition_blocks - start);
                self.metadata.runs.push((blocks, Some(start)));
                break;
            }
        }
    }

    fn file_set_extent_end(&self, lbn: u64, length: u32) -> Result<u64, String> {
        // A recorded long_ad uses the low 30 bits for a whole number of blocks.
        let bytes = u64::from(length);
        let end = lbn + bytes / SECTOR_LOGICAL;
        if length == 0 || length >> 30 != 0 || !bytes.is_multiple_of(SECTOR_LOGICAL)
            || end > self.partition_blocks
        {
            return Err(format!("UDF: invalid file set extent at block {lbn}"));
        }
        Ok(end)
    }

    // UDF §2.3.2 and ECMA-167 Part 4 §8.3.1. On WORM, choose the highest
    // file set number, then its highest descriptor number. A link ends its
    // extent immediately, even when there are trailing blocks.
    fn default_file_set(&mut self, mut lbn: u64, part_ref: u16, length: u32) -> Result<[u8; 2048], String> {
        let mut end = self.file_set_extent_end(lbn, length)?;
        let mut visited = HashSet::new();
        let rank = |d: &[u8; 2048]| (le32(d, 40), le32(d, 44));
        let mut best = None;
        loop {
            if visited.len() >= MAX_DESCRIPTOR_SECTORS as usize || !visited.insert(lbn) {
                return Err("UDF: cyclic or excessive file set sequence".into());
            }
            let fsd = self.read_sector_for_part(lbn, part_ref)?;
            if fsd.iter().all(|&b| b == 0) || Self::valid_descriptor(&fsd, lbn, TAG_TERM) {
                break;
            }
            if !Self::valid_descriptor(&fsd, lbn, TAG_FSD) {
                return Err(format!("UDF: damaged file set descriptor at block {lbn}"));
            }
            match best.as_ref() {
                Some(prev) if rank(prev) > rank(&fsd) => {}
                Some(prev) if rank(prev) == rank(&fsd) && prev[400..410] != fsd[400..410] => {
                    return Err("UDF: conflicting file set roots".into());
                }
                _ => best = Some(fsd),
            }

            // NextExtent is a long_ad at byte 448. This reader maps one
            // physical partition. Never reinterpret another map as that one.
            let next_len = le32(&fsd, 448);
            if next_len != 0 {
                if le16(&fsd, 456) != part_ref {
                    return Err("UDF: file set continuation on another partition".into());
                }
                lbn = u64::from(le32(&fsd, 452));
                end = self.file_set_extent_end(lbn, next_len)?;
            } else {
                lbn += 1;
                if lbn == end { break; }
            }
        }
        let best = best.ok_or("UDF: empty file set sequence")?;
        let root = le32(&best, 404);
        if !matches!(le32(&best, 400), 2048 | 4096) || le16(&best, 408) != part_ref
            || u64::from(root) >= self.partition_blocks
            || self.read_file_entry(root, part_ref)?[27] != 4
        {
            return Err("UDF: invalid default file set root".into());
        }
        Ok(best)
    }

    fn init(&mut self, avdp: &[u8; 2048]) -> Result<(), String> {
        let mut part_start: Option<u64> = None;
        let mut write_once = false;
        let mut fsd_length = 0;
        let mut fsd_lbn: Option<u32> = None;
        let mut fsd_part_ref: u16 = 0;
        let mut vol_name = String::new();
        let mut lvd_sec: Option<[u8; 2048]> = None;
        let mut lvid_lba: u64 = 0;

        // The reserve sequence is a second copy, for when the main one is damaged.
        for extent in [16, 24] {
            if part_start.is_some() && fsd_lbn.is_some() { break; }
            let vds_sectors = u64::from(le32(avdp, extent)).div_ceil(2048).min(MAX_DESCRIPTOR_SECTORS);
            let vds_lba = le32(avdp, extent + 4) as u64;
            for i in 0..vds_sectors {
                let Ok(sec) = self.phys(vds_lba + i) else { continue };
                match tag_id(&sec) {
                    TAG_TERM => break,
                    TAG_PD => {
                        // PartitionStartingLocation at offset 188 (ECMA-167 3/10.5)
                        write_once = le32(&sec, 184) == 2;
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
                        fsd_length = le32(&sec, 248);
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
        let mut physical_ref = None;
        let mut metadata = None;
        if let Some(ref lvd) = lvd_sec {
            let map_table_len = le32(lvd, 264) as usize;
            let num_pms = le32(lvd, 268) as usize;
            let pm_area_end = (440 + map_table_len).min(2048);
            let mut pm_off = 440usize;
            let mut pm_idx: u16 = 0;

            while pm_off + 2 <= pm_area_end && (pm_idx as usize) < num_pms {
                let pm_type = lvd[pm_off];
                let pm_len = lvd[pm_off + 1] as usize;
                if pm_len < 2 || pm_off + pm_len > pm_area_end { break; }
                if pm_type == 1 { physical_ref = Some(pm_idx); }

                if pm_type == 2 && pm_len >= 64 {
                    // EntityID identifier string starts at pm_off + 5 (after type(1)+len(1)+reserved(2)+flags(1))
                    let ident = &lvd[pm_off + 5..pm_off + 28];

                    if ident.starts_with(b"*UDF Metadata Partition") {
                        metadata = Some((pm_idx, &lvd[pm_off..pm_off + pm_len]));
                    } else if ident == b"*UDF Sparable Partition" {
                        self.sparing = Some(self.load_sparing(&lvd[pm_off..pm_off + pm_len], pm_idx)?);
                    } else if ident.starts_with(b"*UDF Virtual Partition") {
                        self.vat_part_ref = pm_idx;
                    }
                }

                pm_off += pm_len;
                pm_idx += 1;
            }
        }

        if let Some((index, map)) = metadata {
            let backing = self.sparing.as_ref().map(|table| table.part_ref).or(physical_ref)
                .ok_or("UDF: metadata has no backing partition")?;
            self.load_metadata(index, map, backing, fsd_lbn);
        }

        // ── LVID version detection ────────────────────────────────────────────────
        // A VAT can supply a more recent revision than the integrity descriptor.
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

        if self.vat_part_ref != u16::MAX {
            self.load_vat(physical_ref.ok_or("UDF: virtual partition has no physical map")?)?;
        }

        // ── File Set Descriptor ───────────────────────────────────────────────────
        // Only non-sequential write-once media can contain later file sets.
        // On those discs block zero can be a valid but superseded archive.
        let fsd = if write_once && self.vat_part_ref == u16::MAX {
            if physical_ref != Some(fsd_part_ref) {
                return Err("UDF: unsupported file set partition".into());
            }
            self.default_file_set(fsd_lbn.into(), fsd_part_ref, fsd_length)?
        } else {
            // A wrong pointer can fail validation on both metadata copies.
            // Still try the conventional location for a single file set.
            let mut read_fsd = |lbn| {
                let sec = self.read_descriptor(lbn, fsd_part_ref, TAG_FSD)?;
                if tag_id(&sec) != TAG_FSD {
                    return Err("UDF: File Set Descriptor not found".to_string());
                }
                Ok(sec)
            };
            match read_fsd(fsd_lbn.into()) {
                Err(_) if fsd_lbn != 0 => read_fsd(0)?,
                result => result?,
            }
        };

        // RootDirectoryICB long_ad at offset 400: LBN at 404, PartRef at 408.
        self.root_icb_lbn = le32(&fsd, 404);
        self.root_icb_part_ref = le16(&fsd, 408);
        Ok(())
    }

    fn list_dir_at(&mut self, icb_lbn: u32, part_ref: u16) -> Result<Vec<DiscEntry>, String> {
        let fe = self.read_file_entry(icb_lbn, part_ref)?;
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
        let fe = self.read_file_entry(icb_lbn, part_ref)?;
        // ECMA-167 Part 4 §§14.9 and 14.17. The extended entry inserts
        // an eight-byte Object Size after Information Length, before the dates.
        let modified = match tag_id(&fe) {
            TAG_FILE_ENTRY => &fe[84..96],
            TAG_EXT_FILE_ENTRY => &fe[92..104],
            _ => return Err("UDF: damaged file entry".into()),
        };
        Ok((le64(&fe, 56), udf_timestamp(modified)))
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
        let fe = self.read_file_entry(dir_lbn, dir_part_ref)?;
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
        if self.track.track_offset != 0 || self.track.stride != SECTOR_LOGICAL || part_ref != 0
            || self.sparing.is_some()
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
        let fe = self.read_file_entry(lbn, part_ref)?;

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
    use std::path::Path;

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

    fn seal(block: &mut [u8], location: u32, size: usize) {
        block[2] = 2;
        let crc = crate::crc16_ccitt(&block[16..size]);
        block[8..10].copy_from_slice(&crc.to_le_bytes());
        block[10..12].copy_from_slice(&((size - 16) as u16).to_le_bytes());
        block[12..16].copy_from_slice(&location.to_le_bytes());
        block[4] = 0;
        block[4] = block[..16].iter().fold(0u8, |sum, &b| sum.wrapping_add(b));
    }

    fn file_set(block: &mut [u8], lbn: u32, set: u32, revision: u32, root: u32) {
        block[..2].copy_from_slice(&TAG_FSD.to_le_bytes());
        block[40..44].copy_from_slice(&set.to_le_bytes());
        block[44..48].copy_from_slice(&revision.to_le_bytes());
        block[400..416].copy_from_slice(&descriptor(0, 2048, root));
        seal(block, lbn, 512);
    }

    // Block zero is a plausible but stale fallback. The LVD points to 7..10.
    // The link at 8 skips 9 and continues at 10..12. The winner is neither
    // the last descriptor nor the one with the highest descriptor number.
    fn file_sets(change: impl FnOnce(&mut [&mut [u8]])) -> (TempDir, std::path::PathBuf) {
        let temp = TempDir::create(&std::env::temp_dir()).unwrap();
        let iso = temp.0.join("archive.iso");
        write_image(&iso, false, 4, &[descriptor(0, 4, FIRST_DATA)], &[]);
        let mut image = std::fs::read(&iso).unwrap();
        image.resize((PARTITION_START + 14) * BLOCK_SIZE, 0);
        image[257 * BLOCK_SIZE + 184] = 2; // write-once
        image[257 * BLOCK_SIZE + 192] = 14;
        let lvd = &mut image[258 * BLOCK_SIZE..];
        lvd[248..264].copy_from_slice(&descriptor(0, 3 * 2048, 7));
        lvd[264] = 6;
        lvd[268] = 1;
        lvd[440..446].copy_from_slice(&[1, 6, 1, 0, 0, 0]);
        let part = &mut image[PARTITION_START * BLOCK_SIZE..];
        part.copy_within(BLOCK_SIZE..2 * BLOCK_SIZE, 12 * BLOCK_SIZE);
        let mut b: Vec<_> = part.chunks_exact_mut(BLOCK_SIZE).collect();
        b[1][215..218].copy_from_slice(b"OLD");
        for n in [1, 12] {
            b[n][27] = 4;
            seal(&mut b[n][176..], n as u32, 48);
            seal(b[n], n as u32, 224);
        }
        file_set(b[0], 0, 0, 0, 1);
        file_set(b[7], 7, 0, 0, 1);
        b[8][448..464].copy_from_slice(&descriptor(0, 4096, 10));
        file_set(b[8], 8, 4, 1, 1);
        file_set(b[9], 9, 9, 2, 1);
        file_set(b[10], 10, 4, 3, 12);
        file_set(b[11], 11, 2, 6, 1);
        change(&mut b);
        std::fs::write(&iso, image).unwrap();
        (temp, iso)
    }

    #[test]
    fn file_set_continuations_select_the_default_root() {
        let (temp, iso) = file_sets(|_| {});
        assert_eq!(names(&iso), (vec!["BIG.BIN".into()], false));
        let out = temp.0.join("latest");
        extract(&iso, &out).unwrap();
        assert_eq!(std::fs::read(out).unwrap(), [0xa5; 4]);

        // A read-only partition cannot contain a sequence of archive snapshots.
        let mut image = std::fs::read(&iso).unwrap();
        image[257 * BLOCK_SIZE + 184] = 1;
        std::fs::write(&iso, image).unwrap();
        assert_eq!(names(&iso), (vec!["OLD.BIN".into()], false));
    }

    #[test]
    fn file_set_sequence_stops_at_blank_or_terminating_descriptor() {
        for terminal in [false, true] {
            let (_temp, iso) = file_sets(|b| {
                b[8][448..464].fill(0);
                file_set(b[8], 8, 0, 1, 12);
                b[9].fill(0);
                if terminal {
                    b[9][..2].copy_from_slice(&TAG_TERM.to_le_bytes());
                    seal(b[9], 9, 512);
                }
            });
            assert_eq!(names(&iso), (vec!["BIG.BIN".into()], false));
        }
    }

    #[test]
    fn file_set_damage_never_reopens_the_first_archive() {
        for case in 0..13 {
            let (_temp, iso) = file_sets(|b| {
                match case {
                    0 => b[8][452] = 7, // cycle
                    1 => b[8][452] = 13, // extent runs off the partition
                    2 => b[8][456] = 1, // unknown partition
                    3 => b[8][448] = 1, // fractional block
                    4 => b[8][451] = 0x40, // unrecorded extent
                    5 => b[10][404] ^= 1, // damaged CRC
                    6 => seal(b[10], 8, 512), // wrong tag location
                    7 => file_set(b[10], 10, 4, 3, 14), // root outside partition
                    8 => { b[10][408] = 1; seal(b[10], 10, 512); }
                    9 => b[11][..2].copy_from_slice(&TAG_TERM.to_le_bytes()), // bad terminator
                    10 => file_set(b[11], 11, 4, 3, 1), // conflicting roots
                    11 => file_set(b[10], 10, 4, 3, 2), // file instead of a directory
                    _ => { b[10][403] = 0x40; seal(b[10], 10, 512); }
                }
                seal(b[8], 8, 512);
            });
            assert!(crate::open_udf_fs(&crate::raw_data_track(&iso)).is_err(), "case {case}");
        }
    }

    #[test]
    fn file_set_single_block_link_is_validated_before_following_it() {
        let (_temp, iso) = file_sets(|b| {
            b[7][448..464].copy_from_slice(&descriptor(0, 2048, 10));
            seal(b[7], 7, 512);
        });
        let mut image = std::fs::read(&iso).unwrap();
        image[258 * BLOCK_SIZE + 248..258 * BLOCK_SIZE + 264]
            .copy_from_slice(&descriptor(0, 2048, 7));
        std::fs::write(&iso, &image).unwrap();
        assert_eq!(names(&iso), (vec!["BIG.BIN".into()], false));

        let first = (PARTITION_START + 7) * BLOCK_SIZE;
        image[first + 448..first + 464].fill(0); // erased link, stale CRC
        std::fs::write(&iso, &image).unwrap();
        assert!(crate::open_udf_fs(&crate::raw_data_track(&iso)).is_err());
        image[first..first + BLOCK_SIZE].fill(0);
        std::fs::write(&iso, image).unwrap();
        assert!(crate::open_udf_fs(&crate::raw_data_track(&iso)).is_err());
    }

    fn strategy_entry(block: &mut [u8], lbn: u32, prior: u32, size: usize) {
        block[16..20].copy_from_slice(&prior.to_le_bytes());
        block[20..26].copy_from_slice(&[0, 16, 1, 0, 2, 0]);
        seal(block, lbn, size);
    }

    fn strategy_link(block: &mut [u8], lbn: u32, prior: u32, next: Option<u32>) {
        block.fill(0);
        if let Some(next) = next {
            block[..2].copy_from_slice(&TAG_INDIRECT_ENTRY.to_le_bytes());
            block[27] = 3;
            block[36..52].copy_from_slice(&descriptor(0, 4096, next));
            strategy_entry(block, lbn, prior, 52);
        } else {
            block[..2].copy_from_slice(&TAG_TERMINAL_ENTRY.to_le_bytes());
            block[27] = 11;
            strategy_entry(block, lbn, prior, 36);
        }
    }

    // Root 1 -> 7 renames OLD.BIN to BIG.BIN. File 9 -> 11 changes the
    // contents and length. Both directory records still point to block 9.
    fn revisions(change: impl FnOnce(&mut [&mut [u8]])) -> (TempDir, std::path::PathBuf) {
        let temp = TempDir::create(&std::env::temp_dir()).unwrap();
        let iso = temp.0.join("revisions.iso");
        write_image(&iso, false, 4, &[descriptor(0, 4, FIRST_DATA)], &[]);
        let mut image = std::fs::read(&iso).unwrap();
        image.resize((PARTITION_START + 15) * BLOCK_SIZE, 0);
        image[257 * BLOCK_SIZE + 184] = 2;
        image[257 * BLOCK_SIZE + 192] = 15;
        let lvd = &mut image[258 * BLOCK_SIZE..];
        lvd[248..264].copy_from_slice(&descriptor(0, 2048, 0));
        lvd[264] = 6;
        lvd[268] = 1;
        lvd[440..446].copy_from_slice(&[1, 6, 1, 0, 0, 0]);
        let part = &mut image[PARTITION_START * BLOCK_SIZE..];
        part.copy_within(BLOCK_SIZE..2 * BLOCK_SIZE, 7 * BLOCK_SIZE);
        part.copy_within(2 * BLOCK_SIZE..3 * BLOCK_SIZE, 9 * BLOCK_SIZE);
        let mut b: Vec<_> = part.chunks_exact_mut(BLOCK_SIZE).collect();
        b[0][400..404].copy_from_slice(&4096u32.to_le_bytes());
        seal(b[0], 0, 512);
        b[1][215..218].copy_from_slice(b"OLD");
        for (slot, prior) in [(1, 0), (7, 1)] {
            let dir = &mut b[slot];
            dir[27] = 4;
            dir[196..212].copy_from_slice(&descriptor(0, 4096, 9));
            seal(&mut dir[176..], slot as u32, 48);
            strategy_entry(dir, slot as u32, prior, 224);
        }
        strategy_link(b[2], 2, 1, Some(7));
        strategy_link(b[8], 8, 2, None);
        strategy_entry(b[9], 9, 0, 184);
        strategy_link(b[10], 10, 1, Some(11));
        let last = &mut b[11];
        last[..2].copy_from_slice(&TAG_EXT_FILE_ENTRY.to_le_bytes());
        last[27] = 5;
        last[56] = 3;
        last[94..101].copy_from_slice(&[0xe8, 7, 5, 4, 3, 2, 1]);
        last[212] = 8;
        last[216..224].copy_from_slice(&descriptor(0, 3, SECOND_DATA)[..8]);
        strategy_entry(last, 11, 1, 224);
        strategy_link(b[12], 12, 2, None);
        change(&mut b);
        std::fs::write(&iso, image).unwrap();
        (temp, iso)
    }

    #[test]
    fn strategy_4096_follows_directory_and_file_revisions() {
        for end in 0..4 {
            let (temp, iso) = revisions(|b| match end {
                0 => (),
                1 => b[12].fill(0),
                2 => strategy_link(b[12], 12, 2, Some(13)),
                _ => {
                    strategy_link(b[12], 12, 2, Some(13));
                    strategy_link(b[13], 13, 2, None);
                }
            });
            let mut fs = crate::open_udf_fs(&crate::raw_data_track(&iso)).unwrap();
            let entries = fs.list_directory("/").unwrap();
            assert_eq!(entries[0].name, "BIG.BIN");
            assert_eq!(entries[0].size_bytes, 3);
            assert_eq!(entries[0].modified, "2024-05-04 03:02:01");
            assert!(fs.copy_file_to("/OLD.BIN", &mut Vec::new()).is_err());
            let out = temp.0.join("latest");
            extract(&iso, &out).unwrap();
            assert_eq!(std::fs::read(out).unwrap(), [0x5a; 3]);
        }
    }

    #[test]
    fn strategy_4096_broken_links_never_export_the_old_revision() {
        for case in 0..17 {
            let (temp, iso) = revisions(|b| match case {
                0 => strategy_link(b[12], 12, 2, Some(9)), // cycle
                1 => strategy_link(b[10], 10, 1, Some(14)), // no room for a pair
                2 => b[10][40] ^= 1, // bad CRC
                3 => seal(b[10], 8, 52), // wrong logical block
                4 => { b[10][44] = 1; seal(b[10], 10, 52); }
                5 => { b[10][37] = 8; seal(b[10], 10, 52); }
                6 => { b[11][27] = 4; seal(b[11], 11, 224); }
                7 => b[11][56] ^= 1,
                8 => b[12][27] ^= 1,
                9 => { b[11][200] = 1; seal(b[11], 11, 224); } // different UniqueID
                10 => { b[11][22] = 2; seal(b[11], 11, 224); }
                11 => { b[11][16] = 0; seal(b[11], 11, 224); }
                12 => { b[10][27] = 5; seal(b[10], 10, 52); }
                13 => { b[12].fill(0); b[12][2047] = 1; }
                14 => strategy_link(b[10], 10, 0, Some(11)),
                15 => { b[12][27] = 3; seal(b[12], 12, 36); }
                _ => b[9][4] ^= 1,
            });
            assert_eq!(names(&iso), (vec!["BIG.BIN".into()], true), "case {case}");
            let out = temp.0.join("existing");
            std::fs::write(&out, b"keep").unwrap();
            assert!(extract(&iso, &out).is_err(), "case {case}");
            assert_eq!(std::fs::read(out).unwrap(), b"keep");
        }
    }

    #[test]
    fn strategy_4096_missing_link_sector_is_not_a_blank_end() {
        let (_temp, iso) = revisions(|_| {});
        let image = std::fs::OpenOptions::new().write(true).open(&iso).unwrap();
        image.set_len(((PARTITION_START + 12) * BLOCK_SIZE) as u64).unwrap();
        drop(image);
        assert_eq!(names(&iso), (vec!["BIG.BIN".into()], true));
        let mut fs = crate::open_udf_fs(&crate::raw_data_track(&iso)).unwrap();
        let mut data = Vec::new();
        assert!(fs.copy_file_to("/BIG.BIN", &mut data).is_err());
        assert!(data.is_empty());
    }

    #[test]
    fn one_unreadable_sector_does_not_hide_a_later_vat() {
        for (capacity, bad_sector) in [(1800, 1035), (3000, 1635), (3000, 1798)] {
            let end = recorded_end(270, capacity, |lba| {
                assert!((270..capacity).contains(&lba));
                lba < 1800 && lba != bad_sector
            });
            assert_eq!(end, 1800);
        }
        let mut reads = 0;
        assert_eq!(recorded_end(270, 270 + u64::from(u32::MAX), |_| {
            reads += 1;
            false
        }), 270);
        assert!(reads <= 100);
    }

    #[test]
    fn unknown_drive_size_does_not_make_partition_capacity_the_vat_position() {
        let (_temp, iso) = virtual_image(true, true, 3);
        let mut image = std::fs::read(&iso).unwrap();
        let length = 257 * BLOCK_SIZE + 192;
        image[length..length + 4].copy_from_slice(&2000u32.to_le_bytes());
        std::fs::write(&iso, image).unwrap();
        let mut track = crate::raw_data_track(&iso);
        track.sector_count = 0;
        let mut fs = UdfFs::probe_file(&track, File::open(&iso).unwrap(), None).unwrap().unwrap();
        assert_eq!(fs.vat, [0, 1, 3]);
        assert_eq!(fs.list_directory("/").unwrap()[0].name, "BIG.BIN");
    }

    // Primary metadata occupies 2..6, the mirror is split over 7..9 and
    // 11..13. The file itself lives in the physical partition at block 6.
    fn mirrored(change: impl FnOnce(&mut [&mut [u8]])) -> (TempDir, std::path::PathBuf) {
        let temp = TempDir::create(&std::env::temp_dir()).unwrap();
        let iso = temp.0.join("mirror.iso");
        write_image(&iso, true, 4, &[descriptor(0, 4, 6)], &[]);
        let mut image = std::fs::read(&iso).unwrap();
        image.resize((PARTITION_START + 13) * BLOCK_SIZE, 0);
        image[257 * BLOCK_SIZE + 192] = 13;
        let lvd = &mut image[258 * BLOCK_SIZE..];
        lvd[256] = 1;
        lvd[264] = 70;
        lvd[268] = 2;
        lvd[440..448].copy_from_slice(&[1, 6, 1, 0, 0, 0, 2, 64]);
        let map = &mut lvd[446..510];
        map[5..28].copy_from_slice(b"*UDF Metadata Partition");
        map[44] = 1;
        map[58] = 1;

        let part = &mut image[PARTITION_START * BLOCK_SIZE..];
        part.copy_within(..3 * BLOCK_SIZE, 2 * BLOCK_SIZE);
        part[..2 * BLOCK_SIZE].fill(0);
        let mut b: Vec<_> = part.chunks_exact_mut(BLOCK_SIZE).collect();
        for i in 0..2 {
            let fe = &mut b[i];
            fe[..2].copy_from_slice(&TAG_FILE_ENTRY.to_le_bytes());
            fe[27] = 250 + i as u8;
            fe[56..64].copy_from_slice(&8192u64.to_le_bytes());
            let ads = if i == 0 {
                vec![descriptor(0, 8192, 2)]
            } else {
                vec![descriptor(0, 4096, 7), descriptor(0, 4096, 11)]
            };
            fe[172] = write_descriptors(&mut fe[176..], false, &ads) as u8;
            seal(fe, i as u32, 176 + ads.len() * 8);
        }
        b[2][408] = 1;
        seal(b[2], 0, 512);
        let fid = b[3][176..224].to_vec();
        b[5].fill(0); // clear the original file data before using this block as a directory
        b[5][..48].copy_from_slice(&fid);
        b[5][28] = 1;
        seal(b[5], 3, 48);
        b[3][27] = 4;
        b[3][34] = 0;
        b[3][172] = 8;
        b[3][176..184].copy_from_slice(&descriptor(0, 48, 3)[..8]);
        seal(b[3], 1, 184);
        seal(b[4], 2, 232);
        b[6].fill(0xa5);
        part.copy_within(2 * BLOCK_SIZE..4 * BLOCK_SIZE, 7 * BLOCK_SIZE);
        part.copy_within(4 * BLOCK_SIZE..6 * BLOCK_SIZE, 11 * BLOCK_SIZE);
        change(&mut part.chunks_exact_mut(BLOCK_SIZE).collect::<Vec<_>>());
        std::fs::write(&iso, image).unwrap();
        (temp, iso)
    }

    #[test]
    fn metadata_mirror_recovers_only_the_damaged_parts() {
        for block in 0..6 {
            let (temp, iso) = mirrored(|b| {
                b[block].fill(0);
                // The mirror alone cannot supply the whole tree either.
                if block >= 2 { b[if block == 2 { 8 } else { 7 }].fill(0); }
            });
            assert_eq!(names(&iso), (vec!["BIG.BIN".into()], false), "block {block}");
            let out = temp.0.join("out");
            extract(&iso, &out).unwrap();
            assert_eq!(std::fs::read(out).unwrap(), [0xa5; 4]);
        }
    }

    #[test]
    fn metadata_mirror_checks_crc_location_and_primary_precedence() {
        let (temp, iso) = mirrored(|b| {
            b[4][56] = 1; // plausible file size, invalid CRC
            b[5][39] = b'X'; // plausible name, invalid CRC
            b[8].fill(0);
        });
        assert_eq!(names(&iso), (vec!["BIG.BIN".into()], false));
        let out = temp.0.join("out");
        extract(&iso, &out).unwrap();
        assert_eq!(std::fs::read(out).unwrap(), [0xa5; 4]);

        let (_temp, iso) = mirrored(|b| {
            b[12][39] = b'X';
            seal(b[12], 3, 48);
        });
        assert_eq!(names(&iso), (vec!["BIG.BIN".into()], false));

        let (_temp, iso) = mirrored(|b| {
            b[4].fill(0);
            seal(b[11], 1, 232); // intact descriptor for the wrong block
        });
        assert!(names(&iso).1);
    }

    #[test]
    fn metadata_mirror_recovers_a_name_across_noncontiguous_blocks() {
        // A long implementation-use field leaves only 32 bytes of the
        // second FID in the first sector. The name is in the next extent.
        let mut data = vec![0; 2016 + 48];
        data[..2].copy_from_slice(&TAG_FID.to_le_bytes());
        data[18] = 8;
        data[36..38].copy_from_slice(&1978u16.to_le_bytes());
        seal(&mut data, 1, 2016);
        let (_temp, iso) = mirrored(|b| {
            data[2016..].copy_from_slice(&b[5][..48]);
            seal(&mut data[2016..], 1, 48);
            b[8].copy_from_slice(&data[..BLOCK_SIZE]);
            b[11][..16].copy_from_slice(&data[BLOCK_SIZE..]);
        });
        let mut fs = crate::open_udf_fs(&crate::raw_data_track(&iso)).unwrap();
        let mut damaged = data.clone();
        damaged[BLOCK_SIZE..].fill(0);
        let (_, damage) = listing::watch(|| {
            fs.recover_directory(&mut damaged, &[(0, 1), (BLOCK_SIZE, 2)]);
        });
        assert_eq!(damage, None);
        assert_eq!(damaged, data);
    }

    #[test]
    fn metadata_mirror_follows_its_own_allocation_chain() {
        let (_temp, iso) = mirrored(|b| {
            b[0].fill(0);
            b[1][184..192].copy_from_slice(&descriptor(3, 32, 9)[..8]);
            seal(b[1], 1, 192);
            b[9][..2].copy_from_slice(&TAG_ALLOC_EXTENT.to_le_bytes());
            b[9][20] = 8;
            b[9][24..32].copy_from_slice(&descriptor(0, 4096, 11)[..8]);
            seal(b[9], 9, 32);
        });
        assert_eq!(names(&iso), (vec!["BIG.BIN".into()], false));
    }

    #[test]
    fn metadata_mirror_checks_the_mirror_before_accepting_directory_padding() {
        for erase in [false, true] {
            let (_temp, iso) = mirrored(|b| {
                // One 48-byte record, followed by padding in both copies.
                for i in [3, 8] {
                    b[i][56..64].copy_from_slice(&2048u64.to_le_bytes());
                    b[i][176..184].copy_from_slice(&descriptor(0, 2048, 3)[..8]);
                    seal(b[i], 1, 184);
                }
                if erase { b[5].fill(0); }
            });
            assert_eq!(names(&iso), (vec!["BIG.BIN".into()], false));
        }
    }

    #[test]
    fn metadata_mirror_distinguishes_padding_from_a_gap_before_another_record() {
        for later_record in [false, true] {
            let mut data = vec![0; BLOCK_SIZE + 48];
            let (_temp, iso) = mirrored(|b| {
                data[..48].copy_from_slice(&b[5][..48]);
                seal(&mut data, 1, 48);
                b[8].copy_from_slice(&data[..BLOCK_SIZE]);
                b[11].fill(0);
                if later_record {
                    b[11][..48].copy_from_slice(&data[..48]);
                    b[11][39] = b'X';
                    seal(b[11], 2, 48);
                }
                b[11][48] = 0xff; // outside the directory
            });
            let mut fs = crate::open_udf_fs(&crate::raw_data_track(&iso)).unwrap();
            let (_, damage) = listing::watch(|| {
                fs.recover_directory(&mut data, &[(0, 1), (BLOCK_SIZE, 2)]);
            });
            assert_eq!(damage.is_some(), later_record);
            let (entries, _) = parse_fids(&data);
            assert_eq!(entries.len(), if later_record { 2 } else { 1 });
        }
    }

    #[test]
    fn metadata_mirror_retries_block_zero_for_a_wrong_file_set_pointer() {
        let (_temp, iso) = mirrored(|b| b[2].fill(0));
        // Both copies contain a root entry at LBN 1. Only the mirror
        // contains the valid file set descriptor at LBN 0.
        let mut f = OpenOptions::new().write(true).open(&iso).unwrap();
        f.seek(SeekFrom::Start(258 * SECTOR_LOGICAL + 252)).unwrap();
        f.write_all(&1u32.to_le_bytes()).unwrap();
        drop(f);
        assert_eq!(names(&iso), (vec!["BIG.BIN".into()], false));
    }

    #[test]
    fn metadata_mirror_does_not_mask_unrecoverable_damage() {
        for bad in [0, 1, 2, 3] {
            let (_temp, iso) = mirrored(|b| {
                b[0].fill(0);
                match bad {
                    0 => b[1][27] = 250,
                    1 => b[1][180] = 13, // past the partition
                    2 => b[1][176 + 3] = 0x80, // unallocated
                    _ => b[1][185] = 0x20, // extends past the end of the metadata file
                }
                seal(b[1], 1, 192);
            });
            assert!(crate::open_udf_fs(&crate::raw_data_track(&iso)).is_err());
        }
        let (_temp, iso) = mirrored(|b| {
            b[5].fill(0);
            b[12].fill(0);
        });
        assert_eq!(names(&iso), (Vec::new(), true));
    }

    #[test]
    fn metadata_entry_and_its_contents_follow_packet_replacements() {
        for meta in [0, 1] {
            let (_temp, iso) = damaged(|image| {
                let lvd = &mut image[258 * BLOCK_SIZE..];
                lvd[256] = meta;
                lvd[264] = 128;
                lvd[268] = 2;
                let maps = &mut lvd[440..568];
                maps[..2].copy_from_slice(&[2, 64]);
                maps[64..66].copy_from_slice(&[2, 64]);
                let m = 64 * meta as usize;
                maps[m + 5..m + 28].copy_from_slice(b"*UDF Metadata Partition");
                let s = 64 - m;
                maps[s + 5..s + 28].copy_from_slice(b"*UDF Sparable Partition");
                maps[s + 40] = 32;
                maps[s + 42] = 1;
                maps[s + 44] = 64;
                maps[s + 48] = 32;
                let table = &mut image[32 * BLOCK_SIZE..];
                table[17..35].copy_from_slice(b"*UDF Sparing Table");
                table[48] = 1;
                table[60] = 160;
                seal(table, 32, 64);
                // The metadata file entry is in block 0 of the spare packet.
                // Its first extent begins at block 1 and contains the tree.
                image.copy_within(PARTITION_START * BLOCK_SIZE.., 161 * BLOCK_SIZE);
                image[PARTITION_START * BLOCK_SIZE..].fill(0);
                let packet = &mut image[160 * BLOCK_SIZE..];
                packet[..2].copy_from_slice(&TAG_FILE_ENTRY.to_le_bytes());
                packet[27] = 250;
                packet[56..64].copy_from_slice(&6144u64.to_le_bytes());
                packet[172] = 8;
                packet[176..184].copy_from_slice(&descriptor(0, 6144, 1)[..8]);
                packet[BLOCK_SIZE + 408] = meta;
                packet[2 * BLOCK_SIZE + 176 + 28] = meta;
                seal(packet, 0, 184);
                seal(&mut packet[BLOCK_SIZE..], 0, 512);
                seal(&mut packet[2 * BLOCK_SIZE..], 1, 224);
                seal(&mut packet[3 * BLOCK_SIZE..], 2, 184);
            });
            assert_eq!(names(&iso), (vec!["BIG.BIN".into()], false));
        }
    }

    #[test]
    fn fixed_anchors_work_when_the_drive_cannot_report_its_size() {
        for lba in [256, 512] {
            let (_temp, iso) = damaged(|_| {});
            if lba == 512 {
                let mut image = std::fs::read(&iso).unwrap();
                image.resize(513 * BLOCK_SIZE, 0);
                image.copy_within(256 * BLOCK_SIZE..257 * BLOCK_SIZE, 512 * BLOCK_SIZE);
                image[256 * BLOCK_SIZE..257 * BLOCK_SIZE].fill(0);
                seal(&mut image[512 * BLOCK_SIZE..], 512, 512);
                std::fs::write(&iso, image).unwrap();
            }
            let mut track = crate::raw_data_track(&iso);
            track.sector_count = 0;
            for len in [Some(0), None] {
                let mut fs = UdfFs::probe_file(&track, File::open(&iso).unwrap(), len).unwrap().unwrap();
                assert_eq!(fs.list_directory("/").unwrap()[0].name, "BIG.BIN");
            }
        }
    }

    #[test]
    fn cooked_nero_track_uses_its_own_last_sector() {
        let (temp, iso) = damaged(|_| {});
        let nrg = temp.0.join("bridge.nrg");
        let mut image = std::fs::read(&iso).unwrap();
        let end = image.len() as u32;
        let last = image.len() / BLOCK_SIZE - 1;
        image.copy_within(256 * BLOCK_SIZE..257 * BLOCK_SIZE, last * BLOCK_SIZE);
        image[256 * BLOCK_SIZE..257 * BLOCK_SIZE].fill(0);
        seal(&mut image[last * BLOCK_SIZE..], last as u32, 512);
        // Data from another track follows the UDF track before the DAO info.
        image.extend_from_slice(&[0; BLOCK_SIZE]);
        let chunks = image.len() as u32;
        image.extend_from_slice(b"DAOI");
        image.extend_from_slice(&52u32.to_be_bytes());
        image.extend_from_slice(&[0; 48]);
        image.extend_from_slice(&end.to_be_bytes());
        image.extend_from_slice(&chunks.to_be_bytes());
        image.extend_from_slice(b"NERO");
        std::fs::write(&nrg, image).unwrap();
        let track = crate::parse_nrg_for_data_track(&nrg).unwrap();
        assert_eq!(track.stride, 2048);
        assert_eq!(track.sector_count, last as u64 + 1);
        let output = temp.0.join("file.bin");
        extract(&nrg, &output).unwrap();
        assert_eq!(std::fs::read(output).unwrap(), [0xa5; 4]);
    }

    #[test]
    fn damaged_udf_does_not_hide_a_working_iso_view() {
        let temp = TempDir::create(&std::env::temp_dir()).unwrap();
        let path = temp.0.join("bridge.iso");
        let mut image = include_bytes!("../crates/iso9660/test.iso").to_vec();
        let anchor = &mut image[256 * BLOCK_SIZE..257 * BLOCK_SIZE];
        anchor.fill(0);
        anchor[..2].copy_from_slice(&TAG_AVDP.to_le_bytes());
        seal(anchor, 256, 512);
        std::fs::write(&path, &image).unwrap();
        let list = |fs| crate::list_disc_contents(path.to_string_lossy().into_owned(), "/".into(), fs, false);
        assert!(!list(None).unwrap().is_empty());
        assert!(list(Some("UDF".into())).is_err());
        image[256 * BLOCK_SIZE] = 0;
        std::fs::write(&path, image).unwrap();
        assert!(list(Some("UDF".into())).is_err());
    }

    #[test]
    fn backup_anchors_restore_detection_and_extraction() {
        for (lba, size) in [(799, 512), (799, BLOCK_SIZE), (799 - 256, 512), (512, 512)] {
            let (temp, iso) = damaged(|_| {});
            let mut image = std::fs::read(&iso).unwrap();
            image.resize(800 * BLOCK_SIZE, 0);
            image.copy_within(256 * BLOCK_SIZE..257 * BLOCK_SIZE, lba * BLOCK_SIZE);
            seal(&mut image[lba * BLOCK_SIZE..], lba as u32, size);
            image[256 * BLOCK_SIZE..257 * BLOCK_SIZE].fill(0);
            std::fs::write(&iso, &image).unwrap();
            assert_eq!(crate::detect_filesystems_raw(&iso), ["UDF"]);
            let output = temp.0.join("output.bin");
            extract(&iso, &output).unwrap();
            assert_eq!(std::fs::read(output).unwrap(), [0xa5; 4]);

            // Even a plausible tag and working pointers cannot authenticate a
            // stale or damaged copy at the end of an unrelated track.
            image[lba * BLOCK_SIZE + 33] ^= 1;
            std::fs::write(&iso, &image).unwrap();
            assert!(!crate::detect_filesystems_raw(&iso).iter().any(|s| s.starts_with("UDF")));
        }
    }

    fn virtual_image(legacy: bool, embedded: bool, mapping: u32) -> (TempDir, std::path::PathBuf) {
        damaged(|image| {
            let lvd = &mut image[258 * BLOCK_SIZE..];
            lvd[256] = 1;
            lvd[264] = 70;
            lvd[268] = 2;
            lvd[440..446].copy_from_slice(&[1, 6, 1, 0, 0, 0]);
            lvd[446..448].copy_from_slice(&[2, 64]);
            lvd[451..473].copy_from_slice(b"*UDF Virtual Partition");
            let partition = &mut image[PARTITION_START * BLOCK_SIZE..];
            partition[408] = 1;
            partition[BLOCK_SIZE + 176 + 28] = 1;
            // Virtual 0..2 hold the file set, root and file. Place the file
            // entry at physical 3 and leave the data in the physical partition.
            partition.copy_within(2 * BLOCK_SIZE..3 * BLOCK_SIZE, 3 * BLOCK_SIZE);
            partition[2 * BLOCK_SIZE..3 * BLOCK_SIZE].fill(0);
            let entry = &mut partition[3 * BLOCK_SIZE..];
            entry[34] = 1;
            entry[172] = 16;
            let mut vat = Vec::new();
            if !legacy {
                vat.resize(152, 0);
                vat[0] = 152;
                vat[144..146].copy_from_slice(&0x0200u16.to_le_bytes());
            }
            for lbn in [0, 1, mapping] {
                vat.extend_from_slice(&lbn.to_le_bytes());
            }
            if legacy {
                vat.extend_from_slice(b"\0*UDF Virtual Alloc Tbl\0");
                vat.extend_from_slice(&[0x50, 1, 4, 5, 0, 0, 0, 0]);
                vat.extend_from_slice(&u32::MAX.to_le_bytes());
            }
            partition[4 * BLOCK_SIZE..4 * BLOCK_SIZE + vat.len()].copy_from_slice(&vat);
            let fe = &mut partition[6 * BLOCK_SIZE..];
            fe.fill(0);
            fe[..2].copy_from_slice(&TAG_FILE_ENTRY.to_le_bytes());
            fe[27] = if legacy { 0 } else { FILE_TYPE_VAT };
            fe[56] = vat.len() as u8;
            let data = if embedded {
                fe[34] = 3;
                vat
            } else {
                descriptor(0, vat.len() as u32, 4)[..8].to_vec()
            };
            fe[172] = data.len() as u8;
            fe[176..176 + data.len()].copy_from_slice(&data);
            seal(fe, 6, 176 + data.len());
        })
    }

    #[test]
    fn vat_version_comes_from_the_file_entry_even_without_integrity_metadata() {
        for legacy in [true, false] {
            for embedded in [true, false] {
                let (temp, iso) = virtual_image(legacy, embedded, 3);
                assert_eq!(names(&iso), (vec!["BIG.BIN".into()], false));
                let udf = crate::open_udf_fs(&crate::raw_data_track(&iso)).unwrap();
                assert_eq!(udf.vat, [0, 1, 3]);
                assert_eq!(udf.udf_version, if legacy { "UDF 1.50" } else { "UDF 2.00" });
                let output = temp.0.join("output.bin");
                extract(&iso, &output).unwrap();
                assert_eq!(std::fs::read(output).unwrap(), [0xa5; 4]);
            }
        }
    }

    #[test]
    fn virtual_blocks_never_fall_back_to_physical_addresses() {
        for invalid in [u32::MAX, 7] {
            let (_temp, iso) = virtual_image(true, true, invalid);
            let mut udf = crate::open_udf_fs(&crate::raw_data_track(&iso)).unwrap();
            assert!(udf.read_sector_for_part(2, 1).is_err());
            assert!(udf.read_sector_for_part(3, 1).is_err());
            assert!(udf.read_sector_for_part(3, 0).is_ok());
        }
    }

    #[test]
    fn an_unspecified_file_is_not_a_legacy_vat() {
        let (_temp, iso) = virtual_image(true, true, 3);
        let mut image = std::fs::read(&iso).unwrap();
        let entry = &mut image[(PARTITION_START + 6) * BLOCK_SIZE..];
        entry[176 + 12 + 1] ^= 1;
        seal(entry, 6, 176 + 48);
        std::fs::write(&iso, image).unwrap();
        assert!(crate::open_udf_fs(&crate::raw_data_track(&iso)).is_err());
    }

    #[test]
    fn backup_uses_the_last_sector_of_the_track_including_its_stride() {
        let (temp, iso) = damaged(|_| {});
        let mut image = std::fs::read(&iso).unwrap();
        image.resize(300 * BLOCK_SIZE, 0);
        image.copy_within(256 * BLOCK_SIZE..257 * BLOCK_SIZE, 299 * BLOCK_SIZE);
        image[256 * BLOCK_SIZE..257 * BLOCK_SIZE].fill(0);
        seal(&mut image[299 * BLOCK_SIZE..], 299, 512);
        let mut raw = vec![0; 320 * 2448];
        for (index, block) in image.chunks_exact(BLOCK_SIZE).enumerate() {
            let offset = (index + 2) * 2448 + 16;
            raw[offset..offset + BLOCK_SIZE].copy_from_slice(block);
        }
        let bin = temp.0.join("track.bin");
        std::fs::write(&bin, raw).unwrap();
        let mut track = DataTrack {
            bin_path: bin, track_offset: 2 * 2448, user_data_offset: 16, stride: 2448,
            lba_offset: 0, descramble: false, form2_edc_reserved: false, sector_count: 300,
        };
        assert_eq!(crate::detect_filesystems_in_bin(&track), ["UDF"]);
        let mut fs = crate::open_udf_fs(&track).unwrap();
        assert_eq!(fs.list_directory("/").unwrap()[0].name, "BIG.BIN");
        track.sector_count = 299;
        assert!(UdfFs::probe(&track).is_none());
    }

    #[test]
    fn newest_intact_sparing_table_redirects_the_whole_packet() {
        let (temp, iso) = damaged(|image| {
            let lvd = &mut image[258 * BLOCK_SIZE..];
            lvd[264] = 64;
            lvd[268] = 1;
            let map = &mut lvd[440..504];
            map[..2].copy_from_slice(&[2, 64]);
            map[5..28].copy_from_slice(b"*UDF Sparable Partition");
            map[40] = 32;
            map[42] = 2;
            map[44] = 64;
            map[48] = 32;
            map[52] = 64;
            for (seq, sector) in [(1, 32), (2, 64)] {
                let table = &mut image[sector * BLOCK_SIZE..];
                table[17..35].copy_from_slice(b"*UDF Sparing Table");
                table[48] = 1;
                table[52] = seq;
                table[60] = if seq == 2 { 160 } else { 128 };
                seal(table, sector as u32, 64);
            }
            image.copy_within(PARTITION_START * BLOCK_SIZE.., 160 * BLOCK_SIZE);
            image[PARTITION_START * BLOCK_SIZE..].fill(0);
        });
        let output = temp.0.join("packet.bin");
        extract(&iso, &output).unwrap();
        assert_eq!(std::fs::read(output).unwrap(), [0xa5; 4]);
    }

    fn names(iso: &Path) -> (Vec<String>, bool) {
        let mut udf = crate::open_udf_fs(&crate::raw_data_track(iso)).unwrap();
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
    fn modification_time_uses_the_file_entry_layout() {
        let temp = TempDir::create(&std::env::temp_dir()).unwrap();
        for extended in [false, true] {
            let iso = temp.0.join(if extended { "extended.iso" } else { "regular.iso" });
            write_image(&iso, extended, 4, &[descriptor(0, 4, FIRST_DATA)], &[]);
            let mut image = std::fs::read(&iso).unwrap();
            let entry = &mut image[(PARTITION_START + 2) * BLOCK_SIZE..];
            // Access, modification and creation/attribute times are distinct.
            let access = if extended { 80 } else { 72 };
            for (i, day) in [27, 29, 28].into_iter().enumerate() {
                let offset = access + i * 12;
                entry[offset..offset + 12].copy_from_slice(&[
                    0, 0x10, 0xe8, 0x07, 2, day, 13, 14, 15, 16, 17, 18,
                ]);
            }
            seal(entry, 2, if extended { 232 } else { 184 });
            std::fs::write(&iso, image).unwrap();

            let mut fs = crate::open_udf_fs(&crate::raw_data_track(&iso)).unwrap();
            let entries = fs.list_directory("/").unwrap();
            assert_eq!(entries[0].modified, "2024-02-29 13:14:15", "extended={extended}");
        }
    }

    #[test]
    fn files_over_four_gibibytes_list_their_real_size() {
        let temp = TempDir::create(&std::env::temp_dir()).unwrap();
        let iso = temp.0.join("large.iso");
        write_image(&iso, false, 4_620_158_976, &[descriptor(0, BLOCK_SIZE as u32, FIRST_DATA)], &[]);
        let mut fs = crate::open_udf_fs(&crate::raw_data_track(&iso)).unwrap();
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

        let fs = crate::open_udf_fs(&crate::raw_data_track(Path::new(&image))).unwrap();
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

        let fs = crate::open_udf_fs(&crate::raw_data_track(Path::new(&image))).unwrap();
        let tree = output.0.join("tree");
        crate::extract_dir_tree(fs, &mut Default::default(), "/", &tree.to_string_lossy()).unwrap();
        verify(&tree.join(NAME));
    }
}
