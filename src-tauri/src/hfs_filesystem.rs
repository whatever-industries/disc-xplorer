// HFS (Hierarchical File System) reader for Apple Macintosh CD-ROM discs.
// Supports classic HFS (not HFS+). Handles both the standard MDB signature
// (0xD2D7) and the macTOPiX non-standard variant (0x4244).

use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use crate::DiscEntry;
use encoding_rs::{SHIFT_JIS, MACINTOSH};

const RAW_SECTOR: u64 = 2352;
const UD_PER_SECTOR: u64 = 2048;
const DEV_BLOCK: u64 = 512;       // Apple partition map block size
const HFS_ROOT_CNID: u32 = 2;    // CNID of the root directory in HFS
const HFS_CATALOG_CNID: u32 = 4; // CNID of the catalog file itself

// ── Low-level read ────────────────────────────────────────────────────────────

/// Blocks to search for a volume when there is no partition map. A Mac CD puts
/// its volume within the first few sectors; this is far past that.
const SCAN_BLOCKS: u64 = 256;

/// Does a plausible HFS Master Directory Block start here?
///
/// The signature alone is two bytes and turns up in ordinary data, so the
/// fields around it are checked too. A real MDB has a sane allocation block
/// size, some allocation blocks, and a Pascal volume name that fits its field.
fn looks_like_mdb(buf: &[u8]) -> bool {
    let sig = u16_be(buf, 0);
    if sig != 0xD2D7 && sig != 0x4244 {
        return false;
    }
    let al_blk_sz = u32_be(buf, 0x14) as u64;
    let num_al_blks = u16_be(buf, 0x12) as u64;
    let name_len = buf[0x24] as usize;
    al_blk_sz != 0
        && al_blk_sz.is_multiple_of(DEV_BLOCK)
        && al_blk_sz <= 64 * 1024 * 1024
        && num_al_blks != 0
        && (1..=27).contains(&name_len)
}

/// Where the HFS volume starts, in user-data bytes from the track's beginning.
///
/// The documented layout is a driver descriptor, then an Apple partition map
/// naming an Apple_HFS partition, with the MDB 1024 bytes into it. Plenty of Mac
/// CDs never wrote a partition map and simply placed a volume on the disc: The
/// Manhole is one, with a driver descriptor, no partition entries at all, and
/// its MDB at user-data byte 4096 (issue #15). Requiring the map meant those
/// discs were reported as having no filesystem.
///
/// So the map is preferred when present, and the volume is searched for when it
/// is not. Returns the partition start, which is 1024 bytes before the MDB.
pub(crate) fn find_hfs_volume(
    file: &mut File,
    track_offset: u64,
    user_data_offset: u64,
) -> Option<u64> {
    let mut buf = [0u8; 512];

    // The partition map, when the disc has one.
    if read_ud(file, track_offset, user_data_offset, 0, &mut buf).is_ok() && &buf[0..2] == b"ER" {
        let dev_blk_sz = { let d = u16_be(&buf, 2) as u64; if d == 0 { DEV_BLOCK } else { d } };
        for pm_blk in 1u64..=16 {
            if read_ud(file, track_offset, user_data_offset, pm_blk * dev_blk_sz, &mut buf).is_err() {
                break;
            }
            if &buf[0..2] != b"PM" {
                break;
            }
            let p_start = u32_be(&buf, 8) as u64;
            let p_type = std::str::from_utf8(&buf[48..80]).unwrap_or("").trim_end_matches('\0');
            if p_type == "Apple_HFS" {
                return Some(p_start * dev_blk_sz);
            }
        }
    }

    // No usable map: look for the volume itself. The MDB sits 1024 bytes into
    // the volume, so a hit at block n means the volume starts at n * 512 - 1024.
    for blk in 2u64..SCAN_BLOCKS {
        let at = blk * DEV_BLOCK;
        if read_ud(file, track_offset, user_data_offset, at, &mut buf).is_err() {
            break;
        }
        if looks_like_mdb(&buf) {
            return Some(at - 1024);
        }
    }
    None
}

fn read_ud(
    file: &mut File,
    track_offset: u64,
    user_data_offset: u64,
    ud_start: u64,
    buf: &mut [u8],
) -> Result<(), String> {
    let mut done = 0usize;
    let mut offset = ud_start;
    while done < buf.len() {
        let sector = offset / UD_PER_SECTOR;
        let ud_off = offset % UD_PER_SECTOR;
        let can = ((UD_PER_SECTOR - ud_off) as usize).min(buf.len() - done);
        let raw = track_offset + sector * RAW_SECTOR + user_data_offset + ud_off;
        file.seek(SeekFrom::Start(raw)).map_err(|e| format!("Seek: {e}"))?;
        file.read_exact(&mut buf[done..done + can]).map_err(|e| format!("Read: {e}"))?;
        done += can;
        offset += can as u64;
    }
    Ok(())
}

// ── Big-endian helpers ────────────────────────────────────────────────────────

fn u16_be(b: &[u8], o: usize) -> u16 {
    ((b[o] as u16) << 8) | b[o + 1] as u16
}

fn u32_be(b: &[u8], o: usize) -> u32 {
    ((b[o] as u32) << 24)
        | ((b[o + 1] as u32) << 16)
        | ((b[o + 2] as u32) << 8)
        | b[o + 3] as u32
}

// ── Mac-specific conversions ──────────────────────────────────────────────────

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum HfsEncoding { Roman, Japanese }

/// User override for filename decoding. Detection gets Western and Japanese
/// discs right, but HFS records no dependable encoding field, so there will
/// always be discs it cannot know about — 0 auto, 1 MacRoman, 2 Shift-JIS.
pub static ENCODING_OVERRIDE: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

fn encoding_override() -> Option<HfsEncoding> {
    match ENCODING_OVERRIDE.load(std::sync::atomic::Ordering::Relaxed) {
        1 => Some(HfsEncoding::Roman),
        2 => Some(HfsEncoding::Japanese),
        _ => None,
    }
}

fn decode_mac(bytes: &[u8], enc: HfsEncoding) -> String {
    let decoded = match enc {
        HfsEncoding::Japanese => {
            let (s, _, _) = SHIFT_JIS.decode(bytes);
            s.into_owned()
        }
        HfsEncoding::Roman => {
            let (s, _, _) = MACINTOSH.decode(bytes);
            s.into_owned()
        }
    };
    // On HFS, '/' is a legal filename character and ':' is the path separator —
    // the reverse of POSIX. We use '/' to separate path components internally, so
    // a literal '/' in a name would be mis-split during list/extract. Map it to
    // ':' (exactly how macOS surfaces such names at the BSD layer). Applied here
    // so listing, path resolution, and extent lookup all stay consistent.
    if decoded.contains('/') { decoded.replace('/', ":") } else { decoded }
}

// Mac OS timestamp (seconds since 1904-01-01) → "YYYY-MM-DD HH:MM:SS"
fn mac_date(ts: u32) -> String {
    if ts == 0 {
        return String::new();
    }
    // Seconds from Mac epoch to Unix epoch
    const EPOCH_DIFF: i64 = 2_082_844_800;
    let unix = (ts as i64) - EPOCH_DIFF;
    // Rudimentary date decomposition (no external crate)
    let (neg, unix) = if unix < 0 { (true, -unix) } else { (false, unix) };
    let sec = unix % 60;
    let min = (unix / 60) % 60;
    let hour = (unix / 3600) % 24;
    let days = unix / 86400;
    // Gregorian calendar (simplified)
    let mut y = if neg { 1970 - days / 365 } else { 1970 + days / 365 } as i32;
    let mut remaining = days % 365;
    let is_leap = |yr: i32| yr % 4 == 0 && (yr % 100 != 0 || yr % 400 == 0);
    let days_in = |m: u32, yr: i32| -> u64 {
        match m {
            1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
            4 | 6 | 9 | 11 => 30,
            2 => if is_leap(yr) { 29 } else { 28 },
            _ => 0,
        }
    };
    let mut month = 1u32;
    loop {
        let d = days_in(month, y);
        if remaining < d as i64 { break; }
        remaining -= d as i64;
        month += 1;
        if month > 12 { month = 1; y += 1; }
    }
    let day = remaining + 1;
    format!("{y:04}-{month:02}-{day:02} {hour:02}:{min:02}:{sec:02}")
}

// ── B-tree helpers ────────────────────────────────────────────────────────────

// Offset table: entry i is at bytes [510-i*2 .. 512-i*2] (big-endian u16).
fn bt_entry(node: &[u8], i: usize) -> usize {
    u16_be(node, 510 - i * 2) as usize
}

// Record i spans [bt_entry(i) .. bt_entry(i+1)]
fn bt_record(node: &[u8], i: usize) -> &[u8] {
    let s = bt_entry(node, i);
    let e = bt_entry(node, i + 1);
    &node[s..e.min(node.len())]
}

// (file ID, first allocation block covered) → that record's extents.
type OverflowMap = std::collections::HashMap<(u32, u64), Vec<(u64, u64)>>;

// An extent record: three (start, count) pairs of allocation blocks, where a
// count of zero is an unused slot.
fn extent_record(b: &[u8]) -> Vec<(u64, u64)> {
    (0..3)
        .map(|i| (u16_be(b, i * 4) as u64, u16_be(b, i * 4 + 2) as u64))
        .filter(|&(_, count)| count > 0)
        .collect()
}

// ── HFS filesystem struct ─────────────────────────────────────────────────────

pub struct HfsFs {
    file: File,
    track_offset: u64,
    user_data_offset: u64,
    encoding: HfsEncoding,

    // HFS partition geometry
    part_ud: u64,       // partition start, in user-data bytes from disc start
    al_bl_st: u64,      // MDB.alBlSt: partition-relative device blocks to first alloc block
    al_blk_sz: u64,     // MDB.alBlkSiz: bytes per allocation block
    dev_per_ab: u64,    // device blocks (512 bytes) per allocation block

    // Catalog B-tree
    cat_ext: Vec<(u64, u64)>, // [(abs_alloc_block_start, count)]
    // Extents overflow B-tree: where files in more than three pieces keep the rest.
    // The map is read on first use; most discs have no such file.
    xt_ext: Vec<(u64, u64)>,
    overflow: Option<OverflowMap>,
    node_sz: u64,
    first_leaf: u32,

    pub volume_name: String,
}

impl HfsFs {
    pub fn new(
        mut file: File,
        track_offset: u64,
        user_data_offset: u64,
    ) -> Result<Self, String> {
        let mut buf = [0u8; 512];

        // ── 1. Locate the volume, with or without a partition map ────────────
        let part_ud = find_hfs_volume(&mut file, track_offset, user_data_offset)
            .ok_or("No HFS volume found on this track")?;

        // The device block size still comes from the driver descriptor when
        // there is one, since allocation blocks are counted in it.
        read_ud(&mut file, track_offset, user_data_offset, 0, &mut buf)?;
        let dev_blk_sz = if &buf[0..2] == b"ER" {
            let d = u16_be(&buf, 2) as u64;
            if d == 0 { DEV_BLOCK } else { d }
        } else {
            DEV_BLOCK
        };

        // ── 3. HFS MDB (at partition start + 1024 = volume block 2) ──────────
        read_ud(&mut file, track_offset, user_data_offset, part_ud + 1024, &mut buf)?;
        let sig = u16_be(&buf, 0);
        if sig != 0xD2D7 && sig != 0x4244 {
            return Err(format!("Unknown HFS MDB signature: {sig:#06x}"));
        }

        let al_bl_st   = u16_be(&buf, 0x1C) as u64;
        let al_blk_sz  = u32_be(&buf, 0x14) as u64;
        let dev_per_ab = al_blk_sz / dev_blk_sz;

        // Script code hint: drFndrInfo[3] high byte (0x5C + 12 = 0x68, high byte at
        // 0x6A). smJapanese=1. Plain HFS has no dependable per-volume text encoding
        // field — HFS+ was the first to record one per catalog record — and most
        // Japanese discs leave this zero, so treat it only as a positive hint and
        // otherwise sniff the catalog below.
        let script_code = buf[0x6A];
        let encoding = HfsEncoding::Roman; // provisional; replaced after sniffing

        let vn_len = buf[0x24] as usize;
        let volume_name_raw = buf[0x25..0x25 + vn_len.min(31)].to_vec();
        let volume_name = decode_mac(&volume_name_raw, encoding);

        // Catalog file extents at MDB offset 0x96 (3 × 4 bytes: u16 start + u16 count)
        let cat_ext = extent_record(&buf[0x96..]);
        let cat_size = u32_be(&buf, 0x92) as u64;
        // Extents overflow file: same layout at 0x86.
        let xt_ext = extent_record(&buf[0x86..]);
        if cat_ext.is_empty() {
            return Err("Catalog file has no extents".to_string());
        }

        // ── 4. B-tree header node (node 0 of catalog file) ───────────────────
        let cat_node0_ud = Self::alloc_to_ud(part_ud, al_bl_st, dev_per_ab, cat_ext[0].0);
        let mut node0 = [0u8; 512];
        read_ud(&mut file, track_offset, user_data_offset, cat_node0_ud, &mut node0)?;

        let num_recs = u16_be(&node0, 10);
        if num_recs == 0 {
            return Err("B-tree header node has no records".to_string());
        }
        // Record 0 = B-tree header record
        let hdr = bt_record(&node0, 0);
        if hdr.len() < 22 {
            return Err("B-tree header record too short".to_string());
        }
        let first_leaf = u32_be(hdr, 10);
        let node_sz    = u16_be(hdr, 18) as u64;
        let node_sz    = if node_sz == 0 { 512 } else { node_sz };

        let mut fs = HfsFs {
            file,
            track_offset,
            user_data_offset,
            encoding,
            part_ud,
            al_bl_st,
            al_blk_sz,
            dev_per_ab,
            cat_ext,
            xt_ext,
            overflow: None,
            node_sz,
            first_leaf,
            volume_name,
        };

        // The catalog itself can be in more than three pieces. Without the rest,
        // folders listed there are unreachable, but the others still work.
        if let Ok(all) = fs.all_extents(HFS_CATALOG_CNID, fs.cat_ext.clone(), cat_size) {
            fs.cat_ext = all;
        }

        // Now that the catalog is reachable, determine the real text encoding and
        // re-decode the volume name with it.
        fs.encoding = match encoding_override() {
            Some(forced) => forced,
            None if script_code == 1 => HfsEncoding::Japanese,
            None => fs.sniff_encoding(),
        };
        fs.volume_name = decode_mac(&volume_name_raw, fs.encoding);
        Ok(fs)
    }

    // Guess the volume's text encoding from its own file names. MacRoman maps every
    // byte, so it can never fail and thus can't discriminate; Shift-JIS can, which
    // makes it the one worth testing. A name votes Japanese only if it decodes as
    // Shift-JIS with no malformed sequences *and* yields at least one kana, kanji or
    // fullwidth character — so a MacRoman name with stray accents can't tip it.
    fn sniff_encoding(&mut self) -> HfsEncoding {
        let (mut jp, mut roman) = (0u32, 0u32);
        let mut node_num = self.first_leaf;
        let mut nodes = 0;
        while node_num != 0 && nodes < 16 && jp + roman < 64 {
            let Ok(node) = self.read_node(node_num) else { break };
            let num_recs = u16_be(&node, 10) as usize;
            for i in 0..num_recs {
                let rec = bt_record(&node, i);
                if rec.len() < 8 { continue; }
                let name_len = rec[6] as usize;
                if rec.len() < 7 + name_len { continue; }
                let raw = &rec[7..7 + name_len];
                if !raw.iter().any(|&b| b >= 0x80) { continue; } // pure ASCII: no vote
                let (decoded, _, had_err) = SHIFT_JIS.decode(raw);
                // Two full-width kana, not one, and not kanji. Accented Latin in
                // MacRoman is hard to tell from Shift-JIS, and every weaker test
                // fails on real discs:
                //   "Système" is 53 79 73 74 8F 6D 65, where 8F 6D is a genuine
                //   kanji, so counting kanji reads a French disc as Japanese;
                //   "À" is 0xCB, halfwidth katakana on its own, so counting
                //   halfwidth kana does the same;
                //   "École" is 83 63 6F 6C 65, and 83 63 is the katakana ツ — the
                //   lead bytes for full-width kana are 0x82 and 0x83, which in
                //   MacRoman are Ç and É, both ordinary in French.
                // Only the first accented letter can pair with the ASCII byte after
                // it, so a Western name yields at most one kana, while real
                // Japanese names run to three or more.
                let kana = decoded
                    .chars()
                    .filter(|c| matches!(*c as u32, 0x3040..=0x30FF))
                    .count();
                let japanese = kana >= 2;
                if !had_err && japanese { jp += 1 } else { roman += 1 }
            }
            node_num = u32_be(&node, 0);
            nodes += 1;
        }
        if jp > roman { HfsEncoding::Japanese } else { HfsEncoding::Roman }
    }

    // ── Geometry helpers ──────────────────────────────────────────────────────

    fn alloc_to_ud(part_ud: u64, al_bl_st: u64, dev_per_ab: u64, abs_ab: u64) -> u64 {
        part_ud + (al_bl_st + abs_ab * dev_per_ab) * DEV_BLOCK
    }

    fn ab_to_ud(&self, abs_ab: u64) -> u64 {
        Self::alloc_to_ud(self.part_ud, self.al_bl_st, self.dev_per_ab, abs_ab)
    }

    // Map byte offset within the catalog file to user-data byte position.
    fn catalog_ud(&self, file_offset: u64) -> u64 {
        self.extent_ud(&self.cat_ext, file_offset).unwrap_or(0) // should not be missing
    }

    // Map a byte offset within a file made of `extents` to a user-data position.
    fn extent_ud(&self, extents: &[(u64, u64)], file_offset: u64) -> Option<u64> {
        let mut block = file_offset / self.al_blk_sz;
        for &(start, count) in extents {
            if block < count {
                return Some(self.ab_to_ud(start + block) + file_offset % self.al_blk_sz);
            }
            block -= count;
        }
        None
    }

    // ── Extents overflow ──────────────────────────────────────────────────────

    // Every data-fork record of the extents overflow B-tree, keyed by file ID and
    // the fork's allocation block at which the record takes over.
    fn read_overflow(&mut self) -> Result<OverflowMap, String> {
        const BAD: &str = "Invalid HFS extents overflow file.";
        let mut map = OverflowMap::new();
        let mut node = vec![0u8; 512];
        let read = |fs: &mut Self, number: u32, node: &mut Vec<u8>| -> Result<(), String> {
            let ud = fs.extent_ud(&fs.xt_ext, number as u64 * 512).ok_or(BAD)?;
            read_ud(&mut fs.file, fs.track_offset, fs.user_data_offset, ud, node)
        };
        read(self, 0, &mut node)?;
        let mut next = u32_be(&node, 14 + 10); // first leaf, in the header record
        let mut visited = std::collections::HashSet::new();
        while next != 0 {
            if !visited.insert(next) { return Err(BAD.into()); }
            read(self, next, &mut node)?;
            for i in 0..u16_be(&node, 10) as usize {
                if 2 * (i + 2) > node.len() { return Err(BAD.into()); }
                // Key: length 7, fork type (0 data, 0xFF resource), file ID, start block.
                let Some(rec) = node.get(bt_entry(&node, i)..bt_entry(&node, i + 1)) else { return Err(BAD.into()) };
                if rec.len() < 20 || rec[0] != 7 || rec[1] != 0 { continue; }
                map.insert((u32_be(rec, 2), u16_be(rec, 6) as u64), extent_record(&rec[8..]));
            }
            next = u32_be(&node, 0);
        }
        Ok(map)
    }

    // A data fork's extents, completed from the overflow file when the three in
    // its own record do not cover `length` bytes. Never returns a partial map.
    fn all_extents(&mut self, cnid: u32, mut extents: Vec<(u64, u64)>, length: u64) -> Result<Vec<(u64, u64)>, String> {
        loop {
            let blocks: u64 = extents.iter().map(|e| e.1).sum();
            if blocks * self.al_blk_sz >= length { return Ok(extents); }
            if self.overflow.is_none() { self.overflow = Some(self.read_overflow()?); }
            match self.overflow.as_ref().and_then(|map| map.get(&(cnid, blocks))) {
                Some(more) if !more.is_empty() => extents.extend(more),
                _ => return Err("Incomplete HFS allocation map.".into()),
            }
        }
    }

    // ── B-tree node read ──────────────────────────────────────────────────────

    fn read_node(&mut self, node_num: u32) -> Result<Vec<u8>, String> {
        let file_off = node_num as u64 * self.node_sz;
        let ud = self.catalog_ud(file_off);
        let mut buf = vec![0u8; self.node_sz as usize];
        read_ud(&mut self.file, self.track_offset, self.user_data_offset, ud, &mut buf)?;
        Ok(buf)
    }

    // ── Catalog scanning ──────────────────────────────────────────────────────

    // Walk leaf node chain looking for records with parentID == dir_cnid.
    fn scan_dir(&mut self, dir_cnid: u32) -> Result<Vec<DiscEntry>, String> {
        let mut result: Vec<DiscEntry> = Vec::new();
        let mut node_num = self.first_leaf;

        loop {
            if node_num == 0 {
                break;
            }
            let node = self.read_node(node_num)?;
            let flink = u32_be(&node, 0);
            let num_recs = u16_be(&node, 10) as usize;

            let mut stop = false;
            for i in 0..num_recs {
                let rec = bt_record(&node, i);
                if rec.len() < 8 {
                    continue;
                }
                // Catalog key: [0]=keyLen [1]=reserved [2-5]=parentID [6]=nameLen [7+]=name
                let key_len   = rec[0] as usize;
                let parent_id = u32_be(rec, 2);
                if parent_id < dir_cnid {
                    continue;
                }
                if parent_id > dir_cnid {
                    stop = true;
                    break;
                }
                let name_len = rec[6] as usize;
                if rec.len() < 7 + name_len {
                    continue;
                }
                let name = decode_mac(&rec[7..7 + name_len], self.encoding);

                // Data starts after key, padded to even offset
                let key_total = 1 + key_len + (1 + key_len) % 2;
                if rec.len() <= key_total + 2 {
                    continue;
                }
                let data = &rec[key_total..];
                if data.is_empty() { continue; }
                let rec_type = data[0];

                let entry = match rec_type {
                    // Directory record
                    1 if data.len() >= 18 => {
                        let cnid     = u32_be(data, 6);
                        let mod_date = u32_be(data, 14);
                        DiscEntry {
                            is_xa: false,
                            deleted: false,
                            name,
                            is_dir: true,
                            lba: cnid,
                            size: 0,
                            size_bytes: 0,
                            modified: mac_date(mod_date),
                        }
                    }
                    // File record
                    2 if data.len() >= 52 => {
                        let cnid     = u32_be(data, 20);
                        let lgl_len  = u32_be(data, 26);
                        let mod_date = u32_be(data, 48);
                        DiscEntry {
                            is_xa: false,
                            deleted: false,
                            name,
                            is_dir: false,
                            lba: cnid,
                            size: lgl_len.into(),
                            size_bytes: lgl_len.into(),
                            modified: mac_date(mod_date),
                        }
                    }
                    _ => continue,
                };
                result.push(entry);
            }

            if stop {
                break;
            }
            node_num = flink;
        }

        Ok(result)
    }

    // Find CNID of a direct child of parent_cnid with the given name.
    fn find_cnid(&mut self, parent_cnid: u32, child_name: &str) -> Result<u32, String> {
        let mut node_num = self.first_leaf;
        loop {
            if node_num == 0 {
                break;
            }
            let node = self.read_node(node_num)?;
            let flink = u32_be(&node, 0);
            let num_recs = u16_be(&node, 10) as usize;

            let mut stop = false;
            for i in 0..num_recs {
                let rec = bt_record(&node, i);
                if rec.len() < 8 {
                    continue;
                }
                let key_len   = rec[0] as usize;
                let parent_id = u32_be(rec, 2);
                if parent_id < parent_cnid { continue; }
                if parent_id > parent_cnid { stop = true; break; }
                let name_len = rec[6] as usize;
                if rec.len() < 7 + name_len { continue; }
                let name = decode_mac(&rec[7..7 + name_len], self.encoding);
                if !name.eq_ignore_ascii_case(child_name) { continue; }

                let key_total = 1 + key_len + (1 + key_len) % 2;
                if rec.len() <= key_total { continue; }
                let data = &rec[key_total..];
                if data.is_empty() { continue; }
                match data[0] {
                    1 if data.len() >= 10 => return Ok(u32_be(data, 6)),
                    2 if data.len() >= 24 => return Ok(u32_be(data, 20)),
                    _ => {}
                }
            }
            if stop { break; }
            node_num = flink;
        }
        Err(format!("Not found: '{child_name}'"))
    }

    // Resolve a slash-separated path to the CNID of the target directory.
    fn resolve(&mut self, path: &str) -> Result<u32, String> {
        let mut cnid = HFS_ROOT_CNID;
        for seg in path.split('/').filter(|s| !s.is_empty()) {
            cnid = self.find_cnid(cnid, seg)?;
        }
        Ok(cnid)
    }

    // ── Public API ────────────────────────────────────────────────────────────

    pub fn list_directory(&mut self, dir_path: &str) -> Result<Vec<DiscEntry>, String> {
        let cnid = self.resolve(dir_path)?;
        self.scan_dir(cnid)
    }

    pub fn extract_file(&mut self, file_path: &str, dest_path: &str) -> Result<(), String> {
        crate::entry_tools::write_to_path(dest_path, |out| self.copy_file_to(file_path, out))
    }

    pub(crate) fn copy_file_to(&mut self, file_path: &str, dest: &mut dyn Write) -> Result<(), String> {
        let (dir, fname) = match file_path.rfind('/') {
            Some(i) => (&file_path[..i], &file_path[i + 1..]),
            None    => ("", file_path),
        };
        let dir_cnid = if dir.is_empty() || dir == "/" {
            HFS_ROOT_CNID
        } else {
            self.resolve(dir)?
        };

        // Find the file record to get data fork extents
        let extents = self.find_file_extents(dir_cnid, fname)?;


        let (lgl_len, exts) = extents;
        let mut remaining = lgl_len as u64;

        for (start_ab, count) in exts {
            for ab in 0..count {
                if remaining == 0 { break; }
                let ud = self.ab_to_ud(start_ab + ab);
                let to_write = remaining.min(self.al_blk_sz) as usize;
                let mut buf = vec![0u8; self.al_blk_sz as usize];
                read_ud(&mut self.file, self.track_offset, self.user_data_offset, ud, &mut buf)?;
                dest.write_all(&buf[..to_write])
                    .map_err(|e| format!("Write error: {e}"))?;
                remaining -= to_write as u64;
            }
            if remaining == 0 { break; }
        }
        Ok(())
    }

    // Physical allocation metadata for the selected data fork. HFS folders
    // have catalog records, rather than their own ISO-style directory extents.
    pub(crate) fn entry_location(&mut self, file_path: &str) -> Result<crate::entry_tools::Location, String> {
        let path = file_path.trim_matches('/');
        let root = path.is_empty();
        let (parent, name) = path.rsplit_once('/').unwrap_or(("", path));
        let parent_cnid = if root { 1 } else if parent.is_empty() { HFS_ROOT_CNID } else { self.resolve(parent)? };
        let mut node_num = self.first_leaf;
        let mut visited = std::collections::HashSet::new();
        while node_num != 0 {
            if visited.len() >= 200_000 || !visited.insert(node_num) { return Err("Invalid HFS catalog chain.".into()); }
            let node = self.read_node(node_num)?;
            for i in 0..u16_be(&node,10) as usize {
                let rec = bt_record(&node,i);
                if rec.len() < 8 || u32_be(rec,2) != parent_cnid { continue; }
                let name_len = rec[6] as usize;
                if rec.len() < 7 + name_len { continue; }
                if !root && !decode_mac(&rec[7..7+name_len],self.encoding).eq_ignore_ascii_case(name) { continue; }
                let key_len = rec[0] as usize;
                let key_total = 1 + key_len + (1 + key_len) % 2;
                let Some(data) = rec.get(key_total..) else { continue; };
                if data.len() < 10 { continue; }
                if root && (data[0] != 1 || u32_be(data,6) != HFS_ROOT_CNID) { continue; }
                if data[0] == 1 {
                    // A record can cross allocation boundaries in the catalog.
                    let mut offset = node_num as u64 * self.node_sz + bt_entry(&node,i) as u64;
                    let mut remaining = rec.len() as u64;
                    let mut ranges = Vec::new();
                    while remaining > 0 {
                        let at = self.catalog_ud(offset);
                        if at == 0 { return Err("Incomplete HFS allocation map.".into()); }
                        let len = remaining.min(self.al_blk_sz - offset % self.al_blk_sz);
                        ranges.push((at,len)); offset += len; remaining -= len;
                    }
                    return crate::entry_tools::Location::from_track_bytes(true,rec.len() as u64,ranges,UD_PER_SECTOR);
                }
                if data[0] != 2 || data.len() < 86 { continue; }
                let length = u32_be(data,26) as u64;
                let mut remaining = length;
                let mut ranges = Vec::new();
                // Refuses a partial map rather than inventing a final sector.
                for (start, count) in self.all_extents(u32_be(data, 20), extent_record(&data[74..]), length)? {
                    let len = remaining.min(count * self.al_blk_sz);
                    if len > 0 { ranges.push((self.ab_to_ud(start),len)); remaining -= len; }
                }
                return crate::entry_tools::Location::from_track_bytes(false,length,ranges,UD_PER_SECTOR);
            }
            node_num = u32_be(&node,0);
        }
        Err(format!("File not found: {file_path}"))
    }

    // ── Internal: find file extents ───────────────────────────────────────────

    // Returns (logical_length, vec of (abs_alloc_block_start, count))
    fn find_file_extents(
        &mut self,
        parent_cnid: u32,
        name: &str,
    ) -> Result<(u32, Vec<(u64, u64)>), String> {
        let mut node_num = self.first_leaf;
        loop {
            if node_num == 0 { break; }
            let node = self.read_node(node_num)?;
            let flink = u32_be(&node, 0);
            let num_recs = u16_be(&node, 10) as usize;
            let mut stop = false;
            for i in 0..num_recs {
                let rec = bt_record(&node, i);
                if rec.len() < 8 { continue; }
                let key_len   = rec[0] as usize;
                let parent_id = u32_be(rec, 2);
                if parent_id < parent_cnid { continue; }
                if parent_id > parent_cnid { stop = true; break; }
                let name_len = rec[6] as usize;
                if rec.len() < 7 + name_len { continue; }
                if !decode_mac(&rec[7..7 + name_len], self.encoding).eq_ignore_ascii_case(name) { continue; }

                let key_total = 1 + key_len + (1 + key_len) % 2;
                if rec.len() <= key_total { continue; }
                let data = &rec[key_total..];
                if data.is_empty() || data[0] != 2 || data.len() < 86 { continue; }

                let lgl_len = u32_be(data, 26);
                // Data fork extents: 3 × (u16 start, u16 count) at data offset 74
                let first = extent_record(&data[74..]);
                let cnid = u32_be(data, 20);
                return Ok((lgl_len, self.all_extents(cnid, first, lgl_len as u64)?));
            }
            if stop { break; }
            node_num = flink;
        }
        Err(format!("File not found: '{name}'"))
    }
}

// ── Detection ─────────────────────────────────────────────────────────────────

/// Returns true when the disc image at the given track parameters contains an
/// Apple Macintosh HFS filesystem (detected via DDR → APM → MDB chain).
pub fn is_hfs_disc(
    bin_path: &std::path::Path,
    track_offset: u64,
    user_data_offset: u64,
) -> bool {
    let Ok(mut f) = File::open(bin_path) else { return false };
    let Some(part_ud) = find_hfs_volume(&mut f, track_offset, user_data_offset) else {
        return false;
    };
    // Confirm the volume really is there, rather than trusting a partition
    // entry that says so.
    let mut buf = [0u8; 512];
    read_ud(&mut f, track_offset, user_data_offset, part_ud + 1024, &mut buf).is_ok()
        && looks_like_mdb(&buf)
}

#[cfg(test)]
mod encoding_tests {
    use super::*;

    /// The decision sniff_encoding makes for one catalog name.
    fn votes_japanese(raw: &[u8]) -> bool {
        let (decoded, _, had_err) = SHIFT_JIS.decode(raw);
        let kana = decoded
            .chars()
            .filter(|c| matches!(*c as u32, 0x3040..=0x30FF))
            .count();
        !had_err && kana >= 2
    }

    // The names from issue #9: a French Mac disc whose accented MacRoman bytes
    // are all valid Shift-JIS, which used to be read as Japanese and rendered
    // "Système" as "Syst<kanji>e".
    #[test]
    fn french_macroman_names_are_not_mistaken_for_japanese() {
        // "Système" — è is 0x8F in MacRoman, and 8F 6D is a real Shift-JIS kanji.
        let systeme = b"Syst\x8Fme";
        // "Polices de caractères"
        let caracteres = b"Polices de caract\x8Fres";
        // "Mise à jour Système 7.5" — à is 0x88.
        let mise_a_jour = b"Mise \x88 jour Syst\x8Fme 7.5";
        // "À placer dans le Système" — À is 0xCB.
        let a_placer = b"\xCB placer dans le Syst\x8Fme";

        for (label, raw) in [
            ("Système", &systeme[..]),
            ("caractères", &caracteres[..]),
            ("Mise à jour", &mise_a_jour[..]),
            ("À placer", &a_placer[..]),
        ] {
            assert!(!votes_japanese(raw), "{label} must not vote Japanese");
            let decoded = decode_mac(raw, HfsEncoding::Roman);
            assert!(!decoded.contains('\u{FFFD}'), "{label} decoded with replacements: {decoded}");
        }

        // Spelling out what used to go wrong: as Shift-JIS these turn into kanji.
        let (as_jp, _, err) = SHIFT_JIS.decode(&systeme[..]);
        assert!(!err, "the mis-detection was silent, which is why it slipped through");
        assert!(as_jp.chars().any(|c| matches!(c as u32, 0x4E00..=0x9FFF)),
            "expected the old kanji misreading, got {as_jp}");
    }

    // É and Ç are the Shift-JIS lead bytes for full-width kana, and both are
    // everyday letters in French — "École" decodes to the katakana ツ followed by
    // "ole". One kana is all a Western name can produce, because only the first
    // accented letter pairs with the byte after it.
    #[test]
    fn accented_french_words_beginning_with_e_acute_are_not_japanese() {
        // École, Économie, Étude, Édition, Élément — Mac OS Roman.
        for (label, raw) in [
            ("École", &b"\x83cole"[..]),
            ("Économie", &b"\x83conomie"[..]),
            ("Étude", &b"\x83tude"[..]),
            ("Édition", &b"\x83dition"[..]),
            ("Élément", &b"\x83l\x8ement"[..]),
            ("État", &b"\x83tat"[..]),
        ] {
            assert!(!votes_japanese(raw), "{label} must not vote Japanese");
        }
    }

    // Real Japanese names must still be detected, so the fix cannot simply be
    // "never say Japanese".
    #[test]
    fn japanese_names_still_vote_japanese() {
        for (label, raw) in [
            // メッセージ — katakana
            ("messeeji", vec![0x83u8, 0x81, 0x83, 0x62, 0x83, 0x5A, 0x81, 0x5B, 0x83, 0x57]),
            // ときメモ — hiragana and katakana
            ("tokimemo", vec![0x82u8, 0xC6, 0x82, 0xAB, 0x83, 0x81, 0x83, 0x82]),
        ] {
            assert!(votes_japanese(&raw), "{label} should vote Japanese");
        }
    }

    #[test]
    fn the_override_wins_over_detection() {
        use std::sync::atomic::Ordering;
        ENCODING_OVERRIDE.store(2, Ordering::Relaxed);
        assert_eq!(encoding_override(), Some(HfsEncoding::Japanese));
        ENCODING_OVERRIDE.store(1, Ordering::Relaxed);
        assert_eq!(encoding_override(), Some(HfsEncoding::Roman));
        ENCODING_OVERRIDE.store(0, Ordering::Relaxed);
        assert_eq!(encoding_override(), None, "0 means fall back to detection");
    }
}
