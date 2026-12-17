use flac_bound::FlacEncoder;
use flate2::read::{DeflateDecoder, ZlibDecoder};
use zstd;
use aes::Aes128;
use cbc::Decryptor;
use aes::cipher::{BlockDecryptMut, KeyIvInit, block_padding::NoPadding};
#[cfg(target_os = "windows")]
use std::os::windows::process::CommandExt;
#[cfg(target_os = "windows")]
const CREATE_NO_WINDOW: u32 = 0x08000000;
use mp3lame_encoder::{Builder as Mp3Builder, DualPcm, FlushGap};
use iso9660::{ISO9660, ISO9660Reader, DirectoryEntry, NameSpace};
use serde::Serialize;
use std::fs::{self, File};
use std::io::{self, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex, OnceLock};
use tauri::{Emitter, Manager};
use chd::Chd;
use chd::read::ChdReader;

mod audio_export;
mod audio_disc;
#[cfg(test)] // Keep the offline core in CI while network access awaits approval.
mod accuraterip;
mod audio_metadata;
mod audio_services;
mod ctdb;
#[cfg(feature = "automation")]
pub mod automation;
mod bincue;
mod disc_info;
mod subchannel;
mod disc_report;
mod entry_tools;
mod skeleton;
mod cab_archive;
mod chd_cue;
mod convert;
#[cfg(test)]
mod audio_codec_tests;
mod cdtext;
mod disc_dump;
#[cfg(any(target_os = "macos", test))]
mod optical_macos;
use disc_dump::{RedumperDumpState, start_redumper_dump, cancel_redumper_dump, get_dump_job, refine_redumper_dump, inspect_redumper_dump, refine_existing_redumper_dump, preview_redumper_command};
mod cdi_filesystem;
mod extract_job;
mod extraction_paths;
use extract_job::{ExtractJob, ExtractReport};
mod fat_filesystem;
mod fatx_filesystem;
mod gcm_filesystem;
mod gcz_reader;
mod kryoflux;
mod hfs_filesystem;
mod listing;
mod lindbergh;
mod ird;
mod nitro_filesystem;
mod pce_filesystem;
mod ps3;
mod raw_volume;
mod ps3_meta;
mod tar_archive;
mod threedo_filesystem;
mod udf_filesystem;
mod vpk_archive;
mod wbfs_reader;
mod wia_reader;
mod wii_partition;
mod wux_reader;
mod wux_writer;
mod xdvdfs_filesystem;
mod zarchive;
mod zip_archive;
#[cfg(test)]
mod cue_resolution_tests;
#[cfg(test)]
mod extraction_collision_tests;
#[cfg(test)]
mod extraction_integrity_tests;

// Spawn a system tool without the AppImage's library/Python env overrides bleeding in.
// Linux-only: used by the cdemu/udisksctl/lsblk disc-mounting helpers.
#[cfg(target_os = "linux")]
fn syscmd(program: &str) -> Command {
    let mut cmd = Command::new(program);
    cmd.env_remove("LD_LIBRARY_PATH")
       .env_remove("LD_PRELOAD")
       .env_remove("PYTHONHOME")
       .env_remove("PYTHONPATH");
    cmd
}

fn copy_dir_recursive(src: &Path, dst: &Path, job: &mut ExtractJob) -> Result<(), String> {
    fs::create_dir_all(dst).map_err(|e| format!("Cannot create dir {:?}: {e}", dst))?;
    for entry in fs::read_dir(src).map_err(|e| format!("Cannot read dir {:?}: {e}", src))? {
        let entry = entry.map_err(|e| format!("Read error: {e}"))?;
        let child_dst = dst.join(entry.file_name());
        if entry.metadata().map(|m| m.is_dir()).unwrap_or(false) {
            if let Err(e) = fs::read_dir(entry.path()) {
                job.fail(&entry.path().to_string_lossy(), format!("Read error: {e}"));
                continue;
            }
            copy_dir_recursive(&entry.path(), &child_dst, job)?;
        } else {
            job.file(&entry.path().to_string_lossy(), || {
                fs::copy(entry.path(), &child_dst).map(|_| ()).map_err(|e| {
                    let full = e.kind() == io::ErrorKind::StorageFull;
                    format!("{}{e}", if full { extract_job::OUTPUT_FAILED } else { "Copy error: " })
                })
            })?;
        }
    }
    Ok(())
}

fn unix_secs_to_string(secs: u64) -> String {
    // Gregorian calendar computation; accurate for dates 1970–2099.
    let s = secs % 60;
    let mins = secs / 60;
    let m = mins % 60;
    let hours = mins / 60;
    let h = hours % 24;
    let mut days = hours / 24; // days since 1970-01-01
    let mut year = 1970u64;
    loop {
        let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
        let dy = if leap { 366 } else { 365 };
        if days < dy { break; }
        days -= dy;
        year += 1;
    }
    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let month_days: [u64; 12] = [31, if leap { 29 } else { 28 }, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31];
    let mut month = 1u64;
    for &md in &month_days {
        if days < md { break; }
        days -= md;
        month += 1;
    }
    format!("{year}-{month:02}-{day:02} {h:02}:{m:02}:{s:02}", day = days + 1)
}

// ── BIN/CUE support ──────────────────────────────────────────────────────────

const RAW_SECTOR_SIZE: u64 = 2352;

struct TrackFile {
    file: File,
    track_offset: u64,
    user_data_offset: u64,
    stride: u64,       // bytes per sector (2048, 2336, or 2352)
    lba_offset: u64,   // for single-BIN legacy mode
    start_lba: u64,    // absolute disc LBA of first sector (for multi-BIN dispatch)
    sector_count: u64, // 0 = unknown / unlimited
    descramble: bool,  // ECMA-130 XOR on read (for .scram files)
}

pub struct MultiTrackBinReader {
    tracks: Vec<TrackFile>,
    root_idx: usize,
    multi_bin: bool,
}

impl MultiTrackBinReader {
    fn single(file: File, track_offset: u64, user_data_offset: u64, stride: u64, lba_offset: u64) -> Self {
        MultiTrackBinReader {
            tracks: vec![TrackFile {
                file, track_offset, user_data_offset, stride, lba_offset,
                start_lba: lba_offset, sector_count: 0, descramble: false,
            }],
            root_idx: 0,
            multi_bin: false,
        }
    }

    fn single_descrambled(file: File, track_offset: u64, user_data_offset: u64, stride: u64, lba_offset: u64) -> Self {
        MultiTrackBinReader {
            tracks: vec![TrackFile {
                file, track_offset, user_data_offset, stride, lba_offset,
                start_lba: lba_offset, sector_count: 0, descramble: true,
            }],
            root_idx: 0,
            multi_bin: false,
        }
    }
}

impl ISO9660Reader for MultiTrackBinReader {
    fn read_at(&mut self, buf: &mut [u8], lba: u64) -> io::Result<usize> {
        if !self.multi_bin {
            // Single-BIN: use lba_offset for multisession compat (same as old BinCueReader).
            let t = &mut self.tracks[self.root_idx];
            let adjusted = if lba >= t.lba_offset { lba - t.lba_offset } else { lba };
            if t.descramble {
                let pos = t.track_offset + adjusted * t.stride;
                t.file.seek(SeekFrom::Start(pos))?;
                let mut sector = [0u8; 2352];
                t.file.read_exact(&mut sector)?;
                let table = cdi_filesystem::scramble_table();
                for i in 12..2352usize { sector[i] ^= table[i - 12]; }
                let start = t.user_data_offset as usize;
                let len = buf.len().min(2352 - start);
                buf[..len].copy_from_slice(&sector[start..start + len]);
                return Ok(len);
            }
            let pos = t.track_offset + adjusted * t.stride + t.user_data_offset;
            t.file.seek(SeekFrom::Start(pos))?;
            return t.file.read(buf);
        }
        let Some((idx, adjusted)) = self.locate(lba) else { return Ok(0) };
        let t = &mut self.tracks[idx];
        let pos = t.track_offset.wrapping_add_signed(adjusted * t.stride as i64) + t.user_data_offset;
        t.file.seek(SeekFrom::Start(pos))?;
        t.file.read(buf)
    }

    // Raw CD-ROM XA payload (2336 bytes: subheader + data + EDC, i.e. everything
    // after the 16-byte sync+header) for one sector. Only Mode 2 raw sources
    // (stride 2352, user_data_offset 24) carry a subheader; everything else
    // returns 0 so callers keep the logical 2048-byte view.
    fn read_raw_sector(&mut self, lba: u64, out: &mut [u8]) -> io::Result<usize> {
        self.read_sector_from(lba, 16, out)
    }

    // The whole 2352-byte sector, sync and header included.
    fn read_full_sector(&mut self, lba: u64, out: &mut [u8]) -> io::Result<usize> {
        self.read_sector_from(lba, 0, out)
    }
}

impl MultiTrackBinReader {
    // Which track holds a sector, and where in it. Descriptors (LBA < 32) are
    // addressed from the start of the root track, everything else by absolute
    // LBA. A BIN can also store the gap before its track, and files do live
    // there: those come out negative.
    // None is a sector no data track holds, such as a Photo CD's audio.
    fn locate(&self, lba: u64) -> Option<(usize, i64)> {
        if lba < 32 { return Some((self.root_idx, lba as i64)); }
        self.tracks.iter().position(|t| lba >= t.start_lba && (t.sector_count == 0 || lba < t.start_lba + t.sector_count))
            .or_else(|| self.tracks.iter().position(|t| lba < t.start_lba && t.start_lba - lba <= t.track_offset / t.stride))
            .map(|i| (i, lba as i64 - self.tracks[i].start_lba as i64))
            // Some later sessions address their own sectors from zero.
            .or_else(|| {
                let count = self.tracks[self.root_idx].sector_count;
                (count == 0 || lba < count).then_some((self.root_idx, lba as i64))
            })
    }

    // Open every data track of a disc, rooted at the one that holds the volume.
    fn for_tracks(tracks: &[DataTrack], root_idx: usize) -> Result<Self, String> {
        let tracks = tracks.iter().map(|t| Ok(TrackFile {
            file: File::open(&t.bin_path).map_err(|e| format!("Cannot open BIN: {e}"))?,
            track_offset: t.track_offset,
            user_data_offset: t.user_data_offset,
            stride: t.stride,
            lba_offset: t.lba_offset,
            start_lba: t.lba_offset,
            sector_count: t.sector_count,
            descramble: t.descramble,
        })).collect::<Result<Vec<_>, String>>()?;
        Ok(MultiTrackBinReader { tracks, root_idx, multi_bin: true })
    }

    // Whether the root directory named by the volume descriptor is really there.
    fn has_root_directory(&mut self) -> bool {
        let mut sector = [0u8; 2048];
        if self.read_at(&mut sector, 16).ok() != Some(2048) || &sector[1..6] != b"CD001" { return false; }
        let root = u32::from_le_bytes(sector[158..162].try_into().unwrap()) as u64;
        // Its first record is the directory itself: name length 1, name 0.
        self.read_at(&mut sector, root).ok() == Some(2048)
            && sector[0] >= 34 && sector[25] & 2 != 0 && sector[32] == 1 && sector[33] == 0
    }

    // Shared body for the two raw reads: locate the track holding `lba`, pull the
    // whole sector, descramble if needed, and hand back everything from `skip`.
    fn read_sector_from(&mut self, lba: u64, skip: usize, out: &mut [u8]) -> io::Result<usize> {
        let (idx, adjusted) = if !self.multi_bin {
            let t = &self.tracks[self.root_idx];
            let adj = if lba >= t.lba_offset { lba - t.lba_offset } else { lba };
            (self.root_idx, adj as i64)
        } else {
            match self.locate(lba) { Some(found) => found, None => return Ok(0) }
        };
        let t = &mut self.tracks[idx];
        if t.stride != RAW_SECTOR_SIZE || t.user_data_offset != 24 {
            return Ok(0); // not a Mode 2 raw sector layout
        }
        let pos = t.track_offset.wrapping_add_signed(adjusted * t.stride as i64);
        t.file.seek(SeekFrom::Start(pos))?;
        let mut sector = [0u8; 2352];
        let mut filled = 0usize;
        loop {
            let r = t.file.read(&mut sector[filled..])?;
            if r == 0 { break; }
            filled += r;
            if filled == 2352 { break; }
        }
        if filled <= skip { return Ok(0); }
        if t.descramble {
            let table = cdi_filesystem::scramble_table();
            for i in 12..filled { sector[i] ^= table[i - 12]; }
        }
        let payload = &sector[skip..filled];
        let n = out.len().min(payload.len());
        out[..n].copy_from_slice(&payload[..n]);
        Ok(n)
    }
}

#[derive(Clone)]
struct DataTrack {
    bin_path: PathBuf,
    track_offset: u64,
    user_data_offset: u64,
    stride: u64,
    lba_offset: u64,
    descramble: bool,
    // Green Book CD-i Form 2 sectors reserve their final four bytes for
    // mastering quality control; they are not guaranteed to contain an EDC.
    form2_edc_reserved: bool,
    sector_count: u64,
}

// Read the absolute disc LBA encoded in the MODE1/MODE2 sector header at
// `byte_offset` within the file.  Returns 0 if the sync pattern is absent.
fn sector_lba_at(path: &Path, byte_offset: u64) -> u64 {
    let Ok(mut f) = File::open(path) else { return 0 };
    let mut hdr = [0u8; 15];
    if f.seek(SeekFrom::Start(byte_offset)).is_err() { return 0 }
    if f.read_exact(&mut hdr).is_err() { return 0 }
    const SYNC: [u8; 12] = [0x00,0xFF,0xFF,0xFF,0xFF,0xFF,0xFF,0xFF,0xFF,0xFF,0xFF,0x00];
    if hdr[0..12] != SYNC { return 0 }
    fn bcd(b: u8) -> u64 { (b >> 4) as u64 * 10 + (b & 0x0F) as u64 }
    let abs_lba = (bcd(hdr[12]) * 60 + bcd(hdr[13])) * 75 + bcd(hdr[14]);
    // CD physical MSF is offset by 150 sectors (2-second pregap) from LBA 0
    abs_lba.saturating_sub(150)
}

// Scan an ISO 9660 directory record's System Use area for the SUSP `SP`
// indicator (magic 0xBE 0xEF), which signals Rock Ridge / SUSP extensions.
fn iso_dir_record_has_susp(sector: &[u8]) -> bool {
    if sector.len() < 34 { return false; }
    let len_dr = sector[0] as usize;
    let len_fi = sector[32] as usize;
    let pad = if len_fi % 2 == 0 { 1 } else { 0 };
    let su_start = 33 + len_fi + pad;
    if len_dr < su_start || len_dr > sector.len() { return false; }
    let su = &sector[su_start..len_dr];
    let mut p = 0;
    while p + 6 < su.len() {
        let l = su[p + 2] as usize;
        if l < 4 || p + l > su.len() { break; }
        if &su[p..p + 2] == b"SP" && su[p + 4] == 0xBE && su[p + 5] == 0xEF {
            return true;
        }
        p += l;
    }
    false
}

// Given the Primary Volume Descriptor sector and a reader that yields the 2048
// user-data bytes for a volume LBA, return any name spaces / boot records
// layered on top of base ISO 9660: Rock Ridge, El Torito, and Joliet.
fn iso_extra_filesystems(pvd: &[u8], mut read_lba: impl FnMut(u64) -> Option<[u8; 2048]>) -> Vec<String> {
    let mut extra = Vec::new();
    // Rock Ridge: probe the root directory's "." record. The PVD carries the
    // root directory record at BP 157-190; its extent location is a both-endian
    // u32 whose little-endian half starts at offset 158.
    if pvd.len() >= 162 {
        let root_lba = read_u32_le(pvd, 158) as u64;
        if let Some(sec) = read_lba(root_lba) {
            if iso_dir_record_has_susp(&sec) {
                extra.push("Rock Ridge".to_string());
            }
        }
    }
    // El Torito boot record and Joliet supplementary descriptor live in the
    // volume descriptor set (LBA 17 onward, terminated by a type 0xFF record).
    for lba in 17u64..32 {
        let Some(d) = read_lba(lba) else { break };
        match d[0] {
            0xFF => break,
            0x00 => {
                if &d[1..6] == b"CD001" && d[7..39].starts_with(b"EL TORITO SPECIFICATION") {
                    extra.push("El Torito".to_string());
                }
            }
            0x02 => {
                let esc = &d[88..120];
                if esc.starts_with(b"%/@") || esc.starts_with(b"%/C") || esc.starts_with(b"%/E") {
                    extra.push("Joliet".to_string());
                }
            }
            _ => {}
        }
    }
    // Every ISO 9660 volume carries a Path Table; expose it as a diagnostic view.
    extra.push("Path Table".to_string());
    extra
}

fn detect_filesystems_in_bin(bin_path: &Path, track_offset: u64, user_data_offset: u64, stride: u64, lba_offset: u64, descramble: bool) -> Vec<String> {
    if cdi_filesystem::is_cdi_disc(bin_path, track_offset, user_data_offset, lba_offset, descramble) {
        return vec!["CD-i".to_string()];
    }
    if pce_filesystem::is_pce_disc(bin_path, track_offset, user_data_offset) {
        return vec!["PC Engine CD-ROM".to_string()];
    }
    if threedo_filesystem::is_threedo_disc(bin_path, track_offset, user_data_offset) {
        return vec!["3DO OperaFS".to_string()];
    }
    if user_data_offset == 0 {
        if let Some(kind) = gcm_filesystem::detect_gcm_disc(bin_path) {
            return vec![gcm_kind_label(kind)];
        }
        // FATX/XTAF dev-drive or HDD image (Xbox / Xbox 360).
        if track_offset == 0 && fatx_filesystem::is_fatx_image(bin_path) {
            return vec!["FATX".to_string()];
        }
    }

    let mut result: Vec<String> = Vec::new();

    // XDVDFS is added first; fall through to also detect ISO 9660 so that
    // full Xbox DVD dumps show both the game partition and the DVD-Video zone.
    if user_data_offset == 0 && xdvdfs_filesystem::is_xdvdfs_disc(bin_path, track_offset) {
        result.push("XDVDFS".to_string());
    }

    let has_hfs = hfs_filesystem::is_hfs_disc(bin_path, track_offset, user_data_offset);
    if has_hfs {
        result.push("HFS".to_string());
    }

    // UDF-bridge discs (most video/data DVDs) carry both UDF and ISO 9660, so
    // record UDF but keep probing for ISO 9660 below rather than returning early.
    if udf_filesystem::is_udf_disc(bin_path, track_offset, user_data_offset) {
        let version = File::open(bin_path).ok()
            .and_then(|f| udf_filesystem::UdfFs::new(f, track_offset, user_data_offset).ok())
            .map(|u| u.udf_version.clone())
            .unwrap_or_else(|| "UDF".to_string());
        result.push(version);
    }

    // Probe for ISO 9660 by verifying the PVD signature at LBA 16.
    // This runs even when HFS was found, to detect Mac/PC hybrid discs.
    // The track's real sector size, not a guess. Assuming 2352 whenever there
    // is a user-data offset silently broke every image with subchannel data
    // appended: at 2448 bytes a sector, the scan lands 96 bytes earlier per
    // sector and by LBA 16 is 1536 bytes adrift, so it found nothing. Two MDS
    // dumps here were affected, and the "assume ISO 9660" fallback that used to
    // sit at the end of this function hid it by reporting the right answer for
    // the wrong reason.
    let stride = if stride > 0 {
        stride
    } else if user_data_offset > 0 {
        RAW_SECTOR_SIZE
    } else {
        2048
    };
    if let Ok(mut f) = File::open(bin_path) {
        let adj16 = if 16u64 >= lba_offset { 16 - lba_offset } else { 16 };
        let read_ud = |f: &mut File, adj: u64| -> Option<[u8; 2048]> {
            if descramble {
                let pos = track_offset + adj * stride;
                f.seek(SeekFrom::Start(pos)).ok()?;
                let mut sector = [0u8; 2352];
                f.read_exact(&mut sector).ok()?;
                let table = cdi_filesystem::scramble_table();
                for i in 12..2352usize { sector[i] ^= table[i - 12]; }
                let start = user_data_offset as usize;
                let mut buf = [0u8; 2048];
                buf.copy_from_slice(&sector[start..start + 2048]);
                Some(buf)
            } else {
                let pos = track_offset + adj * stride + user_data_offset;
                f.seek(SeekFrom::Start(pos)).ok()?;
                let mut buf = [0u8; 2048];
                f.read_exact(&mut buf).ok()?;
                Some(buf)
            }
        };
        if let Some(buf) = read_ud(&mut f, adj16) {
            if &buf[1..6] == b"CD001" {
                result.push("ISO 9660".to_string());
                let mut read_lba = |lba: u64| {
                    let adj = if lba >= lba_offset { lba - lba_offset } else { lba };
                    read_ud(&mut f, adj)
                };
                result.extend(iso_extra_filesystems(&buf, &mut read_lba));
            } else if &buf[9..14] == b"CDROM" {
                // High Sierra (pre-ISO 9660): 8-byte LBN prefix, "CDROM" at
                // offset 9. The iso9660 crate parses it via the same code path.
                result.push("High Sierra".to_string());
            }
        }
    }

    // No "assume ISO 9660" fallback. A data track with no volume descriptor and
    // no recognised filesystem genuinely has none, and claiming one put an entry
    // in the sidebar that failed the moment it was clicked: The Manhole is a
    // bare HFS disc with zeroes at LBA 16, and offering it as ISO 9660 produced
    // "Parse error: Tag" (issue #15).
    result
}

// Returns the user_data_offset if the file uses raw 2352-byte sectors (sync
// header detected), or None for standard 2048-byte logical sector images.
fn detect_raw_sector_offset(path: &Path) -> Option<u64> {
    let Ok(mut f) = File::open(path) else { return None };
    let mut buf = [0u8; 16];
    if f.read_exact(&mut buf).is_err() { return None }
    const SYNC: [u8; 12] = [0x00,0xFF,0xFF,0xFF,0xFF,0xFF,0xFF,0xFF,0xFF,0xFF,0xFF,0x00];
    if buf[0..12] != SYNC { return None }
    Some(if buf[15] == 2 { 24 } else { 16 })
}

// Probe bytes at `offset` in the file for the CD sync pattern.
// Returns (sector_size, user_data_offset): (2352, 16|24) for raw sectors,
// (2048, 0) for logical 2048-byte sectors or unrecognised data.
fn detect_sector_format_at(path: &Path, offset: u64) -> (u64, u64) {
    let Ok(mut f) = File::open(path) else { return (2048, 0) };
    if f.seek(SeekFrom::Start(offset)).is_err() { return (2048, 0) }
    let mut buf = [0u8; 16];
    if f.read_exact(&mut buf).is_err() { return (2048, 0) }
    const SYNC: [u8; 12] = [0x00,0xFF,0xFF,0xFF,0xFF,0xFF,0xFF,0xFF,0xFF,0xFF,0xFF,0x00];
    if buf[..12] == SYNC { (2352, if buf[15] == 2 { 24 } else { 16 }) } else { (2048, 0) }
}

fn detect_filesystems_raw(path: &Path) -> Vec<String> {
    if fs::metadata(path).map(|meta| meta.len() == 0).unwrap_or(true) {
        return Vec::new();
    }
    let user_data_offset = detect_raw_sector_offset(path).unwrap_or(0);
    let sector_size = if user_data_offset > 0 { RAW_SECTOR_SIZE } else { 2048 };

    if user_data_offset == 0 {
        if let Ok(file) = File::open(path) {
            if let Ok(fat) = fat_filesystem::FatFs::new(file) {
                return vec![fat.label];
            }
        }
    }

    if pce_filesystem::is_pce_disc(path, 0, user_data_offset) {
        return vec!["PC Engine CD-ROM".to_string()];
    }
    if threedo_filesystem::is_threedo_disc(path, 0, user_data_offset) {
        return vec!["3DO OperaFS".to_string()];
    }
    if user_data_offset == 0 {
        if let Some(kind) = gcm_filesystem::detect_gcm_disc(path) {
            return vec![gcm_kind_label(kind)];
        }
        // Fallback: try Wii encrypted partition table (self-identifies without DVD magic)
        if let Ok(f) = File::open(path) {
            if wii_partition::WiiPartReader::open(f).is_ok() {
                return vec!["Wii GCM".to_string()];
            }
        }
        // FATX/XTAF dev-drive or HDD image (Xbox / Xbox 360). Self-identifying
        // via the volume signature; not layered with any ISO/UDF view.
        if fatx_filesystem::is_fatx_image(path) {
            return vec!["FATX".to_string()];
        }
    }

    let mut result: Vec<String> = Vec::new();

    // XDVDFS is added first; fall through to also detect ISO 9660 so that
    // full Xbox DVD dumps show both the game partition and the DVD-Video zone.
    if user_data_offset == 0 && xdvdfs_filesystem::is_xdvdfs_disc(path, 0) {
        result.push("XDVDFS".to_string());
    }

    let has_hfs = hfs_filesystem::is_hfs_disc(path, 0, user_data_offset);
    if has_hfs {
        result.push("HFS".to_string());
    }

    // UDF-bridge discs (most video/data DVDs) carry both UDF and ISO 9660, so
    // record UDF but keep probing for ISO 9660 below rather than returning early.
    if udf_filesystem::is_udf_disc(path, 0, user_data_offset) {
        let version = File::open(path).ok()
            .and_then(|f| udf_filesystem::UdfFs::new(f, 0, user_data_offset).ok())
            .map(|u| u.udf_version.clone())
            .unwrap_or_else(|| "UDF".to_string());
        result.push(version);
    }

    // Probe for ISO 9660 by verifying the PVD signature at LBA 16.
    // This runs even when HFS was found, to detect Mac/PC hybrid discs.
    if let Ok(mut f) = File::open(path) {
        let pvd_pos = 16 * sector_size + user_data_offset;
        let mut buf = [0u8; 2048];
        if f.seek(SeekFrom::Start(pvd_pos)).is_ok() && f.read_exact(&mut buf).is_ok() {
            if &buf[1..6] == b"CD001" {
                if user_data_offset == 0 && &buf[8..22] == b"SEGA_LINDBERGH" {
                    let volumes = lindbergh::labels(path);
                    if !volumes.is_empty() { return volumes; }
                }
                result.push("ISO 9660".to_string());
                let read_lba = |lba: u64| -> Option<[u8; 2048]> {
                    let pos = lba * sector_size + user_data_offset;
                    f.seek(SeekFrom::Start(pos)).ok()?;
                    let mut b = [0u8; 2048];
                    f.read_exact(&mut b).ok()?;
                    Some(b)
                };
                result.extend(iso_extra_filesystems(&buf, read_lba));
            } else if &buf[9..14] == b"CDROM" {
                result.push("High Sierra".to_string());
            }
        }
    }

    if result.is_empty() {
        if user_data_offset == 0 {
            let volumes = lindbergh::labels(path);
            if !volumes.is_empty() { return volumes; }
        }
        // No volume descriptor was found anywhere this looked. A container that
        // identifies itself gets named, rather than being claimed as a disc the
        // app cannot then open: an AaruFormat image used to be reported as
        // ISO 9660 and then fail with "Parse error: Tag" the moment it was
        // browsed. Anything unrecognised still falls back to a raw ISO, which is
        // what keeps unusual dumps openable.
        result.push(unsupported_container(path).unwrap_or_else(|| "ISO 9660".to_string()));
    }
    result
}

// Returned by the data-track parsers for a disc whose tracks are all audio.
const NO_DATA_TRACK: &str = "No data track found in CUE sheet";

#[tauri::command(async)]
fn get_disc_filesystems(image_path: String) -> Result<Vec<String>, String> {
    if needs_raw_volume(&image_path) {
        let mut raw = open_raw_volume(&image_path)?;
        return Ok(detect_filesystems_reader(&mut raw));
    }
    let path = Path::new(&image_path);
    let lower = image_path.to_lowercase();
    // An all-audio disc has no filesystem. That is an answer, not a failure:
    // the caller treats a rejection as "detection broke" and falls back to
    // ISO 9660, which sent audio CDs down the filesystem path and surfaced
    // "No data track found in CUE sheet" from "Extract All Contents".
    macro_rules! or_no_filesystems {
        ($e:expr) => {
            match $e {
                Ok(t) => t,
                Err(e) if e == NO_DATA_TRACK => return Ok(Vec::new()),
                Err(e) => return Err(e),
            }
        };
    }
    if lower.ends_with(".raw") && kryoflux::is_kryoflux_stream(path) {
        let img = kryoflux::floppy_image(path)?;
        let fs = fat_filesystem::FatFs::new(std::io::Cursor::new(img))?;
        return Ok(vec![fs.label]);
    }
    if lower.ends_with(".cue") || lower.ends_with(".mds") || lower.ends_with(".nrg") || lower.ends_with(".ccd") || lower.ends_with(".cdi") || lower.ends_with(".gdi") || lower.ends_with(".b5t") || lower.ends_with(".b6t") || lower.ends_with(".cif") {
        let track = or_no_filesystems!(
            if lower.ends_with(".cue") { parse_cue_for_data_track(path) }
            else if lower.ends_with(".mds") { parse_mds_for_data_track(path) }
            else if lower.ends_with(".nrg") { parse_nrg_for_data_track(path) }
            else if lower.ends_with(".ccd") { parse_ccd_for_data_track(path) }
            else if lower.ends_with(".gdi") { parse_gdi_for_data_track(path) }
            else if lower.ends_with(".b5t") || lower.ends_with(".b6t") { parse_b5t_for_data_track(path) }
            else if lower.ends_with(".cif") { parse_cif_for_data_track(path) }
            else { parse_cdi_for_data_track(path) });
        Ok(detect_filesystems_in_bin(&track.bin_path, track.track_offset, track.user_data_offset, track.stride, track.lba_offset, track.descramble))
    } else if lower.ends_with(".chd") {
        Ok(detect_filesystems_chd(path))
    } else if lower.ends_with(".mdx") {
        Ok(detect_filesystems_mdx(path))
    } else if lower.ends_with(".cso") || lower.ends_with(".ciso") || lower.ends_with(".zso") {
        Ok(detect_filesystems_cso(path))
    } else if lower.ends_with(".ecm") {
        Ok(detect_filesystems_ecm(path))
    } else if lower.ends_with(".uif") {
        Ok(detect_filesystems_uif(path))
    } else if is_aaru_ext(&lower) {
        Ok(detect_filesystems_aif(path))
    } else if lower.ends_with(".skeleton") {
        Ok(detect_filesystems_skeleton(path))
    } else if lower.ends_with(".skeleton.zst") || lower.ends_with(".iso.zst") || lower.ends_with(".img.zst") {
        Ok(detect_filesystems_zst(path))
    } else if lower.ends_with(".wbfs") {
        Ok(detect_filesystems_wbfs(path))
    } else if lower.ends_with(".gcz") {
        Ok(detect_filesystems_gcz(path))
    } else if lower.ends_with(".rvz") || lower.ends_with(".wia") {
        Ok(detect_filesystems_wia(path))
    } else if lower.ends_with(".wua") {
        Ok(if zarchive::is_zarchive(path) { vec!["Wii U Archive".to_string()] } else { vec![] })
    } else if lower.ends_with(".zip") {
        Ok(if zip_archive::is_zip(path) { vec!["ZIP".to_string()] } else { vec![] })
    } else if lower.ends_with(".cab") {
        Ok(if cab_archive::is_cab(path) { vec!["Cabinet".to_string()] } else { vec![] })
    } else if lower.ends_with(".vpk") {
        Ok(if vpk_archive::is_vpk(path) { vec!["VPK".to_string()] } else { vec![] })
    } else if lower.ends_with(".nds") || lower.ends_with(".srl") {
        Ok(if nitro_filesystem::is_nds_rom(path) { vec!["Nitro".to_string()] } else { vec![] })
    } else if lower.ends_with(".tar") || lower.ends_with(".tgz") || lower.ends_with(".tar.gz")
        || lower.ends_with(".tar.bz2") || lower.ends_with(".tbz") || lower.ends_with(".tar.xz")
        || lower.ends_with(".txz") || lower.ends_with(".tar.zst")
    {
        Ok(if tar_archive::is_tar(path) { vec!["TAR".to_string()] } else { vec![] })
    } else if lower.ends_with(".wux") || lower.ends_with(".wud") {
        Ok(detect_filesystems_wux(path))
    } else if lower.ends_with(".scram") {
        Ok(detect_filesystems_scram(path))
    } else if lower.ends_with(".sdram") {
        Ok(detect_filesystems_redumper_dvd(path))
    } else if lower.ends_with(".sbram") {
        Ok(detect_filesystems_redumper_bd(path))
    } else if lower.ends_with(".toc") {
        // Redumper/CDRDAO TOC files contain track metadata, not sector data.
        // Keep them mountable on platforms with cdemu, but do not advertise a
        // synthetic ISO filesystem that will inevitably fail when opened.
        Ok(Vec::new())
    } else {
        Ok(detect_filesystems_raw(path))
    }
}

/// Resolve a cue sheet's FILE reference to a path on this machine.
///
/// A cue carries whatever path the machine that wrote it used, and old ones
/// often carry a whole Windows path: one disc here reads
/// `FILE "D:\CD-I\DISCIMAGES\CDINTERLINK.BIN"` while the BIN sits beside the
/// cue. Backslashes are not separators on Unix either, so joining the written
/// name produced a file that could not exist and the disc looked empty.
///
/// The data file is almost always next to its cue, so fall back to the base
/// name, then to a case-insensitive match for sheets written on Windows and
/// read on a case-sensitive filesystem. When nothing matches, the joined path
/// is returned so any error still names what the cue asked for.
fn resolve_cue_file(cue_dir: &Path, name: &str) -> PathBuf {
    let normalised = name.replace('\\', "/");
    let direct = cue_dir.join(&normalised);
    if direct.exists() {
        return direct;
    }
    let Some(base) = Path::new(&normalised).file_name() else { return direct };
    let beside = cue_dir.join(base);
    if beside.exists() {
        return beside;
    }
    match case_insensitive_sibling(cue_dir, &base.to_string_lossy()) {
        Some(found) => found,
        None => direct,
    }
}

// None marks names that identify multiple siblings when case is ignored. Keep
// them ambiguous regardless of directory order rather than opening a random BIN.
type CueSiblingNames = std::collections::HashMap<String, Option<PathBuf>>;
type CueSiblingCache = std::collections::HashMap<PathBuf, (std::time::SystemTime, CueSiblingNames)>;

thread_local! {
    static CUE_SIBLING_CACHE: std::cell::RefCell<Option<CueSiblingCache>> = const { std::cell::RefCell::new(None) };
}

/// Share directory listings during one synchronous planning call, never across
/// calls. A directory timestamp can stay unchanged after a rename or copy, so
/// it cannot safely validate a process-wide cache. Thread-local scope keeps
/// concurrent browsing/extraction fresh while a planner uses its snapshot.
struct CueCacheScope {
    previous: Option<CueSiblingCache>,
    // The guard must be dropped on the thread whose cache it replaced.
    _same_thread: std::marker::PhantomData<std::rc::Rc<()>>,
}

impl CueCacheScope {
    fn new() -> Self {
        Self {
            previous: CUE_SIBLING_CACHE.with(|cache| cache.replace(Some(CueSiblingCache::new()))),
            _same_thread: std::marker::PhantomData,
        }
    }
}

impl Drop for CueCacheScope {
    fn drop(&mut self) {
        CUE_SIBLING_CACHE.with(|cache| cache.replace(self.previous.take()));
    }
}

fn cue_sibling_index(paths: impl IntoIterator<Item = PathBuf>) -> CueSiblingNames {
    let mut names = std::collections::HashMap::new();
    for path in paths {
        if let Some(name) = path.file_name() {
            names.entry(name.to_string_lossy().to_lowercase())
                .and_modify(|found| *found = None)
                .or_insert(Some(path));
        }
    }
    names
}

/// Find an unambiguous file in `dir` whose name matches `wanted` ignoring case.
///
/// Batch planners reuse listings only for their current call, refreshing them
/// if the directory timestamp changes during that scan. Ordinary lookups read
/// the directory afresh, including when its timestamp has not changed. Reusing
/// listings within a plan avoids scanning thousands of siblings for every cue
/// in a cue-sheet-only folder (which previously took nearly thirteen seconds).
fn case_insensitive_sibling(dir: &Path, wanted: &str) -> Option<PathBuf> {
    let scan = || {
        Some(cue_sibling_index(fs::read_dir(dir).ok()?.flatten().map(|e| e.path())))
    };
    let wanted = wanted.to_lowercase();
    CUE_SIBLING_CACHE.with(|slot| {
        let mut slot = slot.borrow_mut();
        let Some(cache) = slot.as_mut() else {
            return scan()?.get(&wanted).cloned().flatten();
        };
        let mtime = fs::metadata(dir).and_then(|m| m.modified()).ok()?;
        if cache.get(dir).is_none_or(|(stamp, _)| *stamp != mtime) {
            cache.insert(dir.to_path_buf(), (mtime, scan()?));
        }
        cache.get(dir)?.1.get(&wanted).cloned().flatten()
    })
}

fn parse_cue_for_data_track(cue_path: &Path) -> Result<DataTrack, String> {
    let text = fs::read_to_string(cue_path)
        .map_err(|e| format!("Cannot read CUE: {e}"))?;
    let cue_dir = cue_path.parent().unwrap_or(Path::new("."));

    let mut cur_bin: Option<PathBuf> = None;
    let mut cur_track_type: Option<String> = None;
    let mut cur_index00: u64 = 0;
    let mut cur_index01: Option<u64> = None;
    let mut first_data: Option<DataTrack> = None;
    let mut last_data: Option<DataTrack> = None;
    let mut audio_pregaps: Vec<(PathBuf, u64, u64)> = Vec::new();

    macro_rules! flush_audio_pregap {
        () => {
            if let (Some(ref bin), Some(ref mode), Some(idx)) = (&cur_bin, &cur_track_type, cur_index01) {
                if mode == "AUDIO" && cur_index00 < idx {
                    audio_pregaps.push((bin.clone(), cur_index00, idx));
                }
            }
        };
    }

    for line in text.lines() {
        let trimmed = line.trim();
        let upper = trimmed.to_uppercase();

        if upper.starts_with("FILE ") {
            flush_audio_pregap!();
            if let Some(name) = extract_quoted(trimmed) {
                cur_bin = Some(resolve_cue_file(cue_dir, name));
            }
            cur_track_type = None;
            cur_index00 = 0;
            cur_index01 = None;
        } else if upper.starts_with("TRACK ") {
            flush_audio_pregap!();
            let parts: Vec<&str> = trimmed.split_whitespace().collect();
            if let Some(mode) = parts.get(2) {
                cur_track_type = Some(mode.to_uppercase());
            }
            cur_index00 = 0;
            cur_index01 = None;
        } else if let Some(rest) = upper.strip_prefix("INDEX ") {
            let parts: Vec<&str> = rest.split_whitespace().collect();
            if parts.first() == Some(&"00") {
                cur_index00 = parts.get(1).and_then(|s| msf_to_sectors(s)).unwrap_or(0);
            } else if parts.first() == Some(&"01") {
                if let Some(secs) = parts.get(1).and_then(|s| msf_to_sectors(s)) {
                    cur_index01 = Some(secs);
                }
            }
        }

        if let (Some(ref bin), Some(ref mode), Some(idx)) =
            (&cur_bin, &cur_track_type, cur_index01)
        {
            let user_data_offset = if mode.starts_with("MODE1") {
                16
            } else if mode.starts_with("MODE2") || mode.starts_with("CDI") {
                24
            } else {
                continue;
            };

            let track_offset = idx * RAW_SECTOR_SIZE;
            let lba_offset = sector_lba_at(bin, track_offset);
            let sector_count = fs::metadata(bin)
                .map(|m| m.len().saturating_sub(track_offset) / RAW_SECTOR_SIZE)
                .unwrap_or(0);
            let form2_edc_reserved = mode.starts_with("CDI");
            let dt = DataTrack { bin_path: bin.clone(), track_offset, user_data_offset, stride: RAW_SECTOR_SIZE, lba_offset, descramble: false, form2_edc_reserved, sector_count };
            if first_data.is_none() { first_data = Some(DataTrack { bin_path: dt.bin_path.clone(), track_offset: dt.track_offset, user_data_offset: dt.user_data_offset, stride: RAW_SECTOR_SIZE, lba_offset: dt.lba_offset, descramble: false, form2_edc_reserved: dt.form2_edc_reserved, sector_count: dt.sector_count }); }
            last_data = Some(dt);
        }
    }
    flush_audio_pregap!();

    if let Some(last) = last_data {
        if let Ok(mut all) = parse_cue_all_data_tracks(cue_path) {
            if let Some(root) = iso_root_track(&all) { return Ok(all.swap_remove(root)); }
        }
        // Photo CD / VCD: last data track has no PVD — filesystem is in the first track.
        if let Some(first) = first_data {
            if first.bin_path != last.bin_path && !has_pvd(&last) {
                return Ok(first);
            }
        }
        return Ok(last);
    }

    // No conventional data track — check AUDIO pregaps for CD-i Ready data.
    // Most are ECMA-130-scrambled, but some mastering tools store the pregap
    // already descrambled even though the CUE still labels the track AUDIO.
    for (bin, pregap_start, _end) in &audio_pregaps {
        let pregap_byte_offset = pregap_start * RAW_SECTOR_SIZE;
        let plain = cdi_filesystem::is_cdi_disc(bin, pregap_byte_offset, 24, 0, false);
        let scrambled = !plain && cdi_filesystem::is_cdi_ready_pregap(bin, pregap_byte_offset);
        if plain || scrambled {
            return Ok(DataTrack {
                bin_path: bin.clone(),
                track_offset: pregap_byte_offset,
                user_data_offset: 24,
                stride: RAW_SECTOR_SIZE,
                lba_offset: 0,
                descramble: scrambled,
                form2_edc_reserved: true,
                sector_count: 0,
            });
        }
    }

    Err(NO_DATA_TRACK.to_string())
}

// The data track an ISO 9660 disc is browsed from: the newest session whose
// descriptor leads to a root directory. Two-session discs can end in a stub that
// repeats the first session's descriptor with no directory behind it, and only
// the first track of a Video CD has a descriptor at all.
fn iso_root_track(tracks: &[DataTrack]) -> Option<usize> {
    (0..tracks.len()).rev().find(|&i| has_pvd(&tracks[i])
        && MultiTrackBinReader::for_tracks(tracks, i).is_ok_and(|mut r| r.has_root_directory()))
}

fn has_pvd(track: &DataTrack) -> bool {
    let Ok(mut f) = File::open(&track.bin_path) else { return false };
    let pos = track.track_offset + 16 * track.stride + track.user_data_offset;
    if f.seek(SeekFrom::Start(pos)).is_err() { return false }
    let mut buf = [0u8; 6];
    if f.read_exact(&mut buf).is_err() { return false }
    &buf[1..6] == b"CD001"
}

// Returns all data tracks from a CUE sheet, ordered as they appear.
fn parse_cue_all_data_tracks(cue_path: &Path) -> Result<Vec<DataTrack>, String> {
    let text = fs::read_to_string(cue_path).map_err(|e| format!("Cannot read CUE: {e}"))?;
    let cue_dir = cue_path.parent().unwrap_or(Path::new("."));

    let mut cur_bin: Option<PathBuf> = None;
    let mut cur_track_type: Option<String> = None;
    let mut cur_index01: Option<u64> = None;
    let mut all_data: Vec<DataTrack> = Vec::new();
    let mut cur_first_index: Option<u64> = None;

    for line in text.lines() {
        let trimmed = line.trim();
        let upper = trimmed.to_uppercase();

        if upper.starts_with("FILE ") {
            if let Some(name) = extract_quoted(trimmed) {
                cur_bin = Some(resolve_cue_file(cue_dir, name));
            }
            cur_track_type = None;
            cur_index01 = None;
        } else if upper.starts_with("TRACK ") {
            let parts: Vec<&str> = trimmed.split_whitespace().collect();
            cur_track_type = parts.get(2).map(|s| s.to_uppercase());
            cur_index01 = None;
            cur_first_index = None;
        } else if let Some(rest) = upper.strip_prefix("INDEX ") {
            let mut parts = rest.split_whitespace();
            let (id, at) = (parts.next(), parts.next().and_then(msf_to_sectors));
            if cur_first_index.is_none() {
                cur_first_index = at;
                // A track sharing this BIN starts here, so the one before it ends.
                if let (Some(at), Some(bin), Some(last)) = (at, &cur_bin, all_data.last_mut()) {
                    if last.bin_path == *bin {
                        last.sector_count = last.sector_count.min(at.saturating_sub(last.track_offset / RAW_SECTOR_SIZE));
                    }
                }
            }
            if id == Some("01") { cur_index01 = at; }
        }

        if let (Some(ref bin), Some(ref mode), Some(idx)) = (&cur_bin, &cur_track_type, cur_index01) {
            let user_data_offset = if mode.starts_with("MODE1") { 16 }
                else if mode.starts_with("MODE2") || mode.starts_with("CDI") { 24 }
                else { continue; };

            let track_offset = idx * RAW_SECTOR_SIZE;
            if all_data.last().map(|d: &DataTrack| d.bin_path == *bin && d.track_offset == track_offset).unwrap_or(false) {
                continue;
            }
            let lba_offset = sector_lba_at(bin, track_offset);
            let sector_count = fs::metadata(bin)
                .map(|m| m.len().saturating_sub(track_offset) / RAW_SECTOR_SIZE)
                .unwrap_or(0);
            let form2_edc_reserved = mode.starts_with("CDI");
            all_data.push(DataTrack { bin_path: bin.clone(), track_offset, user_data_offset, stride: RAW_SECTOR_SIZE, lba_offset, descramble: false, form2_edc_reserved, sector_count });
        }
    }

    if all_data.is_empty() { return Err(NO_DATA_TRACK.to_string()); }
    Ok(all_data)
}

fn msf_to_sectors(s: &str) -> Option<u64> {
    let parts: Vec<&str> = s.split(':').collect();
    if parts.len() != 3 { return None; }
    let m: u64 = parts[0].parse().ok()?;
    let s2: u64 = parts[1].parse().ok()?;
    let f: u64 = parts[2].parse().ok()?;
    Some((m * 60 + s2) * 75 + f)
}

fn extract_quoted(line: &str) -> Option<&str> {
    let start = line.find('"')? + 1;
    let end = line[start..].find('"')? + start;
    Some(&line[start..end])
}

// ── MDX support ───────────────────────────────────────────────────────────────

// MDX (Daemon Tools v2) is a single-file format: 64-byte header + raw sector
// data + an encrypted descriptor tail.  The sector data is unencrypted, so we
// can read it directly without touching the tail.

const MDX_DATA_OFFSET: u64 = 0x40; // sector data begins here in every MDX file

fn mdx_sector_format(path: &Path) -> (u64, u64) {
    detect_sector_format_at(path, MDX_DATA_OFFSET)
}

fn parse_mdx_as_data_track(path: &Path) -> DataTrack {
    let (sector_size, user_data_offset) = mdx_sector_format(path);
    let lba_offset = if sector_size == 2352 { sector_lba_at(path, MDX_DATA_OFFSET) } else { 0 };
    DataTrack { bin_path: path.to_path_buf(), track_offset: MDX_DATA_OFFSET, user_data_offset, stride: RAW_SECTOR_SIZE, lba_offset, descramble: false, form2_edc_reserved: false, sector_count: 0 }
}

// ISO9660Reader for 2048-byte logical MDX sectors (the common case).
struct MdxReader { file: File }

impl ISO9660Reader for MdxReader {
    fn read_at(&mut self, buf: &mut [u8], lba: u64) -> io::Result<usize> {
        self.file.seek(SeekFrom::Start(MDX_DATA_OFFSET + lba * 2048))?;
        self.file.read(buf)
    }
}

fn open_iso_fs_mdx(path: &Path) -> Result<ISO9660<MdxReader>, String> {
    let file = File::open(path).map_err(|e| format!("Cannot open MDX: {e}"))?;
    ISO9660::new(MdxReader { file }).map_err(|e| format!("Invalid MDX disc image: {e}"))
}

fn detect_filesystems_mdx(path: &Path) -> Vec<String> {
    let (sector_size, user_data_offset) = mdx_sector_format(path);
    if sector_size == 2352 {
        return detect_filesystems_in_bin(path, MDX_DATA_OFFSET, user_data_offset, sector_size, 0, false);
    }
    // 2048-byte logical sectors — scan volume descriptors directly.
    let Ok(mut f) = File::open(path) else { return vec!["ISO 9660".to_string()] };
    let mut result = vec!["ISO 9660".to_string()];
    for lba in 17u64..32 {
        let pos = MDX_DATA_OFFSET + lba * 2048;
        if f.seek(SeekFrom::Start(pos)).is_err() { break; }
        let mut buf = [0u8; 2048];
        if f.read_exact(&mut buf).is_err() { break; }
        match buf[0] {
            0xFF => break,
            0x02 => {
                let esc = &buf[88..120];
                if esc.starts_with(b"%/@") || esc.starts_with(b"%/C") || esc.starts_with(b"%/E") {
                    result.push("Joliet".to_string());
                }
            }
            _ => {}
        }
    }
    result
}

// ── NRG support ───────────────────────────────────────────────────────────────

fn parse_nrg_for_data_track(path: &Path) -> Result<DataTrack, String> {
    let data = fs::read(path).map_err(|e| format!("Cannot read NRG: {e}"))?;
    let len = data.len();
    if len < 12 { return Err("File too small for NRG".to_string()); }

    // v1 (NERO): 8-byte footer  [u32 BE chunk_offset][NERO]
    // v2 (NER5): 12-byte footer [u64 LE chunk_offset][NER5]
    let (v2, chunk_offset) = if &data[len - 4..] == b"NER5" && len >= 12 {
        let off = u64::from_le_bytes(data[len - 12..len - 4].try_into().unwrap_or([0; 8])) as usize;
        (true, off)
    } else if &data[len - 4..] == b"NERO" && len >= 8 {
        let off = u32::from_be_bytes(data[len - 8..len - 4].try_into().unwrap_or([0; 4])) as usize;
        (false, off)
    } else {
        return Err("Not a Nero (.nrg) image".to_string());
    };

    if chunk_offset >= len { return Err("Invalid NRG chunk offset".to_string()); }

    let mut pos = chunk_offset;
    while pos + 8 <= len {
        let tag = &data[pos..pos + 4];
        let chunk_len = if v2 {
            u32::from_le_bytes(data[pos + 4..pos + 8].try_into().unwrap_or([0; 4])) as usize
        } else {
            u32::from_be_bytes(data[pos + 4..pos + 8].try_into().unwrap_or([0; 4])) as usize
        };

        if tag == b"END!" || chunk_len == 0 { break; }
        let c = &data[(pos + 8).min(len)..((pos + 8 + chunk_len).min(len))];

        // DAOI (v1) / DAOX (v2): disc-at-once info.
        // Preamble: 22-byte UPC/catalog + 2-byte header = 24 bytes.
        // Per-track entry: 12 ISRC + 2 sector_size + 1 mode + 1 pad +
        //   4-byte (DAOI) or 8-byte (DAOX) index0 + same index1 + same end.
        // mode 0x02 = AUDIO in all known Nero versions.
        if (tag == b"DAOI" || tag == b"DAOX") && c.len() >= 24 {
            let entry_size: usize = if tag == b"DAOX" { 40 } else { 28 };
            let mut tp = 24usize;
            while tp + entry_size <= c.len() {
                let mode = c[tp + 14];
                if mode != 0x02 {
                    let track_off: u64 = if tag == b"DAOX" {
                        u64::from_be_bytes(c[tp + 24..tp + 32].try_into().unwrap_or([0; 8]))
                    } else {
                        u32::from_be_bytes(c[tp + 20..tp + 24].try_into().unwrap_or([0; 4])) as u64
                    };
                    if track_off < len as u64 {
                        let (_, udo) = detect_sector_format_at(path, track_off);
                        let lba_off = if udo > 0 { sector_lba_at(path, track_off) } else { 0 };
                        return Ok(DataTrack {
                            bin_path: path.to_path_buf(),
                            track_offset: track_off,
                            user_data_offset: udo,
                            stride: RAW_SECTOR_SIZE,
                            lba_offset: lba_off,
                            descramble: false,
                            form2_edc_reserved: false,
                            sector_count: 0,
                        });
                    }
                }
                tp += entry_size;
            }
        }

        pos += 8 + chunk_len;
    }
    Err("No data track found in NRG".to_string())
}

// ── CCD/IMG support ───────────────────────────────────────────────────────────

fn parse_ccd_for_data_track(ccd_path: &Path) -> Result<DataTrack, String> {
    fn parse_int_ccd(s: &str) -> i64 {
        let s = s.trim();
        if let Some(h) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
            i64::from_str_radix(h, 16).unwrap_or(0)
        } else {
            s.parse().unwrap_or(0)
        }
    }

    let text = fs::read_to_string(ccd_path).map_err(|e| format!("Cannot read CCD: {e}"))?;
    let img_path = ccd_path.with_extension("img");
    if !img_path.exists() {
        return Err(format!("IMG file not found: {}", img_path.display()));
    }

    struct Entry { control: u32, plba: i64 }
    let mut entries: Vec<Entry> = Vec::new();
    let mut in_entry = false;
    let mut point = -1i32;
    let mut control = 0u32;
    let mut plba = 0i64;
    let mut has = (false, false, false); // point, control, plba

    macro_rules! flush {
        () => {
            if in_entry && has.0 && has.1 && has.2 && point >= 1 && point <= 99 {
                entries.push(Entry { control, plba });
            }
        };
    }

    for line in text.lines() {
        let t = line.trim();
        if t.starts_with('[') {
            flush!();
            in_entry = t.to_ascii_lowercase().starts_with("[entry");
            point = -1; control = 0; plba = 0; has = (false, false, false);
            continue;
        }
        if !in_entry { continue; }
        if let Some(eq) = t.find('=') {
            let val = &t[eq + 1..];
            match t[..eq].trim().to_ascii_lowercase().as_str() {
                "point"   => { point   = parse_int_ccd(val) as i32; has.0 = true; }
                "control" => { control = parse_int_ccd(val) as u32; has.1 = true; }
                "plba"    => { plba    = val.trim().parse().unwrap_or(0); has.2 = true; }
                _ => {}
            }
        }
    }
    flush!();

    for e in &entries {
        if (e.control & 0x04) != 0 && e.plba >= 0 {
            let track_offset = e.plba as u64 * RAW_SECTOR_SIZE;
            let (_, udo) = detect_sector_format_at(&img_path, track_offset);
            let udo = if udo == 0 { 16 } else { udo }; // CCD .img is always raw 2352
            let lba_offset = sector_lba_at(&img_path, track_offset);
            return Ok(DataTrack {
                bin_path: img_path,
                track_offset,
                user_data_offset: udo,
                stride: RAW_SECTOR_SIZE,
                lba_offset,
                descramble: false,
                form2_edc_reserved: false,
                sector_count: 0,
            });
        }
    }
    Err("No data track found in CCD".to_string())
}

// ── CDI (DiscJuggler) support ─────────────────────────────────────────────────

// Scan for the ISO9660 PVD (CD001 signature) near a computed track start and
// return Some(adjusted_track_offset) such that LBA 16 maps exactly to the PVD,
// or None if no PVD was found within MAX_SCAN sectors.
// On standard CDs the PVD is at LBA 16; on Dreamcast GD-ROM discs a 150-sector
// IP.BIN bootstrap precedes the ISO9660 area (PVD at LBA 166).
fn cdi_align_to_pvd(path: &Path, base_offset: u64, stride: u64, udo: u64) -> Option<u64> {
    const PVD_LBA: u64 = 16;
    const CD001: &[u8] = b"\x01CD001\x01";
    const MAX_SCAN: u64 = 512;

    let mut f = File::open(path).ok()?;
    let mut buf = [0u8; 8];

    for delta in 0..MAX_SCAN {
        let pos = base_offset + (PVD_LBA + delta) * stride + udo;
        if f.seek(SeekFrom::Start(pos)).is_err() { break; }
        if f.read_exact(&mut buf).is_err() { break; }
        if buf.starts_with(CD001) {
            return Some(base_offset + delta * stride);
        }
    }
    None
}

// Every data track in the image (one per session on multi-session discs),
// paired with whether its ISO 9660 PVD was confirmed. Read errors after the
// first track are swallowed — later sessions may have corrupt descriptors, and
// partial results beat none.
fn parse_cdi_all_data_tracks(path: &Path) -> Result<Vec<(DataTrack, bool)>, String> {
    let mut tracks = Vec::new();
    match parse_cdi_walk(path, &mut tracks) {
        Ok(()) => Ok(tracks),
        Err(e) if tracks.is_empty() => Err(e),
        Err(_) => Ok(tracks),
    }
}

fn parse_cdi_for_data_track(path: &Path) -> Result<DataTrack, String> {
    let tracks = parse_cdi_all_data_tracks(path)?;
    // Prefer the first track with a confirmed PVD; else the first data track.
    tracks
        .iter()
        .find(|(_, has_pvd)| *has_pvd)
        .or_else(|| tracks.first())
        .map(|(t, _)| t.clone())
        .ok_or_else(|| "No data track found in CDI image".to_string())
}

fn parse_cdi_walk(path: &Path, out: &mut Vec<(DataTrack, bool)>) -> Result<(), String> {
    const CDI_V2:  u32 = 0x80000004;
    // const CDI_V3:  u32 = 0x80000005;
    const CDI_V35: u32 = 0x80000006;

    let mut f = File::open(path).map_err(|e| format!("Cannot open CDI: {e}"))?;
    let file_size = f.seek(SeekFrom::End(0)).map_err(|e| format!("CDI seek: {e}"))?;
    if file_size < 8 { return Err("CDI file too short".to_string()); }

    // Footer: [version u32 LE][header_offset u32 LE] at the last 8 bytes.
    f.seek(SeekFrom::Start(file_size - 8)).map_err(|e| format!("CDI seek: {e}"))?;
    let mut b4 = [0u8; 4];
    f.read_exact(&mut b4).map_err(|e| format!("CDI read: {e}"))?;
    let version = u32::from_le_bytes(b4);
    f.read_exact(&mut b4).map_err(|e| format!("CDI read: {e}"))?;
    let header_offset = u32::from_le_bytes(b4);

    // V2=0x80000004, V3=0x80000005, V3.5=0x80000006
    if version < 0x80000004 || version > 0x80000006 {
        return Err(format!("Not a CDI image (version 0x{version:08X})"));
    }
    if header_offset == 0 { return Err("Bad CDI: zero header offset".to_string()); }

    // V3.5: descriptor occupies the last header_offset bytes.
    // V2/V3: header_offset is an absolute byte position from the start.
    let desc_start: u64 = if version == CDI_V35 {
        file_size.saturating_sub(header_offset as u64)
    } else {
        header_offset as u64
    };

    f.seek(SeekFrom::Start(desc_start)).map_err(|e| format!("CDI seek: {e}"))?;

    let mut b1 = [0u8; 1];
    let mut b2 = [0u8; 2];

    macro_rules! r1 { () => {{ f.read_exact(&mut b1).map_err(|e| format!("CDI read: {e}"))?; b1[0] }} }
    macro_rules! r2 { () => {{ f.read_exact(&mut b2).map_err(|e| format!("CDI read: {e}"))?; u16::from_le_bytes(b2) }} }
    macro_rules! r4 { () => {{ f.read_exact(&mut b4).map_err(|e| format!("CDI read: {e}"))?; u32::from_le_bytes(b4) }} }
    macro_rules! sk { ($n:expr) => {{ f.seek(SeekFrom::Current($n as i64)).map_err(|e| format!("CDI seek: {e}"))?; }} }

    // Based on cdirip source (CDI_get_sessions / CDI_get_tracks / CDI_read_track).
    let num_sessions = r2!() as u32;
    let mut cur_offset: u64 = 0;

    for _ in 0..num_sessions {
        let num_tracks = r2!() as u32;  // CDI_get_tracks

        for _ in 0..num_tracks {
            // -- CDI_read_track layout (verbatim from cdirip/cdi.c) --

            // 4-byte marker; if non-zero, 8 extra bytes follow (DJ 3.00.780+)
            let marker = r4!();
            if marker != 0 { sk!(8); }

            // Two 10-byte track start marks (validated in cdirip, we skip both)
            sk!(20);

            // 4-byte skip, then 1-byte filename length, then filename bytes
            sk!(4);
            let fn_len = r1!() as i64;
            sk!(fn_len);

            // 11 + 4 + 4 = 19 bytes undeciphered
            sk!(19);

            // 4-byte DJ4 marker; if 0x80000000, 8 extra bytes follow
            let dj4 = r4!();
            if dj4 == 0x80000000 { sk!(8); }

            sk!(2);
            let pregap       = r4!() as u64;  // pregap in sectors
            let track_length = r4!() as u64;  // data sectors only (excludes pregap)
            sk!(6);
            let track_mode   = r4!();          // 0=audio, 1=Mode1, 2=Mode2
            sk!(12);
            let start_lba    = r4!() as u64;  // absolute disc LBA of first data sector
            let total_len    = r4!() as u64;  // pregap + data (used to advance cur_offset)
            sk!(16);
            let sector_size_value = r4!();     // 0→2048, 1→2336, 2→2352

            // 29-byte trailer; non-V2 adds 5 skip + 4 read (+ 78 conditional)
            sk!(29);
            if version != CDI_V2 {
                sk!(5);
                let extra = r4!();
                if extra == 0xffffffff { sk!(78); }
            }

            let stride: u64 = match sector_size_value {
                0 => 2048,
                1 => 2336,
                _ => 2352,
            };

            if track_mode != 0 {
                let base_offset = cur_offset + pregap * stride;
                let user_data_offset = match stride {
                    2048 => 0,
                    2336 => 8,
                    _ => detect_sector_format_at(path, base_offset).1,
                };
                // Probe for the actual ISO 9660 PVD. On standard CDs the PVD is at
                // LBA 16 from base_offset. On Dreamcast GD-ROM discs a 150-sector
                // IP.BIN bootstrap precedes the ISO9660 area, so the PVD is at LBA
                // 166. Adjust track_offset so that LBA 16 always hits the PVD.
                let pvd_offset = cdi_align_to_pvd(path, base_offset, stride, user_data_offset);
                let track_offset = pvd_offset.unwrap_or(base_offset);
                let dt = DataTrack {
                    bin_path: path.to_path_buf(),
                    track_offset,
                    user_data_offset,
                    stride,
                    lba_offset: start_lba,
                    descramble: false,
                    form2_edc_reserved: false,
                    sector_count: track_length,
                };
                out.push((dt, pvd_offset.is_some()));
            }

            cur_offset += stride * total_len;
        }

        // CDI_skip_next_session: 4+8 bytes; non-V2 adds 1 more
        sk!(12);
        if version != CDI_V2 { sk!(1); }
    }

    Ok(())
}

// ── GDI support ───────────────────────────────────────────────────────────────
// Format: text index file; each track in its own .bin/.raw file.
// Line 1: num_tracks. Remaining lines: <num> <start_lba> <type> <sector_size> <file> <flags>
// type 0 = audio, 4 = data. sector_size typically 2352 (raw) or 2048 (cooked).

struct GdiTrack { number: u32, lba: u64, is_data: bool, sector_size: u64, path: PathBuf }

// One line per track: number, disc LBA, type (0 audio, 4 data), sector size, file
// name (quoted when it has spaces), offset.
fn parse_gdi(gdi_path: &Path) -> Result<Vec<GdiTrack>, String> {
    let text = fs::read_to_string(gdi_path).map_err(|e| format!("Cannot read GDI: {e}"))?;
    let dir = gdi_path.parent().unwrap_or(Path::new("."));
    let mut lines = text.lines().map(str::trim).filter(|l| !l.is_empty());
    lines.next().ok_or("GDI: missing track count")?;
    Ok(lines.filter_map(|line| {
        let mut rest = line;
        let mut field = || {
            let (head, tail) = rest.trim_start().split_once(char::is_whitespace)?;
            rest = tail;
            head.parse::<u64>().ok()
        };
        let (number, lba, kind, sector_size) = (field()?, field()?, field()?, field()?);
        let name = extract_quoted(rest).or_else(|| rest.split_whitespace().next())?;
        (sector_size > 0).then(|| GdiTrack {
            number: number as u32, lba, is_data: kind != 0, sector_size, path: resolve_cue_file(dir, name),
        })
    }).collect())
}

fn parse_gdi_all_data_tracks(gdi_path: &Path) -> Result<Vec<DataTrack>, String> {
    Ok(parse_gdi(gdi_path)?.into_iter().filter(|t| t.is_data && t.path.exists()).map(|t| {
        let stride = t.sector_size;
        let user_data_offset = if stride == 2048 { 0 } else { detect_sector_format_at(&t.path, 0).1 };
        // Each track is its own file, which may begin with a stored pregap.
        let track_offset = cdi_align_to_pvd(&t.path, 0, stride, user_data_offset).unwrap_or(0);
        let sector_count = fs::metadata(&t.path).map(|m| m.len().saturating_sub(track_offset) / stride).unwrap_or(0);
        DataTrack { bin_path: t.path, track_offset, user_data_offset, stride, lba_offset: t.lba, descramble: false, form2_edc_reserved: false, sector_count }
    }).collect())
}

// The tracks that make up the volume being browsed. A GD-ROM's high-density area
// (LBA 45000 on) is a disc of its own, unrelated to the short CD area before it.
fn parse_gdi_volume_tracks(gdi_path: &Path) -> Result<Vec<DataTrack>, String> {
    let mut tracks = parse_gdi_all_data_tracks(gdi_path)?;
    if tracks.iter().any(|t| t.lba_offset >= GD_AREA_LBA && has_pvd(t)) {
        tracks.retain(|t| t.lba_offset >= GD_AREA_LBA);
    }
    Ok(tracks)
}

const GD_AREA_LBA: u64 = 45_000;

fn parse_gdi_for_data_track(gdi_path: &Path) -> Result<DataTrack, String> {
    let mut tracks = parse_gdi_volume_tracks(gdi_path)?;
    let root = iso_root_track(&tracks)
        .or_else(|| tracks.iter().rposition(has_pvd))
        .or_else(|| tracks.len().checked_sub(1))
        .ok_or("No data track found in GDI image")?;
    Ok(tracks.swap_remove(root))
}

#[tauri::command(async)]
fn get_gdi_tracks(gdi_path: String) -> Result<Vec<TrackInfo>, String> {
    let tracks: Vec<TrackInfo> = parse_gdi(Path::new(&gdi_path))?.into_iter().map(|t| TrackInfo {
        number: t.number,
        is_data: t.is_data,
        mode: if !t.is_data {
            "AUDIO"
        } else if t.sector_size == 2048 {
            "MODE1/2048"
        } else if detect_sector_format_at(&t.path, 0).1 == 24 {
            "MODE2/2352"
        } else {
            "MODE1/2352"
        }.to_string(),
        // start_lba=0: each GDI track is its own file starting at byte 0.
        // open_audio_src uses start_lba * RAW_SECTOR_SIZE as the seek offset within bin_path.
        start_lba: 0,
        num_sectors: fs::metadata(&t.path).map(|m| m.len() / t.sector_size).unwrap_or(0),
        session: if t.lba < GD_AREA_LBA { 1 } else { 2 },
        bin_path: t.path.to_string_lossy().into_owned(),
        pregap_sectors: 0,
        next_pregap_sectors: 0,
    }).collect();

    if tracks.is_empty() { return Err("No tracks found in GDI".to_string()); }
    Ok(tracks)
}

// ── MDS/MDF support ───────────────────────────────────────────────────────────

const MDS_SIGNATURE: &[u8] = b"MEDIA DESCRIPTOR";
const MDS_TRACK_BLOCK_SIZE: usize = 80;

fn read_u32_le(data: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(data[offset..offset + 4].try_into().unwrap_or([0; 4]))
}

fn read_u64_le(data: &[u8], offset: usize) -> u64 {
    u64::from_le_bytes(data[offset..offset + 8].try_into().unwrap_or([0; 8]))
}

fn parse_mds_all_data_tracks(mds_path: &Path) -> Result<Vec<DataTrack>, String> {
    let data = fs::read(mds_path).map_err(|e| format!("Cannot read MDS: {e}"))?;
    if data.len() < 0x60 || !data.starts_with(MDS_SIGNATURE) {
        return Err("Not a valid MDS file".to_string());
    }

    let mdf_path = mds_path.with_extension("mdf");
    if !mdf_path.exists() {
        return Err(format!("MDF file not found: {}", mdf_path.display()));
    }

    // DVD medium types (0x10=DVD-ROM, 0x12=DVD-R, 0x14=DVD-RW, 0x18=DVD+R…):
    // The MDF is a flat 2048-byte-per-sector image; CD session/track parsing doesn't apply.
    let medium_type = data[0x12];
    if medium_type >= 0x10 {
        let sector_count = fs::metadata(&mdf_path).map(|m| m.len() / 2048).unwrap_or(0);
        return Ok(vec![DataTrack {
            bin_path: mdf_path,
            track_offset: 0,
            user_data_offset: 0,
            stride: 2048,
            lba_offset: 0,
            descramble: false,
            form2_edc_reserved: false,
            sector_count,
        }]);
    }

    let first_session_offset = read_u32_le(&data, 0x50) as usize;
    if first_session_offset + MDS_SESSION_BLOCK_SIZE > data.len() {
        return Err("Invalid MDS session offset".to_string());
    }

    let num_sessions = {
        let n = u16::from_le_bytes([data[0x14], data[0x15]]) as usize;
        if n == 0 { 1 } else { n }
    };
    let mut tracks = Vec::new();

    for session in 0..num_sessions {
        let session_offset = first_session_offset + session * MDS_SESSION_BLOCK_SIZE;
        if session_offset + MDS_SESSION_BLOCK_SIZE > data.len() { break; }
        let num_blocks = data[session_offset + 0x0A] as usize;
        let track_blocks_offset = read_u32_le(&data, session_offset + 0x14) as usize;

        for i in 0..num_blocks {
            let tb = track_blocks_offset + i * MDS_TRACK_BLOCK_SIZE;
            if tb + MDS_TRACK_BLOCK_SIZE > data.len() { break; }

            let mode_byte = data[tb];
            let point = data[tb + 4];

            if point == 0 || point > 99 { continue; }
            if mode_byte == 0x00 || mode_byte == 0xA9 { continue; } // AUDIO

            // Sector size stored at +0x10; includes +0x60 subchannel bytes when present.
            let sector_size = u16::from_le_bytes([data[tb + 0x10], data[tb + 0x11]]) as u64;
            let stride = if sector_size >= 0x800 { sector_size } else { RAW_SECTOR_SIZE };

            // Base size without subchannel bytes (always last 0x60 bytes when subchan!=0).
            let subchan_size = if data[tb + 1] != 0 { 0x60u64 } else { 0u64 };
            let base_size = stride.saturating_sub(subchan_size);

            // When base_size == 0x800 the MDF stores user data only (no raw header).
            // When base_size >= 0x930 a full raw sector is stored; skip sync+header.
            let user_data_offset = if base_size > 0x800 {
                match mode_byte {
                    0xAC | 0xAD | 0x03 | 0x04 => 24u64, // MODE2 Form1/2: extra sub-header
                    _ => 16u64,                           // MODE1 / MODE2 raw
                }
            } else {
                0u64
            };

            let track_offset = read_u64_le(&data, tb + 0x28);
            let lba_offset = sector_lba_at(&mdf_path, track_offset);
            let extra_offset = read_u32_le(&data, tb + 0x0C) as usize;
            let sector_count = if extra_offset + 8 <= data.len() {
                read_u32_le(&data, extra_offset + 4) as u64
            } else {
                0
            };
            tracks.push(DataTrack {
                bin_path: mdf_path.clone(),
                track_offset,
                user_data_offset,
                stride,
                lba_offset,
                descramble: false,
                form2_edc_reserved: false,
                sector_count,
            });
        }
    }

    if tracks.is_empty() {
        Err("No data track found in MDS".to_string())
    } else {
        Ok(tracks)
    }
}

fn parse_mds_for_data_track(mds_path: &Path) -> Result<DataTrack, String> {
    parse_mds_all_data_tracks(mds_path)?
        .into_iter()
        .next()
        .ok_or_else(|| "No data track found in MDS".to_string())
}

const MDS_SESSION_BLOCK_SIZE: usize = 24;

// ── CDI track listing ─────────────────────────────────────────────────────────

fn get_cdi_track_list(path: &Path) -> Result<Vec<TrackInfo>, String> {
    const CDI_V2:  u32 = 0x80000004;
    const CDI_V35: u32 = 0x80000006;

    let mut f = File::open(path).map_err(|e| format!("Cannot open CDI: {e}"))?;
    let file_size = f.seek(SeekFrom::End(0)).map_err(|e| format!("CDI seek: {e}"))?;
    if file_size < 8 { return Err("CDI too short".to_string()); }

    f.seek(SeekFrom::Start(file_size - 8)).map_err(|e| format!("CDI seek: {e}"))?;
    let mut b4 = [0u8; 4];
    f.read_exact(&mut b4).map_err(|e| format!("CDI read: {e}"))?;
    let version = u32::from_le_bytes(b4);
    f.read_exact(&mut b4).map_err(|e| format!("CDI read: {e}"))?;
    let header_offset = u32::from_le_bytes(b4);

    if version < 0x80000004 || version > 0x80000006 {
        return Err(format!("Not a CDI image (version {version:#010X})"));
    }

    let desc_start: u64 = if version == CDI_V35 {
        file_size.saturating_sub(header_offset as u64)
    } else {
        header_offset as u64
    };
    f.seek(SeekFrom::Start(desc_start)).map_err(|e| format!("CDI seek: {e}"))?;

    let mut b1 = [0u8; 1];
    let mut b2 = [0u8; 2];
    macro_rules! r1 { () => {{ f.read_exact(&mut b1).map_err(|e| format!("CDI read: {e}"))?; b1[0] }} }
    macro_rules! r2 { () => {{ f.read_exact(&mut b2).map_err(|e| format!("CDI read: {e}"))?; u16::from_le_bytes(b2) }} }
    macro_rules! r4 { () => {{ f.read_exact(&mut b4).map_err(|e| format!("CDI read: {e}"))?; u32::from_le_bytes(b4) }} }
    macro_rules! sk { ($n:expr) => {{ f.seek(SeekFrom::Current($n as i64)).map_err(|e| format!("CDI seek: {e}"))?; }} }

    let num_sessions = r2!() as u32;
    let mut tracks: Vec<TrackInfo> = Vec::new();
    let mut track_num: u32 = 0;
    let mut cur_offset: u64 = 0;

    for sess in 0..num_sessions {
        let num_tracks = r2!() as u32;

        for _ in 0..num_tracks {
            let marker = r4!();
            if marker != 0 { sk!(8); }
            sk!(20);
            sk!(4);
            let fn_len = r1!() as i64;
            sk!(fn_len);
            sk!(19);
            let dj4 = r4!();
            if dj4 == 0x80000000 { sk!(8); }
            sk!(2);
            let _pregap      = r4!() as u64;
            let track_length = r4!() as u64;
            sk!(6);
            let track_mode   = r4!();
            sk!(12);
            let start_lba    = r4!() as u64;
            let total_len    = r4!() as u64;
            sk!(16);
            let sector_size_value = r4!();
            sk!(29);
            if version != CDI_V2 {
                sk!(5);
                let extra = r4!();
                if extra == 0xffffffff { sk!(78); }
            }

            let stride: u64 = match sector_size_value { 0 => 2048, 1 => 2336, _ => 2352 };
            let is_data = track_mode != 0;
            let mode = match (track_mode, stride) {
                (0, _)    => "AUDIO".to_string(),
                (_, 2048) => "MODE1/2048".to_string(),
                (_, 2336) => "MODE2/2336".to_string(),
                (1, _)    => "MODE1/2352".to_string(),
                _         => "MODE2/2352".to_string(),
            };

            track_num += 1;
            tracks.push(TrackInfo {
                number: track_num,
                is_data,
                mode,
                start_lba,
                num_sectors: track_length,
                session: sess + 1,
                bin_path: path.to_string_lossy().into_owned(),
                pregap_sectors: 0,
                next_pregap_sectors: 0,
            });

            cur_offset += stride * total_len;
            let _ = cur_offset; // suppress unused warning; kept for future use
        }

        sk!(12);
        if version != CDI_V2 { sk!(1); }
    }

    if tracks.is_empty() { return Err("No tracks found in CDI".to_string()); }
    Ok(tracks)
}

#[tauri::command(async)]
fn get_cdi_tracks(cdi_path: String) -> Result<Vec<TrackInfo>, String> {
    get_cdi_track_list(Path::new(&cdi_path))
}

// ── CSO/CISO and ZSO/ZISO (Compressed ISO) support ───────────────────────────
// A block-compressed ISO: each block, normally one 2048-byte sector, is stored
// on its own so any sector can be reached without unpacking what precedes it.
// Common for PSP UMD images.
//
// The two are the same container with different codecs, distinguished only by
// the magic: CISO deflates each block, ZISO uses a raw LZ4 block, which decodes
// faster at some cost in size. Everything else — the 24-byte header, the index
// of shifted offsets, the top bit marking a block stored as-is — is shared, so
// they are read and written by the same code.

const CSO_MAGIC: &[u8; 4] = b"CISO";
const ZSO_MAGIC: &[u8; 4] = b"ZISO";

/// Which codec a compressed-ISO block uses.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum CisoCodec {
    Deflate,
    Lz4,
}

impl CisoCodec {
    pub fn magic(self) -> &'static [u8; 4] {
        match self {
            CisoCodec::Deflate => CSO_MAGIC,
            CisoCodec::Lz4 => ZSO_MAGIC,
        }
    }
}

pub struct CsoReader {
    file:       File,
    codec:      CisoCodec,
    block_size: u64,
    total_bytes: u64,
    align:      u8,
    index:      Vec<u32>,   // (num_blocks + 1) entries
    cache:      Option<(u64, Vec<u8>)>, // (block_idx, decompressed)
}

impl CsoReader {
    pub fn open(path: &Path) -> Result<Self, String> {
        let mut f = File::open(path).map_err(|e| format!("Cannot open CSO: {e}"))?;
        let mut hdr = [0u8; 24];
        f.read_exact(&mut hdr).map_err(|e| format!("CSO header: {e}"))?;
        let codec = if &hdr[0..4] == CSO_MAGIC {
            CisoCodec::Deflate
        } else if &hdr[0..4] == ZSO_MAGIC {
            CisoCodec::Lz4
        } else {
            return Err("Not a CSO or ZSO file".to_string());
        };
        let total_bytes = u64::from_le_bytes(hdr[8..16].try_into().unwrap());
        let block_size  = u32::from_le_bytes(hdr[16..20].try_into().unwrap()) as u64;
        let align       = hdr[21];
        if block_size == 0 || block_size > listing::MAX_BLOCK || align > 31 {
            return Err("Invalid CSO: the header is damaged".to_string());
        }

        let index_len = total_bytes.div_ceil(block_size).saturating_add(1).saturating_mul(4);
        let index = listing::read_vec(&mut f, index_len).map_err(|e| format!("CSO index: {e}"))?
            .chunks_exact(4)
            .map(|b| u32::from_le_bytes(b.try_into().unwrap()))
            .collect();

        Ok(CsoReader { file: f, codec, block_size, total_bytes, align, index, cache: None })
    }

    /// Uncompressed length of the image, from the header.
    pub fn total_bytes(&self) -> u64 { self.total_bytes }
    pub fn codec(&self) -> CisoCodec { self.codec }

    fn decompress_block(&mut self, block_idx: u64) -> io::Result<()> {
        if self.cache.as_ref().map_or(false, |(i, _)| *i == block_idx) { return Ok(()); }

        let entry      = self.index[block_idx as usize];
        let next_entry = self.index[block_idx as usize + 1];
        // CISO v1 stores the uncompressed-block flag in bit 31. The remaining
        // 31 bits are the aligned file offset; bit 0 is part of that offset.
        let is_plain   = (entry & 0x8000_0000) != 0;
        let offset     = ((entry      & 0x7FFF_FFFF) as u64) << self.align;
        let next_off   = ((next_entry & 0x7FFF_FFFF) as u64) << self.align;
        let comp_len   = next_off.checked_sub(offset).ok_or_else(|| io::Error::new(
            io::ErrorKind::InvalidData, format!("CSO index is damaged at block {block_idx}")))?;

        // Alignment pads a block; nothing else makes it much larger than its contents.
        if comp_len > self.block_size * 2 + (1u64 << self.align) {
            return Err(io::Error::new(io::ErrorKind::InvalidData, format!("CSO index is damaged at block {block_idx}")));
        }
        self.file.seek(SeekFrom::Start(offset))?;
        let comp = listing::read_vec(&mut self.file, comp_len)?;

        let block = if is_plain {
            comp
        } else {
            let mut out = vec![0u8; self.block_size as usize];
            match self.codec {
                CisoCodec::Deflate => {
                    let mut dec = DeflateDecoder::new(&comp[..]);
                    dec.read_exact(&mut out)
                        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
                }
                CisoCodec::Lz4 => {
                    // A raw LZ4 block, not the framed form: the length comes
                    // from the container, so there is no header to read it from.
                    let n = lz4_flex::block::decompress_into(&comp, &mut out)
                        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
                    if n != out.len() {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            format!("ZSO block {block_idx}: got {n} bytes, expected {}", out.len()),
                        ));
                    }
                }
            }
            out
        };

        self.cache = Some((block_idx, block));
        Ok(())
    }
}

impl ISO9660Reader for CsoReader {
    // Reads may cross CSO block boundaries: block_size is commonly 2048, but
    // the format permits other sizes and the ISO reader always asks by LBA.
    fn read_at(&mut self, buf: &mut [u8], lba: u64) -> io::Result<usize> {
        let mut byte_pos = lba.saturating_mul(2048);
        if byte_pos >= self.total_bytes { return Ok(0); }
        let mut filled = 0usize;
        while filled < buf.len() && byte_pos < self.total_bytes {
            let block_idx = byte_pos / self.block_size;
            let block_off = (byte_pos % self.block_size) as usize;
            self.decompress_block(block_idx)?;

            let block = &self.cache.as_ref().unwrap().1;
            let available = block.len().saturating_sub(block_off);
            let remaining_image = (self.total_bytes - byte_pos) as usize;
            let to_copy = (buf.len() - filled).min(available).min(remaining_image);
            if to_copy == 0 { break; }
            buf[filled..filled + to_copy]
                .copy_from_slice(&block[block_off..block_off + to_copy]);
            filled += to_copy;
            byte_pos += to_copy as u64;
        }
        Ok(filled)
    }
}

/// Adapts an LBA-addressed reader to the sequential byte stream the converter
/// wants. Reads stay on 2048-byte boundaries, which is what `read_at` expects.
struct SectorStream<R: ISO9660Reader> {
    inner: R,
    pos: u64,
    total: u64,
}

impl<R: ISO9660Reader> Read for SectorStream<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.pos >= self.total { return Ok(0); }
        let remaining = (self.total - self.pos) as usize;
        let want = buf.len().min(remaining);
        let n = self.inner.read_at(&mut buf[..want], self.pos / 2048)?;
        if n == 0 {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "short read"));
        }
        self.pos += n as u64;
        Ok(n)
    }
}

fn open_cso_fs(path: &Path) -> Result<ISO9660<CsoReader>, String> {
    let reader = CsoReader::open(path)?;
    ISO9660::new(reader).map_err(|e| format!("ISO9660 (CSO): {e}"))
}

fn detect_filesystems_cso(path: &Path) -> Vec<String> {
    if open_cso_fs(path).is_ok() { vec!["ISO 9660".to_string()] } else { vec![] }
}

// ── ECM (Error Code Modeler) support ─────────────────────────────────────────
// ECM strips ECC/EDC parity bytes from CD sectors to compress them.
// Sector types stored: 0=raw bytes, 1=Mode1 (2048B user data),
// 2=Mode2 Form1 (2048B), 3=Mode2 Form2 (2336B).
// We decode by reading the stored bytes and reconstructing full 2352-byte raw sectors.

const ECM_MAGIC: &[u8; 4] = b"ECM\0";

pub struct EcmReader {
    // Fully decoded sector cache: sector_index → 2352 raw bytes.
    // Built lazily on first access; stored in a flat Vec for O(1) lookup.
    sectors: Vec<[u8; 2352]>,
}

impl EcmReader {
    pub fn open(path: &Path) -> Result<Self, String> {
        let raw = fs::read(path).map_err(|e| format!("Cannot read ECM: {e}"))?;
        if raw.len() < 4 || &raw[0..4] != ECM_MAGIC {
            return Err("Not an ECM file".to_string());
        }

        let mut pos = 4usize;
        let mut sectors: Vec<[u8; 2352]> = Vec::new();

        // Each ECM chunk: variable-length count encoding then data.
        // Count encoding: read bytes; low 7 bits = value fragment, high bit = more.
        // The type is in the low 2 bits of the FIRST byte before shifting.
        while pos < raw.len() {
            // Check for end marker (four 0xFF bytes).
            if pos + 4 <= raw.len() && raw[pos..pos+4] == [0xFF, 0xFF, 0xFF, 0xFF] { break; }

            let b0 = raw[pos]; pos += 1;
            let typ = b0 & 3;
            let mut count = ((b0 >> 2) & 0x1F) as u64;
            let mut shift = 5u32;

            // Continuation bytes for the count.
            while raw.get(pos).copied().map_or(false, |b| b & 0x80 != 0) {
                let b = raw[pos]; pos += 1;
                count |= ((b & 0x7F) as u64) << shift;
                shift += 7;
            }
            // One final byte (high bit clear).
            if let Some(&b) = raw.get(pos) {
                count |= (b as u64) << shift;
                pos += 1;
            }

            let n = count + 1; // actual number of units

            match typ {
                0 => {
                    // Type 0: n raw bytes (not sector-aligned; pad into sectors).
                    let bytes = raw.get(pos..pos + n as usize)
                        .ok_or_else(|| "ECM: truncated type-0 data".to_string())?;
                    pos += n as usize;
                    // Type-0 data is written verbatim into the output stream (rare in practice).
                    // Pad into 2352-byte sectors; leftover bytes go into the next sector.
                    let mut off = 0usize;
                    while off < bytes.len() {
                        let mut sec = [0u8; 2352];
                        let copy = (bytes.len() - off).min(2352);
                        sec[..copy].copy_from_slice(&bytes[off..off + copy]);
                        sectors.push(sec);
                        off += copy;
                    }
                }
                1 => {
                    // Type 1: n Mode1 sectors (sync+header+2048B user data stored; ECC reconstructed).
                    for _ in 0..n {
                        let mut sec = [0u8; 2352];
                        // Sync
                        sec[0] = 0x00;
                        sec[1..12].fill(0xFF); sec[11] = 0x00;
                        // Header (MSF + mode): read 4 bytes
                        let hdr = raw.get(pos..pos+4).ok_or_else(|| "ECM: truncated type-1 header".to_string())?;
                        sec[12..16].copy_from_slice(hdr); pos += 4;
                        sec[15] = 0x01; // Mode 1
                        // User data (2048 bytes)
                        let ud = raw.get(pos..pos+2048).ok_or_else(|| "ECM: truncated type-1 data".to_string())?;
                        sec[16..2064].copy_from_slice(ud); pos += 2048;
                        // EDC/ECC reconstruction skipped — user data is at bytes 16..2064.
                        // ECC bytes (2064..2352) left as zeros; sufficient for ISO9660 reads.
                        sectors.push(sec);
                    }
                }
                2 => {
                    // Type 2: n Mode2 Form1 sectors (sub-header + 2048B user data).
                    for _ in 0..n {
                        let mut sec = [0u8; 2352];
                        sec[0] = 0x00; sec[1..12].fill(0xFF); sec[11] = 0x00;
                        sec[15] = 0x02;
                        // Sub-header (8 bytes: repeated twice in raw sector at 16..24).
                        let sub = raw.get(pos..pos+4).ok_or_else(|| "ECM: truncated type-2 sub-hdr".to_string())?;
                        sec[16..20].copy_from_slice(sub);
                        sec[20..24].copy_from_slice(sub);
                        pos += 4;
                        // User data (2048 bytes at 24..2072)
                        let ud = raw.get(pos..pos+2048).ok_or_else(|| "ECM: truncated type-2 data".to_string())?;
                        sec[24..2072].copy_from_slice(ud); pos += 2048;
                        sectors.push(sec);
                    }
                }
                3 => {
                    // Type 3: n Mode2 Form2 sectors (sub-header + 2324B user data).
                    for _ in 0..n {
                        let mut sec = [0u8; 2352];
                        sec[0] = 0x00; sec[1..12].fill(0xFF); sec[11] = 0x00;
                        sec[15] = 0x02;
                        let sub = raw.get(pos..pos+4).ok_or_else(|| "ECM: truncated type-3 sub-hdr".to_string())?;
                        sec[16..20].copy_from_slice(sub);
                        sec[20..24].copy_from_slice(sub);
                        pos += 4;
                        // Form2 data (2324 bytes at 24..2348)
                        let ud = raw.get(pos..pos+2324).ok_or_else(|| "ECM: truncated type-3 data".to_string())?;
                        sec[24..2348].copy_from_slice(ud); pos += 2324;
                        sectors.push(sec);
                    }
                }
                _ => unreachable!(),
            }
        }

        Ok(EcmReader { sectors })
    }
}

/// Streams the decoded 2352-byte sectors back out, for writing a .bin.
pub struct EcmRawStream {
    inner: EcmReader,
    pos: usize,
}

impl EcmRawStream {
    pub fn new(inner: EcmReader) -> Self { EcmRawStream { inner, pos: 0 } }
    pub fn raw_len(&self) -> u64 { (self.inner.sectors.len() * 2352) as u64 }
}

impl Read for EcmRawStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let total = self.inner.sectors.len() * 2352;
        if self.pos >= total || buf.is_empty() { return Ok(0); }
        let mut filled = 0usize;
        while filled < buf.len() && self.pos < total {
            let sector = &self.inner.sectors[self.pos / 2352];
            let off = self.pos % 2352;
            let n = (buf.len() - filled).min(2352 - off);
            buf[filled..filled + n].copy_from_slice(&sector[off..off + n]);
            filled += n;
            self.pos += n;
        }
        Ok(filled)
    }
}

impl ISO9660Reader for EcmReader {
    fn read_at(&mut self, buf: &mut [u8], lba: u64) -> io::Result<usize> {
        let sec = self.sectors.get(lba as usize)
            .ok_or_else(|| io::Error::new(io::ErrorKind::UnexpectedEof, "ECM: LBA out of range"))?;
        // User data is at offset 16 for Mode1, 24 for Mode2 Form1/2. Determine from mode byte.
        let mode = sec[15];
        let udo: usize = match mode {
            2 => 24,
            _ => 16,
        };
        let avail = 2352usize.saturating_sub(udo);
        let to_copy = buf.len().min(avail);
        buf[..to_copy].copy_from_slice(&sec[udo..udo + to_copy]);
        Ok(to_copy)
    }

    // Raw CD-ROM XA payload (2336 bytes after sync+header) for Mode 2 Form 2
    // extraction. ECM keeps full 2352-byte sectors, so this just slices; Mode 1
    // sectors have no subheader and return 0 to keep the logical view.
    fn read_raw_sector(&mut self, lba: u64, out: &mut [u8]) -> io::Result<usize> {
        let Some(sec) = self.sectors.get(lba as usize) else { return Ok(0) };
        if sec[15] != 2 { return Ok(0); }
        let payload = &sec[16..2352];
        let n = out.len().min(payload.len());
        out[..n].copy_from_slice(&payload[..n]);
        Ok(n)
    }
}

fn open_ecm_fs(path: &Path) -> Result<ISO9660<EcmReader>, String> {
    let reader = EcmReader::open(path)?;
    ISO9660::new(reader).map_err(|e| format!("ISO9660 (ECM): {e}"))
}

fn detect_filesystems_ecm(path: &Path) -> Vec<String> {
    if open_ecm_fs(path).is_ok() { vec!["ISO 9660".to_string()] } else { vec![] }
}

// ── DPM (Dynamic Position Measurement) ───────────────────────────────────────
// DPM records the angular spindle position at each sector so a virtual drive
// can replay copy-protection timing checks (e.g. SafeDisc). Each u32 sample
// is a raw angular velocity reading; resolution = sectors between samples.
//
// An image may contain multiple DPM blocks (e.g. one coarse + one fine-grained).
// A disc emulator should prefer the block with the smallest resolution (finest
// granularity) that covers the queried sector.

#[derive(Serialize, Clone)]
pub struct DpmBlock {
    pub start_sector: u32,
    pub resolution: u32,   // sectors between consecutive samples
    pub data: Vec<u32>,    // raw angular velocity samples, length = num_entries
}

impl DpmBlock {
    /// Last sector covered by this block (exclusive).
    pub fn end_sector(&self) -> u32 {
        self.start_sector.saturating_add(self.resolution.saturating_mul(self.data.len() as u32))
    }

    /// True if this block contains a sample for `sector`.
    pub fn covers(&self, sector: u32) -> bool {
        sector >= self.start_sector && sector < self.end_sector()
    }

    /// Angular velocity sample for `sector`, or None if out of range.
    /// Index = (sector - start_sector) / resolution; no interpolation.
    pub fn sample_at(&self, sector: u32) -> Option<u32> {
        if !self.covers(sector) { return None; }
        let idx = ((sector - self.start_sector) / self.resolution) as usize;
        self.data.get(idx).copied()
    }
}

#[derive(Serialize, Clone)]
pub struct DpmData {
    pub blocks: Vec<DpmBlock>,
}

impl DpmData {
    /// Best available angular velocity sample for `sector`.
    /// Prefers the block with the finest resolution (smallest value) that covers the sector.
    pub fn sample_at(&self, sector: u32) -> Option<u32> {
        self.blocks.iter()
            .filter(|b| b.covers(sector))
            .min_by_key(|b| b.resolution)
            .and_then(|b| b.sample_at(sector))
    }
}

fn parse_dpm_block(raw: &[u8], block_off: usize) -> Option<DpmBlock> {
    // Block layout: block_number(u32) · start_sector(u32) · resolution(u32) · num_entries(u32)
    if block_off + 16 > raw.len() { return None; }
    let start_sector = read_u32_le(raw, block_off + 4);
    let resolution   = read_u32_le(raw, block_off + 8);
    let num_entries  = read_u32_le(raw, block_off + 12) as usize;
    if resolution == 0 || num_entries == 0 { return None; }
    let data_off = block_off + 16;
    if data_off + num_entries * 4 > raw.len() { return None; }
    let data: Vec<u32> = (0..num_entries).map(|i| read_u32_le(raw, data_off + i * 4)).collect();
    Some(DpmBlock { start_sector, resolution, data })
}

fn parse_mds_dpm(mds_path: &Path) -> Option<DpmData> {
    let raw = fs::read(mds_path).ok()?;
    // MDS header is 0x58 bytes; dpm_blocks_offset is at 0x54 (last u32 in header).
    if raw.len() < 0x58 || !raw.starts_with(MDS_SIGNATURE) { return None; }

    let table_off = read_u32_le(&raw, 0x54) as usize;
    if table_off == 0 || table_off + 8 > raw.len() { return None; }

    let num_blocks = read_u32_le(&raw, table_off) as usize;
    if num_blocks == 0 { return None; }

    let mut blocks = Vec::with_capacity(num_blocks);
    for i in 0..num_blocks {
        let ptr_off = table_off + 4 + i * 4;
        if ptr_off + 4 > raw.len() { break; }
        let block_off = read_u32_le(&raw, ptr_off) as usize;
        if let Some(block) = parse_dpm_block(&raw, block_off) {
            blocks.push(block);
        }
    }

    if blocks.is_empty() { None } else { Some(DpmData { blocks }) }
}

fn parse_bwa_dpm(bwa_path: &Path) -> Option<DpmData> {
    // BlindWrite Angular sidecar (.bwa) — 11-word header before data:
    //   [u32×4] fixed signature words
    //   [u32] block_len1  [u32] block_len2  [u32×2] reserved
    //   [u32] start_sector  [u32] resolution  [u32] num_entries
    //   [u32×num_entries] data
    let raw = fs::read(bwa_path).ok()?;
    if raw.len() < 44 { return None; }
    let start_sector = read_u32_le(&raw, 32);
    let resolution   = read_u32_le(&raw, 36);
    let num_entries  = read_u32_le(&raw, 40) as usize;
    if resolution == 0 || num_entries == 0 { return None; }
    let data_off = 44;
    if data_off + num_entries * 4 > raw.len() { return None; }
    let data: Vec<u32> = (0..num_entries).map(|i| read_u32_le(&raw, data_off + i * 4)).collect();
    Some(DpmData { blocks: vec![DpmBlock { start_sector, resolution, data }] })
}

fn parse_b6t_dpm(b6t_path: &Path) -> Option<DpmData> {
    // B6T DPM lives inside B6T_DiscBlock_2 at a variable offset requiring full
    // sequential parsing of the B6T structure. The sidecar .bwa file is equivalent
    // and simpler; prefer it when present.
    let bwa_path = b6t_path.with_extension("bwa");
    parse_bwa_dpm(&bwa_path)
}

/// Return all DPM blocks for the given image file, or null if none present.
/// For a disc emulator, call `sample_at(sector)` on the result to get the
/// angular velocity at any sector (picks finest-resolution covering block).
#[tauri::command(async)]
fn get_dpm_data(image_path: String) -> Option<DpmData> {
    let path = Path::new(&image_path);
    let lower = image_path.to_lowercase();
    if lower.ends_with(".mds") {
        parse_mds_dpm(path)
    } else if lower.ends_with(".b6t") || lower.ends_with(".b5t") {
        parse_b6t_dpm(path)
    } else {
        None
    }
}

/// Look up the angular velocity sample for a single sector.
/// Returns null if the image has no DPM or the sector is out of all block ranges.
#[tauri::command(async)]
fn get_dpm_for_sector(image_path: String, sector: u32) -> Option<u32> {
    get_dpm_data(image_path)?.sample_at(sector)
}

fn get_mds_track_list(mds_path: &Path) -> Result<Vec<TrackInfo>, String> {
    let data = fs::read(mds_path).map_err(|e| format!("Cannot read MDS: {e}"))?;
    if data.len() < 0x60 || !data.starts_with(MDS_SIGNATURE) {
        return Err("Not a valid MDS file".to_string());
    }

    let mdf_path = mds_path.with_extension("mdf");
    let mdf_str = mdf_path.to_string_lossy().into_owned();

    // DVD medium types: single data track, flat 2048-byte sectors.
    let medium_type = data[0x12];
    if medium_type >= 0x10 {
        let num_sectors = fs::metadata(&mdf_path).map(|m| m.len() / 2048).unwrap_or(0);
        return Ok(vec![TrackInfo {
            number: 1, is_data: true, mode: "MODE1/2048".to_string(),
            start_lba: 0, num_sectors, session: 1,
            bin_path: mdf_str,
            pregap_sectors: 0,
            next_pregap_sectors: 0,
        }]);
    }

    // Number of sessions is at 0x14 (2 bytes LE); sessions array starts at 0x50 (4 bytes LE).
    let num_sessions = {
        let n = u16::from_le_bytes([data[0x14], data[0x15]]) as usize;
        if n == 0 { 1 } else { n }
    };
    let first_session_offset = read_u32_le(&data, 0x50) as usize;

    let mut tracks: Vec<TrackInfo> = Vec::new();

    for s in 0..num_sessions {
        let sess_off = first_session_offset + s * MDS_SESSION_BLOCK_SIZE;
        if sess_off + MDS_SESSION_BLOCK_SIZE > data.len() { break; }

        // Session number field is at sess_off+8 (2 bytes LE).
        let session_number = u16::from_le_bytes([data[sess_off + 8], data[sess_off + 9]]) as u32;
        let session_num = if session_number > 0 { session_number } else { (s + 1) as u32 };

        let num_blocks = data[sess_off + 0x0A] as usize;
        let track_blocks_offset = read_u32_le(&data, sess_off + 0x14) as usize;

        for i in 0..num_blocks {
            let tb = track_blocks_offset + i * MDS_TRACK_BLOCK_SIZE;
            if tb + MDS_TRACK_BLOCK_SIZE > data.len() { break; }

            let mode_byte = data[tb];
            let point = data[tb + 4];
            if point == 0 || point > 99 { continue; }

            let is_data = mode_byte != 0x00 && mode_byte != 0xA9;

            // Sector size at +0x10; includes 0x60 subchannel bytes when subchan != 0.
            let sector_size = u16::from_le_bytes([data[tb + 0x10], data[tb + 0x11]]) as u64;
            let subchan_size = if data[tb + 1] != 0 { 0x60u64 } else { 0u64 };
            let base_size = sector_size.saturating_sub(subchan_size);
            let mode = match mode_byte {
                0x00 | 0xA9 => "AUDIO".to_string(),
                0xAB | 0x02 | 0x03 | 0x04 => "MODE2/2352".to_string(),
                0xAA | _ => if base_size <= 0x800 { "MODE1/2048".to_string() } else { "MODE1/2352".to_string() },
            };

            // PLBA: disc-absolute start LBA for this track (field at +0x24, u32 LE).
            let start_lba = read_u32_le(&data, tb + 0x24) as u64;

            // Extra/index block: pregap_sectors(u32) + track_length(u32) at absolute file offset.
            let extra_offset = read_u32_le(&data, tb + 0x0C) as usize;
            let (pregap_sectors, num_sectors) = if extra_offset + 8 <= data.len() {
                (read_u32_le(&data, extra_offset) as u64,      // pregap, sits before PLBA
                 read_u32_le(&data, extra_offset + 4) as u64)  // track length (excludes pregap)
            } else {
                (0, 0)
            };

            tracks.push(TrackInfo {
                number: point as u32,
                is_data,
                mode,
                start_lba,
                num_sectors,
                session: session_num,
                bin_path: mdf_str.clone(),
                pregap_sectors,
                // MDS track lengths already exclude pregaps, so a pregap is not
                // sitting at the end of the previous track the way a cue's is.
                next_pregap_sectors: 0,
            });
        }
    }

    tracks.sort_by_key(|t| t.number);
    Ok(tracks)
}

#[tauri::command(async)]
fn get_mds_tracks(mds_path: String) -> Result<Vec<TrackInfo>, String> {
    get_mds_track_list(Path::new(&mds_path))
}

// ── CHD (Compressed Hunks of Data) support ─────────────────────────────────

/// Open a CHD. The header is checked first, because the library reserves memory
/// for as many hunks as it claims, and panics on some damaged data.
fn open_chd_file(path: &Path) -> Result<Chd<BufReader<File>>, String> {
    let mut file = File::open(path).map_err(|e| format!("Cannot open CHD: {e}"))?;
    let mut h = [0u8; 80];
    file.read_exact(&mut h).map_err(|e| format!("Cannot parse CHD: {e}"))?;
    let be32 = |at: usize| u32::from_be_bytes(h[at..at + 4].try_into().unwrap()) as u64;
    let (hunk_size, hunks) = match be32(12) {
        5 => (be32(56), u64::from_be_bytes(h[32..40].try_into().unwrap()) / be32(56).max(1)),
        4 => (be32(44), be32(24)),
        3 => (be32(76), be32(24)),
        _ => (1, 0),
    };
    if hunk_size == 0 || hunk_size > 64 << 20 || hunks > 1 << 26 {
        return Err("Cannot parse CHD: the header is damaged".into());
    }
    file.seek(SeekFrom::Start(0)).map_err(|e| format!("Cannot open CHD: {e}"))?;
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| Chd::open(BufReader::new(file), None)))
        .map_err(|_| "Cannot parse CHD: the file is damaged".to_string())?
        .map_err(|e| format!("Cannot parse CHD: {e}"))
}

/// A CHD's contents as a byte stream. The library panics on some damaged hunks;
/// here they are read errors like any other.
struct ChdStream {
    inner: ChdReader<BufReader<File>>,
    len: u64,
    pos: u64,
}

impl ChdStream {
    fn new(chd: Chd<BufReader<File>>) -> Self {
        let len = chd.header().logical_bytes();
        ChdStream { inner: ChdReader::new(chd), len, pos: 0 }
    }

    fn guard<T>(&mut self, f: impl FnOnce(&mut ChdReader<BufReader<File>>) -> io::Result<T>) -> io::Result<T> {
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f(&mut self.inner)))
            .unwrap_or_else(|_| Err(io::Error::new(io::ErrorKind::InvalidData, "this part of the CHD is damaged")))
    }
}

impl Read for ChdStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.guard(|r| r.read(buf))?;
        self.pos += n as u64;
        Ok(n)
    }
}

impl Seek for ChdStream {
    fn seek(&mut self, from: SeekFrom) -> io::Result<u64> {
        // The library counts `Current` from the start of the hunk, so it is
        // only ever given absolute positions.
        let to = match from {
            SeekFrom::Start(n) => Some(n),
            SeekFrom::Current(n) => self.pos.checked_add_signed(n),
            SeekFrom::End(n) => self.len.checked_add_signed(n),
        }.ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "seek before the start"))?;
        self.pos = self.guard(|r| r.seek(SeekFrom::Start(to)))?;
        Ok(self.pos)
    }
}

struct ChdSectorReader {
    reader: ChdStream,
    stride: u64,
    user_data_offset: u64,
    track_byte_start: u64,
}

impl ISO9660Reader for ChdSectorReader {
    fn read_at(&mut self, buf: &mut [u8], lba: u64) -> io::Result<usize> {
        let pos = self.track_byte_start + lba * self.stride + self.user_data_offset;
        self.reader.seek(SeekFrom::Start(pos))?;
        self.reader.read(buf)
    }

    // Raw CD-ROM XA payload (2336 bytes after sync+header) for extracting Mode 2
    // Form 2 files from a CD CHD. Only valid when the hunks store full raw sectors
    // (2352/2448 stride) and the layout is Mode 2 (subheader at offset 16, data at
    // 24); otherwise 0, so callers keep the logical view. Mirrors the bin/cue path.
    fn read_raw_sector(&mut self, lba: u64, out: &mut [u8]) -> io::Result<usize> {
        if (self.stride != 2352 && self.stride != 2448) || self.user_data_offset != 24 {
            return Ok(0);
        }
        let pos = self.track_byte_start + lba * self.stride;
        self.reader.seek(SeekFrom::Start(pos))?;
        let mut sector = [0u8; 2352];
        let mut filled = 0usize;
        loop {
            let r = self.reader.read(&mut sector[filled..])?;
            if r == 0 { break; }
            filled += r;
            if filled == 2352 { break; }
        }
        if filled <= 16 { return Ok(0); }
        let payload = &sector[16..filled];
        let n = out.len().min(payload.len());
        out[..n].copy_from_slice(&payload[..n]);
        Ok(n)
    }
}

fn chd_stride(hunk_size: u64, unit_b: u64) -> u64 {
    if unit_b == 2448 || (unit_b == 0 && hunk_size % 2448 == 0 && hunk_size >= 2448) {
        2448
    } else if unit_b == 2352 || (unit_b == 0 && hunk_size % 2352 == 0 && hunk_size >= 2352) {
        2352
    } else {
        2048
    }
}

fn open_chd(path: &Path) -> Result<ChdSectorReader, String> {
    let chd = open_chd_file(path)?;

    let stride = chd_stride(
        chd.header().hunk_size() as u64,
        chd.header().unit_bytes() as u64,
    );
    let mut reader = ChdStream::new(chd);

    if stride == 2048 {
        return Ok(ChdSectorReader { reader, stride: 2048, user_data_offset: 0, track_byte_start: 0 });
    }

    // CD CHD: probe the PVD to find the data track start position and sector mode.
    // Common pregap values: 0 (no stored pregap), 4 (MAME default), 150 (2-sec pregap).
    let mut track_byte_start = 0u64;
    let mut user_data_offset = 16u64;
    'probe: for pregap in [0u64, 4, 150] {
        for udo in [16u64, 24] {
            let pvd_pos = (pregap + 16) * stride + udo;
            let mut buf = [0u8; 6];
            if reader.seek(SeekFrom::Start(pvd_pos)).is_ok()
                && reader.read_exact(&mut buf).is_ok()
                && buf[0] == 1 && &buf[1..6] == b"CD001"
            {
                track_byte_start = pregap * stride;
                user_data_offset = udo;
                break 'probe;
            }
        }
    }

    Ok(ChdSectorReader { reader, stride, user_data_offset, track_byte_start })
}

/// Read a CD CHD's track table, and the size of one stored frame.
///
/// The frame size is normally 2448 (a full 2352-byte sector plus 96 bytes of
/// subcode) but drops to 2352 when the dump kept no subcode, so it is taken from
/// the header rather than assumed.
fn chd_track_table(path: &Path) -> Result<(Vec<chd_cue::ChdTrack>, u64), String> {
    let mut chd = open_chd_file(path)?;
    let frame_bytes = chd_stride(
        chd.header().hunk_size() as u64,
        chd.header().unit_bytes() as u64,
    );
    if frame_bytes == 2048 {
        return Err("This CHD holds a hard disk image, not a CD".to_string());
    }

    use chd::metadata::{KnownMetadata, MetadataTag};
    // Damaged metadata can point back at itself.
    let refs: Vec<_> = chd.metadata_refs().take(4096).collect();
    let mut entries = Vec::new();
    for r in refs {
        if !KnownMetadata::is_cdrom(r.metatag()) {
            continue;
        }
        if let Ok(m) = r.read(chd.inner()) {
            entries.push(String::from_utf8_lossy(&m.value).into_owned());
        }
    }
    Ok((chd_cue::parse_tracks(&entries)?, frame_bytes))
}

fn detect_filesystems_chd(path: &Path) -> Vec<String> {
    let mut r = match open_chd(path) {
        Ok(r) => r,
        Err(_) => return vec!["ISO 9660".to_string()],
    };

    // Probe for 3DO OperaFS (LBA 0 magic, raw CD sectors) before trying ISO 9660.
    if r.stride != 2048 {
        for pregap in [0u64, 4, 150] {
            for udo in [16u64, 24] {
                if threedo_filesystem::is_threedo_reader(&mut r.reader, pregap * r.stride, udo, r.stride) {
                    return vec!["3DO OperaFS".to_string()];
                }
            }
        }
    }

    // Probe for XDVDFS (Xbox DVD, 2048-byte sectors).
    if r.stride == 2048 && xdvdfs_filesystem::is_xdvdfs_reader(&mut r.reader, 0) {
        return vec!["XDVDFS".to_string()];
    }
    // Probe for GameCube/Wii GCM (2048-byte sectors).
    if r.stride == 2048 {
        if let Some(kind) = gcm_filesystem::detect_gcm_reader(&mut r.reader) {
            return vec![gcm_kind_label(kind)];
        }
    }

    let mut result: Vec<String> = Vec::new();
    {
        // For raw-sector CHDs (stride != 2048), open_chd may have defaulted track_byte_start=0
        // and user_data_offset=16 when no ISO PVD was found, which can produce false positives
        // against non-ISO discs (e.g. 3DO). Re-probe with all pregap+udo combinations.
        let s = r.stride;
        let combos: Vec<(u64, u64)> = if s != 2048 {
            [0u64, 4, 150].iter()
                .flat_map(|&pg| [16u64, 24].iter().map(move |&udo| (pg * s, udo)))
                .collect()
        } else {
            vec![(r.track_byte_start, r.user_data_offset)]
        };
        'iso: for (tbs, udo) in combos {
            let pvd_pos = tbs + 16 * s + udo;
            let mut buf = [0u8; 2048];
            if r.reader.seek(SeekFrom::Start(pvd_pos)).is_ok()
                && r.reader.read_exact(&mut buf).is_ok()
                && buf[0] == 1 && &buf[1..6] == b"CD001"
            {
                result.push("ISO 9660".to_string());
                for lba in 17u64..32 {
                    let pos = tbs + lba * s + udo;
                    if r.reader.seek(SeekFrom::Start(pos)).is_err() { break; }
                    let mut buf2 = [0u8; 2048];
                    if r.reader.read_exact(&mut buf2).is_err() { break; }
                    match buf2[0] {
                        0xFF => break,
                        0x02 => {
                            let esc = &buf2[88..120];
                            if esc.starts_with(b"%/@") || esc.starts_with(b"%/C") || esc.starts_with(b"%/E") {
                                result.push("Joliet".to_string());
                            }
                        }
                        _ => {}
                    }
                }
                break 'iso;
            }
        }
    }

    if result.is_empty() {
        if r.stride != 2048 {
            result.push("3DO OperaFS".to_string());
        } else {
            result.push("ISO 9660".to_string());
        }
    }
    result
}

fn open_chd_iso(path: &Path) -> Result<ISO9660<ChdSectorReader>, String> {
    let r = open_chd(path)?;
    ISO9660::new(r).map_err(|e| format!("Invalid CHD: {e}"))
}

// ── Mount disc image ──────────────────────────────────────────────────────────

#[derive(Serialize)]
pub struct MountResult {
    pub mount_point: String,
    pub device: String,
}

pub struct MountedImages(pub Mutex<Vec<String>>);

#[cfg(any(target_os = "windows", test))]
fn verify_windows_mount(
    drive_letters: &str,
    mut read_root: impl FnMut(&str) -> io::Result<()>,
    detach: impl FnOnce() -> Result<(), String>,
) -> Result<String, String> {
    for line in drive_letters.lines() {
        let [letter] = line.trim().as_bytes() else { continue };
        if !letter.is_ascii_alphabetic() { continue }
        let root = format!("{}:\\", letter.to_ascii_uppercase() as char);
        if read_root(&root).is_ok() {
            return Ok(root);
        }
    }

    let message = "Windows could not read the mounted image. Browse the image directly in Disc Xplorer.";
    match detach() {
        Ok(()) => Err(message.into()),
        Err(error) => Err(format!("{message} Windows could not detach the image: {error}")),
    }
}

#[cfg(test)]
mod windows_mount_tests {
    use super::*;

    #[test]
    fn chooses_only_a_readable_windows_drive() {
        let mut checked = Vec::new();
        let root = verify_windows_mount("\r\nE\r\nf\r\n", |root| {
            checked.push(root.to_owned());
            if root == "E:\\" { Err(io::Error::other("Unreadable")) } else { Ok(()) }
        }, || panic!("a readable drive must stay attached")).unwrap();
        assert_eq!(checked, ["E:\\", "F:\\"]);
        assert_eq!(root, "F:\\");
    }

    #[test]
    fn detaches_if_windows_assigned_no_readable_drive() {
        for letters in ["", "E:\\", "E"] {
            let mut detached = false;
            let error = verify_windows_mount(letters, |_| Err(io::Error::other("Unreadable")), || {
                detached = true;
                Ok(())
            }).unwrap_err();
            assert!(detached);
            assert!(error.contains("Browse the image directly"));
        }
        let error = verify_windows_mount("", |_| panic!("no drive to read"), || Err("Device busy".into())).unwrap_err();
        assert!(error.contains("Windows could not detach the image: Device busy"));
    }
}

#[cfg(target_os = "windows")]
fn windows_image_command(image_path: &str, script: &str) -> io::Result<std::process::Output> {
    Command::new("powershell")
        .creation_flags(CREATE_NO_WINDOW)
        .env("DISC_XPLORER_MOUNT_IMAGE", image_path)
        .args(["-NoProfile", "-NonInteractive", "-Command", script])
        .output()
}

#[cfg(target_os = "windows")]
fn dismount_windows_image(image_path: &str) -> Result<(), String> {
    let out = windows_image_command(image_path, "Dismount-DiskImage -ImagePath $env:DISC_XPLORER_MOUNT_IMAGE -ErrorAction Stop")
        .map_err(|e| format!("Dismount-DiskImage failed: {e}"))?;
    if out.status.success() {
        Ok(())
    } else {
        Err(String::from_utf8_lossy(&out.stderr).trim().to_string())
    }
}

#[tauri::command(async)]
fn mount_disc_image(
    image_path: String,
    state: tauri::State<MountedImages>,
) -> Result<MountResult, String> {
    #[cfg(target_os = "macos")]
    {
        let out = Command::new("hdiutil")
            .args(["attach", &image_path])
            .output()
            .map_err(|e| format!("hdiutil failed: {e}"))?;

        if !out.status.success() {
            return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
        }

        let text = String::from_utf8_lossy(&out.stdout);
        for line in text.lines().rev() {
            let parts: Vec<&str> = line.splitn(3, '\t').collect();
            if parts.len() == 3 && !parts[2].trim().is_empty() {
                let device = parts[0].trim().to_string();
                let mount_point = parts[2].trim().to_string();
                state.0.lock().unwrap().push(device.clone());
                return Ok(MountResult { mount_point, device });
            }
        }
        Err("Could not determine mount point".to_string())
    }

    #[cfg(target_os = "windows")]
    {
        // Once attached, return success from this command even if volume
        // enumeration fails, so Rust can still detach the new image.
        let out = windows_image_command(&image_path, r#"
            $ErrorActionPreference = 'Stop'
            $path = $env:DISC_XPLORER_MOUNT_IMAGE
            if ((Get-DiskImage -ImagePath $path).Attached) {
                throw 'This disc image is already mounted.'
            }
            $disk = Mount-DiskImage -ImagePath $path -PassThru
            try { $disk | Get-Volume | ForEach-Object { $_.DriveLetter } }
            catch { [Console]::Error.WriteLine($_.Exception.Message) }
            exit 0
        "#)
            .map_err(|e| format!("Mount-DiskImage failed: {e}"))?;

        if !out.status.success() {
            return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
        }

        let mount_point = verify_windows_mount(&String::from_utf8_lossy(&out.stdout), |root| {
            // Windows can publish a drive letter slightly before its root is readable.
            for _ in 0..2 {
                if fs::read_dir(root).and_then(|mut dir| dir.next().transpose()).is_ok() {
                    return Ok(());
                }
                std::thread::sleep(std::time::Duration::from_millis(150));
            }
            fs::read_dir(root)?.next().transpose().map(|_| ())
        }, || {
            let detached = dismount_windows_image(&image_path);
            if detached.is_err() {
                state.0.lock().unwrap().push(image_path.clone());
            }
            detached
        })?;
        state.0.lock().unwrap().push(image_path.clone());
        Ok(MountResult { mount_point, device: image_path })
    }

    #[cfg(target_os = "linux")]
    {
        let lower = image_path.to_lowercase();
        let use_cdemu = lower.ends_with(".cue") || lower.ends_with(".mds") || lower.ends_with(".mdx")
            || lower.ends_with(".nrg") || lower.ends_with(".ccd")
            || lower.ends_with(".toc") || lower.ends_with(".b6t") || lower.ends_with(".bwt")
            || lower.ends_with(".c2d") || lower.ends_with(".pdi") || lower.ends_with(".gi")
            || lower.ends_with(".daa");

        if use_cdemu {
            ensure_cdemu_daemon()?;

            let load_out = syscmd("cdemu")
                .args(["load", "any", &image_path])
                .output()
                .map_err(|e| if e.kind() == std::io::ErrorKind::NotFound {
                    "CDemu is not installed. Install the 'cdemu' package to mount this image type.".to_string()
                } else {
                    format!("cdemu load failed: {e}")
                })?;

            if !load_out.status.success() {
                return Err(String::from_utf8_lossy(&load_out.stderr).trim().to_string());
            }

            // Parse assigned slot from output: "...loaded image '...' to device N."
            let slot = String::from_utf8_lossy(&load_out.stdout)
                .split_whitespace()
                .last()
                .map(|w| w.trim_end_matches('.').to_string())
                .filter(|w| w.chars().all(|c| c.is_ascii_digit()))
                .unwrap_or_else(|| "0".to_string());

            let new_dev = cdemu_device_for_slot(&slot)
                .ok_or_else(|| format!("CDemu: could not find device for slot {slot}"))?;

            // Mount via udisksctl; fall back to lsblk if auto-mounted by desktop.
            let mount_out = syscmd("udisksctl")
                .args(["mount", "-b", &new_dev])
                .output()
                .map_err(|e| format!("udisksctl mount failed: {e}"))?;

            let mount_point = if mount_out.status.success() {
                let text = String::from_utf8_lossy(&mount_out.stdout);
                text.split(" at ").nth(1).unwrap_or("").trim().trim_end_matches('.').to_string()
            } else {
                // Desktop environment may have auto-mounted it — query lsblk.
                let lsblk = syscmd("lsblk")
                    .args(["-no", "MOUNTPOINT", &new_dev])
                    .output()
                    .map_err(|e| format!("lsblk failed: {e}"))?;
                String::from_utf8_lossy(&lsblk.stdout).trim().to_string()
            };

            if mount_point.is_empty() {
                return Err("CDemu: could not determine mount point".to_string());
            }

            let device_key = format!("cdemu:{slot}:{new_dev}");
            state.0.lock().unwrap().push(device_key.clone());
            return Ok(MountResult { mount_point, device: device_key });
        }

        let loop_out = syscmd("udisksctl")
            .args(["loop-setup", "-f", &image_path])
            .output()
            .map_err(|e| format!("udisksctl loop-setup failed: {e}"))?;

        if !loop_out.status.success() {
            return Err(String::from_utf8_lossy(&loop_out.stderr).trim().to_string());
        }

        // Output: "Mapped file /path as /dev/loop0."
        let loop_text = String::from_utf8_lossy(&loop_out.stdout);
        let loop_device = loop_text
            .split_whitespace()
            .last()
            .unwrap_or("")
            .trim_end_matches('.')
            .to_string();

        if !loop_device.starts_with("/dev/loop") {
            return Err(format!("Unexpected loop-setup output: {loop_text}"));
        }

        let mount_out = syscmd("udisksctl")
            .args(["mount", "-b", &loop_device])
            .output()
            .map_err(|e| format!("udisksctl mount failed: {e}"))?;

        if !mount_out.status.success() {
            return Err(String::from_utf8_lossy(&mount_out.stderr).trim().to_string());
        }

        // Output: "Mounted /dev/loop0 at /media/user/label."
        let mount_text = String::from_utf8_lossy(&mount_out.stdout);
        let mount_point = mount_text
            .split(" at ")
            .nth(1)
            .unwrap_or("")
            .trim()
            .trim_end_matches('.')
            .to_string();

        if mount_point.is_empty() {
            return Err("Could not determine mount point".to_string());
        }

        state.0.lock().unwrap().push(loop_device.clone());
        Ok(MountResult { mount_point, device: loop_device })
    }
}

#[cfg(target_os = "linux")]
fn sr_devices() -> Vec<String> {
    std::fs::read_dir("/dev")
        .map(|rd| {
            rd.filter_map(|e| {
                let e = e.ok()?;
                let name = e.file_name().to_string_lossy().into_owned();
                if name.starts_with("sr") { Some(format!("/dev/{name}")) } else { None }
            }).collect()
        })
        .unwrap_or_default()
}

// Parses `cdemu device-mapping` to find the /dev/srN path for a given slot.
#[cfg(target_os = "linux")]
fn cdemu_device_for_slot(slot: &str) -> Option<String> {
    let out = syscmd("cdemu").args(["device-mapping"]).output().ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    for line in text.lines() {
        let mut cols = line.split_whitespace();
        if cols.next()? == slot {
            return cols.next().map(|s| s.to_string());
        }
    }
    None
}

#[tauri::command(async)]
fn unmount_disc_image(
    device: String,
    state: tauri::State<MountedImages>,
) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        let out = Command::new("hdiutil")
            .args(["detach", &device, "-quiet"])
            .output()
            .map_err(|e| format!("hdiutil detach failed: {e}"))?;

        if !out.status.success() {
            return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
        }
    }

    #[cfg(target_os = "windows")]
    dismount_windows_image(&device)?;

    #[cfg(target_os = "linux")]
    {
        if device.starts_with("cdemu:") {
            let mut parts = device.splitn(3, ':');
            let _ = parts.next();
            let slot = parts.next().unwrap_or("0");
            let dev = parts.next().unwrap_or("");
            let _ = syscmd("udisksctl").args(["unmount", "-b", dev]).output();
            let out = syscmd("cdemu")
                .args(["unload", slot])
                .output()
                .map_err(|e| format!("cdemu unload failed: {e}"))?;
            if !out.status.success() {
                return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
            }
        } else {
            let _ = syscmd("udisksctl").args(["unmount", "-b", &device]).output();
            let out = syscmd("udisksctl")
                .args(["loop-delete", "-b", &device])
                .output()
                .map_err(|e| format!("udisksctl loop-delete failed: {e}"))?;
            if !out.status.success() {
                return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
            }
        }
    }

    state.0.lock().unwrap().retain(|d| d != &device);
    Ok(())
}

fn detach_all(devices: &[String]) {
    #[cfg(target_os = "macos")]
    for device in devices {
        let _ = Command::new("hdiutil")
            .args(["detach", device, "-quiet", "-force"])
            .output();
    }

    #[cfg(target_os = "windows")]
    for device in devices {
        let _ = dismount_windows_image(device);
    }

    #[cfg(target_os = "linux")]
    for device in devices {
        if device.starts_with("cdemu:") {
            let parts: Vec<&str> = device.splitn(3, ':').collect();
            let slot = parts.get(1).copied().unwrap_or("0");
            let dev = parts.get(2).copied().unwrap_or("");
            let _ = syscmd("udisksctl").args(["unmount", "-b", dev]).output();
        } else {
            let _ = syscmd("udisksctl").args(["unmount", "-b", device]).output();
            let _ = syscmd("udisksctl").args(["loop-delete", "-b", device]).output();
        }
    }
}

// ── Platform ──────────────────────────────────────────────────────────────────

#[tauri::command]
fn get_platform() -> &'static str {
    if cfg!(target_os = "linux") { "linux" }
    else if cfg!(target_os = "macos") { "macos" }
    else { "windows" }
}

// ── CDemu installation helpers (Linux) ───────────────────────────────────────

#[tauri::command(async)]
fn check_cdemu_installed() -> bool {
    #[cfg(target_os = "linux")]
    {
        syscmd("which").arg("cdemu")
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
    }
    #[cfg(not(target_os = "linux"))]
    false
}

#[cfg(target_os = "linux")]
fn ensure_vhba_permissions() -> Result<(), String> {
    if !std::path::Path::new("/dev/vhba_ctl").exists() {
        return Err("The vhba kernel module is not loaded. Install the vhba-module package.".to_string());
    }

    if std::fs::OpenOptions::new().read(true).open("/dev/vhba_ctl").is_ok() {
        return Ok(());
    }

    // Grant world read/write on the device for this session.
    let chmod = syscmd("pkexec")
        .args(["chmod", "a+rw", "/dev/vhba_ctl"])
        .output()
        .map_err(|e| format!("pkexec not found: {e}"))?;

    if !chmod.status.success() {
        return Err("Administrator access is required to configure CDEmu device permissions.".to_string());
    }

    // Add the user to the cdemu group so future logins won't need this prompt.
    if let Ok(user) = std::env::var("USER") {
        let _ = syscmd("pkexec")
            .args(["usermod", "-aG", "cdemu", &user])
            .output();
    }

    Ok(())
}

#[cfg(target_os = "linux")]
fn ensure_cdemu_daemon() -> Result<(), String> {
    ensure_vhba_permissions()?;

    let is_active = syscmd("systemctl")
        .args(["--user", "is-active", "cdemu-daemon"])
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default();

    if is_active == "active" {
        return Ok(());
    }

    // Clear a previous failure so systemd will let us start it again.
    if is_active == "failed" {
        let _ = syscmd("systemctl")
            .args(["--user", "reset-failed", "cdemu-daemon"])
            .output();
    }

    let started = syscmd("systemctl")
        .args(["--user", "start", "cdemu-daemon"])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false);

    if started {
        std::thread::sleep(std::time::Duration::from_millis(1000));
        return Ok(());
    }

    Err("CDEmu daemon could not be started. Please check that cdemu-daemon is installed.".to_string())
}

#[cfg(target_os = "linux")]
fn cdemu_install_args() -> Option<(String, Vec<String>)> {
    let managers: &[(&str, &[&str])] = &[
        ("pacman",  &["-S", "--noconfirm", "cdemu-client"]),
        ("apt-get", &["install", "-y", "cdemu-client"]),
        ("dnf",     &["install", "-y", "cdemu-client"]),
        ("zypper",  &["install", "-y", "cdemu-client"]),
        ("eopkg",   &["install", "cdemu-client"]),
    ];
    for (bin, args) in managers {
        if syscmd("which").arg(bin).output().map(|o| o.status.success()).unwrap_or(false) {
            return Some((bin.to_string(), args.iter().map(|s| s.to_string()).collect()));
        }
    }
    None
}

#[tauri::command(async)]
fn install_cdemu() -> Result<String, String> {
    #[cfg(target_os = "linux")]
    {
        let (pm, args) = cdemu_install_args()
            .ok_or_else(|| "Could not detect a supported package manager. Install cdemu-client manually.".to_string())?;

        let out = syscmd("pkexec")
            .arg(&pm)
            .args(&args)
            .output()
            .map_err(|e| if e.kind() == std::io::ErrorKind::NotFound {
                "pkexec not found. Install cdemu-client manually using your package manager.".to_string()
            } else {
                format!("Installation failed: {e}")
            })?;

        if out.status.success() {
            Ok("cdemu-client installed successfully.".to_string())
        } else {
            let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
            Err(if stderr.is_empty() { "Installation cancelled or failed.".to_string() } else { stderr })
        }
    }
    #[cfg(not(target_os = "linux"))]
    Err("Not supported on this platform.".to_string())
}

// ── CDemu drive emulation ─────────────────────────────────────────────────────

#[derive(Serialize, Clone)]
pub struct EmulatedDrive {
    pub slot: String,
    pub device: String,
    pub image_path: String,
}

pub struct EmulatedDrives(pub Mutex<Vec<EmulatedDrive>>);

pub struct WiiUKeyState(pub Mutex<Option<PathBuf>>);

/// Cooperative cancel flag for image conversions (PS3 / Wii U). Set by the
/// `conv_cancel` command; checked inside the conversion loops, which abort and
/// delete their partial output. Reset to `false` at the start of each convert.
pub struct ConvCancelState(pub Arc<std::sync::atomic::AtomicBool>);

#[tauri::command]
fn conv_cancel(cancel_state: tauri::State<'_, ConvCancelState>) {
    cancel_state.0.store(true, std::sync::atomic::Ordering::SeqCst);
}

fn redumper_cmd(
    source: &str,
    external_path: Option<&str>,
    app: &tauri::AppHandle,
) -> Result<tauri_plugin_shell::process::Command, String> {
    use tauri_plugin_shell::ShellExt;
    let cmd = if source == "external" {
        let p = external_path.ok_or("No external redumper path configured")?;
        app.shell().command(p)
    } else {
        app.shell().sidecar("redumper").map_err(|e| e.to_string())?
    };
    // The bundled macOS binary has @executable_path/../lib rpath for libc++.
    // Point DYLD_LIBRARY_PATH at the bundled dylibs so no binary patching is needed.
    #[cfg(target_os = "macos")]
    let cmd = {
        let lib_dir = app.path().resource_dir()
            .map(|p| p.join("lib"))
            .unwrap_or_default();
        cmd.env("DYLD_LIBRARY_PATH", lib_dir.to_string_lossy().as_ref())
    };
    Ok(cmd)
}

#[tauri::command]
async fn get_redumper_version(
    source: String,
    external_path: Option<String>,
    app: tauri::AppHandle,
) -> Result<String, String> {
    let out = redumper_cmd(&source, external_path.as_deref(), &app)?
        .args(["--version"])
        .output()
        .await
        .map_err(|e| e.to_string())?;
    let text = String::from_utf8_lossy(&out.stdout).to_string()
        + &String::from_utf8_lossy(&out.stderr);
    Ok(text.lines().find(|l| !l.trim().is_empty()).unwrap_or("unknown").to_string())
}

#[tauri::command]
fn set_wiiu_key_path(path: Option<String>, state: tauri::State<WiiUKeyState>) {
    *state.0.lock().unwrap() = path.map(PathBuf::from);
}

#[tauri::command]
fn get_wiiu_key_path(state: tauri::State<WiiUKeyState>) -> Option<String> {
    state.0.lock().unwrap().as_ref().map(|p| p.to_string_lossy().into_owned())
}

// ── PS3 ISO encryption / decryption ───────────────────────────────────────────

#[derive(Serialize, Clone)]
struct Ps3IsoInfo {
    is_ps3: bool,
    /// Current state of the image: true = encrypted, false = decrypted.
    encrypted: bool,
    /// A sibling .ird/.dkey/.key was found next to the ISO.
    has_key: bool,
    /// Absolute path of the discovered key file, if any.
    key_path: Option<String>,
}

/// Detect whether `path` is a PS3 disc image, its encryption state, and whether
/// a sibling key file is present. Always returns a value; `is_ps3` is false when
/// the file is not a recognizable PS3 image.
#[tauri::command(async)]
fn ps3_iso_info(path: String) -> Ps3IsoInfo {
    let p = Path::new(&path);
    match ps3::detect(p) {
        Some(d) => {
            let key = ps3::find_key_file(p);
            Ps3IsoInfo {
                is_ps3: true,
                encrypted: d.encrypted,
                has_key: key.is_some(),
                key_path: key.map(|k| k.to_string_lossy().into_owned()),
            }
        }
        None => Ps3IsoInfo { is_ps3: false, encrypted: false, has_key: false, key_path: None },
    }
}

// ── Batch conversion planning ────────────────────────────────────────────────
//
// Everything a batch could go wrong on is decided up front rather than
// discovered halfway through: a missing key, a name that would overwrite
// something, or an output volume too small for the total. A 4.7 GB image takes
// minutes, so finding out at file nine is finding out too late.

#[derive(Serialize, Clone)]
pub struct BatchItem {
    path: String,
    name: String,
    /// Job kind the runner understands: "ps3", "wiiu" or "wux".
    kind: String,
    /// What will happen, for display: "Decrypt", "Encrypt", "Convert to ISO".
    op: String,
    encrypt: bool,
    out_path: String,
    key_path: String,
    /// Ready to run, or the reason it is not.
    problem: Option<String>,
    /// An existing file this would replace.
    conflict: bool,
    out_size: u64,
}

#[derive(Serialize)]
pub struct BatchPlan {
    items: Vec<BatchItem>,
    bytes_needed: u64,
    free_space: u64,
    conflicts: u32,
    missing_keys: u32,
}

/// Every key in the keys folder, indexed by both file stem and, for IRDs, by the
/// title ID inside them.
///
/// Title ID matching is what makes the folder useful: a Redump dump and a key
/// from the IRD database rarely share a filename, but they always share a title
/// ID, and IRD carries it.
fn index_keys(folder: &Path) -> (std::collections::BTreeMap<String, PathBuf>, std::collections::BTreeMap<String, PathBuf>) {
    let mut by_stem = std::collections::BTreeMap::new();
    let mut by_title = std::collections::BTreeMap::new();
    let Ok(entries) = fs::read_dir(folder) else { return (by_stem, by_title) };
    for e in entries.flatten() {
        let path = e.path();
        if !path.is_file() {
            continue;
        }
        let ext = path.extension().and_then(|x| x.to_str()).unwrap_or("").to_lowercase();
        if !matches!(ext.as_str(), "ird" | "dkey" | "key") {
            continue;
        }
        if let Some(stem) = path.file_stem().and_then(|x| x.to_str()) {
            by_stem.insert(stem.to_lowercase(), path.clone());
        }
        if ext == "ird" {
            if let Ok(ird) = ird::parse_file(&path) {
                by_title.insert(ird.title_id.to_uppercase(), path.clone());
            }
        }
    }
    (by_stem, by_title)
}

// ── What the converter can read and write ────────────────────────────────────
//
// Conversion is a copy between containers: the disc bytes are unchanged and only
// the wrapper differs. Every input below already has a reader that presents the
// image as one flat stream, which is the whole reason this generalises.
//
// Multi-track CD containers (CUE/BIN, NRG, CCD, MDS) are deliberately absent.
// Flattening one into a single-stream format would drop its audio tracks without
// saying so, and a converter that quietly loses half the disc is worse than one
// that declines the job.

/// Extensions the batch window will pick up when scanning a folder.
const CONVERT_INPUTS: &[&str] = &[
    "iso", "img", "wud", "wux", "cso", "ciso", "zso", "gcz", "rvz", "wia", "wbfs", "ecm", "cue",
    "chd",
];

fn ext_of(path: &Path) -> String {
    path.extension().and_then(|x| x.to_str()).unwrap_or("").to_lowercase()
}

/// Collect candidate images, optionally through subfolders.
fn is_convertible_image(path: &Path) -> bool {
    CONVERT_INPUTS.contains(&ext_of(path).as_str())
}

/// Open an image as a flat byte stream, with the uncompressed length its header
/// declares. The length is needed before any work starts, both for the free
/// space check and so progress is a real fraction rather than a guess.
fn open_image_stream(path: &Path) -> Result<(Box<dyn Read + Send>, u64), String> {
    let ext = ext_of(path);
    Ok(match ext.as_str() {
        "iso" | "img" | "wud" => {
            let len = fs::metadata(path).map_err(|e| format!("Stat input: {e}"))?.len();
            (Box::new(File::open(path).map_err(|e| format!("Open image: {e}"))?), len)
        }
        "wux" => {
            let r = wux_reader::WuxReader::open(path)?;
            let len = r.total_bytes();
            (Box::new(r), len)
        }
        "gcz" => {
            let r = gcz_reader::GczReader::open(path).map_err(|e| format!("GCZ: {e}"))?;
            let len = r.total_bytes();
            (Box::new(r), len)
        }
        "rvz" | "wia" => {
            let r = wia_reader::WiaReader::open(path).map_err(|e| format!("WIA/RVZ: {e}"))?;
            let len = r.total_bytes();
            (Box::new(r), len)
        }
        "wbfs" => {
            let r = wbfs_reader::WbfsReader::open(path).map_err(|e| format!("WBFS: {e}"))?;
            let len = r.disc_size();
            (Box::new(r), len)
        }
        "cso" | "ciso" | "zso" => {
            let r = CsoReader::open(path)?;
            let len = r.total_bytes();
            (Box::new(SectorStream { inner: r, pos: 0, total: len }), len)
        }
        "ecm" => {
            let r = EcmRawStream::new(EcmReader::open(path)?);
            let len = r.raw_len();
            (Box::new(r), len)
        }
        _ => return Err(format!("Cannot convert .{ext} images")),
    })
}

/// The uncompressed size of a source, read from its header without decoding it.
fn source_raw_size(path: &Path) -> Option<u64> {
    open_image_stream(path).ok().map(|(_, len)| len)
}

/// Is this a Wii U disc image? Extension alone settles .wux and .wud; a raw
/// .iso only qualifies if it carries the GM partition magic.
fn is_wiiu_image(path: &Path) -> bool {
    match ext_of(path).as_str() {
        "wux" | "wud" => true,
        "iso" | "img" => File::open(path)
            .ok()
            .map_or(false, |mut f| find_gm_partition_base(&mut f).is_some()),
        _ => false,
    }
}

/// Whether rebuilding a raw image from this source would need data the source
/// does not carry.
///
/// RVZ and WIA store Wii partitions already decrypted and with the hash block
/// stripped from every sector, because that is all browsing needs. Writing a
/// raw .iso back out means re-encrypting each partition and regenerating its
/// hash tree, which this app does not do. GameCube discs have no encryption and
/// no partitions, so they convert exactly; the partition count tells them apart.
///
/// The alternative to refusing is writing a file that looks like an ISO, is the
/// right size, and cannot be read by anything, which is the worse outcome.
fn needs_reencryption(path: &Path) -> bool {
    matches!(ext_of(path).as_str(), "rvz" | "wia")
        && wia_reader::WiaReader::open(path).map_or(false, |r| r.partition_count() > 0)
}

const REENCRYPT_MSG: &str = "Wii RVZ stores its partitions decrypted; rebuilding a raw image needs re-encryption";

/// What a conversion of one file would do, or why it would not happen.
struct PlannedOp {
    /// Job kind the runner dispatches on.
    kind: &'static str,
    /// Shown in the file list.
    op: &'static str,
    encrypt: bool,
    suffix: &'static str,
    out_ext: &'static str,
    /// Reason this file cannot be converted to the chosen target, if any. A
    /// `None` return from `plan_op` means "nothing to do", which is different:
    /// those files are left out of the list rather than listed as failures.
    problem: Option<String>,
}

fn op(kind: &'static str, op: &'static str, suffix: &'static str, out_ext: &'static str) -> PlannedOp {
    PlannedOp { kind, op, encrypt: false, suffix, out_ext, problem: None }
}

/// Decide what `path` becomes for the chosen output format.
///
/// `target` is "auto" (each image to its natural uncompressed form), or one of
/// the output containers. Returning `None` means the file is already in the
/// target format, or has nothing to convert, and is simply not listed.
fn plan_op(path: &Path, target: &str) -> Option<PlannedOp> {
    let mut planned = plan_op_for(path, target)?;
    // Applies to every container target, since they all copy the raw stream.
    if planned.problem.is_none()
        && matches!(planned.kind, "toiso" | "toraw" | "tocso" | "tozso")
        && needs_reencryption(path)
    {
        planned.problem = Some(REENCRYPT_MSG.to_string());
    }
    Some(planned)
}

fn plan_op_for(path: &Path, target: &str) -> Option<PlannedOp> {
    let ext = ext_of(path);

    // Merging and splitting rearrange a cue sheet's tracks between files. They
    // apply to nothing but cue sheets, and a sheet already in the requested
    // layout has nothing to do, so both cases drop out of the list rather than
    // filling it with rows that would be skipped.
    if target == "merge" || target == "split" {
        // A CHD is a whole CD in one file, so "split into track BINs" is a
        // meaningful thing to ask of it even though it is not a cue sheet.
        if ext == "chd" {
            let (kind, label) = if target == "split" {
                ("chdsplit", "Extract to one BIN per track")
            } else {
                ("chdcue", "Extract to CUE/BIN")
            };
            return match chd_track_table(path) {
                Ok(_) => Some(op(kind, label, "", "cue")),
                Err(e) => Some(PlannedOp { problem: Some(e), ..op(kind, label, "", "cue") }),
            };
        }
        if ext != "cue" { return None; }
        let sheet = match bincue::parse(path) {
            Ok(s) => s,
            // A cue whose BINs are missing is worth showing, since the folder
            // looks complete until you try to use it.
            Err(e) => return Some(PlannedOp {
                problem: Some(e),
                ..op(if target == "split" { "split" } else { "merge" }, "Repackage", "", "cue")
            }),
        };
        let split_already = sheet.files.len() > 1;
        return match target {
            "merge" if split_already => Some(op("merge", "Merge to one BIN", "", "cue")),
            "split" if !split_already && sheet.track_count() > 1 => {
                Some(op("split", "Split into track BINs", "", "cue"))
            }
            _ => None,
        };
    }
    // CHD and CUE only convert through the cue targets handled above.
    if ext == "cue" || ext == "chd" { return None; }
    let compressed = matches!(ext.as_str(), "cso" | "ciso" | "zso" | "gcz" | "rvz" | "wia" | "wbfs");
    let raw = matches!(ext.as_str(), "iso" | "img" | "wud");

    match target {
        "cso" | "zso" => {
            // Already in the requested form. The other of the pair is not: a CSO
            // to ZSO conversion is a real ask, and goes through the raw stream.
            if ext == target { return None; }
            if ext == "ecm" {
                return Some(PlannedOp {
                    problem: Some("ECM holds raw CD sectors; convert to BIN instead".to_string()),
                    ..op("tocso", "Compress", "", "cso")
                });
            }
            if target == "zso" {
                Some(op("tozso", "Compress to ZSO", "", "zso"))
            } else {
                Some(op("tocso", "Compress to CSO", "", "cso"))
            }
        }
        "wux" => {
            if ext == "wux" { return None; }
            // Only Wii U images have anything to gain: WUX deduplicates the
            // large runs of identical padding blocks specific to that layout.
            if !is_wiiu_image(path) {
                return Some(PlannedOp {
                    problem: Some("Not a Wii U image".to_string()),
                    ..op("wux", "Compress to WUX", "", "wux")
                });
            }
            // .wux input is handled above; anything else Wii U is raw already.
            Some(op("wux", "Compress to WUX", "", "wux"))
        }
        // "auto" and "iso" agree on everything except plain ISOs, where auto
        // still has PS3 encryption to offer and "iso" has nothing to do.
        _ => {
            if ext == "wux" || ext == "wud" {
                return Some(op("wiiu", "Convert to ISO", "", "iso"));
            }
            if compressed {
                return Some(op("toiso", "Convert to ISO", "", "iso"));
            }
            if ext == "ecm" {
                // ECM decodes to whole 2352-byte CD sectors, so the honest
                // output is a .bin, not an .iso.
                return Some(op("toraw", "Convert to BIN", "", "bin"));
            }
            if raw && target == "auto" {
                if let Some(d) = ps3::detect(path) {
                    return Some(if d.encrypted {
                        op("ps3", "Decrypt", "_decrypted", "iso")
                    } else {
                        PlannedOp { encrypt: true, ..op("ps3", "Encrypt", "_encrypted", "iso") }
                    });
                }
            }
            None
        }
    }
}

/// Walk a folder gathering files a predicate accepts. The cap is there because
/// a mis-aimed pick at the root of a drive should stall rather than run away.
fn collect_files(root: &Path, recursive: bool, want: &dyn Fn(&Path) -> bool, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(root) else { return };
    for e in entries.flatten() {
        let path = e.path();
        if path.is_dir() {
            if recursive && out.len() < 5000 {
                collect_files(&path, recursive, want, out);
            }
            continue;
        }
        if want(&path) {
            out.push(path);
        }
    }
}

/// Resolve dropped sources into the files a batch will work on.
///
/// A source can be a folder to walk or a single image, and a window can be given
/// several of them at once. Anything unusable comes back named rather than
/// throwing away the whole batch: dropping four folders and one stray file
/// should plan the four, not refuse all five.
fn resolve_sources(
    sources: &[String],
    recursive: bool,
    want: &dyn Fn(&Path) -> bool,
    unusable: &str,
) -> (Vec<PathBuf>, Vec<(PathBuf, String)>) {
    let (mut files, mut bad) = (Vec::new(), Vec::new());
    for source in sources {
        let src = Path::new(source);
        if !src.exists() {
            bad.push((src.to_path_buf(), "Does not exist".to_string()));
        } else if src.is_dir() {
            collect_files(src, recursive, want, &mut files);
        } else if want(src) {
            files.push(src.to_path_buf());
        } else {
            bad.push((src.to_path_buf(), unusable.to_string()));
        }
    }
    files.sort();
    // The same folder dropped twice, or nested inside another, would otherwise
    // plan its contents more than once.
    files.dedup();
    (files, bad)
}

/// Work out what a batch would do, before doing any of it.
#[tauri::command(async)]
fn plan_batch_conversion(
    sources: Vec<String>,
    output: String,
    keys_folder: Option<String>,
    recursive: bool,
    on_conflict: String,
    target: Option<String>,
) -> Result<BatchPlan, String> {
    let _cue_cache = CueCacheScope::new();
    let target = target.unwrap_or_else(|| "auto".to_string());
    if sources.is_empty() {
        return Err("No source chosen".into());
    }
    let out_dir = Path::new(&output);
    if !out_dir.is_dir() {
        return Err("Output folder does not exist".into());
    }

    let (by_stem, by_title) = keys_folder
        .as_deref()
        .filter(|k| !k.is_empty())
        .map(|k| index_keys(Path::new(k)))
        .unwrap_or_default();

    let unusable = format!(
        "Not an image this window converts ({})",
        CONVERT_INPUTS.iter().map(|e| format!(".{e}")).collect::<Vec<_>>().join(", ")
    );
    let (files, bad) = resolve_sources(&sources, recursive, &is_convertible_image, &unusable);

    let mut items: Vec<BatchItem> = Vec::new();
    let (mut conflicts, mut missing_keys, mut bytes_needed) = (0u32, 0u32, 0u64);

    for path in files {
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("").to_string();
        let stem = path.file_stem().and_then(|n| n.to_str()).unwrap_or("").to_string();
        let size = fs::metadata(&path).map(|m| m.len()).unwrap_or(0);

        let Some(planned) = plan_op(&path, &target) else {
            continue; // already in the target format, or nothing to convert
        };
        let PlannedOp { kind, op, encrypt, suffix, out_ext, .. } = planned;

        // What the output will occupy. Decompressing is exact, since the source
        // header states its raw length. Compressing is not knowable without
        // doing it, so estimate rather than claim a figure we cannot stand by.
        let raw_size = if matches!(ext_of(&path).as_str(), "cue" | "chd") {
            size
        } else {
            source_raw_size(&path).unwrap_or(size)
        };
        let out_size = match kind {
            // A repackaging moves the same bytes into a different number of
            // files, so the total is unchanged.
            "merge" | "split" => bincue::parse(&path).map(|s| s.total_bytes()).unwrap_or(size),
            "chdcue" | "chdsplit" => {
                chd_track_table(&path).map(|(t, _)| chd_cue::output_size(&t)).unwrap_or(size)
            }
            "tocso" | "tozso" | "wux" => raw_size * 3 / 5,
            "ps3" => size,
            _ => raw_size,
        };

        // Find a key, by name first and then by the title ID inside an IRD.
        let mut key_path = String::new();
        let mut problem = planned.problem;
        if kind == "ps3" {
            let found = by_stem
                .get(&stem.to_lowercase())
                .cloned()
                .or_else(|| ps3::find_key_file(&path))
                .or_else(|| {
                    let track = raw_data_track(&path);
                    let title = open_udf_fs(&track).ok().and_then(|mut fs| {
                        let tmp = std::env::temp_dir().join("dx_batch_sfb");
                        fs.extract_file("/PS3_DISC.SFB", &tmp.to_string_lossy()).ok()?;
                        let bytes = fs::read(&tmp).ok();
                        let _ = fs::remove_file(&tmp);
                        ps3_meta::parse_sfb(&bytes?).ok()
                    })?;
                    by_title.get(&title.title_id.to_uppercase()).cloned()
                });
            match found {
                Some(k) => key_path = k.to_string_lossy().into_owned(),
                None => {
                    problem = Some("No key found".to_string());
                    missing_keys += 1;
                }
            }
        }

        let mut out_path = out_dir.join(format!("{stem}{suffix}.{out_ext}"));
        let mut conflict = out_path.exists();
        if conflict {
            conflicts += 1;
            match on_conflict.as_str() {
                "skip" => problem = problem.or(Some("Output exists — skipped".to_string())),
                "rename" => {
                    // Find a free name rather than replacing anything.
                    for n in 2..1000 {
                        let candidate = out_dir.join(format!("{stem}{suffix} ({n}).{out_ext}"));
                        if !candidate.exists() {
                            out_path = candidate;
                            conflict = false;
                            break;
                        }
                    }
                }
                _ => {} // overwrite
            }
        }

        if problem.is_none() {
            bytes_needed += out_size;
        }
        items.push(BatchItem {
            path: path.to_string_lossy().into_owned(),
            name,
            kind: kind.to_string(),
            op: op.to_string(),
            encrypt,
            out_path: out_path.to_string_lossy().into_owned(),
            key_path,
            problem,
            conflict,
            out_size,
        });
    }

    for (path, why) in bad {
        items.push(BatchItem {
            name: path.file_name().and_then(|n| n.to_str()).unwrap_or("").to_string(),
            path: path.to_string_lossy().into_owned(),
            kind: "toiso".to_string(),
            op: "Skip".to_string(),
            encrypt: false,
            out_path: String::new(),
            key_path: String::new(),
            problem: Some(why),
            conflict: false,
            out_size: 0,
        });
    }

    Ok(BatchPlan {
        items,
        bytes_needed,
        free_space: ps3::available_space(out_dir).unwrap_or(0),
        conflicts,
        missing_keys,
    })
}

// ── Discs the host cannot mount ──────────────────────────────────────────────
//
// A Wii, GameCube or Xbox disc has no filesystem Windows understands, so it
// never gets a drive letter that can be browsed and `File::open("D:\\")` fails
// with ERROR_UNRECOGNIZED_VOLUME. macOS sidesteps this by falling back to the
// /dev/diskN node, which reads fine. These give Windows the same ability by
// reading the raw volume instead.
//
// The reader-based halves below are deliberately not behind a cfg, so they
// compile and are tested on every platform; only the part that opens a Windows
// device is platform-specific.

/// Presents a seekable reader as 2048-byte logical sectors, so the ISO 9660
/// parser can work over a raw volume the same way it does over a CHD.
struct SectorReaderOf<R: Read + Seek>(R);

impl<R: Read + Seek> ISO9660Reader for SectorReaderOf<R> {
    fn read_at(&mut self, buf: &mut [u8], lba: u64) -> io::Result<usize> {
        self.0.seek(SeekFrom::Start(lba * 2048))?;
        self.0.read(buf)
    }
}

/// Does a failure to list a drive mean the host cannot read the disc, rather
/// than the drive being momentarily unavailable?
///
/// This decides whether to divert to raw sector reads, so it errs towards
/// diverting: an unexpected error still takes the raw path, since that is the
/// one that can read a disc Windows does not understand. Only failures that raw
/// reading cannot help with are excluded, because sending a disc that works
/// today down a path it never used to take would be a regression.
///
/// Kept out of the Windows-only block deliberately, so it is type-checked and
/// tested on every platform rather than only when a release is built. Its one
/// caller is Windows-only, which is why a macOS or Linux build sees it as
/// unused; the tests below are what exercise it here.
#[allow(dead_code)]
fn unreadable_rather_than_busy(e: &io::Error) -> bool {
    !matches!(
        e.raw_os_error(),
        // ERROR_ACCESS_DENIED, ERROR_NOT_READY (no disc, or one still spinning
        // up), ERROR_IO_DEVICE.
        Some(5) | Some(21) | Some(1117)
    )
}

/// Is this a drive whose disc the host will not mount?
///
/// The test is whether the drive letter can be listed, not whether it looks like
/// a directory. Windows will happily call `D:\` a directory and then refuse to
/// read it, so asking `is_dir` alone missed the very discs this exists for.
fn needs_raw_volume(path: &str) -> bool {
    #[cfg(target_os = "windows")]
    {
        let letter = path.trim_end_matches(['\\', '/']);
        let bytes = letter.as_bytes();
        let is_drive_letter =
            bytes.len() == 2 && bytes[1] == b':' && bytes[0].is_ascii_alphabetic();
        return is_drive_letter
            && match fs::read_dir(path) {
                Ok(_) => false,
                Err(e) => unreadable_rather_than_busy(&e),
            };
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = path;
        false
    }
}

#[cfg(test)]
mod raw_volume_gate_tests {
    use super::*;

    fn err(code: i32) -> io::Error {
        io::Error::from_raw_os_error(code)
    }

    /// The failure this whole path exists for: Windows has the disc but no
    /// filesystem driver for it.
    #[test]
    fn an_unrecognised_volume_diverts_to_raw_reads() {
        // ERROR_UNRECOGNIZED_VOLUME, the code a user saw on a Wii disc.
        assert!(unreadable_rather_than_busy(&err(1005)));
        // ERROR_UNRECOGNIZED_MEDIA.
        assert!(unreadable_rather_than_busy(&err(1785)));
    }

    /// A drive that is empty, still spinning up, or off limits is not helped by
    /// reading raw sectors, and diverting would change what working discs do.
    #[test]
    fn a_busy_or_forbidden_drive_does_not_divert() {
        for code in [5, 21, 1117] {
            assert!(
                !unreadable_rather_than_busy(&err(code)),
                "os error {code} should not divert to raw reads"
            );
        }
    }

    /// An error nobody anticipated still tries the raw path, since that is the
    /// one that can read what the host cannot.
    #[test]
    fn an_unexpected_error_still_tries() {
        assert!(unreadable_rather_than_busy(&err(1234)));
        assert!(unreadable_rather_than_busy(&io::Error::other("no os code")));
    }
}

/// Open a drive as a raw volume, saying why if it cannot be done.
///
/// The failure is deliberately not swallowed. An earlier version returned an
/// Option here, so when the raw open failed the caller quietly fell back to the
/// path that cannot work and the user saw the original "volume does not contain
/// a recognized file system" again — indistinguishable from the fix being
/// absent. Whatever goes wrong now reaches the screen.
#[allow(unused_variables)]
fn open_raw_volume(path: &str) -> Result<raw_volume::AlignedReader<File>, String> {
    #[cfg(target_os = "windows")]
    {
        return raw_volume::open(path.trim_end_matches(['\\', '/']));
    }
    #[cfg(not(target_os = "windows"))]
    Err("Raw volume reading is only used on Windows".to_string())
}

/// What filesystems a disc read as raw sectors holds.
///
/// Ordered so the console formats, which are the reason this path exists, are
/// tried before the generic ISO 9660 fallback.
fn detect_filesystems_reader<R: Read + Seek>(r: &mut R) -> Vec<String> {
    if let Some(kind) = gcm_filesystem::detect_gcm_reader(r) {
        return vec![gcm_kind_label(kind)];
    }
    if wii_partition::WiiPartReader::open(&mut *r).is_ok() {
        return vec!["Wii GCM".to_string()];
    }
    if xdvdfs_filesystem::is_xdvdfs_reader(r, 0) {
        return vec!["XDVDFS".to_string()];
    }

    // The volume descriptors and the root directory are all within reach of the
    // start of the disc, so they are read once here. Doing it up front keeps the
    // borrow simple, and costs one window read rather than several.
    let mut sectors: std::collections::BTreeMap<u64, [u8; 2048]> = std::collections::BTreeMap::new();
    {
        let mut sr = SectorReaderOf(&mut *r);
        for lba in 16..40u64 {
            let mut b = [0u8; 2048];
            match ISO9660Reader::read_at(&mut sr, &mut b, lba) {
                Ok(n) if n == 2048 => { sectors.insert(lba, b); }
                _ => break,
            }
        }
    }
    let Some(pvd) = sectors.get(&16).copied() else { return Vec::new() };
    if &pvd[1..6] != b"CD001" {
        return Vec::new();
    }
    let mut out = vec!["ISO 9660".to_string()];
    out.extend(iso_extra_filesystems(&pvd, |lba| {
        if let Some(b) = sectors.get(&lba) {
            return Some(*b);
        }
        // A root directory further in than the block read above.
        let mut b = [0u8; 2048];
        ISO9660Reader::read_at(&mut SectorReaderOf(&mut *r), &mut b, lba).ok()?;
        Some(b)
    }));
    out
}

/// Run `$body` against a disc read from a raw volume, whichever filesystem it
/// holds. Listing and extraction differ only in what they do with the opened
/// filesystem, so the dispatch lives here rather than three times over.
macro_rules! with_raw_volume {
    ($raw:expr, $fs:ident, $filesystem:expr, $body:expr) => {{
        let raw = $raw;
        // `mut` is needed by the extraction expansions but not by listing, the
        // same way with_wbfs_gcm! above has to allow it.
        #[allow(unused_mut)]
        match $filesystem {
            Some("Wii GCM") => { let mut $fs = open_wii_reader(raw)?; $body }
            Some("GameCube GCM") => { let mut $fs = open_gamecube_reader(raw)?; $body }
            Some("XDVDFS") => { let mut $fs = xdvdfs_filesystem::XDVDFSFs::new(raw, 0)?; $body }
            // Detection names the filesystem before anything else runs, so an
            // empty or unexpected one means the disc was not readable at all.
            other => return Err(format!(
                "This disc reports {} and cannot be read directly from the drive",
                other.unwrap_or("no filesystem"),
            )),
        }
    }};
}

/// Which filesystem to read a raw volume as: whatever the caller asked for, or
/// whatever the disc turns out to hold.
///
/// The first listing after a disc is opened can arrive before any filesystem has
/// been chosen, so this works it out rather than refusing.
fn raw_volume_fs(raw: &mut raw_volume::AlignedReader<File>, asked: Option<&str>) -> String {
    match asked {
        Some(f) if !f.is_empty() => f.to_string(),
        _ => detect_filesystems_reader(raw).into_iter().next().unwrap_or_default(),
    }
}

/// A Wii disc keeps its files inside an encrypted partition.
fn open_wii_reader<R: Read + Seek>(
    r: R,
) -> Result<gcm_filesystem::GcmFs<wii_partition::WiiPartReader<R>>, String> {
    gcm_filesystem::GcmFs::new(wii_partition::WiiPartReader::open(r)?, 0)
}

/// A GameCube disc has no partition layer, so the filesystem sits on the disc.
fn open_gamecube_reader<R: Read + Seek>(r: R) -> Result<gcm_filesystem::GcmFs<R>, String> {
    gcm_filesystem::GcmFs::new(r, 0)
}

// ── Batch extraction planning ────────────────────────────────────────────────
//
// The counterpart to batch conversion: instead of rewriting each image into
// another container, walk each one's filesystem and write its contents out.
//
// Almost all the work already exists. `save_directory` extracts a tree and
// `save_audio_track` rips a track, both with the CD-XA and fork settings the
// single-disc path uses. What was missing is the part in front: deciding which
// files in a folder are discs, what each one would be called on disk, and what
// would go wrong, before any of it runs.

/// Container formats worth opening. Deliberately the browsable disc images
/// rather than everything the app can read: extracting an archive is what the
/// host filesystem's own tools are for.
const EXTRACT_INPUTS: &[&str] = &[
    "iso", "img", "cue", "mds", "mdx", "nrg", "ccd", "cdi", "gdi", "chd", "cso", "ciso",
    "ecm", "wbfs", "wux", "wud", "wua", "gcz", "rvz", "wia", "nds", "aaruf", "dicf", "b5t", "b6t",
    "bwt", "uif", "cif", "dmg", "cdr",
];

/// Files a descriptor beside them already accounts for.
///
/// A CUE/BIN pair is one disc in two files, and a CCD set is one in three. Left
/// alone, the walker would list the .bin as a disc of its own and extract it a
/// second time under a different name, so a file is skipped when a sibling
/// descriptor shares its stem.
fn has_sibling_descriptor(path: &Path) -> bool {
    if !matches!(ext_of(path).as_str(), "img" | "iso") {
        return false;
    }
    ["cue", "ccd", "mds", "gdi"]
        .iter()
        .any(|e| path.with_extension(e).exists())
}

fn is_extractable_image(path: &Path) -> bool {
    EXTRACT_INPUTS.contains(&ext_of(path).as_str()) && !has_sibling_descriptor(path)
}

/// Tracks in an image, through whichever listing its container uses. An image
/// with no track structure at all is a single data track, which is not an error.
fn track_list(path: &Path) -> Vec<TrackInfo> {
    let p = path.to_string_lossy().into_owned();
    match ext_of(path).as_str() {
        "cue" => get_cue_tracks(p).unwrap_or_default(),
        "mds" => get_mds_tracks(p).unwrap_or_default(),
        "gdi" => get_gdi_tracks(p).unwrap_or_default(),
        "cdi" => get_cdi_tracks(p).unwrap_or_default(),
        _ => Vec::new(),
    }
}

/// How much disc data an image actually holds.
///
/// The file's own size is not it. A cue sheet is a few hundred bytes of text
/// pointing at gigabytes of BIN, and a CHD or CSO is smaller than what it
/// expands to, so sizing the job by the file the walker found would put the
/// free-space check out by orders of magnitude in both directions.
fn disc_payload_size(path: &Path, tracks: &[TrackInfo]) -> u64 {
    // Containers that know their own uncompressed length.
    if let Some(n) = source_raw_size(path) {
        return n;
    }
    if ext_of(path) == "chd" {
        if let Ok((tracks, _)) = chd_track_table(path) {
            return chd_cue::output_size(&tracks);
        }
    }
    // Descriptor formats name the files holding the data. Several tracks can
    // share one BIN, so each file counts once.
    let mut seen = std::collections::BTreeSet::new();
    let total: u64 = tracks
        .iter()
        .filter(|t| seen.insert(t.bin_path.clone()))
        .map(|t| fs::metadata(&t.bin_path).map(|m| m.len()).unwrap_or(0))
        .sum();
    if total > 0 {
        return total;
    }
    fs::metadata(path).map(|m| m.len()).unwrap_or(0)
}

#[derive(Serialize, Clone)]
pub struct BatchExtractItem {
    path: String,
    name: String,
    /// Every filesystem detected, raw. The frontend reduces these to the ones
    /// worth extracting separately, using the same rule the single-disc button
    /// uses, so the two cannot drift apart.
    filesystems: Vec<String>,
    /// Audio track numbers, so the runner can rip them without asking again.
    audio_tracks: Vec<u32>,
    /// Folder this disc's contents go into.
    dest_path: String,
    problem: Option<String>,
    conflict: bool,
    /// How much disc data this holds, as a stand-in for what it will expand to.
    /// Extracted contents are usually a little smaller, since filesystem
    /// structures and gaps do not come out, so this errs high, which is the
    /// right way to be wrong about free space.
    out_size: u64,
}

#[derive(Serialize)]
pub struct BatchExtractPlan {
    items: Vec<BatchExtractItem>,
    bytes_needed: u64,
    free_space: u64,
    conflicts: u32,
}

/// Work out what a batch extraction would do, before doing any of it.
#[tauri::command(async)]
fn plan_batch_extraction(
    sources: Vec<String>,
    output: String,
    recursive: bool,
    on_conflict: String,
    // `take` is what to pull off each disc: "with" (files and audio), "none"
    // (files only) or "only" (audio only). It decides which discs have nothing
    // to give, which is not the same question for each.
    take: String,
) -> Result<BatchExtractPlan, String> {
    let _cue_cache = CueCacheScope::new();
    if sources.is_empty() {
        return Err("No source chosen".into());
    }
    let out_dir = Path::new(&output);
    if !out_dir.is_dir() {
        return Err("Output folder does not exist".into());
    }

    let (files, bad) = resolve_sources(
        &sources,
        recursive,
        &is_extractable_image,
        "Not a disc image this window can extract",
    );

    let mut items: Vec<BatchExtractItem> = Vec::new();
    let (mut conflicts, mut bytes_needed) = (0u32, 0u64);
    // Two discs can share a volume label, and on a folder of demos they often
    // do. Whoever comes second gets a suffix rather than extracting on top.
    let mut used: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();

    for path in files {
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("").to_string();
        let stem = path.file_stem().and_then(|n| n.to_str()).unwrap_or("disc").to_string();
        // One parse of the track list serves the size estimate and the audio
        // listing; a cue sheet is cheap but a folder of thousands is not.
        let tracks = track_list(&path);
        let size = disc_payload_size(&path, &tracks);

        let filesystems = get_disc_filesystems(path.to_string_lossy().into_owned())
            .unwrap_or_default();
        let audio_tracks: Vec<u32> = tracks
            .iter()
            .filter(|t| !t.is_data)
            .map(|t| t.number)
            .collect();

        // "Files only" on an audio CD would queue a disc and write an empty
        // folder, so each mode is asked its own question rather than sharing one.
        let browsable = filesystems.iter().any(|f| f != "Path Table");
        let problem_text = match take.as_str() {
            "only" if audio_tracks.is_empty() => Some("No audio tracks"),
            "none" if !browsable => Some("No filesystem to extract"),
            "with" if !browsable && audio_tracks.is_empty() => {
                Some("Nothing to extract: no filesystem and no audio tracks")
            }
            _ => None,
        };
        let mut problem = problem_text.map(str::to_string);

        // The disc's own label makes a better folder name than the file's, which
        // is often a release-group string. Falling back to the stem keeps every
        // disc distinguishable when labels are missing or repeated.
        let label = disc_volume_label(
            path.to_string_lossy().into_owned(),
            filesystems.iter().find(|f| *f != "Path Table").cloned(),
        );
        let base = sanitize_component(if label.trim().is_empty() { &stem } else { label.trim() });
        let base = if base.trim().is_empty() { stem.clone() } else { base };

        let mut folder = base.clone();
        for n in 2..1000 {
            if used.insert(folder.clone()) {
                break;
            }
            folder = format!("{base} ({n})");
        }

        let mut dest = out_dir.join(&folder);
        let mut conflict = dest.exists();
        if conflict {
            conflicts += 1;
            match on_conflict.as_str() {
                "skip" => problem = problem.or(Some("Output folder exists, skipped".to_string())),
                "rename" => {
                    for n in 2..1000 {
                        let candidate = out_dir.join(format!("{base} ({n})"));
                        if !candidate.exists() && used.insert(format!("{base} ({n})")) {
                            dest = candidate;
                            conflict = false;
                            break;
                        }
                    }
                }
                _ => {} // overwrite: extract into it as it stands
            }
        }

        if problem.is_none() {
            bytes_needed += size;
        }
        items.push(BatchExtractItem {
            path: path.to_string_lossy().into_owned(),
            name,
            filesystems,
            audio_tracks,
            dest_path: dest.to_string_lossy().into_owned(),
            problem,
            conflict,
            out_size: size,
        });
    }

    for (path, why) in bad {
        items.push(BatchExtractItem {
            name: path.file_name().and_then(|n| n.to_str()).unwrap_or("").to_string(),
            path: path.to_string_lossy().into_owned(),
            filesystems: Vec::new(),
            audio_tracks: Vec::new(),
            dest_path: String::new(),
            problem: Some(why),
            conflict: false,
            out_size: 0,
        });
    }

    Ok(BatchExtractPlan {
        items,
        bytes_needed,
        free_space: ps3::available_space(out_dir).unwrap_or(0),
        conflicts,
    })
}

/// Return Ok(()) if the volume holding `out_path` has room for `needed` bytes,
/// otherwise an error describing the shortfall.
#[tauri::command(async)]
fn ps3_check_space(out_path: String, needed: u64) -> Result<(), String> {
    let p = Path::new(&out_path);
    match ps3::available_space(p) {
        Some(avail) if avail >= needed => Ok(()),
        Some(avail) => Err(format!(
            "Not enough free space: need {needed} bytes, only {avail} available"
        )),
        None => Err("Could not determine available disk space".to_string()),
    }
}

/// Whether a file already exists at `path` (used to prompt before overwriting).
#[tauri::command]
fn path_exists(path: String) -> bool {
    Path::new(&path).exists()
}

#[derive(Serialize, Clone)]
struct Ps3Progress {
    /// Index of the job in a batch (0-based), for the frontend to track which file.
    job: usize,
    done: u64,
    total: u64,
}

/// Convert a PS3 ISO at `in_path` to `out_path` using the key at `key_path`.
/// `encrypt` chooses the direction (true = encrypt, false = decrypt). Emits
/// `ps3-progress` events tagged with `job`. The output volume is checked for
/// space before any work begins.
#[tauri::command]
async fn ps3_convert(
    app: tauri::AppHandle,
    cancel_state: tauri::State<'_, ConvCancelState>,
    in_path: String,
    out_path: String,
    key_path: String,
    encrypt: bool,
    job: usize,
) -> Result<(), String> {
    let key = ps3::load_key(Path::new(&key_path))?;

    let needed = std::fs::metadata(&in_path).map_err(|e| e.to_string())?.len();
    if let Some(avail) = ps3::available_space(Path::new(&out_path)) {
        if avail < needed {
            return Err(format!(
                "Not enough free space: need {needed} bytes, only {avail} available"
            ));
        }
    }

    use std::sync::atomic::Ordering;
    let cancel = cancel_state.0.clone();
    cancel.store(false, Ordering::SeqCst);

    let in_path = PathBuf::from(in_path);
    let out_path = PathBuf::from(out_path);
    let app2 = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let mut last = 0u64;
        ps3::convert(&in_path, &out_path, &key, encrypt, |done, total| {
            // Throttle: emit at most ~once per 1% to avoid flooding the bridge.
            if done == total || done - last >= total / 100 + 1 {
                last = done;
                let _ = app2.emit("ps3-progress", Ps3Progress { job, done, total });
            }
            !cancel.load(Ordering::SeqCst) // false → ps3::convert aborts
        })
    })
    .await
    .map_err(|e| format!("Conversion task failed: {e}"))?
}

/// Info for the frontend's Wii U Convert menu: is this a Wii U disc image, is it
/// compressed (.wux), and does a sibling title `.key` exist (enables decryption).
#[derive(Serialize, Clone)]
struct WiiuConvInfo {
    is_wiiu: bool,
    is_wux: bool,    // compressed — can repackage to raw .wud/.iso
    is_raw: bool,    // raw (.wud/.iso) — can compress to .wux
    has_key: bool,   // sibling .key present — GM decryption / file-tree extraction available
}

#[tauri::command(async)]
fn wiiu_conv_info(path: String) -> WiiuConvInfo {
    let p = Path::new(&path);
    let lower = path.to_lowercase();
    let is_wux = lower.ends_with(".wux");
    let is_wud = lower.ends_with(".wud");
    let is_iso = lower.ends_with(".iso");

    // A raw .iso is only a Wii U disc if it carries the GM partition magic at a
    // standard offset — extension alone is meaningless for .iso.
    let iso_is_wiiu = is_iso
        && File::open(p)
            .ok()
            .map_or(false, |mut f| find_gm_partition_base(&mut f).is_some());

    let is_wiiu = is_wux || is_wud || iso_is_wiiu;
    WiiuConvInfo {
        is_wiiu,
        is_wux,
        is_raw: is_wud || iso_is_wiiu,
        has_key: is_wiiu && load_title_key(p).is_some(),
    }
}

#[derive(Serialize, Clone)]
struct WiiuProgress {
    job: usize,
    done: u64,
    total: u64,
}

/// Repackage a Wii U disc image (`in_path`, .wux or .wud) into a raw image at
/// `out_path`. WUX block-deduplication is expanded to the full raw disc; `.wud` and
/// `.iso` outputs are byte-identical (extension only). Encryption state is preserved
/// — no key is needed. Emits `wiiu-progress` events tagged with `job`.
#[tauri::command]
async fn wiiu_convert(
    app: tauri::AppHandle,
    cancel_state: tauri::State<'_, ConvCancelState>,
    in_path: String,
    out_path: String,
    job: usize,
) -> Result<(), String> {
    let in_lower = in_path.to_lowercase();
    let in_pb = PathBuf::from(&in_path);
    let out_pb = PathBuf::from(&out_path);

    // Determine the raw (decompressed) size up front for the space check + progress.
    let total: u64 = if in_lower.ends_with(".wud") {
        std::fs::metadata(&in_pb).map_err(|e| e.to_string())?.len()
    } else {
        wux_reader::WuxReader::open(&in_pb)?.total_bytes()
    };

    if let Some(avail) = ps3::available_space(&out_pb) {
        if avail < total {
            return Err(format!(
                "Not enough free space: need {total} bytes, only {avail} available"
            ));
        }
    }

    use std::sync::atomic::Ordering;
    let cancel = cancel_state.0.clone();
    cancel.store(false, Ordering::SeqCst);

    let app2 = app.clone();
    tauri::async_runtime::spawn_blocking(move || -> Result<(), String> {
        use std::io::{BufWriter, Read, Write};
        let mut reader: Box<dyn WiiUDisc> = if in_lower.ends_with(".wud") {
            Box::new(File::open(&in_pb).map_err(|e| format!("Open WUD: {e}"))?)
        } else {
            Box::new(wux_reader::WuxReader::open(&in_pb)?)
        };
        let mut writer = BufWriter::with_capacity(
            16 << 20,
            File::create(&out_pb).map_err(|e| format!("Create output: {e}"))?,
        );
        let mut buf = vec![0u8; 16 << 20];
        let mut done = 0u64;
        let mut last = 0u64;
        loop {
            let n = reader.read(&mut buf).map_err(|e| format!("Read: {e}"))?;
            if n == 0 { break; }
            writer.write_all(&buf[..n]).map_err(|e| format!("Write: {e}"))?;
            done += n as u64;
            if cancel.load(Ordering::SeqCst) {
                drop(writer);
                let _ = std::fs::remove_file(&out_pb);
                return Err("__cancelled__".to_string());
            }
            if done == total || done - last >= total / 100 + 1 {
                last = done;
                let _ = app2.emit("wiiu-progress", WiiuProgress { job, done, total });
            }
        }
        writer.flush().map_err(|e| format!("Flush: {e}"))?;
        let _ = app2.emit("wiiu-progress", WiiuProgress { job, done: total, total });
        Ok(())
    })
    .await
    .map_err(|e| format!("Conversion task failed: {e}"))?
}

#[derive(Serialize, Clone)]
struct ConvertProgress {
    job: usize,
    done: u64,
    total: u64,
}

/// Convert one image into another container.
///
/// `target` is "raw" (a flat .iso or .bin, whichever suits the source) or "cso".
/// The disc contents are copied through unchanged, so this neither needs nor
/// touches encryption keys. Emits `convert-progress` events tagged with `job`.
#[tauri::command]
async fn convert_image(
    app: tauri::AppHandle,
    cancel_state: tauri::State<'_, ConvCancelState>,
    in_path: String,
    out_path: String,
    // `overwrite` is the batch window's conflict choice. The planner only
    // guards the named output; a repackaging writes BINs beside it that the
    // planner never checked, so the choice has to reach this far.
    target: String,
    overwrite: bool,
    job: usize,
) -> Result<(), String> {
    use std::sync::atomic::Ordering;
    let in_pb = PathBuf::from(&in_path);
    let out_pb = PathBuf::from(&out_path);

    // Sizing the job before opening the output means a full disk is reported as
    // "not enough space" rather than as a write error partway through.
    // Cue repackaging works on a set of files, not a single stream, so it takes
    // its own path rather than being bent into the copy loop.
    // "chdcue" extracts one BIN with the tracks indexed inside it; "chdsplit"
    // writes one BIN per track. Which one is asked for follows the CUE target
    // the user picked, so the window does what its own label says.
    if target == "chdcue" || target == "chdsplit" {
        let per_track = target == "chdsplit";
        let cancel = cancel_state.0.clone();
        cancel.store(false, Ordering::SeqCst);
        let app2 = app.clone();
        return tauri::async_runtime::spawn_blocking(move || -> Result<(), String> {
            let (tracks, frame_bytes) = chd_track_table(&in_pb)?;
            let total = chd_cue::output_size(&tracks);
            if let Some(avail) = ps3::available_space(&out_pb) {
                if avail < total {
                    return Err(format!(
                        "Not enough free space: need {total} bytes, only {avail} available"
                    ));
                }
            }
            let chd = open_chd_file(&in_pb)?;
            let mut reader = ChdStream::new(chd);
            chd_cue::extract(
                &mut reader, &tracks, frame_bytes, &out_pb, per_track, overwrite, &cancel,
                |done, total| {
                    let _ = app2.emit("convert-progress", ConvertProgress { job, done, total });
                },
            )
        })
        .await
        .map_err(|e| format!("Conversion task failed: {e}"))?;
    }

    if target == "merge" || target == "split" {
        let cancel = cancel_state.0.clone();
        cancel.store(false, Ordering::SeqCst);
        let app2 = app.clone();
        return tauri::async_runtime::spawn_blocking(move || -> Result<(), String> {
            let sheet = bincue::parse(&in_pb)?;
            let total = sheet.total_bytes();
            if let Some(avail) = ps3::available_space(&out_pb) {
                if avail < total {
                    return Err(format!(
                        "Not enough free space: need {total} bytes, only {avail} available"
                    ));
                }
            }
            let emit = |done, total| {
                let _ = app2.emit("convert-progress", ConvertProgress { job, done, total });
            };
            if target == "merge" {
                bincue::merge(&sheet, &out_pb, overwrite, &cancel, emit)
            } else {
                bincue::split(&sheet, &out_pb, overwrite, &cancel, emit)
            }
        })
        .await
        .map_err(|e| format!("Conversion task failed: {e}"))?;
    }

    if needs_reencryption(&in_pb) {
        return Err(REENCRYPT_MSG.to_string());
    }
    let (_, total) = open_image_stream(&in_pb)?;
    if total == 0 {
        return Err("Source image is empty".to_string());
    }
    if target != "cso" {
        if let Some(avail) = ps3::available_space(&out_pb) {
            if avail < total {
                return Err(format!(
                    "Not enough free space: need {total} bytes, only {avail} available"
                ));
            }
        }
    }

    let cancel = cancel_state.0.clone();
    cancel.store(false, Ordering::SeqCst);

    let app2 = app.clone();
    tauri::async_runtime::spawn_blocking(move || -> Result<(), String> {
        let (mut reader, total) = open_image_stream(&in_pb)?;
        let emit = |done, total| {
            let _ = app2.emit("convert-progress", ConvertProgress { job, done, total });
        };
        match target.as_str() {
            "cso" => convert::to_cso(&mut *reader, total, &out_pb, CisoCodec::Deflate, &cancel, emit),
            "zso" => convert::to_cso(&mut *reader, total, &out_pb, CisoCodec::Lz4, &cancel, emit),
            _ => convert::to_raw(&mut *reader, total, &out_pb, &cancel, emit),
        }
    })
    .await
    .map_err(|e| format!("Conversion task failed: {e}"))?
}

/// Compress a raw Wii U image (`in_path`, .wud or raw .iso) into a deduplicated
/// `.wux` at `out_path`. Encryption state is preserved — no key needed. When
/// `verify` is set, the output is read back and compared byte-for-byte to the
/// source before reporting success. Emits `wiiu-progress` tagged with `job`.
#[tauri::command]
async fn wiiu_compress_wux(
    app: tauri::AppHandle,
    cancel_state: tauri::State<'_, ConvCancelState>,
    in_path: String,
    out_path: String,
    job: usize,
    verify: bool,
) -> Result<(), String> {
    use std::sync::atomic::Ordering;
    let in_pb = PathBuf::from(&in_path);
    let out_pb = PathBuf::from(&out_path);
    let cancel = cancel_state.0.clone();
    cancel.store(false, Ordering::SeqCst);

    let app2 = app.clone();
    tauri::async_runtime::spawn_blocking(move || -> Result<(), String> {
        let mut last = 0u64;
        wux_writer::compress(
            &in_pb,
            &out_pb,
            wux_writer::DEFAULT_SECTOR_SIZE,
            |done, total| {
                if cancel.load(Ordering::SeqCst) {
                    return false;
                }
                if done == total || done.saturating_sub(last) >= total / 100 + 1 {
                    last = done;
                    let _ = app2.emit("wiiu-progress", WiiuProgress { job, done, total });
                }
                true
            },
        )?;

        // Opt-in round-trip verification: read the new .wux back through the
        // reader and confirm it reproduces the source raw image exactly.
        if verify {
            use std::io::Read;
            let mut orig = File::open(&in_pb).map_err(|e| format!("Verify open input: {e}"))?;
            let mut rdr = wux_reader::WuxReader::open(&out_pb)?;
            let mut a = vec![0u8; 8 << 20];
            let mut b = vec![0u8; 8 << 20];
            loop {
                if cancel.load(Ordering::SeqCst) {
                    let _ = std::fs::remove_file(&out_pb);
                    return Err("__cancelled__".to_string());
                }
                let na = orig.read(&mut a).map_err(|e| format!("Verify read input: {e}"))?;
                if na == 0 {
                    break;
                }
                let mut got = 0;
                while got < na {
                    let n = rdr
                        .read(&mut b[got..na])
                        .map_err(|e| format!("Verify read wux: {e}"))?;
                    if n == 0 {
                        let _ = std::fs::remove_file(&out_pb);
                        return Err("Verify failed: WUX is shorter than source".to_string());
                    }
                    got += n;
                }
                if a[..na] != b[..na] {
                    let _ = std::fs::remove_file(&out_pb);
                    return Err("Verify failed: WUX does not round-trip to source".to_string());
                }
            }
        }

        Ok(())
    })
    .await
    .map_err(|e| format!("Compression task failed: {e}"))?
}

// ── Detached Sector View window ───────────────────────────────────────────────

#[derive(Serialize, Clone)]
struct SectorViewInitParams {
    image_path: String,
    lba: u64,
    compare_image_path: Option<String>,
}

struct SectorViewParamStore(Mutex<std::collections::HashMap<String, SectorViewInitParams>>);

#[tauri::command]
fn open_sector_view_window(
    app: tauri::AppHandle,
    store: tauri::State<'_, SectorViewParamStore>,
    image_path: String,
    lba: u64,
    compare_image_path: Option<String>,
) -> Result<(), String> {
    let label = format!("sv{}", std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_millis());
    let compare = compare_image_path.is_some();
    store.0.lock().unwrap().insert(label.clone(), SectorViewInitParams { image_path, lba, compare_image_path });
    // Compare mode puts two hex panels side by side, which needs roughly twice
    // the width of a single dump.
    let (w, h) = if compare { (COMPARE_WINDOW_WIDTH, 760.0) } else { (920.0, 680.0) };
    tauri::WebviewWindowBuilder::new(&app, label, tauri::WebviewUrl::App("index.html".into()))
        .title("Sector View — Disc Xplorer")
        .visible(false)
        .inner_size(w, h)
        .min_inner_size(600.0, 400.0)
        .build()
        .map_err(|e| e.to_string())?;
    Ok(())
}

/// Width a detached Sector View needs to show two hex panels without clipping:
/// each dump is a 74-column monospace line, and two of them sit side by side.
const COMPARE_WINDOW_WIDTH: f64 = 1240.0;

/// Widen a detached Sector View when compare mode is switched on after the window
/// already exists. Only ever grows the window — a user who sized it deliberately
/// keeps that size — and stays within the monitor it is on.
#[tauri::command]
fn widen_sector_view_for_compare(window: tauri::WebviewWindow) -> Result<(), String> {
    let scale = window.scale_factor().map_err(|e| e.to_string())?;
    let cur = window.inner_size().map_err(|e| e.to_string())?.to_logical::<f64>(scale);
    if cur.width >= COMPARE_WINDOW_WIDTH {
        return Ok(());
    }

    let monitor = window.current_monitor().ok().flatten();
    let usable = monitor
        .as_ref()
        .map(|m| m.size().to_logical::<f64>(m.scale_factor()).width - 40.0)
        .unwrap_or(COMPARE_WINDOW_WIDTH);
    let target = COMPARE_WINDOW_WIDTH.min(usable.max(cur.width));
    window
        .set_size(tauri::LogicalSize::new(target, cur.height))
        .map_err(|e| e.to_string())?;

    // Growing to the right can push the window off the screen edge; slide it back.
    if let (Some(m), Ok(pos)) = (monitor, window.outer_position()) {
        let mp = m.position().to_logical::<f64>(m.scale_factor());
        let ms = m.size().to_logical::<f64>(m.scale_factor());
        let p = pos.to_logical::<f64>(scale);
        let overflow = (p.x + target) - (mp.x + ms.width - 20.0);
        if overflow > 0.0 {
            let x = (p.x - overflow).max(mp.x + 20.0);
            let _ = window.set_position(tauri::LogicalPosition::new(x, p.y));
        }
    }
    Ok(())
}

#[tauri::command]
fn claim_sector_view_params(
    window: tauri::WebviewWindow,
    store: tauri::State<'_, SectorViewParamStore>,
) -> Option<SectorViewInitParams> {
    store.0.lock().unwrap().remove(window.label())
}

#[tauri::command(async)]
fn emulate_drive(
    image_path: String,
    state: tauri::State<EmulatedDrives>,
) -> Result<EmulatedDrive, String> {
    #[cfg(not(target_os = "linux"))]
    { let _ = (image_path, state); return Err("Drive emulation via CDemu is only available on Linux.".to_string()); }

    #[cfg(target_os = "linux")]
    {
        ensure_cdemu_daemon()?;

        let try_load = || syscmd("cdemu")
            .args(["load", "any", &image_path])
            .output()
            .map_err(|e| if e.kind() == std::io::ErrorKind::NotFound {
                "CDemu is not installed. Install the 'cdemu' package to emulate drives.".to_string()
            } else {
                format!("cdemu load failed: {e}")
            });

        let load_out = {
            let first = try_load()?;
            if !first.status.success()
                && String::from_utf8_lossy(&first.stderr).contains("No empty device found")
            {
                // All slots occupied — add one and retry.
                let _ = syscmd("cdemu").args(["add-device"]).output();
                try_load()?
            } else {
                first
            }
        };

        if !load_out.status.success() {
            return Err(String::from_utf8_lossy(&load_out.stderr).trim().to_string());
        }

        let slot = String::from_utf8_lossy(&load_out.stdout)
            .split_whitespace()
            .last()
            .map(|w| w.trim_end_matches('.').to_string())
            .filter(|w| w.chars().all(|c| c.is_ascii_digit()))
            .unwrap_or_else(|| "0".to_string());

        let device = cdemu_device_for_slot(&slot)
            .ok_or_else(|| format!("CDemu: could not find device for slot {slot}"))?;

        let drive = EmulatedDrive { slot, device, image_path };
        state.0.lock().unwrap().push(drive.clone());
        Ok(drive)
    }
}

#[tauri::command(async)]
fn eject_emulated_drive(
    slot: String,
    state: tauri::State<EmulatedDrives>,
) -> Result<(), String> {
    #[cfg(not(target_os = "linux"))]
    { let _ = (slot, state); return Err("Drive emulation via CDemu is only available on Linux.".to_string()); }

    #[cfg(target_os = "linux")]
    {
        let out = syscmd("cdemu")
            .args(["unload", &slot])
            .output()
            .map_err(|e| format!("cdemu unload failed: {e}"))?;

        if !out.status.success() {
            return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
        }

        state.0.lock().unwrap().retain(|d| d.slot != slot);
        Ok(())
    }
}

#[tauri::command]
fn list_emulated_drives(state: tauri::State<EmulatedDrives>) -> Vec<EmulatedDrive> {
    state.0.lock().unwrap().clone()
}

// ── CUE track listing ─────────────────────────────────────────────────────────

#[derive(Serialize)]
pub struct TrackInfo {
    pub number: u32,
    pub is_data: bool,
    pub mode: String,
    pub start_lba: u64,
    pub num_sectors: u64,
    pub session: u32,
    pub bin_path: String,
    /// Sectors between this track's INDEX 00 and INDEX 01 — the pregap, which is
    /// normally silence but occasionally carries audio. Zero when the cue gives no
    /// INDEX 00 for the track.
    pub pregap_sectors: u64,
    /// The following track's pregap, when it shares this BIN. On a shared-BIN dump
    /// those sectors sit at the end of this track's range, so moving a pregap onto
    /// the track it belongs to means giving these up.
    pub next_pregap_sectors: u64,
}

struct RawCueTrack {
    number: u32,
    mode: String,
    index00_lba: u64,
    // A missing INDEX 00 leaves index00_lba at 0, which on a shared BIN is a real
    // position rather than "no pregap" — so record whether one was actually seen.
    has_index00: bool,
    start_lba: u64,
    bin_path: PathBuf,
    session: u32,
}

#[tauri::command(async)]
// The `flush!` macro resets cur_index00/cur_lba after each track; the reset on
// the final flush is intentionally never read.
#[allow(unused_assignments)]
fn get_cue_tracks(cue_path: String) -> Result<Vec<TrackInfo>, String> {
    let path = Path::new(&cue_path);
    let text = fs::read_to_string(path)
        .map_err(|e| format!("Cannot read CUE: {e}"))?;
    let cue_dir = path.parent().unwrap_or(Path::new("."));

    let mut raw: Vec<RawCueTrack> = Vec::new();
    let mut cur_session: u32 = 1;
    let mut cur_bin: Option<PathBuf> = None;
    let mut cur_number: Option<u32> = None;
    let mut cur_mode: Option<String> = None;
    let mut cur_index00: u64 = 0;
    let mut cur_has_index00 = false;
    let mut cur_lba: u64 = 0;

    // Push any pending track into `raw`, then reset state.
    macro_rules! flush {
        () => {
            if let (Some(n), Some(m), Some(b)) = (cur_number.take(), cur_mode.take(), cur_bin.as_ref()) {
                raw.push(RawCueTrack { number: n, mode: m, index00_lba: cur_index00, has_index00: cur_has_index00, start_lba: cur_lba, bin_path: b.clone(), session: cur_session });
            }
            cur_index00 = 0;
            cur_has_index00 = false;
            cur_lba = 0;
        };
    }

    for line in text.lines() {
        let trimmed = line.trim();
        let upper = trimmed.to_uppercase();

        if upper.starts_with("REM SESSION ") {
            // Flush before changing session so the pending track gets the right number.
            flush!();
            let parts: Vec<&str> = trimmed.split_whitespace().collect();
            if let Some(n) = parts.get(2).and_then(|s| s.parse::<u32>().ok()) {
                cur_session = n;
            }
        } else if upper.starts_with("FILE ") {
            flush!();
            if let Some(name) = extract_quoted(trimmed) {
                cur_bin = Some(resolve_cue_file(cue_dir, name));
            }
        } else if upper.starts_with("TRACK ") {
            flush!();
            let parts: Vec<&str> = trimmed.split_whitespace().collect();
            cur_number = parts.get(1).and_then(|s| s.parse().ok());
            cur_mode = parts.get(2).map(|s| s.to_uppercase());
        } else if let Some(rest) = upper.strip_prefix("INDEX ") {
            let parts: Vec<&str> = rest.split_whitespace().collect();
            if parts.first() == Some(&"00") {
                cur_index00 = parts.get(1).and_then(|s| msf_to_sectors(s)).unwrap_or(0);
                cur_has_index00 = true;
            } else if parts.first() == Some(&"01") {
                if let Some(secs) = parts.get(1).and_then(|s| msf_to_sectors(s)) {
                    cur_lba = secs;
                }
            }
        }
    }
    flush!();

    let result: Vec<TrackInfo> = raw.iter().enumerate().map(|(i, rt)| {
        // For num_sectors: if next track shares the same file, use the LBA delta.
        // Otherwise derive from the file size (handles multi-file CUEs).
        let num_sectors = if i + 1 < raw.len() && raw[i + 1].bin_path == rt.bin_path {
            raw[i + 1].start_lba.saturating_sub(rt.start_lba)
        } else {
            // Use the full BIN file size so sector counts include the pregap,
            // matching what disc authoring tools report per-track.
            fs::metadata(&rt.bin_path)
                .map(|m| m.len() / RAW_SECTOR_SIZE)
                .unwrap_or(0)
        };
        let is_data = rt.mode.starts_with("MODE") || rt.mode.starts_with("CDI");
        let pregap = |t: &RawCueTrack| {
            if t.has_index00 && t.index00_lba < t.start_lba { t.start_lba - t.index00_lba } else { 0 }
        };
        let next_pregap_sectors = raw
            .get(i + 1)
            .filter(|nt| nt.bin_path == rt.bin_path)
            .map(pregap)
            .unwrap_or(0);
        TrackInfo {
            number: rt.number,
            is_data,
            mode: rt.mode.clone(),
            start_lba: rt.start_lba,
            num_sectors,
            session: rt.session,
            bin_path: rt.bin_path.to_string_lossy().into_owned(),
            pregap_sectors: pregap(rt),
            next_pregap_sectors,
        }
    }).collect();

    // Detect AUDIO tracks whose pregap contains scrambled CD-i data (CD-i Ready format).
    // Insert synthetic tracks (number=0) at the front for each such pregap.
    let mut pregap_cdi: Vec<TrackInfo> = Vec::new();
    for rt in &raw {
        if rt.mode == "AUDIO" && rt.index00_lba < rt.start_lba {
            let pregap_byte_offset = rt.index00_lba * RAW_SECTOR_SIZE;
            if cdi_filesystem::is_cdi_ready_pregap(&rt.bin_path, pregap_byte_offset) {
                pregap_cdi.push(TrackInfo {
                    number: 0,
                    is_data: true,
                    mode: "CDI/PREGAP".to_string(),
                    start_lba: rt.index00_lba,
                    num_sectors: rt.start_lba - rt.index00_lba,
                    session: rt.session,
                    bin_path: rt.bin_path.to_string_lossy().into_owned(),
                    pregap_sectors: 0,
                    next_pregap_sectors: 0,
                });
            }
        }
    }
    pregap_cdi.extend(result);

    Ok(pregap_cdi)
}

// ── Sector View ───────────────────────────────────────────────────────────────

#[derive(Serialize)]
pub struct SectorData {
    pub bytes: Vec<u8>,
    pub sector_size: u32,
    pub user_data_offset: u32,
    pub total_sectors: u64,
    pub lba: u64,
}

fn read_sector_impl(image_path: &str, lba: u64) -> Result<SectorData, String> {
    let path = Path::new(image_path);
    let lower = image_path.to_lowercase();

    let (file_path, sector_size, user_data_offset, data_offset): (PathBuf, u64, u64, u64) = if lower.ends_with(".cue") {
        let tracks = parse_cue_all_data_tracks(path)?;
        let track = tracks.into_iter().next().ok_or("No data track in CUE")?;
        (track.bin_path, track.stride, track.user_data_offset, track.track_offset)
    } else if lower.ends_with(".mds") {
        let track = parse_mds_for_data_track(path)?;
        (track.bin_path, track.stride, track.user_data_offset, track.track_offset)
    } else if lower.ends_with(".nrg") {
        let track = parse_nrg_for_data_track(path)?;
        (track.bin_path, track.stride, track.user_data_offset, track.track_offset)
    } else if lower.ends_with(".ccd") {
        let track = parse_ccd_for_data_track(path)?;
        (track.bin_path, track.stride, track.user_data_offset, track.track_offset)
    } else if lower.ends_with(".cdi") {
        let track = parse_cdi_for_data_track(path)?;
        (track.bin_path, track.stride, track.user_data_offset, track.track_offset)
    } else if lower.ends_with(".gdi") {
        let track = parse_gdi_for_data_track(path)?;
        (track.bin_path, track.stride, track.user_data_offset, track.track_offset)
    } else if lower.ends_with(".chd") {
        let chd = open_chd_file(path)?;
        let stride = chd_stride(chd.header().hunk_size() as u64, chd.header().unit_bytes() as u64);
        let logical_bytes = chd.header().logical_bytes();
        let total_sectors = if stride > 0 { logical_bytes / stride } else { 0 };
        if total_sectors == 0 { return Err("CHD is empty".to_string()); }
        if lba >= total_sectors {
            return Err(format!("Sector {lba} out of range (0–{})", total_sectors - 1));
        }
        let mut reader = ChdStream::new(chd);
        reader.seek(SeekFrom::Start(lba * stride)).map_err(|e| format!("Seek error: {e}"))?;
        let mut bytes = vec![0u8; stride as usize];
        reader.read_exact(&mut bytes).map_err(|e| format!("Read error: {e}"))?;
        const SYNC: [u8; 12] = [0x00,0xFF,0xFF,0xFF,0xFF,0xFF,0xFF,0xFF,0xFF,0xFF,0xFF,0x00];
        let udo = if stride > 2048 && bytes.len() >= 16 && bytes[0..12] == SYNC {
            if bytes[15] == 2 { 24u32 } else { 16u32 }
        } else { 0u32 };
        return Ok(SectorData { bytes, sector_size: stride as u32, user_data_offset: udo, total_sectors, lba });
    } else if lower.ends_with(".mdx") {
        let (ss, udo) = mdx_sector_format(path);
        (path.to_path_buf(), ss, udo, MDX_DATA_OFFSET)
    } else if lower.ends_with(".cso") || lower.ends_with(".ciso") || lower.ends_with(".zso") {
        let mut reader = CsoReader::open(path).map_err(|e| format!("CSO: {e}"))?;
        let total_sectors = reader.total_bytes / 2048;
        if total_sectors == 0 { return Err("CSO is empty".to_string()); }
        if lba >= total_sectors {
            return Err(format!("Sector {lba} out of range (0–{})", total_sectors - 1));
        }
        let mut bytes = vec![0u8; 2048];
        reader.read_at(&mut bytes, lba).map_err(|e| format!("Read error: {e}"))?;
        return Ok(SectorData { bytes, sector_size: 2048, user_data_offset: 0, total_sectors, lba });
    } else if lower.ends_with(".ecm") {
        let reader = EcmReader::open(path).map_err(|e| format!("ECM: {e}"))?;
        let total_sectors = reader.sectors.len() as u64;
        if total_sectors == 0 { return Err("ECM is empty".to_string()); }
        if lba >= total_sectors {
            return Err(format!("Sector {lba} out of range (0–{})", total_sectors - 1));
        }
        let sec = reader.sectors[lba as usize];
        const SYNC: [u8; 12] = [0x00,0xFF,0xFF,0xFF,0xFF,0xFF,0xFF,0xFF,0xFF,0xFF,0xFF,0x00];
        let udo = if sec[..12] == SYNC { if sec[15] == 2 { 24u32 } else { 16u32 } } else { 0u32 };
        return Ok(SectorData { bytes: sec.to_vec(), sector_size: 2352, user_data_offset: udo, total_sectors, lba });
    } else if lower.ends_with(".b5t") || lower.ends_with(".b6t") {
        let track = parse_b5t_for_data_track(path)?;
        (track.bin_path, track.stride, track.user_data_offset, track.track_offset)
    } else if lower.ends_with(".cif") {
        let track = parse_cif_for_data_track(path)?;
        (track.bin_path, track.stride, track.user_data_offset, track.track_offset)
    } else if lower.ends_with(".uif") {
        let mut reader = UifReader::open(path).map_err(|e| format!("UIF: {e}"))?;
        let total_sectors = reader.total_sectors();
        if total_sectors == 0 { return Err("UIF is empty".to_string()); }
        if lba >= total_sectors {
            return Err(format!("Sector {lba} out of range (0–{})", total_sectors - 1));
        }
        let ss = reader.sector_size as usize;
        let mut bytes = vec![0u8; ss];
        reader.read_at(&mut bytes, lba).map_err(|e| format!("Read error: {e}"))?;
        const SYNC: [u8; 12] = [0x00,0xFF,0xFF,0xFF,0xFF,0xFF,0xFF,0xFF,0xFF,0xFF,0xFF,0x00];
        let udo = if ss > 2048 && bytes.len() >= 16 && bytes[0..12] == SYNC {
            if bytes[15] == 2 { 24u32 } else { 16u32 }
        } else { 0u32 };
        return Ok(SectorData { bytes, sector_size: ss as u32, user_data_offset: udo, total_sectors, lba });
    } else if lower.ends_with(".rvz") || lower.ends_with(".wia") {
        let mut reader = wia_reader::WiaReader::open(path).map_err(|e| format!("WIA/RVZ: {e}"))?;
        let total_sectors = reader.total_bytes() / 2048;
        if total_sectors == 0 { return Err("Image is empty".to_string()); }
        if lba >= total_sectors {
            return Err(format!("Sector {lba} out of range (0–{})", total_sectors - 1));
        }
        reader.seek(SeekFrom::Start(lba * 2048)).map_err(|e| format!("Seek error: {e}"))?;
        let mut bytes = vec![0u8; 2048];
        reader.read_exact(&mut bytes).map_err(|e| format!("Read error: {e}"))?;
        return Ok(SectorData { bytes, sector_size: 2048, user_data_offset: 0, total_sectors, lba });
    } else if lower.ends_with(".gcz") {
        let mut reader = gcz_reader::GczReader::open(path).map_err(|e| format!("GCZ: {e}"))?;
        let total_sectors = reader.total_bytes() / 2048;
        if total_sectors == 0 { return Err("GCZ is empty".to_string()); }
        if lba >= total_sectors {
            return Err(format!("Sector {lba} out of range (0–{})", total_sectors - 1));
        }
        reader.seek(SeekFrom::Start(lba * 2048)).map_err(|e| format!("Seek error: {e}"))?;
        let mut bytes = vec![0u8; 2048];
        reader.read_exact(&mut bytes).map_err(|e| format!("Read error: {e}"))?;
        return Ok(SectorData { bytes, sector_size: 2048, user_data_offset: 0, total_sectors, lba });
    } else if lower.ends_with(".wbfs") {
        let mut reader = wbfs_reader::WbfsReader::open(path).map_err(|e| format!("WBFS: {e}"))?;
        let total_sectors = reader.disc_size() / 2048;
        if total_sectors == 0 { return Err("WBFS is empty".to_string()); }
        if lba >= total_sectors {
            return Err(format!("Sector {lba} out of range (0–{})", total_sectors - 1));
        }
        reader.seek(SeekFrom::Start(lba * 2048)).map_err(|e| format!("Seek error: {e}"))?;
        let mut bytes = vec![0u8; 2048];
        reader.read_exact(&mut bytes).map_err(|e| format!("Read error: {e}"))?;
        return Ok(SectorData { bytes, sector_size: 2048, user_data_offset: 0, total_sectors, lba });
    } else if lower.ends_with(".skeleton.zst") || lower.ends_with(".iso.zst") || lower.ends_with(".img.zst") {
        let reader = ZstReader::open(path).map_err(|e| format!("ZST: {e}"))?;
        let ss = reader.sector_size;
        let total_sectors = reader.data.len() as u64 / ss;
        if total_sectors == 0 { return Err("ZST image is empty".to_string()); }
        if lba >= total_sectors {
            return Err(format!("Sector {lba} out of range (0–{})", total_sectors - 1));
        }
        let pos = (lba * ss) as usize;
        let bytes = reader.data[pos..pos + ss as usize].to_vec();
        let udo = reader.user_data_offset as u32;
        return Ok(SectorData { bytes, sector_size: ss as u32, user_data_offset: udo, total_sectors, lba });
    } else if lower.ends_with(".wux") {
        let mut reader = wux_reader::WuxReader::open(path).map_err(|e| format!("WUX: {e}"))?;
        let total_sectors = reader.total_bytes() / 2048;
        if total_sectors == 0 { return Err("WUX is empty".to_string()); }
        if lba >= total_sectors {
            return Err(format!("Sector {lba} out of range (0–{})", total_sectors - 1));
        }
        reader.seek(SeekFrom::Start(lba * 2048)).map_err(|e| format!("Seek error: {e}"))?;
        let mut bytes = vec![0u8; 2048];
        reader.read_exact(&mut bytes).map_err(|e| format!("Read error: {e}"))?;
        return Ok(SectorData { bytes, sector_size: 2048, user_data_offset: 0, total_sectors, lba });
    } else if lower.ends_with(".scram") {
        let track = parse_scram_for_data_track(path);
        let file_len = fs::metadata(&track.bin_path).map_err(|e| format!("Cannot stat: {e}"))?.len();
        let total_sectors = file_len.saturating_sub(track.track_offset) / RAW_SECTOR_SIZE;
        if total_sectors == 0 { return Err("SCRAM image is empty".to_string()); }
        if lba >= total_sectors {
            return Err(format!("Sector {lba} out of range (0–{})", total_sectors - 1));
        }
        let byte_offset = track.track_offset + lba * RAW_SECTOR_SIZE;
        let mut f = File::open(&track.bin_path).map_err(|e| format!("Cannot open: {e}"))?;
        f.seek(SeekFrom::Start(byte_offset)).map_err(|e| format!("Seek error: {e}"))?;
        let mut sector = [0u8; 2352];
        f.read_exact(&mut sector).map_err(|e| format!("Read error: {e}"))?;
        let table = cdi_filesystem::scramble_table();
        for i in 12..2352usize { sector[i] ^= table[i - 12]; }
        const SYNC: [u8; 12] = [0x00,0xFF,0xFF,0xFF,0xFF,0xFF,0xFF,0xFF,0xFF,0xFF,0xFF,0x00];
        let udo = if sector[..12] == SYNC { if sector[15] == 2 { 24u32 } else { 16u32 } } else { 0u32 };
        return Ok(SectorData { bytes: sector.to_vec(), sector_size: 2352, user_data_offset: udo, total_sectors, lba });
    } else if lower.ends_with(".sdram") {
        let file_len = fs::metadata(path).map_err(|e| format!("Cannot stat: {e}"))?.len();
        let total_sectors = file_len / SDRAM_RECORD_SIZE;
        if total_sectors == 0 { return Err("SDRAM image is empty".to_string()); }
        if lba >= total_sectors { return Err(format!("Sector {lba} out of range (0–{})", total_sectors - 1)); }
        let mut f = File::open(path).map_err(|e| format!("Cannot open: {e}"))?;
        let lba_abs = lba + SDRAM_LBA_ABS;
        f.seek(SeekFrom::Start(lba_abs * SDRAM_RECORD_SIZE)).map_err(|e| format!("Seek error: {e}"))?;
        let mut frame = [0u8; 2366];
        f.read_exact(&mut frame).map_err(|e| format!("Read error: {e}"))?;
        let mut df = recording_frame_to_df(&frame);
        dvd_descramble(&mut df);
        let mut bytes = vec![0u8; 2048];
        bytes.copy_from_slice(&df[12..2060]);
        return Ok(SectorData { bytes, sector_size: 2048, user_data_offset: 0, total_sectors, lba });
    } else if lower.ends_with(".sbram") {
        let file_len = fs::metadata(path).map_err(|e| format!("Cannot stat: {e}"))?.len();
        let total_sectors = file_len / SBRAM_RECORD_SIZE;
        if total_sectors == 0 { return Err("SBRAM image is empty".to_string()); }
        if lba >= total_sectors { return Err(format!("Sector {lba} out of range (0–{})", total_sectors - 1)); }
        let mut f = File::open(path).map_err(|e| format!("Cannot open: {e}"))?;
        let lba_abs = lba + SBRAM_LBA_ABS;
        f.seek(SeekFrom::Start(lba_abs * SBRAM_RECORD_SIZE)).map_err(|e| format!("Seek error: {e}"))?;
        let mut frame = [0u8; 2052];
        f.read_exact(&mut frame).map_err(|e| format!("Read error: {e}"))?;
        let mut data = [0u8; 2048];
        data.copy_from_slice(&frame[..2048]);
        bd_descramble(&mut data, lba_abs);
        return Ok(SectorData { bytes: data.to_vec(), sector_size: 2048, user_data_offset: 0, total_sectors, lba });
    } else if is_aaru_ext(&lower) {
        return Err("Sector view not supported for this format".to_string());
    } else {
        let udo = detect_raw_sector_offset(path).unwrap_or(0);
        (path.to_path_buf(), if udo > 0 { RAW_SECTOR_SIZE } else { 2048u64 }, udo, 0)
    };

    let file_len = fs::metadata(&file_path)
        .map_err(|e| format!("Cannot stat image: {e}"))?.len();
    let total_sectors = file_len.saturating_sub(data_offset) / sector_size;

    if total_sectors == 0 { return Err("Image file is empty".to_string()); }
    if lba >= total_sectors {
        return Err(format!("Sector {lba} out of range (0–{})", total_sectors - 1));
    }

    let mut f = File::open(&file_path).map_err(|e| format!("Cannot open: {e}"))?;
    f.seek(SeekFrom::Start(data_offset + lba * sector_size)).map_err(|e| format!("Seek error: {e}"))?;
    let mut bytes = vec![0u8; sector_size as usize];
    f.read_exact(&mut bytes).map_err(|e| format!("Read error: {e}"))?;

    Ok(SectorData { bytes, sector_size: sector_size as u32, user_data_offset: user_data_offset as u32, total_sectors, lba })
}

#[tauri::command(async)]
fn read_sector(image_path: String, lba: u64) -> Result<SectorData, String> {
    read_sector_impl(&image_path, lba)
}

struct FlatInfo {
    path: PathBuf,
    sector_size: u64,
    data_offset: u64,
    total_sectors: u64,
}

trait ReadSeek: Read + Seek {}
impl<T: Read + Seek> ReadSeek for T {}

// Containers whose readers present the decoded disc as one seekable stream of
// 2048-byte sectors, so they can be compared in bulk like a plain image.
fn is_disc_container(path: &Path) -> bool {
    matches!(ext_of(path).as_str(), "rvz" | "wia" | "gcz" | "wbfs" | "wux")
}

impl FlatInfo {
    // The same bytes the sector view shows, never the container's own.
    fn open(&self) -> Result<Box<dyn ReadSeek>, String> {
        let path = &self.path;
        Ok(match ext_of(path).as_str() {
            "rvz" | "wia" => Box::new(wia_reader::WiaReader::open(path).map_err(|e| format!("WIA/RVZ: {e}"))?),
            "gcz" => Box::new(gcz_reader::GczReader::open(path).map_err(|e| format!("GCZ: {e}"))?),
            "wbfs" => Box::new(wbfs_reader::WbfsReader::open(path).map_err(|e| format!("WBFS: {e}"))?),
            "wux" => Box::new(wux_reader::WuxReader::open(path).map_err(|e| format!("WUX: {e}"))?),
            _ => Box::new(File::open(path).map_err(|e| e.to_string())?),
        })
    }
}

fn flat_info(image_path: &str) -> Option<FlatInfo> {
    let path = Path::new(image_path);
    let lower = image_path.to_lowercase();
    if is_disc_container(path) {
        let total_sectors = source_raw_size(path)? / 2048;
        return (total_sectors > 0).then(|| FlatInfo { path: path.to_path_buf(), sector_size: 2048, data_offset: 0, total_sectors });
    }
    // Compressed / special formats — cannot do raw bulk reads.
    if lower.ends_with(".chd") || lower.ends_with(".cso") || lower.ends_with(".ciso") || lower.ends_with(".zso")
        || lower.ends_with(".ecm") || lower.ends_with(".uif") || lower.ends_with(".skeleton.zst")
        || lower.ends_with(".iso.zst") || lower.ends_with(".img.zst")
        || is_aaru_ext(&lower) || lower.ends_with(".scram") || lower.ends_with(".sdram") || lower.ends_with(".sbram")
    {
        return None;
    }
    let (file_path, sector_size, data_offset): (PathBuf, u64, u64) = if lower.ends_with(".cue") {
        let track = parse_cue_all_data_tracks(path).ok()?.into_iter().next()?;
        (track.bin_path, track.stride, track.track_offset)
    } else if lower.ends_with(".mds") {
        let track = parse_mds_for_data_track(path).ok()?;
        (track.bin_path, track.stride, track.track_offset)
    } else if lower.ends_with(".nrg") {
        let track = parse_nrg_for_data_track(path).ok()?;
        (track.bin_path, track.stride, track.track_offset)
    } else if lower.ends_with(".ccd") {
        let track = parse_ccd_for_data_track(path).ok()?;
        (track.bin_path, track.stride, track.track_offset)
    } else if lower.ends_with(".cdi") {
        let track = parse_cdi_for_data_track(path).ok()?;
        (track.bin_path, track.stride, track.track_offset)
    } else if lower.ends_with(".gdi") {
        let track = parse_gdi_for_data_track(path).ok()?;
        (track.bin_path, track.stride, track.track_offset)
    } else if lower.ends_with(".b5t") || lower.ends_with(".b6t") {
        let track = parse_b5t_for_data_track(path).ok()?;
        (track.bin_path, track.stride, track.track_offset)
    } else if lower.ends_with(".cif") {
        let track = parse_cif_for_data_track(path).ok()?;
        (track.bin_path, track.stride, track.track_offset)
    } else if lower.ends_with(".mdx") {
        let (ss, _) = mdx_sector_format(path);
        (path.to_path_buf(), ss, MDX_DATA_OFFSET)
    } else {
        let udo = detect_raw_sector_offset(path).unwrap_or(0);
        let ss = if udo > 0 { RAW_SECTOR_SIZE } else { 2048u64 };
        (path.to_path_buf(), ss, 0)
    };
    let file_len = fs::metadata(&file_path).ok()?.len();
    let total_sectors = file_len.saturating_sub(data_offset) / sector_size;
    if total_sectors == 0 { return None; }
    Some(FlatInfo { path: file_path, sector_size, data_offset, total_sectors })
}

// ── Damaged-sector detection (red-X overlay, IsoBuster-style) ──────────────────
//
// Two self-contained signals, both read straight from the image:
//  1. Sync mark (00 FF×10 00): a successfully-dumped raw sector always starts with
//     it; sectors that were never read (partial/interrupted dump) lack it.
//  2. EDC: every MODE1 / MODE2-XA sector embeds a CRC over its own contents. A
//     sector that was read with errors — or regenerated by a dumper to pad a gap —
//     keeps a plausible sync/header but fails its EDC. This is how IsoBuster
//     flags "read but damaged" sectors without any sidecar files.
// We report the contiguous LBA ranges failing either check so the UI can flag any
// file whose extent overlaps one — extracting it would yield truncated/garbage
// data. Only meaningful for raw 2352-byte images; 2048/compressed images report none.

const CD_SYNC: [u8; 12] = [0, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0];

// CRC table for the CD-ROM EDC polynomial (ECMA-130 14.3), reflected form.
static EDC_LUT: OnceLock<[u32; 256]> = OnceLock::new();

fn edc_lut() -> &'static [u32; 256] {
    EDC_LUT.get_or_init(|| {
        let mut lut = [0u32; 256];
        for (i, e) in lut.iter_mut().enumerate() {
            let mut edc = i as u32;
            for _ in 0..8 {
                edc = (edc >> 1) ^ if edc & 1 != 0 { 0xD801_8001 } else { 0 };
            }
            *e = edc;
        }
        lut
    })
}

fn edc_compute(data: &[u8]) -> u32 {
    let lut = edc_lut();
    let mut edc = 0u32;
    for &b in data {
        edc = (edc >> 8) ^ lut[((edc ^ b as u32) & 0xFF) as usize];
    }
    edc
}

// Validate a (descrambled) raw sector's embedded EDC. `sec` is 2352 bytes and
// already carries a valid sync mark.
fn sector_edc_ok(sec: &[u8], form2_edc_reserved: bool) -> bool {
    let stored = |off: usize| u32::from_le_bytes([sec[off], sec[off + 1], sec[off + 2], sec[off + 3]]);
    match sec[15] & 0x0F {
        // MODE0: zero-filled by definition, nothing to validate.
        0 => true,
        // MODE1: EDC over sync..data (0..2064), stored at 2064.
        1 => edc_compute(&sec[..2064]) == stored(2064),
        // MODE2 XA: form bit in the subheader's submode byte.
        2 => {
            // The XA subheader is stored twice; plain MODE2 (no subheader, no
            // EDC) won't have matching copies — nothing to validate there.
            // (A corrupt XA sector can slip through this, but guessing a form
            // from a garbage subheader would false-flag valid plain-MODE2 discs.)
            if sec[16..20] != sec[20..24] { return true; }
            if sec[18] & 0x20 != 0 {
                if form2_edc_reserved { return true; }
                // Form 2: EDC over subheader..data (16..2348) at 2348 — optional,
                // 0 means "not computed".
                let st = stored(2348);
                st == 0 || edc_compute(&sec[16..2348]) == st
            } else {
                // Form 1: EDC over subheader..data (16..2072) at 2072.
                edc_compute(&sec[16..2072]) == stored(2072)
            }
        }
        // Unknown mode byte on a synced sector — corrupt header.
        _ => false,
    }
}

// One contiguous range of full 2352-byte raw CD sectors. `lba_base` is the
// absolute disc LBA of the first sector at `base`; a CUE can contain several
// such ranges in separate data-track BINs.
struct RawSyncTrack {
    file_path: PathBuf,
    base: u64,
    total: u64,
    lba_base: u64,
    stride: u64,
    descramble: bool,
    form2_edc_reserved: bool,
}

// Raw sector ranges for images whose on-disc sectors are full 2352-byte CD
// sectors. Multi-file CUEs retain every data track so later tracks are not
// falsely reported as missing just because they live in another BIN.
fn raw_sync_geometry(image_path: &str) -> Option<Vec<RawSyncTrack>> {
    let lower = image_path.to_lowercase();
    if lower.ends_with(".cue") || lower.ends_with(".gdi") || lower.ends_with(".mds") {
        let path = Path::new(image_path);
        let tracks = if lower.ends_with(".cue") { parse_cue_all_data_tracks(path) }
            else if lower.ends_with(".gdi") { parse_gdi_all_data_tracks(path) }
            else { parse_mds_all_data_tracks(path) }.ok()?;
        let mut result = Vec::new();
        for track in tracks.into_iter().filter(|t| t.stride >= RAW_SECTOR_SIZE) {
            let available = fs::metadata(&track.bin_path)
                .ok()?
                .len()
                .saturating_sub(track.track_offset)
                / track.stride;
            let total = if track.sector_count > 0 {
                track.sector_count.min(available)
            } else {
                available
            };
            if total > 0 {
                result.push(RawSyncTrack {
                    file_path: track.bin_path,
                    base: track.track_offset,
                    total,
                    lba_base: track.lba_offset,
                    stride: track.stride,
                    descramble: track.descramble,
                    form2_edc_reserved: track.form2_edc_reserved,
                });
            }
        }
        return (!result.is_empty()).then_some(result);
    }
    if lower.ends_with(".scram") {
        let track = parse_scram_for_data_track(Path::new(image_path));
        if track.stride != RAW_SECTOR_SIZE { return None; }
        let file_len = fs::metadata(&track.bin_path).ok()?.len();
        let total = file_len.saturating_sub(track.track_offset) / RAW_SECTOR_SIZE;
        return (total > 0).then_some(vec![RawSyncTrack {
            file_path: track.bin_path,
            base: track.track_offset,
            total,
            lba_base: track.lba_offset,
            stride: track.stride,
            descramble: true,
            form2_edc_reserved: true,
        }]);
    }
    let info = flat_info(image_path)?;
    (info.sector_size >= RAW_SECTOR_SIZE).then_some(vec![RawSyncTrack {
        file_path: info.path,
        base: info.data_offset,
        total: info.total_sectors,
        lba_base: 0,
        stride: info.sector_size,
        descramble: false,
        form2_edc_reserved: false,
    }])
}

// A sector is bad if it lacks its sync mark or fails its embedded EDC.
fn sector_bad(sec: &[u8], descramble: bool, form2_edc_reserved: bool, scratch: &mut [u8; RAW_SECTOR_SIZE as usize]) -> bool {
    if sec[..12] != CD_SYNC { return true; }
    if descramble {
        let table = cdi_filesystem::scramble_table();
        scratch[..12].copy_from_slice(&sec[..12]);
        for i in 12..RAW_SECTOR_SIZE as usize {
            scratch[i] = sec[i] ^ table[i - 12];
        }
        !sector_edc_ok(scratch, form2_edc_reserved)
    } else {
        !sector_edc_ok(sec, form2_edc_reserved)
    }
}

// Scan every sector for sync + EDC validity; return the contiguous LBA ranges
// (inclusive) that fail. A spread sample short-circuits healthy images before
// the full read.
fn scan_sync_gaps(file_path: &Path, base: u64, total: u64, lba_base: u64, stride: u64, descramble: bool, form2_edc_reserved: bool) -> Vec<(u32, u32)> {
    let Ok(mut file) = File::open(file_path) else { return vec![] };
    let sz = stride;
    let mut scratch = [0u8; RAW_SECTOR_SIZE as usize];
    let mut one = [0u8; RAW_SECTOR_SIZE as usize];

    // Sampling pre-check: if a spread of sectors all pass, treat as clean.
    let step = (total / 512).max(1);
    let mut any_bad = false;
    let mut l = 0u64;
    while l < total {
        if file.seek(SeekFrom::Start(base + l * sz)).is_ok()
            && file.read_exact(&mut one).is_ok()
            && sector_bad(&one, descramble, form2_edc_reserved, &mut scratch)
        {
            any_bad = true;
            break;
        }
        l += step;
    }
    if !any_bad { return vec![]; }

    // Full scan, chunked.
    const CHUNK_SECTORS: u64 = 4096; // ~9.6 MB
    let mut ranges: Vec<(u32, u32)> = Vec::new();
    let mut run_start: Option<u32> = None;
    if file.seek(SeekFrom::Start(base)).is_err() { return vec![] }
    let mut buf = vec![0u8; (CHUNK_SECTORS * sz) as usize];
    let mut l = 0u64;
    while l < total {
        let want = (CHUNK_SECTORS.min(total - l) * sz) as usize;
        let mut filled = 0;
        while filled < want {
            match file.read(&mut buf[filled..want]) {
                Ok(0) => break,
                Ok(r) => filled += r,
                Err(_) => break,
            }
        }
        let got = (filled as u64) / sz;
        for s in 0..got {
            let sector_start = (s * sz) as usize;
            let bad = sector_bad(&buf[sector_start..sector_start + RAW_SECTOR_SIZE as usize], descramble, form2_edc_reserved, &mut scratch);
            let lba = lba_base.saturating_add(l + s).min(u32::MAX as u64) as u32;
            match (bad, run_start) {
                (true, None) => run_start = Some(lba),
                (false, Some(st)) => { ranges.push((st, lba - 1)); run_start = None; }
                _ => {}
            }
        }
        l += got;
        if got < CHUNK_SECTORS.min(total - (l - got)) { break; } // short read
    }
    if let Some(st) = run_start { ranges.push((st, (total - 1) as u32)); }
    ranges
}

// Cache keyed by image path; value = (file_len, ranges) so it invalidates if the
// file grows (a dump still being written).
static DAMAGED_RANGES_CACHE: OnceLock<Mutex<std::collections::HashMap<PathBuf, (u64, Vec<(u32, u32)>)>>> = OnceLock::new();

#[derive(Serialize)]
struct DamagedMap {
    total_sectors: u32,
    ranges: Vec<(u32, u32)>,
}

#[tauri::command(async)]
fn disc_damaged_lba_ranges(image_path: String) -> DamagedMap {
    let Some(tracks) = raw_sync_geometry(&image_path) else {
        return DamagedMap { total_sectors: 0, ranges: vec![] };
    };
    let file_len = tracks.iter().fold(0u64, |sum, track| {
        sum.saturating_add(fs::metadata(&track.file_path).map(|m| m.len()).unwrap_or(0))
    });
    let total = tracks.iter()
        .map(|track| track.lba_base.saturating_add(track.total))
        .max()
        .unwrap_or(0);
    let key = PathBuf::from(&image_path);
    let cache = DAMAGED_RANGES_CACHE.get_or_init(|| Mutex::new(std::collections::HashMap::new()));
    let ranges = {
        let cached = cache.lock().ok().and_then(|g| g.get(&key).filter(|(len, _)| *len == file_len).map(|(_, r)| r.clone()));
        match cached {
            Some(r) => r,
            None => {
                let mut r: Vec<(u32, u32)> = tracks.iter()
                    .flat_map(|track| scan_sync_gaps(
                        &track.file_path,
                        track.base,
                        track.total,
                        track.lba_base,
                        track.stride,
                        track.descramble,
                        track.form2_edc_reserved,
                    ))
                    .collect();
                r.sort_unstable();
                let mut merged: Vec<(u32, u32)> = Vec::with_capacity(r.len());
                for (start, end) in r {
                    match merged.last_mut() {
                        Some((_, previous_end)) if start <= previous_end.saturating_add(1) => {
                            *previous_end = (*previous_end).max(end);
                        }
                        _ => merged.push((start, end)),
                    }
                }
                let r = merged;
                if let Ok(mut g) = cache.lock() { g.insert(key, (file_len, r.clone())); }
                r
            }
        }
    };
    DamagedMap { total_sectors: total.min(u32::MAX as u64) as u32, ranges }
}

// Write text content to a path (for exporting a file-list catalog).
#[tauri::command(async)]
fn write_text_file(dest_path: String, content: String) -> Result<(), String> {
    std::fs::write(&dest_path, content).map_err(|e| format!("Cannot write {dest_path}: {e}"))
}

// Fast bulk comparison for images readable as a flat stream with the same sector stride.
// Reads both files CHUNK_BYTES at a time; within a differing chunk, finds the exact sector.
fn find_diff_flat(
    a: &FlatInfo, b: &FlatInfo,
    scan_start: u64, scan_end: u64, forward: bool,
) -> Result<Option<u64>, String> {
    if scan_start > scan_end { return Ok(None); }
    // A sector present only in A is a difference, not an I/O failure. Bound
    // batches to the shared prefix so a short B cannot make read_exact fail.
    if !forward && scan_end >= b.total_sectors { return Ok(Some(scan_end)); }
    const CHUNK_BYTES: u64 = 1 << 20; // 1 MB
    let ss = a.sector_size;
    let chunk_sectors = (CHUNK_BYTES / ss).max(1);

    let mut fa = a.open()?;
    let mut fb = b.open()?;
    let mut buf_a = vec![0u8; (chunk_sectors * ss) as usize];
    let mut buf_b = vec![0u8; (chunk_sectors * ss) as usize];

    if forward {
        let mut lba = scan_start;
        while lba <= scan_end {
            if lba >= b.total_sectors { return Ok(Some(lba)); }
            let batch = chunk_sectors.min(scan_end - lba + 1).min(b.total_sectors - lba);
            let n = (batch * ss) as usize;
            fa.seek(SeekFrom::Start(a.data_offset + lba * ss)).map_err(|e| e.to_string())?;
            fb.seek(SeekFrom::Start(b.data_offset + lba * ss)).map_err(|e| e.to_string())?;
            fa.read_exact(&mut buf_a[..n]).map_err(|e| e.to_string())?;
            fb.read_exact(&mut buf_b[..n]).map_err(|e| e.to_string())?;
            if buf_a[..n] != buf_b[..n] {
                for i in 0..batch {
                    let s = (i * ss) as usize;
                    let e2 = s + ss as usize;
                    if buf_a[s..e2] != buf_b[s..e2] { return Ok(Some(lba + i)); }
                }
            }
            lba += batch;
        }
    } else {
        let mut lba_end = scan_end;
        loop {
            let batch = chunk_sectors.min(lba_end - scan_start + 1);
            let batch_start = lba_end + 1 - batch;
            let n = (batch * ss) as usize;
            fa.seek(SeekFrom::Start(a.data_offset + batch_start * ss)).map_err(|e| e.to_string())?;
            fb.seek(SeekFrom::Start(b.data_offset + batch_start * ss)).map_err(|e| e.to_string())?;
            fa.read_exact(&mut buf_a[..n]).map_err(|e| e.to_string())?;
            fb.read_exact(&mut buf_b[..n]).map_err(|e| e.to_string())?;
            if buf_a[..n] != buf_b[..n] {
                for i in (0..batch).rev() {
                    let s = (i * ss) as usize;
                    let e2 = s + ss as usize;
                    if buf_a[s..e2] != buf_b[s..e2] { return Ok(Some(batch_start + i)); }
                }
            }
            if batch_start == scan_start { break; }
            lba_end = batch_start - 1;
        }
    }
    Ok(None)
}

// Off the UI thread: a decoded comparison of a whole disc takes many seconds.
#[tauri::command(async)]
fn find_diff_sector(
    image_path_a: String,
    image_path_b: String,
    from_lba: u64,
    forward: bool,
    inclusive: bool,
) -> Result<Option<u64>, String> {
    let total = read_sector_impl(&image_path_a, 0)?.total_sectors;
    let total_b = read_sector_impl(&image_path_b, 0)?.total_sectors;
    if total == 0 { return Ok(None); }

    let (scan_start, scan_end) = if forward {
        let start = if inclusive { from_lba } else { from_lba.saturating_add(1) };
        (start, total - 1)
    } else {
        if from_lba == 0 { return Ok(None); }
        (0, (from_lba - 1).min(total - 1))
    };
    if scan_start > scan_end { return Ok(None); }

    // Fast path: both images are flat files with the same sector stride.
    if let (Some(ia), Some(ib)) = (flat_info(&image_path_a), flat_info(&image_path_b)) {
        if ia.sector_size == ib.sector_size {
            return find_diff_flat(&ia, &ib, scan_start, scan_end, forward);
        }
    }

    // Slow fallback: per-sector reads (necessary for compressed formats).
    if forward {
        for lba in scan_start..=scan_end {
            if lba >= total_b { return Ok(Some(lba)); }
            let a = read_sector_impl(&image_path_a, lba)?.bytes;
            let b = read_sector_impl(&image_path_b, lba)?.bytes;
            let len = a.len().max(b.len());
            if (0..len).any(|i| a.get(i) != b.get(i)) { return Ok(Some(lba)); }
        }
    } else {
        for lba in (scan_start..=scan_end).rev() {
            if lba >= total_b { return Ok(Some(lba)); }
            let a = read_sector_impl(&image_path_a, lba)?.bytes;
            let b = read_sector_impl(&image_path_b, lba)?.bytes;
            let len = a.len().max(b.len());
            if (0..len).any(|i| a.get(i) != b.get(i)) { return Ok(Some(lba)); }
        }
    }
    Ok(None)
}

// ── Sector range export ───────────────────────────────────────────────────────

#[tauri::command]
async fn export_sector_range(
    image_path: String,
    lba_start: u64,
    lba_end: u64,
    dest_path: String,
) -> Result<u64, String> {
    if lba_end < lba_start {
        return Err("End LBA must be >= start LBA".to_string());
    }
    let count = lba_end - lba_start + 1;
    let path = Path::new(&image_path);
    let lower = image_path.to_lowercase();

    let mut dest = File::create(&dest_path)
        .map_err(|e| format!("Cannot create output: {e}"))?;

    // ── compressed / special-reader formats ──────────────────────────────────

    if lower.ends_with(".chd") {
        let chd = open_chd_file(path)?;
        let stride = chd_stride(chd.header().hunk_size() as u64, chd.header().unit_bytes() as u64);
        let total = if stride > 0 { chd.header().logical_bytes() / stride } else { 0 };
        if lba_end >= total {
            return Err(format!("LBA {lba_end} out of range (0–{})", total.saturating_sub(1)));
        }
        let mut reader = ChdStream::new(chd);
        let mut buf = vec![0u8; stride as usize];
        for lba in lba_start..=lba_end {
            reader.seek(SeekFrom::Start(lba * stride))
                .map_err(|e| format!("Seek error at LBA {lba}: {e}"))?;
            reader.read_exact(&mut buf)
                .map_err(|e| format!("Read error at LBA {lba}: {e}"))?;
            dest.write_all(&buf).map_err(|e| format!("Write error: {e}"))?;
        }
        return Ok(count);
    }

    if lower.ends_with(".cso") || lower.ends_with(".ciso") || lower.ends_with(".zso") {
        let mut reader = CsoReader::open(path).map_err(|e| format!("CSO: {e}"))?;
        let total = reader.total_bytes / 2048;
        if lba_end >= total {
            return Err(format!("LBA {lba_end} out of range (0–{})", total.saturating_sub(1)));
        }
        let mut buf = vec![0u8; 2048];
        for lba in lba_start..=lba_end {
            reader.read_at(&mut buf, lba).map_err(|e| format!("Read error at LBA {lba}: {e}"))?;
            dest.write_all(&buf).map_err(|e| format!("Write error: {e}"))?;
        }
        return Ok(count);
    }

    if lower.ends_with(".ecm") {
        let reader = EcmReader::open(path).map_err(|e| format!("ECM: {e}"))?;
        let total = reader.sectors.len() as u64;
        if lba_end >= total {
            return Err(format!("LBA {lba_end} out of range (0–{})", total.saturating_sub(1)));
        }
        for lba in lba_start..=lba_end {
            dest.write_all(&reader.sectors[lba as usize])
                .map_err(|e| format!("Write error: {e}"))?;
        }
        return Ok(count);
    }

    if lower.ends_with(".uif") {
        let mut reader = UifReader::open(path).map_err(|e| format!("UIF: {e}"))?;
        let total = reader.total_sectors();
        let ss = reader.sector_size as usize;
        if lba_end >= total {
            return Err(format!("LBA {lba_end} out of range (0–{})", total.saturating_sub(1)));
        }
        let mut buf = vec![0u8; ss];
        for lba in lba_start..=lba_end {
            reader.read_at(&mut buf, lba).map_err(|e| format!("Read error at LBA {lba}: {e}"))?;
            dest.write_all(&buf).map_err(|e| format!("Write error: {e}"))?;
        }
        return Ok(count);
    }

    if lower.ends_with(".rvz") || lower.ends_with(".wia") {
        let mut reader = wia_reader::WiaReader::open(path)
            .map_err(|e| format!("WIA/RVZ: {e}"))?;
        let total = reader.total_bytes() / 2048;
        if lba_end >= total {
            return Err(format!("LBA {lba_end} out of range (0–{})", total.saturating_sub(1)));
        }
        let mut buf = vec![0u8; 2048];
        for lba in lba_start..=lba_end {
            reader.seek(SeekFrom::Start(lba * 2048))
                .map_err(|e| format!("Seek error at LBA {lba}: {e}"))?;
            reader.read_exact(&mut buf)
                .map_err(|e| format!("Read error at LBA {lba}: {e}"))?;
            dest.write_all(&buf).map_err(|e| format!("Write error: {e}"))?;
        }
        return Ok(count);
    }

    if lower.ends_with(".gcz") {
        let mut reader = gcz_reader::GczReader::open(path)
            .map_err(|e| format!("GCZ: {e}"))?;
        let total = reader.total_bytes() / 2048;
        if lba_end >= total {
            return Err(format!("LBA {lba_end} out of range (0–{})", total.saturating_sub(1)));
        }
        let mut buf = vec![0u8; 2048];
        for lba in lba_start..=lba_end {
            reader.seek(SeekFrom::Start(lba * 2048))
                .map_err(|e| format!("Seek error at LBA {lba}: {e}"))?;
            reader.read_exact(&mut buf)
                .map_err(|e| format!("Read error at LBA {lba}: {e}"))?;
            dest.write_all(&buf).map_err(|e| format!("Write error: {e}"))?;
        }
        return Ok(count);
    }

    if lower.ends_with(".wbfs") {
        let mut reader = wbfs_reader::WbfsReader::open(path)
            .map_err(|e| format!("WBFS: {e}"))?;
        let total = reader.disc_size() / 2048;
        if lba_end >= total {
            return Err(format!("LBA {lba_end} out of range (0–{})", total.saturating_sub(1)));
        }
        let mut buf = vec![0u8; 2048];
        for lba in lba_start..=lba_end {
            reader.seek(SeekFrom::Start(lba * 2048))
                .map_err(|e| format!("Seek error at LBA {lba}: {e}"))?;
            reader.read_exact(&mut buf)
                .map_err(|e| format!("Read error at LBA {lba}: {e}"))?;
            dest.write_all(&buf).map_err(|e| format!("Write error: {e}"))?;
        }
        return Ok(count);
    }

    if lower.ends_with(".wux") || lower.ends_with(".wud") {
        let (mut reader, _) = open_wiiu_disc(path)?;
        let total_bytes = if lower.ends_with(".wud") {
            fs::metadata(path).map(|m| m.len()).unwrap_or(0)
        } else {
            wux_reader::WuxReader::open(path).map(|r| r.total_bytes()).unwrap_or(0)
        };
        let total = total_bytes / 2048;
        if lba_end >= total {
            return Err(format!("LBA {lba_end} out of range (0–{})", total.saturating_sub(1)));
        }
        let mut buf = vec![0u8; 2048];
        for lba in lba_start..=lba_end {
            reader.seek(SeekFrom::Start(lba * 2048))
                .map_err(|e| format!("Seek error at LBA {lba}: {e}"))?;
            reader.read_exact(&mut buf)
                .map_err(|e| format!("Read error at LBA {lba}: {e}"))?;
            dest.write_all(&buf).map_err(|e| format!("Write error: {e}"))?;
        }
        return Ok(count);
    }

    if lower.ends_with(".skeleton.zst") || lower.ends_with(".iso.zst") || lower.ends_with(".img.zst") {
        let mut reader = ZstReader::open(path).map_err(|e| format!("ZST: {e}"))?;
        let ss = reader.sector_size;
        let total = reader.data.len() as u64 / ss;
        if lba_end >= total {
            return Err(format!("LBA {lba_end} out of range (0–{})", total.saturating_sub(1)));
        }
        let mut buf = vec![0u8; ss as usize];
        for lba in lba_start..=lba_end {
            reader.read_at(&mut buf, lba).map_err(|e| format!("Read error at LBA {lba}: {e}"))?;
            dest.write_all(&buf).map_err(|e| format!("Write error: {e}"))?;
        }
        return Ok(count);
    }

    // ── file-based formats (seek + read loop) ────────────────────────────────

    let (file_path, sector_size, data_offset): (PathBuf, u64, u64) = if lower.ends_with(".cue") {
        let tracks = parse_cue_all_data_tracks(path)?;
        let track = tracks.into_iter().next().ok_or("No data track in CUE")?;
        (track.bin_path, track.stride, track.track_offset)
    } else if lower.ends_with(".mds") {
        let track = parse_mds_for_data_track(path)?;
        (track.bin_path, track.stride, track.track_offset)
    } else if lower.ends_with(".nrg") {
        let track = parse_nrg_for_data_track(path)?;
        (track.bin_path, track.stride, track.track_offset)
    } else if lower.ends_with(".ccd") {
        let track = parse_ccd_for_data_track(path)?;
        (track.bin_path, track.stride, track.track_offset)
    } else if lower.ends_with(".cdi") {
        let track = parse_cdi_for_data_track(path)?;
        (track.bin_path, track.stride, track.track_offset)
    } else if lower.ends_with(".gdi") {
        let track = parse_gdi_for_data_track(path)?;
        (track.bin_path, track.stride, track.track_offset)
    } else if lower.ends_with(".b5t") || lower.ends_with(".b6t") {
        let track = parse_b5t_for_data_track(path)?;
        (track.bin_path, track.stride, track.track_offset)
    } else if lower.ends_with(".cif") {
        let track = parse_cif_for_data_track(path)?;
        (track.bin_path, track.stride, track.track_offset)
    } else if lower.ends_with(".mdx") {
        let (ss, _) = mdx_sector_format(path);
        (path.to_path_buf(), ss, MDX_DATA_OFFSET)
    } else {
        let udo = detect_raw_sector_offset(path).unwrap_or(0);
        (path.to_path_buf(), if udo > 0 { RAW_SECTOR_SIZE } else { 2048u64 }, 0)
    };

    let file_len = fs::metadata(&file_path)
        .map_err(|e| format!("Cannot stat image: {e}"))?.len();
    let total = file_len.saturating_sub(data_offset) / sector_size;
    if lba_end >= total {
        return Err(format!("LBA {lba_end} out of range (0–{})", total.saturating_sub(1)));
    }

    let mut src = File::open(&file_path).map_err(|e| format!("Cannot open: {e}"))?;
    let mut buf = vec![0u8; sector_size as usize];
    for lba in lba_start..=lba_end {
        src.seek(SeekFrom::Start(data_offset + lba * sector_size))
            .map_err(|e| format!("Seek error at LBA {lba}: {e}"))?;
        src.read_exact(&mut buf)
            .map_err(|e| format!("Read error at LBA {lba}: {e}"))?;
        dest.write_all(&buf).map_err(|e| format!("Write error: {e}"))?;
    }

    Ok(count)
}

// ── WAV export ────────────────────────────────────────────────────────────────

fn write_wav_header(file: &mut File, data_size: u32) -> io::Result<()> {
    file.write_all(b"RIFF")?;
    file.write_all(&(data_size + 36).to_le_bytes())?;
    file.write_all(b"WAVE")?;
    file.write_all(b"fmt ")?;
    file.write_all(&16u32.to_le_bytes())?;
    file.write_all(&1u16.to_le_bytes())?;      // PCM
    file.write_all(&2u16.to_le_bytes())?;      // stereo
    file.write_all(&44100u32.to_le_bytes())?;
    file.write_all(&176400u32.to_le_bytes())?; // byte rate = 44100 * 2 * 2
    file.write_all(&4u16.to_le_bytes())?;      // block align
    file.write_all(&16u16.to_le_bytes())?;     // bits per sample
    file.write_all(b"data")?;
    file.write_all(&data_size.to_le_bytes())?;
    Ok(())
}

// 1 MB per chunk — divisible by 4 (stereo 16-bit frame = 4 bytes)
const AUDIO_CHUNK: usize = 1 << 20;

/// Where a track's pregap — the lead-in a disc marks before the audio — ends up.
/// The names and the default follow Exact Audio Copy, which is what people compare
/// a ripper against.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum GapMode {
    /// Append gaps to previous track (EAC's default). Nothing is discarded.
    AppendPrevious,
    /// Append gaps to next track: each gap goes onto the track it introduces.
    AppendNext,
    /// Leave out gaps: the gap sectors are written nowhere.
    LeaveOut,
}

impl GapMode {
    fn parse(s: Option<&str>) -> GapMode {
        match s.unwrap_or("previous") {
            "next" => GapMode::AppendNext,
            "leave-out" => GapMode::LeaveOut,
            _ => GapMode::AppendPrevious,
        }
    }
}

fn file_sectors_of(path: &str) -> u64 {
    fs::metadata(path).map(|m| m.len() / RAW_SECTOR_SIZE).unwrap_or(0)
}

/// A byte range within one BIN. Append-previous on a per-track dump is the one
/// case that needs two of these, since the gap it collects lives in the *next*
/// track's file.
type Segment = (String, u64, u64);

/// The sectors that make up a track's audio under `mode`.
///
/// `num_sectors` means two different things depending on how the disc was dumped,
/// and every boundary here follows from which one applies:
///
///   one BIN per track — it counts the whole file, and `start_lba` is the pregap
///                       inside it, so the audio is what follows the pregap.
///   one shared BIN    — it is this track's own length (INDEX 01 to the next
///                       INDEX 01), so the track already ends with the *next*
///                       track's pregap.
///
/// The last track in a shared BIN also reports the whole file size. Check
/// adjacent tracks before using the per-track layout, and limit the final
/// shared track to the sectors after its own INDEX 01.
fn audio_segments(tracks: &[TrackInfo], idx: usize, mode: GapMode) -> Vec<Segment> {
    let t = &tracks[idx];
    let file_sectors = file_sectors_of(&t.bin_path);
    let adjacent = tracks.get(idx + 1);
    let next = adjacent.filter(|n| !n.is_data);
    let shares_bin = adjacent.is_some_and(|n| n.bin_path == t.bin_path)
        || idx.checked_sub(1).and_then(|i| tracks.get(i)).is_some_and(|p| p.bin_path == t.bin_path);

    // Never promise more than the file actually holds, whatever the cue claims.
    let clamp = |path: &str, start: u64, len: u64| -> Option<Segment> {
        let avail = file_sectors_of(path).saturating_sub(start);
        let len = len.min(avail);
        (len > 0).then(|| (path.to_string(), start * RAW_SECTOR_SIZE, len * RAW_SECTOR_SIZE))
    };

    if !shares_bin && t.num_sectors >= file_sectors {
        // One BIN per track. Sectors before INDEX 01 are this track's own gap,
        // whether or not the cue bothered to write an INDEX 00 line.
        let start = match mode {
            GapMode::AppendNext => 0,
            _ => t.start_lba,
        };
        let mut segs: Vec<Segment> = clamp(&t.bin_path, start, file_sectors.saturating_sub(start))
            .into_iter()
            .collect();
        if mode == GapMode::AppendPrevious {
            // Collect the following track's gap out of the head of its own file.
            if let Some(n) = next.filter(|n| n.bin_path != t.bin_path) {
                if n.num_sectors >= file_sectors_of(&n.bin_path) && n.start_lba > 0 {
                    segs.extend(clamp(&n.bin_path, 0, n.start_lba));
                }
            }
        }
        return segs;
    }

    // One shared BIN: every boundary is an offset into the same file.
    let own = t.pregap_sectors;
    let trailing = t.next_pregap_sectors;
    let sectors = t.num_sectors.min(file_sectors.saturating_sub(t.start_lba));
    let (start, len) = match mode {
        GapMode::AppendPrevious => (t.start_lba, sectors),
        GapMode::AppendNext => (
            t.start_lba.saturating_sub(own),
            (sectors + own).saturating_sub(trailing),
        ),
        GapMode::LeaveOut => (t.start_lba, sectors.saturating_sub(trailing)),
    };
    clamp(&t.bin_path, start, len).into_iter().collect()
}

/// A reader over a track's audio, plus its exact length in bytes.
fn open_audio_src(
    tracks: &[TrackInfo],
    idx: usize,
    mode: GapMode,
) -> Result<(Box<dyn Read>, u64), String> {
    open_audio_segments(audio_segments(tracks, idx, mode))
}

fn open_audio_segments(segs: Vec<Segment>) -> Result<(Box<dyn Read>, u64), String> {
    let total = segs.iter().map(|(_, _, len)| len).sum();
    let mut chained: Box<dyn Read> = Box::new(io::empty());
    for (path, offset, len) in segs {
        let mut f = File::open(&path).map_err(|e| format!("Cannot open BIN: {e}"))?;
        f.seek(SeekFrom::Start(offset)).map_err(|e| format!("Seek error: {e}"))?;
        chained = Box::new(chained.chain(f.take(len)));
    }
    Ok((chained, total))
}

fn encode_audio_wav(mut src: impl Read, total_bytes: u64, dest_path: &Path) -> Result<(), String> {
    let mut dest = File::create(dest_path)
        .map_err(|e| format!("Cannot create WAV: {e}"))?;
    let wav_size = u32::try_from(total_bytes).ok().filter(|size| *size <= u32::MAX - 36)
        .ok_or("WAV exceeds the RIFF size limit.")?;
    write_wav_header(&mut dest, wav_size)
        .map_err(|e| format!("WAV header error: {e}"))?;
    let mut remaining = total_bytes;
    let mut buf = vec![0u8; AUDIO_CHUNK];
    while remaining > 0 {
        let to_read = remaining.min(AUDIO_CHUNK as u64) as usize;
        src.read_exact(&mut buf[..to_read]).map_err(|e| format!("Read error: {e}"))?;
        dest.write_all(&buf[..to_read]).map_err(|e| format!("Write error: {e}"))?;
        remaining -= to_read as u64;
    }
    Ok(())
}

fn encode_audio_flac(mut src: impl Read, total_bytes: u64, dest_path: &Path) -> Result<(), String> {
    let total_frames = total_bytes / 4; // stereo 16-bit

    let mut enc = FlacEncoder::new()
        .ok_or_else(|| "FLAC encoder allocation failed".to_string())?
        .channels(2)
        .bits_per_sample(16)
        .sample_rate(44100)
        .compression_level(8)
        .total_samples_estimate(total_frames)
        .init_file(&dest_path)
        .map_err(|e| format!("FLAC encoder init failed: {e:?}"))?;

    let mut remaining = total_bytes;
    let mut buf = vec![0u8; AUDIO_CHUNK];
    while remaining > 0 {
        let to_read = remaining.min(AUDIO_CHUNK as u64) as usize;
        src.read_exact(&mut buf[..to_read])
            .map_err(|e| format!("Read error: {e}"))?;
        let samples: Vec<i32> = buf[..to_read].chunks_exact(2)
            .map(|b| i16::from_le_bytes([b[0], b[1]]) as i32)
            .collect();
        enc.process_interleaved(&samples, (samples.len() / 2) as u32)
            .map_err(|_| "FLAC process error".to_string())?;
        remaining -= to_read as u64;
    }
    enc.finish().map_err(|_| "FLAC finish error".to_string())?;
    Ok(())
}


fn encode_audio_mp3(mut src: impl Read, total_bytes: u64, dest_path: &Path) -> Result<(), String> {

    let mut enc = Mp3Builder::new()
        .ok_or_else(|| "MP3 encoder allocation failed".to_string())?
        .with_num_channels(2).map_err(|e| format!("MP3 set channels: {e:?}"))?
        .with_sample_rate(44_100).map_err(|e| format!("MP3 set sample rate: {e:?}"))?
        .with_brate(mp3lame_encoder::Bitrate::Kbps320).map_err(|e| format!("MP3 set bitrate: {e:?}"))?
        .with_quality(mp3lame_encoder::Quality::Best).map_err(|e| format!("MP3 set quality: {e:?}"))?
        .with_to_write_vbr_tag(true).map_err(|e| format!("MP3 enable timing metadata: {e:?}"))?
        .build().map_err(|e| format!("MP3 encoder init failed: {e:?}"))?;

    let mut out = std::io::BufWriter::new(
        File::create(dest_path).map_err(|e| format!("Cannot create MP3: {e}"))?
    );

    let mut raw = vec![0u8; AUDIO_CHUNK];
    let mut remaining = total_bytes;
    while remaining > 0 {
        let to_read = remaining.min(AUDIO_CHUNK as u64) as usize;
        src.read_exact(&mut raw[..to_read]).map_err(|e| format!("Read error: {e}"))?;
        remaining -= to_read as u64;

        let frames = to_read / 4;
        let mut left = vec![0i16; frames];
        let mut right = vec![0i16; frames];
        for i in 0..frames {
            left[i] = i16::from_le_bytes([raw[i*4],   raw[i*4+1]]);
            right[i] = i16::from_le_bytes([raw[i*4+2], raw[i*4+3]]);
        }

        let mut chunk = Vec::with_capacity(mp3lame_encoder::max_required_buffer_size(frames));
        let n = enc.encode(DualPcm { left: &left, right: &right }, chunk.spare_capacity_mut())
            .map_err(|e| format!("MP3 encode error: {e:?}"))?;
        unsafe { chunk.set_len(n); }
        out.write_all(&chunk).map_err(|e| format!("Write error: {e}"))?;
    }

    let mut tail = Vec::with_capacity(7200);
    let n = enc.flush::<FlushGap>(tail.spare_capacity_mut())
        .map_err(|e| format!("MP3 flush error: {e:?}"))?;
    unsafe { tail.set_len(n); }
    out.write_all(&tail).map_err(|e| format!("Write error: {e}"))?;
    let tag_size = enc.lame_tag_size();
    if tag_size > 0 {
        // LAME reserves this frame. The final tag lets decoders trim the
        // encoder delay and padding to the original track length.
        let mut tag = Vec::with_capacity(tag_size);
        enc.lame_tag_encode_to_vec(&mut tag).ok_or("Could not write MP3 timing metadata.")?;
        out.seek(SeekFrom::Start(enc.id3v2_tag_size() as u64))
            .and_then(|_| out.write_all(&tag))
            .map_err(|e| format!("Write error: {e}"))?;
    }
    out.flush().map_err(|e| format!("Write error: {e}"))
}

/// Read the CD-TEXT recorded in an image's CUE sheet or its sidecar.
#[tauri::command(async)]
fn disc_cdtext(image_path: String, last_track: Option<u8>) -> cdtext::CdText {
    let lower = image_path.to_lowercase();
    if lower.ends_with(".cue") {
        cdtext::from_cue(Path::new(&image_path), last_track)
    } else {
        cdtext::CdText::default()
    }
}

#[tauri::command(async)]
fn save_audio_track(
    cue_path: String,
    track_number: u32,
    dest_path: String,
    format: String,
    gap_mode: Option<String>,
) -> Result<(), String> {
    save_audio_track_inner(cue_path, track_number, dest_path, format, gap_mode, None)
}

#[tauri::command]
async fn save_tagged_audio_track(
    cue_path: String,
    track_number: u32,
    dest_path: String,
    format: String,
    gap_mode: Option<String>,
    tags: audio_metadata::TrackTags,
) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move ||
        save_audio_track_inner(cue_path, track_number, dest_path, format, gap_mode, Some(&tags))
    ).await.map_err(|e| e.to_string())?
}

fn save_audio_track_inner(
    cue_path: String,
    track_number: u32,
    dest_path: String,
    format: String,
    gap_mode: Option<String>,
    tags: Option<&audio_metadata::TrackTags>,
) -> Result<(), String> {
    let tracks = image_audio_tracks(cue_path)?;
    let idx = tracks.iter()
        .position(|t| t.number == track_number && !t.is_data)
        .ok_or_else(|| format!("Audio track {track_number} not found"))?;
    let mode = GapMode::parse(gap_mode.as_deref());
    // "Extract All Contents" drops the tracks of a mixed-mode disc into an
    // "Audio Tracks" folder that does not exist yet, and File::create will not
    // make it.
    if let Some(parent) = Path::new(&dest_path).parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("Cannot create {}: {e}", parent.display()))?;
        }
    }
    let (src, bytes) = open_audio_src(&tracks, idx, mode)?;
    let format = audio_export::Format::from_extension(&format);
    let dest = Path::new(&dest_path);
    if tags.is_none() {
        return format.encode(src, bytes, dest);
    }
    if !dest.extension().is_some_and(|ext| ext.eq_ignore_ascii_case(format.extension())) {
        return Err("The destination extension does not match the audio format.".into());
    }
    if fs::canonicalize(dest).is_ok_and(|dest| {
        tracks.iter().any(|track| fs::canonicalize(&track.bin_path).is_ok_and(|path| path == dest))
    }) {
        return Err("Choose an output path separate from the source image.".into());
    }
    let parent = dest.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or_else(|| Path::new("."));
    let stage = audio_export::TempDir::create(parent)?;
    let staged = stage.0.join(format!("track.{}", format.extension()));
    format.encode(src, bytes, &staged)?;
    audio_export::stage_tags(&staged, format, tags)?;
    audio_export::sync_encoded_file(&staged).map_err(|e| e.to_string())?;
    audio_export::replace_encoded_file(&staged, dest).map_err(|e| e.to_string())
}

fn image_audio_tracks(path: String) -> Result<Vec<TrackInfo>, String> {
    let lower = path.to_lowercase();
    if lower.ends_with(".gdi") {
        get_gdi_tracks(path)
    } else if lower.ends_with(".mds") {
        get_mds_track_list(Path::new(&path))
    } else {
        get_cue_tracks(path)
    }
}

// Decode an audio track to WAV bytes for in-app playback (returned as a raw IPC
// response so the webview can wrap it in a Blob).
#[tauri::command(async)]
fn audio_track_wav(
    cue_path: String,
    track_number: u32,
    gap_mode: Option<String>,
) -> Result<tauri::ipc::Response, String> {
    let uniq = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos()).unwrap_or(0);
    let tmp = std::env::temp_dir().join(format!("dxaudio_{}_{}.wav", std::process::id(), uniq));
    let tmp_str = tmp.to_string_lossy().into_owned();
    save_audio_track(cue_path, track_number, tmp_str, "wav".to_string(), gap_mode)?;
    let bytes = std::fs::read(&tmp).map_err(|e| format!("Read error: {e}"))?;
    let _ = std::fs::remove_file(&tmp);
    Ok(tauri::ipc::Response::new(bytes))
}

// ── Optical drive listing ─────────────────────────────────────────────────────

#[derive(Serialize)]
pub struct DriveInfo {
    pub name: String,
    pub device_path: String,
    pub raw_device_path: String,
    pub has_disc: bool,
    pub volume_name: Option<String>,
    pub mount_point: Option<String>,
}

// ── macOS ─────────────────────────────────────────────────────────────────────

#[cfg(target_os = "macos")]
fn check_disc_in_drive(device_path: &str) -> (bool, Option<String>, Option<String>) {
    let Ok(out) = Command::new("diskutil").args(["info", device_path]).output() else {
        return (false, None, None);
    };
    if !out.status.success() { return (false, None, None); }
    let (has_disc, mut volume_name, mut mount_point) =
        optical_macos::disc_status(&String::from_utf8_lossy(&out.stdout));
    if !has_disc || volume_name.is_some() {
        return (has_disc, volume_name, mount_point);
    }
    // A partitioned CD has no filesystem on its whole-disk node. Resolve its
    // mounted child volume for browsing/naming, while keeping the whole node
    // separately as redumper's raw drive target.
    if let Ok(list) = Command::new("diskutil").args(["list", device_path]).output() {
        for node in optical_macos::partition_nodes(&String::from_utf8_lossy(&list.stdout), device_path) {
            let Ok(info) = Command::new("diskutil").args(["info", &node]).output() else { continue };
            if !info.status.success() { continue; }
            let (_, name, mount) = optical_macos::disc_status(&String::from_utf8_lossy(&info.stdout));
            if mount.is_some() {
                volume_name = name;
                mount_point = mount;
                break;
            }
            if volume_name.is_none() { volume_name = name; }
        }
    }
    (has_disc, volume_name, mount_point)
}

// Confirm each physical whole-disk candidate using its optical hardware type.
// CD_partition_scheme (and other partition maps) must not exclude an optical disc.
#[cfg(target_os = "macos")]
fn scan_optical_nodes() -> Result<Vec<(String, String)>, String> {
    let mut nodes = Vec::new();
    let out = Command::new("diskutil").args(["list"]).output()
        .map_err(|e| format!("Cannot query disk inventory: {e}"))?;
    if !out.status.success() { return Err("Could not refresh the disk inventory.".into()); }
    for node in optical_macos::candidate_nodes(&String::from_utf8_lossy(&out.stdout)) {
        let Ok(info) = Command::new("diskutil").args(["info", &node]).output() else { continue };
        if !info.status.success() { continue; }
        if let Some(name) = optical_macos::optical_name(&String::from_utf8_lossy(&info.stdout)) {
            nodes.push((name, node));
        }
    }
    Ok(nodes)
}

#[cfg(target_os = "macos")]
#[tauri::command(async)]
fn list_optical_drives() -> Result<Vec<DriveInfo>, String> {
    let profiler = Command::new("system_profiler")
        .args(["SPDiscBurningDataType", "-json"]).output()
        .map_err(|e| format!("Cannot query optical drives: {e}"))
        .and_then(|out| {
            if !out.status.success() { return Err("Could not query optical drive information.".into()); }
            serde_json::from_slice::<serde_json::Value>(&out.stdout)
                .map_err(|e| format!("Invalid optical drive information: {e}"))
        });
    let scanned = scan_optical_nodes();
    let nodes = optical_macos::resolve_nodes(
        profiler.as_ref().unwrap_or(&serde_json::Value::Null),
        scanned.as_deref().unwrap_or(&[]),
    );
    if nodes.is_empty() {
        // A failed query is not evidence that no drive is attached.
        profiler?;
        scanned?;
    }
    let mut result = Vec::new();
    for (name, node) in nodes {
        let device_path = format!("/dev/{node}");
        let (has_disc, volume_name, mount_point) = check_disc_in_drive(&device_path);
        let access_path = mount_point.clone().unwrap_or(device_path);
        result.push(DriveInfo {
            name,
            device_path: access_path,
            // redumper expects the whole BSD name, never the mounted partition.
            raw_device_path: node,
            has_disc,
            volume_name,
            mount_point,
        });
    }
    Ok(result)
}

// ── Windows ───────────────────────────────────────────────────────────────────

// Query optical drives via PowerShell Get-CimInstance Win32_CDROMDrive.
// Each drive exposes: Name, Drive (letter e.g. "D:"), VolumeName, MediaLoaded.
#[cfg(target_os = "windows")]
#[tauri::command(async)]
fn list_optical_drives() -> Result<Vec<DriveInfo>, String> {
    // Force UTF-8 output so non-ASCII volume names survive the pipe.
    let script = r#"
[Console]::OutputEncoding = [System.Text.Encoding]::UTF8;
$drives = Get-CimInstance Win32_CDROMDrive | Select-Object Name, Drive, VolumeName, MediaLoaded;
if ($drives -eq $null) { '[]' } else { $drives | ConvertTo-Json -Compress }
"#;
    let out = Command::new("powershell")
            .creation_flags(CREATE_NO_WINDOW)
        .args(["-NoProfile", "-NonInteractive", "-Command", script])
        .output()
        .map_err(|e| format!("PowerShell failed: {e}"))?;

    if !out.status.success() { return Err("Could not refresh optical drives (PowerShell failed).".into()); }
    let text = String::from_utf8_lossy(&out.stdout);
    let text = text.trim();
    if text.is_empty() || text == "[]" { return Ok(vec![]); }

    // PowerShell returns an object (not array) when there's only one drive.
    let json: serde_json::Value = serde_json::from_str(text)
        .map_err(|e| format!("Invalid optical drive information: {e}"))?;
    let arr: Vec<serde_json::Value> = match json {
        serde_json::Value::Array(a) => a,
        obj @ serde_json::Value::Object(_) => vec![obj],
        _ => vec![],
    };

    let mut result = Vec::new();
    for drive in arr {
        let name = drive.get("Name").and_then(|v| v.as_str()).unwrap_or("Optical Drive").to_string();
        let raw_letter = drive.get("Drive").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
        if raw_letter.is_empty() { continue; }
        // Normalise to "D:" regardless of whether Windows included the colon.
        let letter = if raw_letter.ends_with(':') {
            raw_letter.clone()
        } else {
            format!("{raw_letter}:")
        };

        let media_loaded = drive.get("MediaLoaded").and_then(|v| v.as_bool()).unwrap_or(false);
        let volume_name = drive.get("VolumeName")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string());

        // "D:\" is a valid directory path that list_disc_contents handles via is_dir().
        let mount_path = format!("{}\\", letter);
        let (device_path, mount_point) = if media_loaded {
            (mount_path.clone(), Some(mount_path))
        } else {
            (letter.clone(), None)
        };

        result.push(DriveInfo {
            name,
            raw_device_path: letter,
            device_path,
            has_disc: media_loaded,
            volume_name,
            mount_point,
        });
    }
    Ok(result)
}

// ── Linux ─────────────────────────────────────────────────────────────────────

// Query optical drives via lsblk JSON output filtered to rom type.
// Uses the raw /dev/srN device path for sector-level access; mount point is
// kept for informational use. SIZE field is used for reliable disc detection.
#[cfg(target_os = "linux")]
#[tauri::command(async)]
fn list_optical_drives() -> Result<Vec<DriveInfo>, String> {
    // -d: list devices without children (avoids partition sub-entries).
    // SIZE is non-zero when media is present; 0B/empty when drive is empty.
    let out = match syscmd("lsblk")
        .args(["-J", "-d", "-o", "NAME,TYPE,LABEL,MOUNTPOINT,MODEL,SIZE"])
        .output()
    {
        Ok(o) => o,
        Err(e) => return Err(format!("Cannot query optical drives: {e}")),
    };
    if !out.status.success() { return Err("Could not refresh optical drives (lsblk failed).".into()); }

    let json: serde_json::Value = serde_json::from_slice(&out.stdout)
        .map_err(|e| format!("Invalid optical drive information: {e}"))?;
    let devices = json.get("blockdevices")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();

    let mut result = Vec::new();
    for dev in devices {
        let dev_type = dev.get("type").and_then(|v| v.as_str()).unwrap_or("");
        if dev_type != "rom" { continue; }

        let dev_name = dev.get("name").and_then(|v| v.as_str()).unwrap_or("");
        if dev_name.is_empty() { continue; }

        let model = dev.get("model").and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .unwrap_or(dev_name)
            .trim()
            .to_string();

        let label = dev.get("label").and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string());

        // lsblk ≥2.37 emits "mountpoints" (array); older versions emit "mountpoint" (scalar).
        let mount = dev.get("mountpoints")
            .and_then(|v| v.as_array())
            .and_then(|arr| arr.iter().find_map(|m| m.as_str().filter(|s| !s.is_empty())))
            .map(|s| s.to_string())
            .or_else(|| {
                dev.get("mountpoint").and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                    .map(|s| s.to_string())
            });

        // SIZE is "0B" or empty when no media; a real capacity like "700M" when loaded.
        let size_str = dev.get("size").and_then(|v| v.as_str()).unwrap_or("").trim();
        let has_disc = (!size_str.is_empty() && size_str != "0" && size_str != "0B")
            || label.is_some() || mount.is_some();

        let device_node = format!("/dev/{dev_name}");

        result.push(DriveInfo {
            name: model,
            raw_device_path: device_node.clone(),
            device_path: device_node,
            has_disc,
            volume_name: label,
            mount_point: mount,
        });
    }
    Ok(result)
}

// ── Disc ejection ─────────────────────────────────────────────────────────────

#[tauri::command(async)]
fn eject_disc(path: String, dump_state: tauri::State<'_, RedumperDumpState>) -> Result<(), String> {
    if dump_state.reserves(&path) {
        return Err("This drive is reserved by the running dump. Stop the dump before ejecting it.".into());
    }
    #[cfg(target_os = "macos")]
    {
        let out = Command::new("diskutil")
            .args(["eject", &path])
            .output()
            .map_err(|e| format!("diskutil eject failed: {e}"))?;
        if !out.status.success() {
            return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
        }
        return Ok(());
    }

    #[cfg(target_os = "windows")]
    {
        // path is like "D:\" — trim to "D:" for the Shell.Application eject verb
        let drive = path.trim_end_matches(['\\', '/']);
        let script = format!(
            r#"(New-Object -ComObject Shell.Application).NameSpace(17).ParseName('{drive}').InvokeVerb('Eject')"#
        );
        Command::new("powershell")
            .creation_flags(CREATE_NO_WINDOW)
            .args(["-NoProfile", "-NonInteractive", "-Command", &script])
            .output()
            .map_err(|e| format!("PowerShell eject failed: {e}"))?;
        return Ok(());
    }

    #[cfg(target_os = "linux")]
    {
        // Try `eject` first (util-linux), fall back to `udisksctl`
        match Command::new("eject").arg(&path).output() {
            Ok(out) if out.status.success() => return Ok(()),
            Ok(out) => {
                let eject_err = String::from_utf8_lossy(&out.stderr).trim().to_string();
                // Try udisksctl as fallback
                match syscmd("udisksctl")
                    .args(["eject", "-b", &path])
                    .output()
                {
                    Ok(u) if u.status.success() => return Ok(()),
                    Ok(u) => {
                        let ud_err = String::from_utf8_lossy(&u.stderr).trim().to_string();
                        return Err(format!("eject: {eject_err}; udisksctl: {ud_err}"));
                    }
                    Err(_) => return Err(eject_err),
                }
            }
            Err(_) => {
                // `eject` not installed — try udisksctl
                match syscmd("udisksctl")
                    .args(["eject", "-b", &path])
                    .output()
                {
                    Ok(u) if u.status.success() => return Ok(()),
                    Ok(u) => {
                        return Err(String::from_utf8_lossy(&u.stderr).trim().to_string());
                    }
                    Err(_) => {
                        return Err(
                            "Neither 'eject' nor 'udisksctl' is available on this system"
                                .to_string(),
                        );
                    }
                }
            }
        }
    }

    #[allow(unreachable_code)]
    Err("Eject not supported on this platform".to_string())
}

// ── Disc entry ────────────────────────────────────────────────────────────────

#[derive(Serialize)]
pub struct DiscEntry {
    pub name: String,
    pub is_dir: bool,
    pub lba: u32,
    pub size: u64,
    pub size_bytes: u64,
    pub modified: String,
    // Erased-but-recoverable directory entry (UDF deleted FID, FATX 0xE5).
    pub deleted: bool,
    // CD-ROM XA streaming file (real-time or Form 2 sectors), so the UI can offer
    // the "as XA" extraction. Only set by the ISO 9660 lister, which is the only
    // place raw sectors are reachable.
    #[serde(default)]
    pub is_xa: bool,
}

// ── Generic helpers ───────────────────────────────────────────────────────────

fn collect_entries<T: ISO9660Reader>(fs: &ISO9660<T>, dir_path: &str, ns: NameSpace, show_forks: bool) -> Result<Vec<DiscEntry>, String> {
    let dir = match fs.open_view(dir_path, ns).map_err(|e| format!("Path error: {e}"))? {
        Some(DirectoryEntry::Directory(d)) => d,
        Some(_) => return Err(format!("{dir_path} is not a directory")),
        None => return Err(format!("Directory not found: {dir_path}")),
    };

    let mut seen = std::collections::HashSet::new();
    let mut entries: Vec<DiscEntry> = Vec::new();
    // A file too large for one extent repeats its directory record, flagged
    // "more to follow" on all but the last. While that is open, this holds the
    // file being continued and where it was listed (None if it was skipped).
    let mut continued: Option<(String, u16, bool, Option<usize>)> = None;
    let mut damage = None;
    for item in dir.contents() {
        let item = match item {
            Ok(item) => item,
            Err(e) => { damage.get_or_insert(format!("Read error: {e}")); continue; }
        };
        let mut name = item.identifier().to_string();
        let open = continued.take();
        if matches!(name.as_str(), "\0" | "\x01" | "." | "..") { continue; }

        let header = item.header();
        if let DirectoryEntry::File(f) = &item {
            let associated = header.file_flags.bits() & 0x04 != 0;
            let same = open.filter(|(id, version, assoc, _)| *id == name && *version == f.version && *assoc == associated);
            let index = match same {
                Some((.., index)) => {
                    if let Some(i) = index {
                        let (size, is_xa) = xa_aware_size(f);
                        entries[i].size += size;
                        entries[i].size_bytes += size;
                        entries[i].is_xa |= is_xa;
                    }
                    if header.file_flags.bits() & 0x80 != 0 {
                        continued = Some((name, f.version, associated, index));
                    }
                    continue;
                }
                None => {
                    let listed = if associated { format!("{name}.[R]") } else { name.clone() };
                    let skipped = (associated && !show_forks) || seen.contains(&(listed, header.extent_loc));
                    (!skipped).then_some(entries.len())
                }
            };
            if header.file_flags.bits() & 0x80 != 0 {
                continued = Some((name.clone(), f.version, associated, index));
            }
        }
        // ISO9660 "associated files" (flag bit 2) are Apple/Mac hybrid resource forks
        // stored under the same name as their data fork. By default we hide them
        // (the data fork is the real file, and it avoids confusing same-name
        // duplicates); when the user opts in, list them with a ".[R]" suffix to
        // disambiguate — matching IsoBuster's "List Resource Forks as separate files".
        let is_assoc = header.file_flags.bits() & 0x04 != 0;
        if is_assoc {
            if !show_forks { continue; }
            name.push_str(".[R]");
        }
        let lba = header.extent_loc;

        let (is_dir, size, is_xa, modified) = match &item {
            DirectoryEntry::Directory(d) => {
                let t = d.time();
                (true, 0u64, false, format!("{}-{:02}-{:02} {:02}:{:02}:{:02}",
                    t.year(), t.month() as u8, t.day(), t.hour(), t.minute(), t.second()))
            }
            DirectoryEntry::File(f) => {
                let t = f.time();
                // Report the size as extracted: a CD-ROM XA streaming file carries
                // more per sector than the logical directory size implies. `is_xa`
                // tells the UI to offer the "as XA" extraction for this entry.
                let (size, is_xa) = xa_aware_size(f);
                (false, size, is_xa, format!("{}-{:02}-{:02} {:02}:{:02}:{:02}",
                    t.year(), t.month() as u8, t.day(), t.hour(), t.minute(), t.second()))
            }
        };
        if !seen.insert((name.clone(), lba)) { continue; }
        entries.push(DiscEntry { name, is_dir, lba, size, size_bytes: size, modified, deleted: false, is_xa });
    }
    match damage {
        Some(e) if entries.is_empty() => Err(e),
        Some(e) => { listing::damaged(e); Ok(entries) }
        None => Ok(entries),
    }
}

// Resolve a ".[R]" path to its ISO9660 associated-file (resource fork) record.
// `base_path` is the path with the ".[R]" suffix already stripped. open_view can't
// be used because it resolves to the data fork; we iterate the parent directory and
// pick the record with the associated-file flag set.
fn open_resource_fork<T: ISO9660Reader>(fs: &ISO9660<T>, base_path: &str, ns: NameSpace) -> Result<iso9660::ISOFile<T>, String> {
    let (dir_path, fname) = match base_path.rsplit_once('/') {
        Some((d, n)) => (if d.is_empty() { "/" } else { d }, n),
        None => ("/", base_path),
    };
    let dir = match fs.open_view(dir_path, ns).map_err(|e| format!("Path error: {e}"))? {
        Some(DirectoryEntry::Directory(d)) => d,
        _ => return Err(format!("Directory not found: {dir_path}")),
    };
    for item in dir.contents() {
        let Ok(item) = item else { continue };
        if item.header().file_flags.bits() & 0x04 == 0 { continue; }
        if !item.identifier().eq_ignore_ascii_case(fname) { continue; }
        if let DirectoryEntry::File(f) = item { return Ok(f); }
    }
    Err(format!("Resource fork not found: {fname}"))
}

// When set, file extraction also writes an AppleDouble sidecar for any file that
// has a Mac resource fork. Set by the save commands (the only callers of
// extract_file_from_fs), so there's no stale-state risk across the thread pool.
thread_local! { static APPLE_DOUBLE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) }; }

// How to extract CD-ROM XA (Mode 2) streaming files. Default (false) is the file's
// actual content: the user-data field of each sector. When true we keep a flat 2336
// bytes/sector — subheader + user data + EDC.
//
// This is a CD-ROM XA property, not a PlayStation one: XA originates in the Green
// Book and the same files appear on CD-i, Video CD and Saturn discs. The subheader
// matters because XA-ADPCM audio interleaves several streams in one file, told apart
// only by the subheader's channel byte, with sample rate and stereo/bit-depth in the
// coding byte. Strip it and the audio can't be demuxed or decoded. Video and data
// files carry no such state, so for them the user data alone is the file.
//
// It can't be inferred cheaply: CTR's TEST.STR opens with a Form 1 real-time sector
// carrying no audio flag and only turns out to contain audio deeper in, so a
// first-sector test picks the wrong mode. Hence a user preference.
//
// Chosen per extraction rather than globally — it's a property of what you want out
// of one file, not a standing preference (IsoBuster likewise puts it on the extract
// menu, as "Extract XA"). Set by save_file/save_directory for the duration of the
// synchronous call, exactly like APPLE_DOUBLE. A stray value can't leak anywhere
// meaningful because every extraction entry point sets it explicitly and the size
// column no longer reads it.
// 0 = file content (per-sector user data), 1 = keep subheader (flat 2336),
// 2 = raw whole sectors (flat 2352, what a Windows CD driver returns for Form 2).
thread_local! { static XA_MODE: std::cell::Cell<u8> = const { std::cell::Cell::new(0) }; }

const XA_CONTENT: u8 = 0;
const XA_SUBHEADER: u8 = 1;
const XA_RAW: u8 = 2;

fn xa_mode() -> u8 {
    XA_MODE.with(|c| c.get())
}

// User-data length of one Mode 2 sector, from its subheader submode byte.
// Form 2 (submode bit 0x20) carries 2324 bytes; Form 1 carries 2048, with the
// remainder given over to EDC and 268 bytes of ECC parity. A single file can mix
// both — real CD-i/VCD discs do — so this must be decided per sector, never once
// per file.
const fn xa_user_data_len(submode: u8) -> usize {
    if submode & 0x20 != 0 { 2324 } else { 2048 }
}

// Build an AppleDouble container (the format macOS writes as `._NAME` on non-HFS
// volumes): a header + a Finder Info entry + the resource fork.
fn build_appledouble(rsrc: &[u8]) -> Vec<u8> {
    let mut v = Vec::with_capacity(82 + rsrc.len());
    v.extend_from_slice(&0x0005_1607u32.to_be_bytes()); // magic
    v.extend_from_slice(&0x0002_0000u32.to_be_bytes()); // version 2
    v.extend_from_slice(&[0u8; 16]);                    // home filesystem (unused)
    v.extend_from_slice(&2u16.to_be_bytes());           // entry count
    let finfo_off: u32 = 50; // header(26) + 2 descriptors(24)
    let rsrc_off: u32 = finfo_off + 32;
    v.extend_from_slice(&9u32.to_be_bytes());           // entry 9 = Finder Info
    v.extend_from_slice(&finfo_off.to_be_bytes());
    v.extend_from_slice(&32u32.to_be_bytes());
    v.extend_from_slice(&2u32.to_be_bytes());           // entry 2 = Resource Fork
    v.extend_from_slice(&rsrc_off.to_be_bytes());
    v.extend_from_slice(&(rsrc.len() as u32).to_be_bytes());
    v.extend_from_slice(&[0u8; 32]);                    // Finder Info (empty)
    v.extend_from_slice(rsrc);
    v
}

// If `file_path` has a resource fork, write `._NAME` next to its extracted data fork.
fn write_appledouble_sidecar<T: ISO9660Reader>(fs: &ISO9660<T>, file_path: &str, dest_path: &str, ns: NameSpace) -> Result<(), String> {
    if open_resource_fork(fs, file_path, ns).is_err() { return Ok(()); }
    let mut buf = Vec::new();
    copy_file_from_fs(fs, &format!("{file_path}.[R]"), &mut buf, ns).map_err(|e| format!("Resource fork: {e}"))?;
    let dest = Path::new(dest_path);
    let Some(name) = dest.file_name().map(|n| n.to_string_lossy().into_owned()) else { return Ok(()) };
    let sidecar = dest.with_file_name(format!("._{name}"));
    entry_tools::write_to_path(&sidecar.to_string_lossy(), |out| {
        out.write_all(&build_appledouble(&buf)).map_err(|e| format!("Write error: {e}"))
    })
}

fn extract_file_from_fs<T: ISO9660Reader>(fs: &ISO9660<T>, file_path: &str, dest_path: &str, ns: NameSpace) -> Result<(), String> {
    entry_tools::write_to_path(dest_path, |out| copy_file_from_fs(fs, file_path, out, ns))?;
    if !file_path.ends_with(".[R]") && APPLE_DOUBLE.with(|c| c.get()) {
        write_appledouble_sidecar(fs, file_path, dest_path, ns)?;
    }
    Ok(())
}

fn copy_file_from_fs<T: ISO9660Reader>(fs: &ISO9660<T>, file_path: &str, dest: &mut dyn Write, ns: NameSpace) -> Result<(), String> {
    // Large files span several extents, and an extent can open with an extended
    // attribute record or be interleaved with another file. The ranges account
    // for all three.
    let (entry, location) = entry_tools::iso_resolve(fs, file_path, ns)?;
    let DirectoryEntry::File(iso_file) = entry else {
        return Err(format!("{file_path} is not a file"));
    };
    let Some(first) = location.ranges.first() else { return Ok(()) }; // empty file
    // On a raw CD-ROM (Mode 2 / 2352-byte sectors), CD-ROM XA streaming files
    // (audio/video — PSX .XA / .STR, VCD .DAT, CD Extra MPEG, etc.) carry more
    // content per sector than the 2048 the directory record implies; the logical
    // view would truncate ~12% of every Form 2 sector. Classify from the first
    // sector's subheader submode: bit 6 (0x40) = real-time, bit 5 (0x20) = Form 2 —
    // either marks a streaming file. Non-raw sources (plain .iso, CHD, …) return 0
    // and fall through to the logical copy.
    //
    // read_raw_sector hands back everything after sync+header, so the returned
    // buffer is [subheader(8)][user data][EDC/ECC], and the submode byte is at
    // offset 2. Form is decided per sector — a file can legitimately mix Form 1
    // and Form 2 sectors — so we slice each sector's own user-data field rather
    // than applying one fixed width to the whole file.
    let mut probe = [0u8; 2336];
    let probed = iso_file.read_raw_sector(first.start_lba, &mut probe).unwrap_or(0);
    if probed >= 8 && (probe[2] & 0x60) != 0 {
        let mode = xa_mode();
        let mut sec = [0u8; 2352];
        for lba in location.ranges.iter().flat_map(|r| r.start_lba..=r.end_lba) {
            let n = if mode == XA_RAW {
                iso_file.read_full_sector(lba, &mut sec)
            } else {
                iso_file.read_raw_sector(lba, &mut sec[..2336])
            }
            .map_err(|e| format!("Read error: {e}"))?;
            let required = match mode {
                XA_RAW => 2352,
                XA_SUBHEADER => 2336,
                _ => 8 + xa_user_data_len(sec[2]),
            };
            if n < required { return Err(format!("Read error: incomplete XA sector at LBA {lba}")); }
            let out = match mode {
                // Every byte of the sector, sync and header included.
                XA_RAW => &sec[..n],
                // Subheader + user data + EDC, as PSX tooling expects.
                XA_SUBHEADER => &sec[..n],
                // The file's own content: each sector's user-data field.
                _ => {
                    let end = (8 + xa_user_data_len(sec[2])).min(n);
                    &sec[8..end]
                }
            };
            dest.write_all(out).map_err(|e| format!("Write error: {e}"))?;
        }
    } else {
        for range in &location.ranges {
            let mut reader = iso_file.read_extent(range.start_lba, range.byte_len(2048));
            io::copy(&mut reader, dest).map_err(|e| format!("Read error: {e}"))?;
        }
    }

    Ok(())
}

// Size a file as it will actually be extracted: a raw CD-ROM XA streaming file
// (real-time or Form 2) carries more per sector than the 2048 the directory record
// reports. Returns the adjusted size (or logical, for plain / non-raw files).
//
// This runs once per file for every directory listing, so it reads only the first
// sector and assumes the rest share its form. Scanning every subheader would make
// listing a large VCD track cost hundreds of megabytes of reads, which isn't worth
// it for a size column; extraction itself is always per-sector exact.
//
// Consequences, measured on real discs. In subheader mode the width is a flat 2336
// so the figure is always exact. In content mode it is exact for a uniform file, and
// for a mixed-form file it can err either way: a Form-2-first file (CD-i CONTROLS.RTF)
// reads high because some sectors turn out to be 2048, while a Form-1-first file —
// which is every PSX .STR seen so far, they all open 0x48 — reads low because later
// sectors turn out to be 2324. Carmageddon's LOSE.STR shows 1,177,600 and extracts
// 1,197,196.
fn xa_aware_size<T: ISO9660Reader>(f: &iso9660::ISOFile<T>) -> (u64, bool) {
    let logical = f.size() as u64;
    let mut probe = [0u8; 2336];
    let raw = f.read_raw_sector(f.data_lba(), &mut probe).unwrap_or(0) >= 8;
    if raw && (probe[2] & 0x60) != 0 {
        (logical.div_ceil(2048) * xa_user_data_len(probe[2]) as u64, true)
    } else {
        (logical, false)
    }
}

// ── Directory extraction ─────────────────────────────────────────────────────
//
// Extraction isn't centralised — each filesystem has its own extract_directory
// that recurses opaquely — so we drive a single generic walker over a uniform
// list/extract interface. The filesystem is opened once; we enumerate the tree
// (building the directory skeleton and a flat file list), then extract
// file-by-file, checking a cancellation flag between files. Standard
// filesystems all expose list_directory/extract_file, so adapting them is a
// one-liner. Special views (Wii U SI/GM partitions, El Torito, Path Table,
// WBFS, on-disk folders) keep their existing wholesale extraction path.

// Sanitize one path component before it becomes a name on the *host* filesystem.
// Disc images can carry names that are illegal/reserved on the host (Windows
// especially) or that would escape the destination directory. We scrub these for
// the destination only — the internal path used to read back from the image keeps
// the original name. Because every separator is stripped, a crafted name can never
// traverse out of the chosen folder (no "..", no embedded "/" or "\", no absolute
// or drive-relative path).
fn sanitize_component(name: &str) -> String {
    let mut out: String = name
        .chars()
        .map(|c| match c {
            // Illegal on Windows + both path separators (traversal guard).
            '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*' => '_',
            c if (c as u32) < 0x20 => '_',
            c => c,
        })
        .collect();

    // Windows silently drops trailing dots/spaces, which would desync the name.
    let trimmed_len = out.trim_end_matches(|c| c == ' ' || c == '.').len();
    out.truncate(trimmed_len);

    // Windows reserved device names (with or without an extension), e.g. CON.txt.
    const RESERVED: [&str; 22] = [
        "CON", "PRN", "AUX", "NUL",
        "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8", "COM9",
        "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
    ];
    let stem = out.split('.').next().unwrap_or("").to_ascii_uppercase();
    if RESERVED.contains(&stem.as_str()) {
        out.insert(0, '_');
    }

    // Never yield an empty component or a pure-dot one ("", ".", "..").
    if out.is_empty() || out.chars().all(|c| c == '.') {
        return "_".to_string();
    }
    out
}

// Sanitize only the final component of a destination path. That last segment is
// the disc-derived file/folder name (built frontend-side as `${base}/${name}`);
// the parent directories are the user's chosen location and must be left alone.
fn sanitize_dest_leaf(dest_path: &str) -> String {
    let p = Path::new(dest_path);
    match (p.parent(), p.file_name()) {
        (Some(parent), Some(name)) => {
            let safe = sanitize_component(&name.to_string_lossy());
            if parent.as_os_str().is_empty() {
                safe
            } else {
                parent.join(safe).to_string_lossy().into_owned()
            }
        }
        _ => dest_path.to_string(),
    }
}

pub struct ExtractCancelState(pub Arc<std::sync::atomic::AtomicBool>);

#[tauri::command]
fn extract_cancel(cancel_state: tauri::State<'_, ExtractCancelState>) {
    cancel_state.0.store(true, std::sync::atomic::Ordering::SeqCst);
}

// Uniform interface so one walker can drive every filesystem.
trait ExtractFs {
    fn ls(&mut self, path: &str) -> Result<Vec<DiscEntry>, String>;
    fn get(&mut self, path: &str, dest: &str) -> Result<(), String>;
}

macro_rules! impl_extract_fs {
    ($ty:ty) => {
        impl ExtractFs for $ty {
            fn ls(&mut self, path: &str) -> Result<Vec<DiscEntry>, String> { self.list_directory(path) }
            fn get(&mut self, path: &str, dest: &str) -> Result<(), String> { self.extract_file(path, dest) }
        }
    };
    ($ty:ty, $($gen:tt)+) => {
        impl<$($gen)+> ExtractFs for $ty {
            fn ls(&mut self, path: &str) -> Result<Vec<DiscEntry>, String> { self.list_directory(path) }
            fn get(&mut self, path: &str, dest: &str) -> Result<(), String> { self.extract_file(path, dest) }
        }
    };
}
impl_extract_fs!(udf_filesystem::UdfFs);
impl_extract_fs!(hfs_filesystem::HfsFs);
impl_extract_fs!(cdi_filesystem::CdiFs);
impl_extract_fs!(pce_filesystem::PceFs);
impl_extract_fs!(gcm_filesystem::GcmFs<F>, F: Read + Seek);
impl_extract_fs!(threedo_filesystem::ThreeDOFs<F>, F: Read + Seek);
impl_extract_fs!(xdvdfs_filesystem::XDVDFSFs<F>, F: Read + Seek);
impl_extract_fs!(fatx_filesystem::FatxFs<F>, F: Read + Seek);
impl_extract_fs!(fat_filesystem::FatFs<F>, F: Read + Seek);

// Adapter so the ISO 9660 reader (different API, namespace-aware) plugs into the
// same walker.
struct IsoExtract<'a, T: ISO9660Reader> {
    fs: &'a ISO9660<T>,
    ns: NameSpace,
}
impl<'a, T: ISO9660Reader> ExtractFs for IsoExtract<'a, T> {
    fn ls(&mut self, path: &str) -> Result<Vec<DiscEntry>, String> { collect_entries(self.fs, path, self.ns, false) }
    fn get(&mut self, path: &str, dest: &str) -> Result<(), String> { extract_file_from_fs(self.fs, path, dest, self.ns) }
}

struct ExtractItem {
    src: String,
    dest: PathBuf,
    modified: String,
}

fn enumerate_tree<F: ExtractFs>(
    fs: &mut F,
    job: &mut ExtractJob,
    src_dir: &str,
    dest_root: &Path,
    dirs: &mut Vec<(PathBuf, String)>,
    files: &mut Vec<ExtractItem>,
    parents: &mut Vec<u32>,
) -> Result<(), String> {
    job.check_cancelled()?;
    let depth = parents.len();
    if depth > 128 {
        job.fail(src_dir, "Folders are nested too deeply".to_string());
        return Ok(());
    }
    let base = src_dir.trim_end_matches('/');
    let (entries, damage) = listing::watch(|| fs.ls(src_dir));
    if let Some(e) = damage {
        job.fail(src_dir, format!("Part of this folder could not be read: {e}"));
    }
    let entries = match entries {
        Ok(entries) => entries,
        // Only the folder the user asked for has to be readable.
        Err(e) if depth > 0 => {
            job.fail(src_dir, e);
            return Ok(());
        }
        Err(e) => return Err(e),
    };
    extraction_paths::validate_names(entries.iter()
        .filter(|e| !matches!(e.name.as_str(), "" | "." | ".."))
        .map(|e| e.name.as_str()))?;
    for e in entries {
        if matches!(e.name.as_str(), "" | "." | "..") { continue; }
        let child_src = format!("{base}/{}", e.name);
        let child_dest = dest_root.join(sanitize_component(&e.name));
        if e.is_dir {
            // Damage, or a copy-protection trick. Following it would copy the
            // same files again at every level. 0 means the format has no LBA.
            if e.lba != 0 && parents.contains(&e.lba) {
                job.fail(&child_src, "This folder leads back to one it is inside".to_string());
                continue;
            }
            dirs.push((child_dest.clone(), e.modified));
            parents.push(e.lba);
            enumerate_tree(fs, job, &child_src, &child_dest, dirs, files, parents)?;
            parents.pop();
        } else {
            files.push(ExtractItem { src: child_src, dest: child_dest, modified: e.modified });
        }
    }
    Ok(())
}

fn extract_dir_tree<F: ExtractFs>(
    mut fs: F,
    job: &mut ExtractJob,
    src_dir: &str,
    dest_path: &str,
) -> Result<(), String> {
    let dest_root = PathBuf::from(dest_path);
    std::fs::create_dir_all(&dest_root).map_err(|e| format!("Cannot create directory: {e}"))?;

    let mut dirs = Vec::new();
    let mut files = Vec::new();
    enumerate_tree(&mut fs, job, src_dir, &dest_root, &mut dirs, &mut files, &mut Vec::new())?;

    // Recreate the directory skeleton first so empty directories survive.
    for (d, _) in &dirs {
        std::fs::create_dir_all(d).map_err(|e| format!("Cannot create {d:?}: {e}"))?;
    }

    for f in &files {
        if let Some(parent) = f.dest.parent() { let _ = std::fs::create_dir_all(parent); }
        if job.file(&f.src, || fs.get(&f.src, &f.dest.to_string_lossy()))? {
            apply_entry_mtime(&f.dest, &f.modified);
        }
    }
    // Directory mtimes last (deepest first) — file writes above would bump them.
    for (d, modified) in dirs.iter().rev() {
        apply_entry_mtime(d, modified);
    }
    Ok(())
}

// Route a directory extraction through the walker. `$fs` is the opened
// filesystem (consumed by value); `$job` carries cancellation and failures.
macro_rules! extract_tree {
    ($job:expr, $fs:expr, $src:expr, $dest:expr) => {
        extract_dir_tree($fs, $job, $src, $dest)
    };
}

// ---------------------------------------------------------------------------
// El Torito (bootable CD-ROM) and ISO 9660 Path Table support.
//
// Both read base ISO 9660 logical sectors, so they operate on a `DataTrack`
// describing where/how user data is laid out. This unifies the in_bin track
// path (CUE/BIN, raw 2352-byte sectors, descrambled CD-i, etc.) and plain
// 2048-byte .iso images (expressed as a trivial single track).
// ---------------------------------------------------------------------------

// A DataTrack view of a plain image file (2048- or 2352-byte sectors).
fn raw_data_track(path: &Path) -> DataTrack {
    let user_data_offset = detect_raw_sector_offset(path).unwrap_or(0);
    let stride = if user_data_offset > 0 { RAW_SECTOR_SIZE } else { 2048 };
    let sector_count = fs::metadata(path).map(|m| m.len() / stride).unwrap_or(0);
    DataTrack { bin_path: path.to_path_buf(), track_offset: 0, user_data_offset, stride, lba_offset: 0, descramble: false, form2_edc_reserved: false, sector_count }
}

// Read one 2048-byte logical sector at volume `lba` from an open track file.
fn read_track_logical(f: &mut File, track: &DataTrack, lba: u64) -> Option<[u8; 2048]> {
    let adj = if lba >= track.lba_offset { lba - track.lba_offset } else { lba };
    if track.descramble {
        let pos = track.track_offset + adj * track.stride;
        f.seek(SeekFrom::Start(pos)).ok()?;
        let mut sector = [0u8; 2352];
        f.read_exact(&mut sector).ok()?;
        let table = cdi_filesystem::scramble_table();
        for i in 12..2352usize { sector[i] ^= table[i - 12]; }
        let start = track.user_data_offset as usize;
        let mut buf = [0u8; 2048];
        buf.copy_from_slice(&sector[start..start + 2048]);
        Some(buf)
    } else {
        let pos = track.track_offset + adj * track.stride + track.user_data_offset;
        f.seek(SeekFrom::Start(pos)).ok()?;
        let mut buf = [0u8; 2048];
        f.read_exact(&mut buf).ok()?;
        Some(buf)
    }
}

struct ElToritoImage {
    name: String,
    lba: u32,   // load RBA (2048-byte logical block)
    size: u32,  // bytes
}

fn el_torito_media_name(media: u8) -> &'static str {
    match media & 0x0f {
        0 => "No Emulation",
        1 => "1.2MB Diskette",
        2 => "1.44MB Diskette",
        3 => "2.88MB Diskette",
        4 => "Hard Disk",
        _ => "Unknown",
    }
}

// Parse one 32-byte El Torito boot entry into an image descriptor.
fn parse_el_torito_entry(e: &[u8], label: &str, idx: usize) -> Option<ElToritoImage> {
    if e.len() < 12 { return None; }
    let media = e[1] & 0x0f;
    let sector_count = u16::from_le_bytes([e[6], e[7]]) as u32;
    let load_rba = read_u32_le(e, 8);
    if load_rba == 0 { return None; }
    // Sector count is in 512-byte virtual sectors; floppy emulation reports the
    // fixed medium size.
    let size = match media {
        1 => 1_228_800,
        2 => 1_474_560,
        3 => 2_949_120,
        _ => sector_count.max(1) * 512,
    };
    Some(ElToritoImage {
        name: format!("{} Boot {} ({}).img", label, idx, el_torito_media_name(media)),
        lba: load_rba,
        size,
    })
}

fn parse_el_torito(f: &mut File, track: &DataTrack) -> Result<Vec<ElToritoImage>, String> {
    // Locate the El Torito boot record descriptor and read the boot catalog
    // pointer (absolute LBA) at BP 72-75 (offset 71).
    let mut catalog_lba = None;
    for lba in 17u64..32 {
        let Some(d) = read_track_logical(f, track, lba) else { break };
        if d[0] == 0xFF { break; }
        if d[0] == 0x00 && &d[1..6] == b"CD001" && d[7..39].starts_with(b"EL TORITO SPECIFICATION") {
            catalog_lba = Some(read_u32_le(&d, 71));
            break;
        }
    }
    let catalog_lba = catalog_lba.ok_or("No El Torito boot record found")?;
    let cat = read_track_logical(f, track, catalog_lba as u64)
        .ok_or("Cannot read El Torito boot catalog")?;

    let mut images = Vec::new();
    let mut n = 1;
    // Validation entry occupies cat[0..32]; the initial/default entry follows.
    if let Some(img) = parse_el_torito_entry(&cat[32..64], "Default", n) {
        images.push(img);
        n += 1;
    }
    // Optional section headers (0x90 = more follow, 0x91 = final) each precede a
    // run of section entries.
    let mut off = 64;
    while off + 32 <= cat.len() {
        let hdr = &cat[off..off + 32];
        if hdr[0] != 0x90 && hdr[0] != 0x91 { break; }
        let count = u16::from_le_bytes([hdr[2], hdr[3]]) as usize;
        let last = hdr[0] == 0x91;
        off += 32;
        for _ in 0..count {
            if off + 32 > cat.len() { break; }
            if let Some(img) = parse_el_torito_entry(&cat[off..off + 32], "Section", n) {
                images.push(img);
                n += 1;
            }
            off += 32;
        }
        if last { break; }
    }

    if images.is_empty() {
        return Err("El Torito catalog contains no boot images".to_string());
    }
    Ok(images)
}

fn el_torito_list(track: &DataTrack, dir_path: &str) -> Result<Vec<DiscEntry>, String> {
    if dir_path.trim_matches('/') != "" {
        return Ok(Vec::new()); // boot images are a flat list at the root
    }
    let mut f = File::open(&track.bin_path).map_err(|e| format!("Cannot open: {e}"))?;
    let images = parse_el_torito(&mut f, track)?;
    Ok(images.into_iter().map(|img| DiscEntry {
        is_xa: false,
        deleted: false,
        name: img.name, is_dir: false, lba: img.lba, size: img.size.into(), size_bytes: img.size.into(), modified: String::new(),
    }).collect())
}

fn el_torito_extract(track: &DataTrack, file_path: &str, dest_path: &str) -> Result<(), String> {
    entry_tools::write_to_path(dest_path, |out| el_torito_extract_to(track, file_path, out))
}

fn el_torito_extract_to(track: &DataTrack, file_path: &str, out: &mut dyn Write) -> Result<(), String> {
    let name = file_path.trim_start_matches('/');
    let mut f = File::open(&track.bin_path).map_err(|e| format!("Cannot open: {e}"))?;
    let images = parse_el_torito(&mut f, track)?;
    let img = images.into_iter().find(|i| i.name == name)
        .ok_or_else(|| format!("Boot image not found: {name}"))?;
    let mut remaining = img.size as usize;
    let mut lba = img.lba as u64;
    while remaining > 0 {
        let sector = read_track_logical(&mut f, track, lba)
            .ok_or("Read error while extracting boot image")?;
        let take = remaining.min(2048);
        out.write_all(&sector[..take]).map_err(|e| format!("Write error: {e}"))?;
        remaining -= take;
        lba += 1;
    }
    Ok(())
}

// Extract every El Torito boot image into `dest_dir`.
fn el_torito_extract_dir(track: &DataTrack, dest_dir: &str, job: &mut ExtractJob) -> Result<(), String> {
    let mut f = File::open(&track.bin_path).map_err(|e| format!("Cannot open: {e}"))?;
    let images = parse_el_torito(&mut f, track)?;
    fs::create_dir_all(dest_dir).map_err(|e| format!("Cannot create dir: {e}"))?;
    for img in &images {
        let dest = Path::new(dest_dir).join(&img.name);
        job.file(&img.name, || el_torito_extract(track, &img.name, &dest.to_string_lossy()))?;
    }
    Ok(())
}

// Room for all 65,535 folders a path table can number, at the longest names.
const MAX_PATH_TABLE_SECTORS: u64 = 8448;

// Reconstruct directory full paths from the ISO 9660 Type-L Path Table. Returns
// (full_path, extent_lba) for every directory, root first.
fn parse_path_table(f: &mut File, track: &DataTrack) -> Result<Vec<(String, u32)>, String> {
    let pvd = read_track_logical(f, track, 16).ok_or("No primary volume descriptor")?;
    let pt_size = read_u32_le(&pvd, 132) as usize;      // BP 133-140 (both-endian), LE half
    let pt_lba = read_u32_le(&pvd, 140);                // BP 141-144 (LE)
    if pt_size == 0 { return Ok(Vec::new()); }

    let n_sectors = pt_size.div_ceil(2048) as u64;
    let mut data = Vec::new();
    for i in 0..n_sectors.min(MAX_PATH_TABLE_SECTORS) {
        match read_track_logical(f, track, pt_lba as u64 + i) {
            Some(s) => data.extend_from_slice(&s),
            None if i == 0 => return Err("Cannot read path table".into()),
            None => break,
        }
    }
    if data.len() < pt_size { listing::damaged("The path table is cut short"); }
    data.truncate(pt_size);

    // Path table records are 1-indexed; index 1 is the root.
    let mut names: Vec<String> = vec![String::new(), "/".to_string()];
    let mut parents: Vec<u16> = vec![0, 1];
    let mut extents: Vec<u32> = vec![0, read_u32_le(&pvd, 158)];

    let mut p = 0;
    let mut first = true;
    while p + 8 <= data.len() {
        let len_di = data[p] as usize;
        if len_di == 0 { break; }
        let extent = read_u32_le(&data, p + 2);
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
    for idx in 1..names.len() {
        let mut parts: Vec<&str> = Vec::new();
        let mut cur = idx;
        while cur > 1 {
            parts.push(&names[cur]);
            cur = parents[cur] as usize;
            // Damaged parents can form a loop, or name a folder that isn't there.
            if cur == 0 || cur >= names.len() || parts.len() > 128 {
                listing::damaged("The path table is damaged");
                break;
            }
        }
        parts.reverse();
        let full = if parts.is_empty() { "/".to_string() } else { format!("/{}", parts.join("/")) };
        out.push((full, extents[idx]));
    }
    Ok(out)
}

fn path_table_list(track: &DataTrack, dir_path: &str) -> Result<Vec<DiscEntry>, String> {
    if dir_path.trim_matches('/') != "" {
        return Ok(Vec::new()); // flat diagnostic listing presented at the root
    }
    let mut f = File::open(&track.bin_path).map_err(|e| format!("Cannot open: {e}"))?;
    let dirs = parse_path_table(&mut f, track)?;
    Ok(dirs.into_iter().map(|(path, lba)| DiscEntry {
        is_xa: false,
        deleted: false,
        name: path, is_dir: true, lba, size: 0, size_bytes: 0, modified: String::new(),
    }).collect())
}

macro_rules! with_fs {
    ($image_path:expr, $fs:ident, $body:expr) => {{
        let path: &str = $image_path.as_ref();
        let lower = path.to_lowercase();
        if lower.ends_with(".cue") {
            let $fs = open_iso_image(path, &parse_track(path)?)?;
            $body
        } else if lower.ends_with(".mds") {
            let track = parse_mds_for_data_track(Path::new(path))?;
            let $fs = open_iso_fs(&track)?;
            $body
        } else if lower.ends_with(".cso") || lower.ends_with(".ciso") || lower.ends_with(".zso") {
            let $fs = open_cso_fs(Path::new(path))?;
            $body
        } else if lower.ends_with(".ecm") {
            let $fs = open_ecm_fs(Path::new(path))?;
            $body
        } else {
            let file = File::open(path).map_err(|e| format!("Cannot open file: {e}"))?;
            let $fs = ISO9660::new(file).map_err(|e| format!("Invalid disc image: {e}"))?;
            $body
        }
    }};
}

// Dispatch WBFS to GcmFs, transparently decrypting Wii partitions when needed.
// Try Wii encrypted partition first (self-identifies via partition table at 0x40000),
// fall back to plain GcmFs for GameCube discs that have the DVD magic directly visible.
// GCZ decompresses to a plain GameCube/Wii image, so it needs the same
// Wii-partition-then-GameCube fallback as WBFS.
// WIA/RVZ holds either a GameCube image, read straight through, or a Wii one,
// whose partitions are stored already decrypted and hash-free — so the game
// partition goes to GcmFs directly, with no key and no re-encryption.
//
// The largest partition is the game; the others are the update and channel
// partitions, which carry no title. Partitions are tried largest first and the
// first that opens wins.
macro_rules! with_wia_gcm {
    ($path:expr, $fs:ident, $body:expr) => {{
        let path__ = $path;
        let mut order__: Vec<(u64, usize)> = wia_reader::WiaReader::open(path__)
            .map(|r| (0..r.partition_count()).map(|i| (r.partition_len(i), i)).collect())
            .unwrap_or_default();
        order__.sort_by(|a, b| b.0.cmp(&a.0));

        let mut wii__ = None;
        for (_, i) in order__ {
            let opened__ = wia_reader::WiaReader::open(path__)
                .map(|r| wia_reader::WiaPartitionReader::new(r, i))
                .and_then(|p| gcm_filesystem::GcmFs::new(p, 0));
            if let Ok(fs__) = opened__ {
                wii__ = Some(fs__);
                break;
            }
        }

        #[allow(unused_mut)]
        if let Some(mut $fs) = wii__ {
            $body
        } else {
            let rdr__ = wia_reader::WiaReader::open(path__)?;
            #[allow(unused_mut)]
            let mut $fs = gcm_filesystem::GcmFs::new(rdr__, 0)?;
            $body
        }
    }};
}

macro_rules! with_gcz_gcm {
    ($path:expr, $fs:ident, $body:expr) => {{
        let path__ = $path;
        let wii_result__ = gcz_reader::GczReader::open(path__)
            .and_then(|r| wii_partition::WiiPartReader::open(r))
            .and_then(|p| gcm_filesystem::GcmFs::new(p, 0));
        #[allow(unused_mut)]
        if let Ok(mut $fs) = wii_result__ {
            $body
        } else {
            let rdr__ = gcz_reader::GczReader::open(path__)?;
            #[allow(unused_mut)]
            let mut $fs = gcm_filesystem::GcmFs::new(rdr__, 0)?;
            $body
        }
    }};
}

macro_rules! with_wbfs_gcm {
    ($path:expr, $fs:ident, $body:expr) => {{
        let path__ = $path;
        let wii_result__ = wbfs_reader::WbfsReader::open(path__)
            .and_then(|r| wii_partition::WiiPartReader::open(r))
            .and_then(|p| gcm_filesystem::GcmFs::new(p, 0));
        // `mut` is required by some expansions (e.g. extract_directory) but not
        // others (list_directory); silence the spurious unused_mut per call site.
        #[allow(unused_mut)]
        if let Ok(mut $fs) = wii_result__ {
            $body
        } else {
            let rdr__ = wbfs_reader::WbfsReader::open(path__)?;
            #[allow(unused_mut)]
            let mut $fs = gcm_filesystem::GcmFs::new(rdr__, 0)?;
            $body
        }
    }};
}

// ── Tauri commands ────────────────────────────────────────────────────────────

fn open_udf_fs(track: &DataTrack) -> Result<udf_filesystem::UdfFs, String> {
    let bin = File::open(&track.bin_path).map_err(|e| format!("Cannot open: {e}"))?;
    udf_filesystem::UdfFs::new(bin, track.track_offset, track.user_data_offset)
}

fn open_hfs_fs(track: &DataTrack) -> Result<hfs_filesystem::HfsFs, String> {
    let bin = File::open(&track.bin_path).map_err(|e| format!("Cannot open: {e}"))?;
    hfs_filesystem::HfsFs::new(bin, track.track_offset, track.user_data_offset)
}

fn open_cdi_fs(track: &DataTrack) -> Result<cdi_filesystem::CdiFs, String> {
    let bin = File::open(&track.bin_path).map_err(|e| format!("Cannot open: {e}"))?;
    cdi_filesystem::CdiFs::new(bin, track.track_offset, track.user_data_offset, track.lba_offset, track.descramble)
}

fn open_pce_fs(track: &DataTrack) -> Result<pce_filesystem::PceFs, String> {
    let bin = File::open(&track.bin_path).map_err(|e| format!("Cannot open: {e}"))?;
    pce_filesystem::PceFs::new(bin, track.track_offset, track.user_data_offset)
}

fn open_threedo_fs(track: &DataTrack) -> Result<threedo_filesystem::ThreeDOFs<File>, String> {
    let bin = File::open(&track.bin_path).map_err(|e| format!("Cannot open: {e}"))?;
    let stride = threedo_filesystem::default_stride(track.user_data_offset);
    threedo_filesystem::ThreeDOFs::new(bin, track.track_offset, track.user_data_offset, stride)
}

fn open_threedo_chd(path: &Path) -> Result<threedo_filesystem::ThreeDOFs<ChdStream>, String> {
    let chd = open_chd_file(path)?;
    let stride = chd_stride(chd.header().hunk_size() as u64, chd.header().unit_bytes() as u64);
    let mut reader = ChdStream::new(chd);

    let mut track_byte_start = 0u64;
    let mut udo = if stride == 2048 { 0u64 } else { 16u64 };
    if stride != 2048 {
        'probe: for pregap in [0u64, 4, 150] {
            for ud in [16u64, 24] {
                if threedo_filesystem::is_threedo_reader(&mut reader, pregap * stride, ud, stride) {
                    track_byte_start = pregap * stride;
                    udo = ud;
                    break 'probe;
                }
            }
        }
    }

    threedo_filesystem::ThreeDOFs::new(reader, track_byte_start, udo, stride)
}

fn gcm_kind_label(kind: gcm_filesystem::DiscKind) -> String {
    match kind {
        gcm_filesystem::DiscKind::GameCube => "GameCube GCM".to_string(),
        gcm_filesystem::DiscKind::Wii => "Wii GCM".to_string(),
    }
}

fn open_gcm_fs(track: &DataTrack) -> Result<gcm_filesystem::GcmFs<File>, String> {
    let bin = File::open(&track.bin_path).map_err(|e| format!("Cannot open: {e}"))?;
    gcm_filesystem::GcmFs::new(bin, track.track_offset)
}

fn open_gcm_chd(path: &Path) -> Result<gcm_filesystem::GcmFs<ChdStream>, String> {
    let chd = open_chd_file(path)?;
    let reader = ChdStream::new(chd);
    gcm_filesystem::GcmFs::new(reader, 0)
}

fn is_nds_path(lower: &str) -> bool {
    lower.ends_with(".nds") || lower.ends_with(".srl")
}

fn is_zip_path(lower: &str) -> bool {
    lower.ends_with(".zip")
}

/// Every spelling of a tar the wild uses, compressed or not.
fn is_tar_path(lower: &str) -> bool {
    [".tar", ".tgz", ".tar.gz", ".tar.bz2", ".tbz", ".tbz2", ".tar.xz", ".txz", ".tar.zst"]
        .iter()
        .any(|ext| lower.ends_with(ext))
}

fn detect_filesystems_wia(path: &Path) -> Vec<String> {
    let Ok(mut reader) = wia_reader::WiaReader::open(path) else { return vec![] };
    // A Wii image's disc header lives inside a partition, not in the raw data,
    // so probe the largest partition rather than the image itself.
    if reader.partition_count() > 0 {
        let mut order: Vec<(u64, usize)> =
            (0..reader.partition_count()).map(|i| (reader.partition_len(i), i)).collect();
        order.sort_by(|a, b| b.0.cmp(&a.0));
        for (_, i) in order {
            if let Ok(mut p) = wia_reader::WiaReader::open(path)
                .map(|r| wia_reader::WiaPartitionReader::new(r, i))
            {
                if let Some(kind) = gcm_filesystem::detect_gcm_reader(&mut p) {
                    return vec![gcm_kind_label(kind)];
                }
            }
        }
        return vec![];
    }
    match gcm_filesystem::detect_gcm_reader(&mut reader) {
        Some(kind) => vec![gcm_kind_label(kind)],
        None => vec![],
    }
}

fn detect_filesystems_gcz(path: &Path) -> Vec<String> {
    let Ok(mut reader) = gcz_reader::GczReader::open(path) else { return vec![] };
    match gcm_filesystem::detect_gcm_reader(&mut reader) {
        Some(kind) => vec![gcm_kind_label(kind)],
        None => vec![],
    }
}

fn detect_filesystems_wbfs(path: &Path) -> Vec<String> {
    let Ok(mut reader) = wbfs_reader::WbfsReader::open(path) else { return vec![] };
    match gcm_filesystem::detect_gcm_reader(&mut reader) {
        Some(kind) => vec![gcm_kind_label(kind)],
        None => vec![],
    }
}

// ── WUX (Wii U compressed disc image) support ────────────────────────────────
// Wii U game discs (Blu-ray based, 25 GB).  The WuxReader deduplication layer
// maps the WUD logical layout.  The cleartext SI (System Information) partition
// is at logical disc offset 0x28000 and contains title.cert, title.tik,
// title.tmd inside an FST under the "01/" content directory.
//
// Partition layout, key hierarchy, FST section header field order, and NUS
// chunk-IV scheme derived from JNUSLib by Maschell
// (https://github.com/Maschell/JNUSLib), used as reference only.
//
// FST layout (all multi-byte integers big-endian):
//   Header 0x20 bytes: magic "FST\0", offsetFactor (u32), numSections (u32)
//   Section headers (numSections × 0x20): [0x00] offsetSector (1-indexed), [0x04] sizeSector
//     content_base = partition_base + (offsetSector - 1) * 0x8000
//   File entries (entry_count × 0x10), root entry first:
//     [0x00] u8 flags (bit 0 = directory)
//     [0x01-0x03] u24 name_off in string table
//     [0x04-0x07] u32 data_off (file: in offsetFactor units; dir: parent entry idx)
//     [0x08-0x0B] u32 size (file: bytes; dir: next-entry idx = subtree end)
//     [0x0C-0x0D] u16 flags2
//     [0x0E-0x0F] u16 content_idx (section index)
//   String table immediately follows the last file entry.
//
// File disc byte offset = SecHdr[content_idx].base_sectors * sector_size
//                       + data_off * offsetFactor

const WIIU_SI_FST_OFFSET: u64 = 0x28000; // SI FST = SI_BASE + 1 block (0x8000 bytes)
const WIIU_PARTITION_MAGIC: u32 = 0xCC93A4F5;
// Wii U CAT-R (dev/kiosk) common key — used to decrypt the per-title key from a ticket.
const WIIU_DEV_COMMON_KEY: [u8; 16] = [
    0x2f, 0x5c, 0x1b, 0x29, 0x44, 0xe7, 0xfd, 0x6f,
    0xc3, 0x97, 0x96, 0x4b, 0x05, 0x76, 0x91, 0xfa,
];
// Wii U retail common key — used to decrypt the per-title key from a retail ticket.
const WIIU_RETAIL_COMMON_KEY: [u8; 16] = [
    0xd7, 0xb0, 0x04, 0x02, 0x65, 0x9b, 0xa2, 0xab,
    0xd2, 0xcb, 0x0d, 0xb2, 0x7f, 0xa2, 0xb6, 0x56,
];

trait WiiUDisc: Read + Seek + Send {}
impl WiiUDisc for wux_reader::WuxReader {}
impl WiiUDisc for File {}  // .wud is a plain raw disc image

struct WiiUFstEntry {
    flags:       u8,
    name_off:    u32,
    data_off:    u32,
    size:        u32,
    content_idx: u16,
}

struct WiiUFst {
    entries:        Vec<WiiUFstEntry>,
    string_table:   Vec<u8>,
    sec_hdrs:       Vec<(u64, u64)>,  // (offset_sector, size_sector) — 1-indexed sector position
    sector_size:    u64,
    offset_factor:  u64,
    partition_base: u64,              // absolute disc offset of the partition data area start
    // Per-content (by section index) metadata from the TMD. Empty for SI FST / dev discs.
    content_hashed: Vec<bool>,        // true → 0x400-hash-table + 0xFC00-data block layout
    content_iv_idx: Vec<u16>,         // TMD content index, used as the non-hashed CBC initial IV
}

impl WiiUFst {
    fn name(&self, idx: usize) -> &str {
        let off = self.entries[idx].name_off as usize;
        let Some(rest) = self.string_table.get(off..) else {
            listing::damaged("The file table is damaged");
            return "?";
        };
        let end = rest.iter().position(|&b| b == 0).unwrap_or(rest.len());
        std::str::from_utf8(&rest[..end]).unwrap_or("?")
    }

    fn is_dir(&self, idx: usize) -> bool {
        self.entries[idx].flags & 1 != 0
    }

    fn content_base(&self, content_idx: usize) -> u64 {
        let (offset_sector, _) = self.sec_hdrs.get(content_idx).copied().unwrap_or((1, 0));
        self.partition_base + offset_sector.saturating_sub(1) * self.sector_size
    }

    // Whether the content section uses the hashed block layout (0x400 hashes + 0xFC00 data).
    fn content_is_hashed(&self, content_idx: usize) -> bool {
        self.content_hashed.get(content_idx).copied().unwrap_or(false)
    }

    // TMD content index for a section, used as the non-hashed CBC initial IV.
    // Falls back to the section index itself when no TMD metadata is loaded.
    fn content_iv_index(&self, content_idx: usize) -> u16 {
        self.content_iv_idx.get(content_idx).copied().unwrap_or(content_idx as u16)
    }

    fn disc_offset(&self, idx: usize) -> u64 {
        let e = &self.entries[idx];
        self.content_base(e.content_idx as usize) + e.data_off as u64 * self.offset_factor
    }

    // Direct children of the directory at dir_idx.
    fn list_children(&self, dir_idx: usize) -> Vec<usize> {
        let end = self.entries[dir_idx].size as usize;
        let mut result = Vec::new();
        let mut i = dir_idx + 1;
        while i < end && i < self.entries.len() {
            result.push(i);
            let next = if self.is_dir(i) { self.entries[i].size as usize } else { i + 1 };
            // A damaged folder can claim to end before it starts.
            if next <= i { listing::damaged("The file table is damaged"); }
            i = next.max(i + 1);
        }
        result
    }

    fn find_entry(&self, path: &str) -> Option<usize> {
        let mut current = 0usize;
        for part in path.split('/').filter(|s| !s.is_empty()) {
            if !self.is_dir(current) { return None; }
            let children = self.list_children(current);
            current = *children.iter().find(|&&i| self.name(i) == part)?;
        }
        Some(current)
    }
}

fn parse_wiiu_fst(buf: &[u8], sector_size: u64, partition_base: u64) -> Result<WiiUFst, String> {
    if buf.len() < 0x20 { return Err("WUX FST: buffer too small".to_string()); }
    if &buf[0..4] != b"FST\0" {
        return Err(format!("WUX FST: bad magic {:08X}",
            u32::from_be_bytes(buf[0..4].try_into().unwrap())));
    }
    let offset_factor = u32::from_be_bytes(buf[4..8].try_into().unwrap()) as u64;
    let num_sec_hdrs  = u32::from_be_bytes(buf[8..12].try_into().unwrap()) as usize;

    let sec_start = 0x20usize;
    let sec_end   = sec_start + num_sec_hdrs * 0x20;
    if buf.len() < sec_end + 0x10 {
        return Err("WUX FST: buffer too small for section headers".to_string());
    }

    let mut sec_hdrs = Vec::with_capacity(num_sec_hdrs);
    for i in 0..num_sec_hdrs {
        let b = sec_start + i * 0x20;
        // JNUSLib ContentFSTInfo: first u32 = offsetSector (1-indexed), second u32 = sizeSector
        let offset_sector = u32::from_be_bytes(buf[b..b+4].try_into().unwrap()) as u64;
        let size_sector   = u32::from_be_bytes(buf[b+4..b+8].try_into().unwrap()) as u64;
        sec_hdrs.push((offset_sector, size_sector));
    }

    // Root entry at sec_end; its size field = total entry count.
    let root_base   = sec_end;
    let entry_count = u32::from_be_bytes(buf[root_base+8..root_base+12].try_into().unwrap()) as usize;
    let entries_end = root_base + entry_count * 0x10;
    if buf.len() < entries_end {
        return Err(format!("WUX FST: buffer too small for {entry_count} entries"));
    }

    let mut entries = Vec::with_capacity(entry_count);
    for i in 0..entry_count {
        let b = root_base + i * 0x10;
        entries.push(WiiUFstEntry {
            flags:       buf[b],
            name_off:    u32::from_be_bytes([0, buf[b+1], buf[b+2], buf[b+3]]),
            data_off:    u32::from_be_bytes(buf[b+4..b+8].try_into().unwrap()),
            size:        u32::from_be_bytes(buf[b+8..b+12].try_into().unwrap()),
            content_idx: u16::from_be_bytes(buf[b+14..b+16].try_into().unwrap()),
        });
    }

    let string_table = buf[entries_end..].to_vec();
    Ok(WiiUFst {
        entries, string_table, sec_hdrs, sector_size, offset_factor, partition_base,
        content_hashed: Vec::new(), content_iv_idx: Vec::new(),
    })
}

// Load a Wii U title key from a same-named .key file alongside the disc image.
// Title key files contain exactly 16 raw bytes (the AES-128 key).
fn load_title_key(disc_path: &Path) -> Option<[u8; 16]> {
    let key_path = disc_path.with_extension("key");
    let data = fs::read(key_path).ok()?;
    if data.len() < 16 { return None; }
    let mut key = [0u8; 16];
    key.copy_from_slice(&data[..16]);
    Some(key)
}

// AES-128-CBC decrypt with IV = 0 (Wii U per-sector scheme).
// Each 0x8000-byte disc sector is an independent CBC stream starting with IV=0.
fn wiiu_decrypt_sector(key: &[u8; 16], data: &mut [u8]) {
    let iv = [0u8; 16];
    if let Ok(dec) = Decryptor::<Aes128>::new_from_slices(key, &iv) {
        let _ = dec.decrypt_padded_mut::<NoPadding>(data);
    }
}

// IV for a GM content chunk.  Each 0x10000-byte chunk is an independent AES-128-CBC stream.
// IV bytes 8–15 = (offset_within_content >> 16) as u64 BE; bytes 0–7 are zero.
fn wiiu_gm_chunk_iv(offset_within_content: u64) -> [u8; 16] {
    let mut iv = [0u8; 16];
    iv[8..16].copy_from_slice(&(offset_within_content >> 16).to_be_bytes());
    iv
}

// Scan disc for the GM partition header (magic 0xCC93A4F5) at known standard offsets.
fn find_gm_partition_base(reader: &mut dyn WiiUDisc) -> Option<u64> {
    let candidates: &[u64] = &[0xC000_0000, 0x0004_8000];
    let mut buf = [0u8; 4];
    for &base in candidates {
        if reader.seek(SeekFrom::Start(base)).is_ok()
            && reader.read_exact(&mut buf).is_ok()
            && u32::from_be_bytes(buf) == WIIU_PARTITION_MAGIC
        {
            return Some(base);
        }
    }
    None
}

// Read `size` bytes from `disc_off` in the GM partition.
// content_base: absolute disc offset of the start of the section this file belongs to.
// Each 0x10000-byte chunk within the content is an independent AES-128-CBC stream;
// IV bytes 8–15 = (chunk_start_within_content >> 16) as u64 BE.
fn wiiu_gm_read_at<R: Read + Seek + ?Sized>(
    reader: &mut R,
    disc_off: u64,
    content_base: u64,
    size: u64,
    title_key: &[u8; 16],
) -> io::Result<Vec<u8>> {
    const CHUNK: u64 = 0x10000;
    let mut result = Vec::with_capacity(size.min(16 << 20) as usize);
    let mut remaining = size;
    let mut cur = disc_off;
    while remaining > 0 {
        let off_in_content   = cur - content_base;
        let chunk_start      = (off_in_content / CHUNK) * CHUNK;
        let chunk_disc_off   = content_base + chunk_start;
        let off_in_chunk     = (off_in_content - chunk_start) as usize;
        let take             = ((CHUNK - off_in_chunk as u64).min(remaining)) as usize;
        let iv = wiiu_gm_chunk_iv(chunk_start);
        let mut chunk_buf = vec![0u8; CHUNK as usize];
        reader.seek(SeekFrom::Start(chunk_disc_off))?;
        reader.read_exact(&mut chunk_buf)?;
        if let Ok(dec) = Decryptor::<Aes128>::new_from_slices(title_key, &iv) {
            let _ = dec.decrypt_padded_mut::<NoPadding>(&mut chunk_buf);
        }
        result.extend_from_slice(&chunk_buf[off_in_chunk..off_in_chunk + take]);
        remaining -= take as u64;
        cur       += take as u64;
    }
    Ok(result)
}

// Hashed-content block geometry (Wii U NUS content with the SHA-1 hash-tree layout).
// Reference: JNUSLib NUSDecryption (Maschell, used as reference only).
const WIIU_HASH_BLOCK:  u64 = 0x10000; // physical block size
const WIIU_HASH_HDR:    u64 = 0x400;   // hash table at the start of each block
const WIIU_HASH_DATA:   u64 = 0xFC00;  // decrypted data payload per block

// Read `size` bytes from logical offset `logical_off` within a content section.
//
// Two layouts, selected by `hashed`:
//   * Non-hashed (TMD type bit 0x0002 clear): each 0x8000 disc sector is an independent
//     AES-128-CBC stream whose IV resets every sector to the TMD content index in the
//     first two bytes (big-endian). (This is the on-disc scheme; it differs from the
//     continuous-stream layout NUS .app downloads use.)
//   * Hashed (bit 0x0002 set): each 0x10000 physical block = 0x400 SHA-1 hash table
//     (decrypted with IV=0) + 0xFC00 data. The data IV = H0 of the block, located at
//     hashes[(block % 16) * 20 .. +16]. Logical offsets index the hash-stripped stream.
fn wiiu_content_read<R: Read + Seek + ?Sized>(
    reader: &mut R,
    content_base: u64,
    logical_off: u64,
    size: u64,
    title_key: &[u8; 16],
    hashed: bool,
    iv_index: u16,
) -> io::Result<Vec<u8>> {
    if size == 0 { return Ok(Vec::new()); }

    if !hashed {
        // Per-0x8000-sector CBC; IV resets to the content index at each sector start.
        const SECTOR: u64 = 0x8000;
        let mut iv = [0u8; 16];
        iv[0] = (iv_index >> 8) as u8;
        iv[1] = (iv_index & 0xff) as u8;
        let mut result = Vec::with_capacity(size.min(16 << 20) as usize);
        let mut remaining = size;
        let mut cur = logical_off;
        while remaining > 0 {
            let sector        = cur / SECTOR;
            let off_in_sector = (cur % SECTOR) as usize;
            let take          = ((SECTOR - off_in_sector as u64).min(remaining)) as usize;
            let mut sec = vec![0u8; SECTOR as usize];
            reader.seek(SeekFrom::Start(content_base + sector * SECTOR))?;
            reader.read_exact(&mut sec)?;
            if let Ok(dec) = Decryptor::<Aes128>::new_from_slices(title_key, &iv) {
                let _ = dec.decrypt_padded_mut::<NoPadding>(&mut sec);
            }
            result.extend_from_slice(&sec[off_in_sector..off_in_sector + take]);
            remaining -= take as u64;
            cur       += take as u64;
        }
        return Ok(result);
    }

    // Hashed layout: walk block by block over the requested logical range.
    let mut result = Vec::with_capacity(size.min(16 << 20) as usize);
    let mut remaining = size;
    let mut cur = logical_off;
    while remaining > 0 {
        let block        = cur / WIIU_HASH_DATA;
        let off_in_data  = (cur % WIIU_HASH_DATA) as usize;
        let take         = ((WIIU_HASH_DATA - off_in_data as u64).min(remaining)) as usize;
        let phys         = content_base + block * WIIU_HASH_BLOCK;

        let mut blk = vec![0u8; WIIU_HASH_BLOCK as usize];
        reader.seek(SeekFrom::Start(phys))?;
        reader.read_exact(&mut blk)?;

        // Decrypt the hash table (IV = 0) and pull this block's H0 hash.
        let mut hashes = blk[..WIIU_HASH_HDR as usize].to_vec();
        let iv0 = [0u8; 16];
        if let Ok(dec) = Decryptor::<Aes128>::new_from_slices(title_key, &iv0) {
            let _ = dec.decrypt_padded_mut::<NoPadding>(&mut hashes);
        }
        let h0 = ((block % 16) * 20) as usize;
        let mut data_iv = [0u8; 16];
        data_iv.copy_from_slice(&hashes[h0..h0 + 16]);

        // Decrypt the 0xFC00 data payload with the H0-derived IV.
        let mut data = blk[WIIU_HASH_HDR as usize..].to_vec();
        if let Ok(dec) = Decryptor::<Aes128>::new_from_slices(title_key, &data_iv) {
            let _ = dec.decrypt_padded_mut::<NoPadding>(&mut data);
        }
        result.extend_from_slice(&data[off_in_data..off_in_data + take]);
        remaining -= take as u64;
        cur       += take as u64;
    }
    Ok(result)
}

// Parse the GM title's TMD (from the SI partition) into per-content (index, hashed) pairs.
// Returns a vector indexed by content position (matching FST section index).
fn wiiu_parse_tmd_contents(tmd: &[u8]) -> Vec<(u16, bool)> {
    if tmd.len() < 0x1E0 { return Vec::new(); }
    let count = u16::from_be_bytes([tmd[0x1DE], tmd[0x1DF]]) as usize;
    // Content chunk records are 0x30 bytes each (id u32, index u16, type u16, size u64,
    // SHA-1 hash 0x14, padding). The table base varies slightly by TMD; locate it by
    // requiring the first two records to have index 0 then 1.
    const STRIDE: usize = 0x30;
    let record_index = |base: usize, i: usize| -> Option<(u16, u16)> {
        let o = base + i * STRIDE;
        if o + 8 > tmd.len() { return None; }
        Some((
            u16::from_be_bytes([tmd[o + 4], tmd[o + 5]]),
            u16::from_be_bytes([tmd[o + 6], tmd[o + 7]]),
        ))
    };
    let mut base = None;
    for cand in (0x0AC0..0x0B80).step_by(4) {
        if let (Some((i0, _)), Some((i1, _))) = (record_index(cand, 0), record_index(cand, 1)) {
            if i0 == 0 && i1 == 1 { base = Some(cand); break; }
        }
    }
    let Some(base) = base else { return Vec::new() };
    (0..count)
        .filter_map(|i| record_index(base, i).map(|(idx, ty)| (idx, ty & 0x0002 != 0)))
        .collect()
}

// Locate and read a file from the SI partition (disc-key encrypted on retail, cleartext on dev).
fn wiiu_read_si_file(
    si_fst: &WiiUFst,
    reader: &mut dyn WiiUDisc,
    disc_key: Option<&[u8; 16]>,
    candidates: &[&str],
) -> Result<Vec<u8>, String> {
    let path = candidates
        .iter()
        .copied()
        .find(|&p| si_fst.find_entry(p).map(|i| !si_fst.is_dir(i)).unwrap_or(false))
        .ok_or_else(|| format!("WiiU SI: none of {candidates:?} found"))?;
    let idx      = si_fst.find_entry(path).unwrap();
    let disc_off = si_fst.disc_offset(idx);
    let size     = (si_fst.entries[idx].size as u64).max(0x200);
    // SI files use the disc-key chunk scheme (small files live in the first chunk where IV=0).
    if let Some(key) = disc_key {
        let content_base = si_fst.content_base(si_fst.entries[idx].content_idx as usize);
        wiiu_gm_read_at(reader, disc_off, content_base, size, key)
            .map_err(|e| format!("WiiU SI: failed to read {path}: {e}"))
    } else {
        wiiu_read_at(reader, disc_off, size, None)
            .map_err(|e| format!("WiiU SI: failed to read {path}: {e}"))
    }
}

// Derive the GM title key from the SI partition ticket.
// Reads title.tik from SI (decrypting with disc_key if the partition is retail-encrypted),
// then unwraps the per-title key using the retail or dev common key accordingly.
fn wiiu_gm_derive_key_from_si(
    si_fst: &WiiUFst,
    reader: &mut dyn WiiUDisc,
    disc_key: Option<&[u8; 16]>,
) -> Result<[u8; 16], String> {
    let tik_data = wiiu_read_si_file(
        si_fst, reader, disc_key,
        &["02/title.tik", "01/title.tik", "title.tik"],
    )?;

    if tik_data.len() < 0x1E4 {
        return Err("WiiU GM: title.tik too small to contain title key".to_string());
    }
    if tik_data[0x1BF..0x1CF].iter().all(|&b| b == 0) {
        return Err(
            "WiiU GM: title.tik is not available in this disc (sparse sector) — \
             GM partition inaccessible".to_string(),
        );
    }

    let enc_key: [u8; 16] = tik_data[0x1BF..0x1CF].try_into().unwrap();
    // IV = title_id (8 bytes at 0x1DC) padded to 16 bytes with zeros.
    let mut iv = [0u8; 16];
    iv[..8].copy_from_slice(&tik_data[0x1DC..0x1E4]);

    let common_key = if disc_key.is_some() { &WIIU_RETAIL_COMMON_KEY } else { &WIIU_DEV_COMMON_KEY };
    let mut key_buf = enc_key;
    if let Ok(dec) = Decryptor::<Aes128>::new_from_slices(common_key, &iv) {
        let _ = dec.decrypt_padded_mut::<NoPadding>(&mut key_buf);
    }
    Ok(key_buf)
}

// Open and parse the GM partition FST.
// Returns (gm_fst, disc_reader, gm_title_key).
fn open_wiiu_gm_fst(path: &Path) -> Result<(WiiUFst, Box<dyn WiiUDisc>, [u8; 16]), String> {
    // A cleartext SI partition means a CAT-R disc, whatever .key file sits beside
    // the image: no disc key, and a ticket wrapped with the dev common key.
    let (si_fst, mut reader, disc_key) = open_wiiu_si_fst(path)?;
    let (_, sector_size) = open_wiiu_disc(path)?;

    // Derive the GM title key from the SI partition ticket.
    let gm_title_key = wiiu_gm_derive_key_from_si(&si_fst, &mut *reader, disc_key.as_ref())?;

    // Parse the GM title's TMD (in SI) for per-content (index, hashed) metadata.
    let tmd = wiiu_read_si_file(
        &si_fst, &mut *reader, disc_key.as_ref(),
        &["02/title.tmd", "01/title.tmd", "title.tmd"],
    )?;
    let contents = wiiu_parse_tmd_contents(&tmd);
    let content_hashed: Vec<bool> = contents.iter().map(|&(_, h)| h).collect();
    let content_iv_idx: Vec<u16>  = contents.iter().map(|&(i, _)| i).collect();
    let (fst0_iv, fst0_hashed) = contents.first().copied().unwrap_or((0, false));

    // Locate GM partition header (magic 0xCC93A4F5).
    let gm_base = find_gm_partition_base(&mut *reader)
        .ok_or_else(|| "WiiU: GM partition not found at known offsets".to_string())?;

    // Read the cleartext partition volume header (64 bytes, all BE u32 fields):
    //   [0x04] blockSize; [0x14] FSTSize (bytes); [0x18] FSTAddress (in blocks from partition start)
    reader.seek(SeekFrom::Start(gm_base))
        .map_err(|e| format!("WiiU GM header seek: {e}"))?;
    let mut hdr_sector = vec![0u8; 0x8000];
    reader.read_exact(&mut hdr_sector)
        .map_err(|e| format!("WiiU GM header read: {e}"))?;

    let block_size     = u32::from_be_bytes(hdr_sector[0x04..0x08].try_into().unwrap()) as u64;
    let fst_size       = u32::from_be_bytes(hdr_sector[0x14..0x18].try_into().unwrap()) as u64;
    let fst_block_addr = u32::from_be_bytes(hdr_sector[0x18..0x1C].try_into().unwrap()) as u64;
    let fst_disc_off   = gm_base + fst_block_addr * block_size;

    // Decrypt the FST (content 0) using its TMD-declared layout. It starts at logical
    // offset 0 of its content, so the non-hashed CBC IV reduces to the content index.
    let fst_buf = wiiu_content_read(
        &mut *reader, fst_disc_off, 0, fst_size, &gm_title_key, fst0_hashed, fst0_iv,
    ).map_err(|e| format!("WiiU GM FST read: {e}"))?;
    if !fst_buf.starts_with(b"FST\0") {
        return Err("WiiU GM FST: bad magic after decryption — wrong title key?".to_string());
    }
    // partition_base for GM = gm_base + block_size (the volume header sector).
    // offsetSector values in the GM FST are 1-indexed from this base.
    let mut fst = parse_wiiu_fst(&fst_buf, sector_size, gm_base + block_size)?;
    fst.content_hashed = content_hashed;
    fst.content_iv_idx = content_iv_idx;
    Ok((fst, reader, gm_title_key))
}

fn wiiu_gm_fst_extract_file<R: Read + Seek>(
    fst: &WiiUFst, reader: &mut R, file_path: &str, dest_path: &str,
    title_key: &[u8; 16],
) -> Result<(), String> {
    entry_tools::write_to_path(dest_path, |out| wiiu_gm_fst_extract_file_to(fst, reader, file_path, out, title_key))
}

fn wiiu_gm_fst_extract_file_to<R: Read + Seek>(
    fst: &WiiUFst, reader: &mut R, file_path: &str, out: &mut dyn Write,
    title_key: &[u8; 16],
) -> Result<(), String> {
    let idx = fst.find_entry(file_path)
        .ok_or_else(|| format!("WiiU GM: file not found: {file_path}"))?;
    if fst.is_dir(idx) {
        return Err(format!("WiiU GM: {file_path} is a directory"));
    }
    let e            = &fst.entries[idx];
    let cidx         = e.content_idx as usize;
    let content_base = fst.content_base(cidx);
    let logical_off  = e.data_off as u64 * fst.offset_factor;
    let size         = e.size as u64;
    let data = wiiu_content_read(
        reader, content_base, logical_off, size, title_key,
        fst.content_is_hashed(cidx), fst.content_iv_index(cidx),
    ).map_err(|e| format!("WiiU GM file read: {e}"))?;
    out.write_all(&data).map_err(|e| format!("Write: {e}"))?;
    Ok(())
}

fn wiiu_gm_fst_extract_dir<R: Read + Seek>(
    fst: &WiiUFst, reader: &mut R, dir_path: &str, dest_path: &str,
    title_key: &[u8; 16],
    job: &mut ExtractJob,
) -> Result<(), String> {
    let dir_idx = fst.find_entry(dir_path)
        .ok_or_else(|| format!("WiiU GM: directory not found: {dir_path}"))?;
    if !fst.is_dir(dir_idx) {
        return Err(format!("WiiU GM: {dir_path} is not a directory"));
    }
    fs::create_dir_all(dest_path)
        .map_err(|e| format!("Create dir {dest_path}: {e}"))?;
    let children = fst.list_children(dir_idx);
    extraction_paths::validate_names(children.iter().map(|&idx| fst.name(idx)))?;
    for idx in children {
        let name       = fst.name(idx).to_string();
        let child_dest = format!("{dest_path}/{}", sanitize_component(&name));
        let child_src  = if dir_path == "/" || dir_path.is_empty() {
            format!("/{name}")
        } else {
            format!("{dir_path}/{name}")
        };
        if fst.is_dir(idx) {
            wiiu_gm_fst_extract_dir(fst, reader, &child_src, &child_dest, title_key, job)?;
        } else {
            job.file(&child_src, || wiiu_gm_fst_extract_file(fst, reader, &child_src, &child_dest, title_key))?;
        }
    }
    Ok(())
}

fn open_wiiu_disc(path: &Path) -> Result<(Box<dyn WiiUDisc>, u64), String> {
    let lower = path.to_string_lossy().to_lowercase();
    if lower.ends_with(".wud") {
        // .wud is a plain raw disc image — read directly from the file.
        let f = File::open(path).map_err(|e| format!("Cannot open WUD: {e}"))?;
        Ok((Box::new(f), 0x8000))
    } else {
        let r = wux_reader::WuxReader::open(path)?;
        let ss = r.sector_size();
        Ok((Box::new(r), ss))
    }
}

fn open_wiiu_si_fst(path: &Path) -> Result<(WiiUFst, Box<dyn WiiUDisc>, Option<[u8; 16]>), String> {
    let (mut reader, sector_size) = open_wiiu_disc(path)?;
    reader.seek(SeekFrom::Start(WIIU_SI_FST_OFFSET))
        .map_err(|e| format!("WiiU SI seek: {e}"))?;
    // One 0x8000-byte sector is ample for the SI FST (typically < 1 KB).
    let mut buf = vec![0u8; 0x8000];
    let n = reader.read(&mut buf).map_err(|e| format!("WiiU SI read: {e}"))?;
    buf.truncate(n);

    // Try cleartext (CAT-R / dev discs).
    if buf.starts_with(b"FST\0") {
        let fst = parse_wiiu_fst(&buf, sector_size, WIIU_SI_FST_OFFSET)?;
        return Ok((fst, reader, None));
    }

    // Encrypted (retail disc) — look for a same-named .key file with the title key.
    let title_key = load_title_key(path)
        .ok_or_else(|| "Wii U disc is encrypted; place a matching .key file alongside it".to_string())?;

    let mut dec_buf = buf.clone();
    wiiu_decrypt_sector(&title_key, &mut dec_buf);

    if !dec_buf.starts_with(b"FST\0") {
        return Err("Wii U SI FST decryption failed — wrong title key?".to_string());
    }

    let fst = parse_wiiu_fst(&dec_buf, sector_size, WIIU_SI_FST_OFFSET)?;
    Ok((fst, reader, Some(title_key)))
}

// Read `size` bytes from `disc_off`, decrypting each 0x8000-byte sector with IV=0
// if a title key is provided.
fn wiiu_read_at<R: Read + Seek + ?Sized>(
    reader: &mut R,
    disc_off: u64,
    size: u64,
    title_key: Option<&[u8; 16]>,
) -> io::Result<Vec<u8>> {
    const WSECTOR: u64 = 0x8000;
    let mut result = Vec::with_capacity(size.min(16 << 20) as usize);
    let mut remaining = size;
    let mut cur = disc_off;
    while remaining > 0 {
        let sec_base = (cur / WSECTOR) * WSECTOR;
        let sec_off  = (cur - sec_base) as usize;
        let chunk    = ((WSECTOR - sec_off as u64).min(remaining)) as usize;
        if let Some(key) = title_key {
            let mut sector = vec![0u8; WSECTOR as usize];
            reader.seek(SeekFrom::Start(sec_base))?;
            reader.read_exact(&mut sector)?;
            wiiu_decrypt_sector(key, &mut sector);
            result.extend_from_slice(&sector[sec_off..sec_off + chunk]);
        } else {
            let mut raw = vec![0u8; chunk];
            reader.seek(SeekFrom::Start(cur))?;
            reader.read_exact(&mut raw)?;
            result.extend_from_slice(&raw);
        }
        remaining -= chunk as u64;
        cur       += chunk as u64;
    }
    Ok(result)
}

fn wiiu_fst_list_dir(fst: &WiiUFst, dir_path: &str) -> Result<Vec<DiscEntry>, String> {
    let dir_idx = fst.find_entry(dir_path)
        .ok_or_else(|| format!("WUX: directory not found: {dir_path}"))?;
    if !fst.is_dir(dir_idx) {
        return Err(format!("WUX: not a directory: {dir_path}"));
    }
    let mut entries = Vec::new();
    for idx in fst.list_children(dir_idx) {
        let is_dir = fst.is_dir(idx);
        let e = &fst.entries[idx];
        let size_bytes = if is_dir { 0 } else { e.size.into() };
        let lba = if is_dir { 0 } else { (fst.disc_offset(idx) / 2048) as u32 };
        entries.push(DiscEntry {
            is_xa: false,
            deleted: false,
            name:       fst.name(idx).to_string(),
            is_dir,
            lba,
            size:       size_bytes,
            size_bytes,
            modified:   String::new(),
        });
    }
    Ok(entries)
}

fn wiiu_fst_extract_file<R: Read + Seek>(
    fst: &WiiUFst, reader: &mut R, file_path: &str, dest_path: &str,
    title_key: Option<&[u8; 16]>,
) -> Result<(), String> {
    entry_tools::write_to_path(dest_path, |out| wiiu_fst_extract_file_to(fst, reader, file_path, out, title_key))
}

fn wiiu_fst_extract_file_to<R: Read + Seek>(
    fst: &WiiUFst, reader: &mut R, file_path: &str, out: &mut dyn Write,
    title_key: Option<&[u8; 16]>,
) -> Result<(), String> {
    let idx = fst.find_entry(file_path)
        .ok_or_else(|| format!("WiiU: file not found: {file_path}"))?;
    if fst.is_dir(idx) {
        return Err(format!("WiiU: {file_path} is a directory"));
    }
    let disc_off = fst.disc_offset(idx);
    let size     = fst.entries[idx].size as u64;
    let data = wiiu_read_at(reader, disc_off, size, title_key)
        .map_err(|e| format!("WiiU file read: {e}"))?;
    out.write_all(&data).map_err(|e| format!("Write: {e}"))?;
    Ok(())
}

fn wiiu_fst_extract_dir<R: Read + Seek>(
    fst: &WiiUFst, reader: &mut R, dir_path: &str, dest_path: &str,
    title_key: Option<&[u8; 16]>,
    job: &mut ExtractJob,
) -> Result<(), String> {
    let dir_idx = fst.find_entry(dir_path)
        .ok_or_else(|| format!("WiiU: directory not found: {dir_path}"))?;
    if !fst.is_dir(dir_idx) {
        return Err(format!("WiiU: {dir_path} is not a directory"));
    }
    fs::create_dir_all(dest_path)
        .map_err(|e| format!("Create dir {dest_path}: {e}"))?;
    let children = fst.list_children(dir_idx);
    extraction_paths::validate_names(children.iter().map(|&idx| fst.name(idx)))?;
    for idx in children {
        let name      = fst.name(idx).to_string();
        let child_dest = format!("{dest_path}/{}", sanitize_component(&name));
        let child_src  = if dir_path == "/" || dir_path.is_empty() {
            format!("/{name}")
        } else {
            format!("{dir_path}/{name}")
        };
        if fst.is_dir(idx) {
            wiiu_fst_extract_dir(fst, reader, &child_src, &child_dest, title_key, job)?;
        } else {
            job.file(&child_src, || wiiu_fst_extract_file(fst, reader, &child_src, &child_dest, title_key))?;
        }
    }
    Ok(())
}

fn wux_disc_label(path: &Path) -> Option<String> {
    let (mut reader, _) = open_wiiu_disc(path).ok()?;
    // Wii U disc header at offset 0: bytes 0x20–0x5F contain the title string.
    let mut hdr = [0u8; 0x60];
    reader.seek(SeekFrom::Start(0)).ok()?;
    reader.read_exact(&mut hdr).ok()?;
    let title_raw = &hdr[0x20..0x60];
    let title_end = title_raw.iter().position(|&b| b == 0).unwrap_or(title_raw.len());
    let title = String::from_utf8_lossy(&title_raw[..title_end]).trim().to_string();
    if title.is_empty() {
        Some("Wii U disc".to_string())
    } else {
        Some(format!("Wii U — {title}"))
    }
}

fn detect_filesystems_wux(path: &Path) -> Vec<String> {
    match wux_disc_label(path) {
        Some(label) => vec![label],
        None => vec![],
    }
}

// ── Redumper raw dump support ─────────────────────────────────────────────────
// .scram — Redumper scrambled CD dump: raw 2352-byte ECMA-130 sectors.
//   Layout: sector index 0 = LBA -45150 (full lead-in reserve), data track
//   at (track_lba + 45150) * 2352 + write_offset_bytes.  Drive read offset
//   is already applied; disc write offset is not (parsed from companion .log).
// .sdram — Redumper scrambled DVD dump (raw EFM/ECC encoded 2366-byte frames).
//   Layout: frame index 0 = LBA -0x30000 (-196608).
//   file_offset(lba) = (lba + 0x30000) * 2366.
//   Each RecordingFrame (2366 bytes) contains 12 rows × (172 main_data +
//   10 parity_inner) + 182 parity_outer.  Strip ECC → 2064-byte DataFrame
//   (id[6] + cpr_mai[6] + main_data[2048] + edc[4]).  Descramble main_data
//   with a 15-bit LFSR keyed on PSN.
// .sbram — Redumper Blu-ray dump (2052-byte frames: 2048 data + 4 EDC).
//   Layout: frame index 0 = LBA -0x100000 (-1048576).
//   file_offset(lba) = (lba + 0x100000) * 2052.
//   Descramble first 2048 bytes with a per-sector 16-bit LFSR (ISO/IEC 30190).

const SCRAM_LBA_START: i64 = -45150; // cd_common.ixx: LBA_START
const SDRAM_LBA_ABS: u64 = 0x30000;  // dvd/dvd.ixx: |LBA_START|
const SDRAM_RECORD_SIZE: u64 = 2366; // RecordingFrame size
const SBRAM_LBA_ABS: u64 = 0x100000; // dvd/bd.ixx: |LBA_START|
const SBRAM_RECORD_SIZE: u64 = 2052; // DataFrame size (2048 data + 4 EDC)

// DVD scramble table: 15-bit LFSR (dvd_scrambler.ixx), table covers 16×2048
// bytes.  Polynomial: shift-left, feedback bit = sr[14] ^ sr[10], initial
// state 0x0001.  Table indexed as (psn>>4 & 0xF)*2048 for a given sector.
static DVD_SCRAMBLE_TABLE: OnceLock<[u8; 32768]> = OnceLock::new();

fn dvd_scramble_table() -> &'static [u8; 32768] {
    DVD_SCRAMBLE_TABLE.get_or_init(|| {
        let mut sr: u16 = 1;
        let mut table = [0u8; 32768];
        for byte in table.iter_mut() {
            let mut v = 0u8;
            for b in 0..8u8 {
                v |= ((sr & 1) as u8) << b;
                let lsb = (sr >> 14) ^ (sr >> 10);
                sr = ((sr << 1) | (lsb & 1)) & 0x7FFF;
            }
            *byte = v;
        }
        table
    })
}

// Convert a 2366-byte DVD RecordingFrame to a 2064-byte DataFrame by stripping
// ECC parity.  Each of the 12 rows is 172 main_data bytes followed by 10
// parity_inner bytes; the 182-byte parity_outer trail is discarded.
fn recording_frame_to_df(frame: &[u8; 2366]) -> [u8; 2064] {
    let mut df = [0u8; 2064];
    for i in 0..12usize {
        let src = i * 182; // row stride = 172 + 10
        let dst = i * 172;
        df[dst..dst + 172].copy_from_slice(&frame[src..src + 172]);
    }
    df
}

// Descramble a DVD DataFrame in-place.  PSN is at df[1..4] (big-endian 24-bit,
// after a 1-byte sector_type field).  XOR table offset = (psn>>4 & 0xF) * 2048.
// Only the main_data region df[12..2060] is XORed.
fn dvd_descramble(df: &mut [u8; 2064]) {
    let psn = u32::from_be_bytes([0, df[1], df[2], df[3]]);
    let offset = ((psn >> 4) & 0xF) as usize * 2048;
    let table = dvd_scramble_table();
    for i in 0..2048usize {
        df[12 + i] ^= table[offset + i]; // offset+i <= 15*2048+2047 = 32767 < 32768
    }
}

struct SdramReader { file: File }

impl ISO9660Reader for SdramReader {
    fn read_at(&mut self, buf: &mut [u8], lba: u64) -> io::Result<usize> {
        let file_offset = (lba + SDRAM_LBA_ABS) * SDRAM_RECORD_SIZE;
        self.file.seek(SeekFrom::Start(file_offset))?;
        let mut frame = [0u8; 2366];
        self.file.read_exact(&mut frame)?;
        let mut df = recording_frame_to_df(&frame);
        dvd_descramble(&mut df);
        let len = buf.len().min(2048);
        buf[..len].copy_from_slice(&df[12..12 + len]);
        Ok(len)
    }
}

// Descramble a 2048-byte BD sector in-place.  Seed = (lba + 0x100000) >> 5.
// LFSR: 16-bit ISO/IEC 30190, init = (1<<15)|(seed & 0x7FFF),
// feedback bit = sr[15]^sr[14]^sr[12]^sr[3], shift left.
fn bd_descramble(buf: &mut [u8; 2048], lba: u64) {
    let seed = ((lba + SBRAM_LBA_ABS) >> 5) as u16;
    let mut sr: u16 = (1 << 15) | (seed & 0x7FFF);
    for b in buf.iter_mut() {
        let mut v = 0u8;
        for bit in 0..8u8 {
            v |= ((sr & 1) as u8) << bit;
            let feedback = (sr >> 15) ^ (sr >> 14) ^ (sr >> 12) ^ (sr >> 3);
            sr = ((sr << 1) | (feedback & 1)) & 0xFFFF;
        }
        *b ^= v;
    }
}

struct SbramReader { file: File, lba_base: u64 }

impl ISO9660Reader for SbramReader {
    fn read_at(&mut self, buf: &mut [u8], lba: u64) -> io::Result<usize> {
        let file_offset = (lba + SBRAM_LBA_ABS) * SBRAM_RECORD_SIZE;
        self.file.seek(SeekFrom::Start(file_offset))?;
        let mut frame = [0u8; 2052];
        self.file.read_exact(&mut frame)?;
        let mut data = [0u8; 2048];
        data.copy_from_slice(&frame[..2048]);
        bd_descramble(&mut data, self.lba_base + lba);
        let len = buf.len().min(2048);
        buf[..len].copy_from_slice(&data[..len]);
        Ok(len)
    }
}

fn parse_log_write_offset(path: &Path) -> i64 {
    let log_path = path.with_extension("log");
    let Ok(text) = fs::read_to_string(&log_path) else { return 0 };
    // Redumper log contains an unambiguous "disc write offset: -30" line.
    for line in text.lines() {
        if let Some(pos) = line.find("disc write offset:") {
            let after = line[pos + 18..].trim();
            if let Some(num_str) = after.split_whitespace().next() {
                if let Ok(n) = num_str.trim_end_matches(',').parse::<i64>() {
                    return n;
                }
            }
        }
    }
    0
}

// Determine the Mode 2 user-data offset (16 vs 24) for a `.scram` by descrambling
// the sector at the given track offset's LBA 16 and locating the volume descriptor.
fn scram_probe_udo(file: &mut File, track_offset: u64, table: &[u8; 2340]) -> Option<u64> {
    file.seek(SeekFrom::Start(track_offset + 16 * RAW_SECTOR_SIZE)).ok()?;
    let mut sec = [0u8; 2352];
    file.read_exact(&mut sec).ok()?;
    for i in 12..2352 { sec[i] ^= table[i - 12]; }
    for uo in [16usize, 24] {
        if &sec[uo + 1..uo + 6] == b"CD001" || &sec[uo + 1..uo + 6] == b"CD-I " {
            return Some(uo as u64);
        }
    }
    None
}

// Anchor a redumper `.scram` on a real synced sector. The nominal layout (sector 0
// == SCRAM_LBA_START, plus the log's `disc write offset:` line) breaks for
// interrupted dumps whose log lacks that line, so the read-offset shift desyncs the
// descrambler and the volume descriptor can't be found. Instead, scan from the start
// of the file for the first sector carrying a valid sync mark, descramble its header
// to read its true disc LBA, and compute track_offset so disc LBA 0 lands correctly.
// The offset is derived entirely from the sector's own LBA, so this does not depend
// on SCRAM_LBA_START or on where in the file the data happens to begin (lead-in
// length, pregap, read-offset shift, or a different redumper LBA_START all just work).
// Returns (track_offset, user_data_offset).
// Scan the byte range [start, end) of a `.scram` for the first sector carrying a
// valid sync mark whose descrambled header LBA is confirmed by the next sector.
// Returns (sync_byte_offset, disc_lba, mode). Chunked so memory stays bounded.
fn scram_scan_range(file: &mut File, start: u64, end: u64, table: &[u8; 2340]) -> Option<(u64, i64, u8)> {
    const SYNC: [u8; 12] = [0, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0];
    const CHUNK: usize = 8 * 1024 * 1024;
    let sz = RAW_SECTOR_SIZE as usize;
    if start + 2 * sz as u64 > end { return None; }
    let is_bcd = |b: u8| (b >> 4) <= 9 && (b & 0x0F) <= 9;
    let bcd = |b: u8| ((b >> 4) * 10 + (b & 0x0F)) as i64;
    let decode = |w: &[u8]| -> Option<i64> {
        if w.len() < 16 || w[..12] != SYNC { return None; }
        let mode = w[15] ^ table[3];
        if mode != 1 && mode != 2 { return None; }
        let (m, s, f) = (w[12] ^ table[0], w[13] ^ table[1], w[14] ^ table[2]);
        if !is_bcd(m) || !is_bcd(s) || !is_bcd(f) { return None; }
        let (m, s, f) = (bcd(m), bcd(s), bcd(f));
        if s >= 60 || f >= 75 { return None; }
        Some((m * 60 + s) * 75 + f - 150)
    };

    file.seek(SeekFrom::Start(start)).ok()?;
    let mut buf: Vec<u8> = Vec::new();
    let mut buf_start = start; // absolute file offset of buf[0]
    loop {
        let remaining = end.saturating_sub(buf_start + buf.len() as u64);
        let to_read = CHUNK.min(remaining as usize);
        if to_read > 0 {
            let mut tmp = vec![0u8; to_read];
            let n = file.read(&mut tmp).ok()?;
            tmp.truncate(n);
            buf.extend_from_slice(&tmp);
            if n == 0 && buf.len() < 2 * sz { return None; }
        }
        let mut i = 0usize;
        while i + 2 * sz <= buf.len() {
            if buf[i] == 0 && buf[i + 1] == 0xFF {
                if let Some(lba) = decode(&buf[i..]) {
                    if decode(&buf[i + sz..]) == Some(lba + 1) {
                        return Some((buf_start + i as u64, lba, buf[i + 15] ^ table[3]));
                    }
                }
            }
            i += 1;
        }
        if to_read == 0 { return None; } // reached `end` with no match
        // Carry the last 2 sectors so a sync straddling the chunk boundary is caught.
        let keep = (2 * sz).min(buf.len());
        let drop = buf.len() - keep;
        buf.drain(0..drop);
        buf_start += drop as u64;
    }
}

fn scram_sync_anchor(path: &Path) -> Option<(u64, u64)> {
    // Data always begins within the lead-in region at the front of the file; cap the
    // full scan generously so a blank/damaged file fails fast instead of reading to EOF.
    const MAX_SCAN: u64 = 256 * 1024 * 1024;
    let table = cdi_filesystem::scramble_table();
    let mut file = File::open(path).ok()?;
    let file_len = file.metadata().ok()?.len();

    // Fast path: most redumper dumps store only the pregap + data, so the first
    // synced sector sits near the nominal LBA-0 byte. Probe a small window there
    // first (a direct seek — no need to read the blank lead-in). This is a hint
    // only: if it misses, the full scan below is the authority, so correctness
    // never depends on SCRAM_LBA_START.
    let nominal_lba0 = (-SCRAM_LBA_START).max(0) as u64 * RAW_SECTOR_SIZE;
    let hint_start = nominal_lba0.saturating_sub(12 * 1024 * 1024);
    let hint_end = (nominal_lba0 + 4 * 1024 * 1024).min(file_len);
    let anchor = scram_scan_range(&mut file, hint_start, hint_end, table)
        .or_else(|| scram_scan_range(&mut file, 0, MAX_SCAN.min(file_len), table))?;

    let (sync_byte, lba, mode) = anchor;
    let track_offset = sync_byte as i64 - lba * RAW_SECTOR_SIZE as i64;
    if track_offset < 0 { return None; }
    let track_offset = track_offset as u64;
    let uo = scram_probe_udo(&mut file, track_offset, table)
        .unwrap_or(if mode == 2 { 24 } else { 16 });
    Some((track_offset, uo))
}

// Cache of resolved `.scram` anchors so the one-time sector scan isn't repeated on
// every navigation/extract. Keyed by path; the stored file length invalidates the
// entry if the file changes (e.g. a dump that's still being written). Value =
// (file_len, track_offset, user_data_offset).
static SCRAM_ANCHOR_CACHE: OnceLock<Mutex<std::collections::HashMap<PathBuf, (u64, u64, u64)>>> = OnceLock::new();

fn parse_scram_for_data_track(path: &Path) -> DataTrack {
    let mk = |track_offset: u64, user_data_offset: u64| DataTrack {
        bin_path: path.to_path_buf(),
        track_offset,
        user_data_offset,
        stride: RAW_SECTOR_SIZE,
        lba_offset: 0,
        descramble: true,
        form2_edc_reserved: true,
        sector_count: 0,
    };

    let file_len = fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    let cache = SCRAM_ANCHOR_CACHE.get_or_init(|| Mutex::new(std::collections::HashMap::new()));
    if let Ok(guard) = cache.lock() {
        if let Some(&(len, to, uo)) = guard.get(path) {
            if len == file_len {
                return mk(to, uo);
            }
        }
    }

    // Prefer anchoring on a real synced sector — robust to interrupted dumps and
    // read-offset misalignment where the nominal layout below would be off.
    let (track_offset, user_data_offset) = scram_sync_anchor(path).unwrap_or_else(|| {
        let write_offset_samples = parse_log_write_offset(path);
        // file_offset = (track_lba - LBA_START) * CD_DATA_SIZE + write_offset * CD_SAMPLE_SIZE
        // track_lba = 0 for track 1; CD_SAMPLE_SIZE = 4 bytes
        let nominal = (-SCRAM_LBA_START) as i64 * RAW_SECTOR_SIZE as i64;
        let to = (nominal + write_offset_samples * 4).max(0) as u64;
        (to, 16) // MODE1/2352; CDi (MODE2 offset=24) checked separately
    });

    if let Ok(mut guard) = cache.lock() {
        guard.insert(path.to_path_buf(), (file_len, track_offset, user_data_offset));
    }
    mk(track_offset, user_data_offset)
}

fn detect_filesystems_scram(path: &Path) -> Vec<String> {
    let track = parse_scram_for_data_track(path);
    detect_filesystems_in_bin(&track.bin_path, track.track_offset, track.user_data_offset, track.stride, track.lba_offset, track.descramble)
}

fn detect_filesystems_redumper_dvd(path: &Path) -> Vec<String> {
    let Ok(file) = File::open(path) else { return vec!["ISO 9660".to_string()] };
    let mut reader = SdramReader { file };
    let mut buf = [0u8; 2048];
    if reader.read_at(&mut buf, 16).is_err() { return vec!["ISO 9660".to_string()] }
    if buf[0] != 1 || &buf[1..6] != b"CD001" { return vec!["ISO 9660".to_string()] }
    let mut result = vec!["ISO 9660".to_string()];
    for lba in 17u64..32 {
        if reader.read_at(&mut buf, lba).is_err() { break; }
        match buf[0] {
            0xFF => break,
            0x02 => {
                let esc = &buf[88..120];
                if esc.starts_with(b"%/@") || esc.starts_with(b"%/C") || esc.starts_with(b"%/E") {
                    result.push("Joliet".to_string());
                }
            }
            _ => {}
        }
    }
    result
}

fn detect_filesystems_redumper_bd(path: &Path) -> Vec<String> {
    let Ok(file) = File::open(path) else { return vec!["ISO 9660".to_string()] };
    let mut reader = SbramReader { file, lba_base: 0 };
    let mut buf = [0u8; 2048];
    if reader.read_at(&mut buf, 16).is_err() { return vec!["ISO 9660".to_string()] }
    if buf[0] != 1 || &buf[1..6] != b"CD001" { return vec!["ISO 9660".to_string()] }
    let mut result = vec!["ISO 9660".to_string()];
    for lba in 17u64..32 {
        if reader.read_at(&mut buf, lba).is_err() { break; }
        match buf[0] {
            0xFF => break,
            0x02 => {
                let esc = &buf[88..120];
                if esc.starts_with(b"%/@") || esc.starts_with(b"%/C") || esc.starts_with(b"%/E") {
                    result.push("Joliet".to_string());
                }
            }
            _ => {}
        }
    }
    result
}

// ── BlindWrite 5/6 (.b5t/.b6t) support ──────────────────────────────────────
// BWT5 single-file metadata format + companion .b5i/.b6i data file.
// Header layout (260 bytes, all LE):
//   [0x00]  u8[16]  signature "BWT5 STREAM SIGN"
//   [0x10]  u32[8]  unknown1
//   [0x30]  u16     profile  (0–8 = CD types; >=9 = DVD → use dvdInfoLen)
//   [0x32]  u16     sessions
//   [0x34]  u32[3]  unknown2
//   [0x40]  bool[3] mcnIsValid
//   [0x43]  u8[13]  mcn
//   [0x50]  u16     unknown3
//   [0x52]  u32[4]  unknown4
//   [0x62]  u16     pmaLen
//   [0x64]  u16     atipLen
//   [0x66]  u16     cdtLen
//   [0x68]  u16     cdInfoLen
//   [0x6A]  u32     bcaLen
//   [0x6E]  u32[3]  unknown5
//   [0x7A]  u32     dvdStrLen
//   [0x7E]  u32     dvdInfoLen
//   [0x82]  u8[32]  unknown6
//   [0xA2]  u8[8]   manufacturer
//   [0xAA]  u8[16]  product
//   [0xBA]  u8[4]   revision
//   [0xBE]  u8[20]  vendor
//   [0xD2]  u8[32]  volumeId
//   [0xF2]  u32     mode2ALen
//   [0xF6]  u32     unkBlkLen
//   [0xFA]  u32     dataLen
//   [0xFE]  u32     sessionsLen
//   [0x102] u32     dpmLen
//
// After header: blobs in order: mode2A, unkBlk, pma, atip, cdt, bca, dvdStr, discInfo
// Then: u32 pathCharCount + pathCharCount*2 UTF-16LE bytes
// Then: u32 dataBlockCount + dataBlockCount × DataFile records
// DataFile fixed block (52 bytes):
//   [0x00] u32 type, [0x04] u32 length,
//   [0x08] u32[4] unknown1, [0x18] u32 offset (into .b5i/.b6i),
//   [0x1C] u32[3] unknown2, [0x28] i32 startLba, [0x2C] i32 sectors,
//   [0x30] u32 filenameLen
// Followed by filenameLen UTF-16LE bytes + 4 bytes unknown3.
// TrackType: 0=NotData, 1=Audio, 2=Mode1, 3=Mode2, 4=Mode2F1, 5=Mode2F2, 6=Dvd

const B5T_SIGNATURE: &[u8; 16] = b"BWT5 STREAM SIGN";

fn parse_b5t_for_data_track(path: &Path) -> Result<DataTrack, String> {
    use encoding_rs::UTF_16LE;
    let data = fs::read(path).map_err(|e| format!("Cannot read BlindWrite: {e}"))?;
    if data.len() < 260 || &data[0..16] != B5T_SIGNATURE {
        return Err("Not a BlindWrite 5/6 file".to_string());
    }

    let r16 = |off: usize| u16::from_le_bytes([data[off], data[off+1]]) as usize;
    let r32 = |off: usize| u32::from_le_bytes([data[off], data[off+1], data[off+2], data[off+3]]) as usize;

    let profile      = r16(0x30) as u16;
    let pma_len      = r16(0x62);
    let atip_len     = r16(0x64);
    let cdt_len      = r16(0x66);
    let cd_info_len  = r16(0x68);
    let bca_len      = r32(0x6A);
    let dvd_str_len  = r32(0x7A);
    let dvd_info_len = r32(0x7E);
    let mode2a_len   = r32(0xF2);
    let unk_blk_len  = r32(0xF6);

    let disc_info_len = if profile <= 8 { cd_info_len } else { dvd_info_len };
    let blob_skip = mode2a_len + unk_blk_len + pma_len + atip_len + cdt_len + bca_len + dvd_str_len + disc_info_len;

    let mut pos = 260 + blob_skip;
    if pos + 4 > data.len() { return Err("BlindWrite: truncated after blobs".to_string()); }

    let path_char_count = r32(pos);
    pos += 4 + path_char_count * 2;
    if pos + 4 > data.len() { return Err("BlindWrite: truncated before dataBlockCount".to_string()); }

    let data_block_count = r32(pos);
    pos += 4;

    let companion_ext = if path.extension().map_or(false, |e| e.eq_ignore_ascii_case("b5t")) { "b5i" } else { "b6i" };
    let parent_dir = path.parent().unwrap_or(Path::new("."));

    for _ in 0..data_block_count {
        if pos + 52 > data.len() { break; }
        let df_type      = u32::from_le_bytes([data[pos], data[pos+1], data[pos+2], data[pos+3]]);
        let df_offset    = u32::from_le_bytes([data[pos+0x18], data[pos+0x19], data[pos+0x1A], data[pos+0x1B]]) as u64;
        let filename_len = u32::from_le_bytes([data[pos+0x30], data[pos+0x31], data[pos+0x32], data[pos+0x33]]) as usize;
        pos += 52;
        if pos + filename_len > data.len() { break; }
        let fname_bytes = &data[pos..pos+filename_len];
        pos += filename_len + 4; // skip filename + Unknown3

        // Skip NotData (0) and Audio (1)
        if df_type == 0 || df_type == 1 { continue; }

        let (stride, user_data_offset) = match df_type {
            6 => (2048u64, 0u64),       // DVD
            2 | 4 => (2352u64, 16u64),  // Mode1, Mode2Form1
            _ => (2352u64, 24u64),      // Mode2, Mode2Form2
        };

        // Resolve companion file: try decoded filename, then extension swap
        let (decoded, _, _) = UTF_16LE.decode(fname_bytes);
        let decoded_name = decoded.trim_end_matches('\0');
        let bin_path = if !decoded_name.is_empty() {
            let candidate = parent_dir.join(Path::new(decoded_name).file_name().unwrap_or_default());
            if candidate.exists() { candidate } else { path.with_extension(companion_ext) }
        } else {
            path.with_extension(companion_ext)
        };

        let lba_offset = if user_data_offset > 0 { sector_lba_at(&bin_path, df_offset) } else { 0 };

        return Ok(DataTrack {
            bin_path, track_offset: df_offset, user_data_offset, stride,
            lba_offset, descramble: false, form2_edc_reserved: false, sector_count: 0,
        });
    }

    Err("BlindWrite: no data track found".to_string())
}

// ── UIF (MagicISO compressed image) support ───────────────────────────────────
// BBIS footer (56 bytes at file_end - 56) points to BLHR block.
// BLHR contains a zlib-compressed table of sector-block descriptors.
// Each block covers `size` sectors, compressed with zlib or stored raw.

const UIF_BBIS_SIGN: u32 = 0x73696262; // "bbis" LE
const UIF_BLHR_SIGN: u32 = 0x72686C62; // "blhr" LE

struct BlhrEntry {
    offset: u64,
    zsize:  u32,
    sector: u32,
    size:   u32,
    typ:    u32,
}

pub struct UifReader {
    file:        File,
    entries:     Vec<BlhrEntry>,
    sector_size: u32,
    cache:       Option<(usize, Vec<u8>)>, // (entry_idx, decompressed block)
}

impl UifReader {
    pub fn open(path: &Path) -> Result<Self, String> {
        let mut f = File::open(path).map_err(|e| format!("Cannot open UIF: {e}"))?;
        let file_len = fs::metadata(path).map_err(|e| format!("UIF stat: {e}"))?.len();
        if file_len < 56 { return Err("UIF: file too small".to_string()); }

        // Read BBIS footer
        f.seek(SeekFrom::Start(file_len - 56)).map_err(|e| format!("UIF BBIS seek: {e}"))?;
        let mut footer = [0u8; 56];
        f.read_exact(&mut footer).map_err(|e| format!("UIF BBIS read: {e}"))?;

        if u32::from_le_bytes([footer[0], footer[1], footer[2], footer[3]]) != UIF_BBIS_SIGN {
            return Err("Not a UIF file".to_string());
        }
        let sector_size = u32::from_le_bytes([footer[0x14], footer[0x15], footer[0x16], footer[0x17]]);
        let blhr_off = u64::from_le_bytes(footer[0x1C..0x24].try_into().unwrap());
        if sector_size == 0 { return Err("UIF: sector_size=0".to_string()); }

        // Read BLHR header
        f.seek(SeekFrom::Start(blhr_off)).map_err(|e| format!("UIF BLHR seek: {e}"))?;
        let mut blhr_hdr = [0u8; 16];
        f.read_exact(&mut blhr_hdr).map_err(|e| format!("UIF BLHR header: {e}"))?;
        if u32::from_le_bytes([blhr_hdr[0], blhr_hdr[1], blhr_hdr[2], blhr_hdr[3]]) != UIF_BLHR_SIGN {
            return Err("UIF: invalid BLHR signature".to_string());
        }
        let blhr_size    = u32::from_le_bytes([blhr_hdr[4], blhr_hdr[5], blhr_hdr[6], blhr_hdr[7]]) as usize;
        let num_entries  = u32::from_le_bytes([blhr_hdr[12], blhr_hdr[13], blhr_hdr[14], blhr_hdr[15]]) as usize;

        // Compressed entry table follows; size field includes the ver+num fields (8 bytes).
        let comp_size = blhr_size.saturating_sub(8);
        let comp_data = listing::read_vec(&mut f, comp_size as u64).map_err(|e| format!("UIF BLHR data: {e}"))?;

        let raw = listing::read_vec(&mut ZlibDecoder::new(&comp_data[..]), num_entries as u64 * 24)
            .map_err(|e| format!("UIF BLHR decompress: {e}"))?;

        let entries: Vec<BlhrEntry> = raw.chunks_exact(24).map(|e| BlhrEntry {
            offset: u64::from_le_bytes(e[0..8].try_into().unwrap()),
            zsize:  u32::from_le_bytes([e[8],  e[9],  e[10], e[11]]),
            sector: u32::from_le_bytes([e[12], e[13], e[14], e[15]]),
            size:   u32::from_le_bytes([e[16], e[17], e[18], e[19]]),
            typ:    u32::from_le_bytes([e[20], e[21], e[22], e[23]]),
        }).collect();

        Ok(UifReader { file: f, entries, sector_size, cache: None })
    }

    pub fn total_sectors(&self) -> u64 {
        self.entries.last().map(|e| e.sector as u64 + e.size as u64).unwrap_or(0)
    }

    fn find_entry(&self, lba: u64) -> Option<usize> {
        let lba32 = lba as u32;
        self.entries.iter().position(|e| lba32 >= e.sector && lba32 - e.sector < e.size)
    }

    fn load_entry(&mut self, idx: usize) -> io::Result<()> {
        if self.cache.as_ref().map_or(false, |(i, _)| *i == idx) { return Ok(()); }
        let e = &self.entries[idx];
        self.file.seek(SeekFrom::Start(e.offset))?;
        let comp = listing::read_vec(&mut self.file, e.zsize as u64)?;
        let out_size = e.size as u64 * self.sector_size as u64;
        if out_size > listing::MAX_BLOCK {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "UIF: block size is damaged"));
        }
        let out_size = out_size as usize;
        let block = match e.typ {
            1 => comp, // raw/uncompressed
            3 => vec![0u8; out_size], // zero-fill
            _ => {
                let mut out = vec![0u8; out_size];
                ZlibDecoder::new(&comp[..])
                    .read_exact(&mut out)
                    .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
                out
            }
        };
        self.cache = Some((idx, block));
        Ok(())
    }
}

impl ISO9660Reader for UifReader {
    fn read_at(&mut self, buf: &mut [u8], lba: u64) -> io::Result<usize> {
        let idx = self.find_entry(lba)
            .ok_or_else(|| io::Error::new(io::ErrorKind::UnexpectedEof, "UIF: LBA not found"))?;
        self.load_entry(idx)?;
        let e = &self.entries[idx];
        let block_off = ((lba as u32 - e.sector) * self.sector_size) as usize;
        let block = &self.cache.as_ref().unwrap().1;
        let avail = block.len().saturating_sub(block_off);
        let to_copy = buf.len().min(avail);
        buf[..to_copy].copy_from_slice(&block[block_off..block_off + to_copy]);
        Ok(to_copy)
    }
}

fn open_uif_fs(path: &Path) -> Result<ISO9660<UifReader>, String> {
    let reader = UifReader::open(path)?;
    ISO9660::new(reader).map_err(|e| format!("ISO9660 (UIF): {e}"))
}

fn detect_filesystems_uif(path: &Path) -> Vec<String> {
    if open_uif_fs(path).is_ok() { vec!["ISO 9660".to_string()] } else { vec![] }
}

// ── CIF (Easy CD Creator) support ─────────────────────────────────────────────
// Pure RIFF file: form type "imag". Data tracks are embedded in the .cif itself.
// The "ofs " chunk holds an offset table mapping tracks to in-file data positions.
// Each CifOffsetEntry (22 bytes): signature(4) + length(4) + type(4) + offset(4) + dummy(6).
// Type "info" (0x6F666E69) = data track; add 12 to entry.offset to skip RIFF block header.

const CIF_RIFF:   u32 = 0x46464952; // "RIFF" LE
const CIF_IMAG:   u32 = 0x67616D69; // "imag" LE
const CIF_OFS_ID: u32 = 0x2073666F; // "ofs " LE (6F 66 73 20)
const CIF_INFO:   u32 = 0x6F666E69; // "info" LE

fn parse_cif_for_data_track(path: &Path) -> Result<DataTrack, String> {
    let data = fs::read(path).map_err(|e| format!("Cannot read CIF: {e}"))?;
    if data.len() < 12 { return Err("Not a CIF file".to_string()); }
    let riff_id  = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
    let form_type = u32::from_le_bytes([data[8], data[9], data[10], data[11]]);
    if riff_id != CIF_RIFF || form_type != CIF_IMAG {
        return Err("Not a CIF (Easy CD Creator) file".to_string());
    }

    // Scan for "ofs " chunk by iterating RIFF blocks starting at byte 12.
    let mut scan = 12usize;
    while scan + 8 <= data.len() {
        let chunk_id  = u32::from_le_bytes([data[scan], data[scan+1], data[scan+2], data[scan+3]]);
        let chunk_len = u32::from_le_bytes([data[scan+4], data[scan+5], data[scan+6], data[scan+7]]) as usize;
        let chunk_data_start = scan + 8;

        if chunk_id == CIF_OFS_ID && chunk_len >= 14 {
            // "ofs " chunk: 8 dummy bytes + u16 numEntries + entries
            let entries_start = chunk_data_start + 8;
            if entries_start + 2 > data.len() { break; }
            let num_entries = u16::from_le_bytes([data[entries_start], data[entries_start+1]]) as usize;
            let mut ep = entries_start + 2;
            for _ in 0..num_entries {
                if ep + 22 > data.len() { break; }
                let entry_type   = u32::from_le_bytes([data[ep+8], data[ep+9], data[ep+10], data[ep+11]]);
                let entry_offset = u32::from_le_bytes([data[ep+12], data[ep+13], data[ep+14], data[ep+15]]) as u64;
                ep += 22;
                if entry_type != CIF_INFO { continue; }
                // Data sector data starts 12 bytes after the raw RIFF block header offset
                let data_start = entry_offset + 12;
                let (stride, user_data_offset) = detect_sector_format_at(path, data_start);
                return Ok(DataTrack {
                    bin_path: path.to_path_buf(),
                    track_offset: data_start,
                    user_data_offset,
                    stride,
                    lba_offset: 0,
                    descramble: false,
                    form2_edc_reserved: false,
                    sector_count: 0,
                });
            }
            break;
        }

        // Each RIFF chunk is padded to even length
        let padded = chunk_len + (chunk_len & 1);
        scan = chunk_data_start + padded;
    }

    Err("CIF: no data track found".to_string())
}

// ── AaruFormat (.aif) support ─────────────────────────────────────────────────
// Complex multi-compression format (LZMA, zstd, zlib, raw).  We detect the
// magic and report the format name; full filesystem browsing is not yet
// implemented.

const AARU_MAGIC: &[u8; 8] = b"AARUFRMT";
const DICM_MAGIC: &[u8; 8] = b"DICMFRMT";

/// Aaru writes `.aaruf`, and wrote `.dicf` under its former name DiscImageChef.
///
/// `.aif` is accepted too because this project advertised it for a while, but it
/// is not an extension Aaru has ever written and it collides with AIFF audio, so
/// it is no longer offered in the open dialog or scanned for in batches.
fn is_aaru_ext(lower: &str) -> bool {
    lower.ends_with(".aaruf") || lower.ends_with(".dicf") || lower.ends_with(".aif")
}

/// Is this a container we can name but not yet read?
///
/// Without this the raw fallback below claims ISO 9660 for anything it cannot
/// identify, so an AaruFormat image was reported as a browsable disc and then
/// failed to open. Naming it is both honest and more useful.
fn unsupported_container(path: &Path) -> Option<String> {
    let mut f = File::open(path).ok()?;
    let mut magic = [0u8; 8];
    f.read_exact(&mut magic).ok()?;
    if &magic == AARU_MAGIC || &magic == DICM_MAGIC {
        return Some("AaruFormat image".to_string());
    }
    None
}

fn detect_filesystems_aif(path: &Path) -> Vec<String> {
    let Ok(mut f) = File::open(path) else { return vec![] };
    let mut magic = [0u8; 8];
    if f.read_exact(&mut magic).is_err() { return vec![]; }
    if &magic == AARU_MAGIC || &magic == DICM_MAGIC {
        vec!["AaruFormat image".to_string()]
    } else {
        vec![]
    }
}

// ── Skeleton disc images (.skeleton) ─────────────────────────────────────────
// Disc images with zeroed file data; structurally identical to a raw ISO/BIN.
// Sector size is auto-detected (2048 logical or 2352 raw with sync bytes).

pub struct SkeletonReader {
    file:             File,
    file_len:         u64,
    sector_size:      u64,
    user_data_offset: u64,
    lba_offset:       u64,
}

impl SkeletonReader {
    pub fn open(path: &Path) -> Result<Self, String> {
        let mut file = File::open(path).map_err(|e| format!("Cannot open Skeleton: {e}"))?;
        let file_len = file.seek(SeekFrom::End(0)).map_err(|e| format!("Seek error: {e}"))?;
        let user_data_offset = detect_raw_sector_offset(path).unwrap_or(0);
        let sector_size = if user_data_offset > 0 { RAW_SECTOR_SIZE } else { 2048 };
        let lba_offset = if user_data_offset > 0 { sector_lba_at(path, 0) } else { 0 };
        Ok(SkeletonReader { file, file_len, sector_size, user_data_offset, lba_offset })
    }
}

impl ISO9660Reader for SkeletonReader {
    fn read_at(&mut self, buf: &mut [u8], lba: u64) -> io::Result<usize> {
        // Multisession skeletons are often per-track files whose directory
        // extents remain disc-absolute. Volume descriptors are still addressed
        // from local LBA 16, so translate only LBAs at/after the track anchor.
        let local_lba = if lba >= self.lba_offset { lba - self.lba_offset } else { lba };
        let pos = local_lba * self.sector_size + self.user_data_offset;
        if pos >= self.file_len { return Ok(0); }
        self.file.seek(SeekFrom::Start(pos))?;
        let avail = ((self.file_len - pos) as usize).min(buf.len());
        self.file.read(&mut buf[..avail])
    }
}

fn open_skeleton_fs(path: &Path) -> Result<ISO9660<SkeletonReader>, String> {
    let reader = SkeletonReader::open(path)?;
    ISO9660::new(reader).map_err(|e| format!("ISO9660 (Skeleton): {e}"))
}

fn detect_filesystems_skeleton(path: &Path) -> Vec<String> {
    if open_skeleton_fs(path).is_ok() { vec!["ISO 9660".to_string()] } else { vec![] }
}

// ── Zstandard-compressed disc images (.skeleton.zst, etc.) ───────────────────
// Decompress the entire file into memory, then detect + serve sectors normally.
// Skeleton images compress to near-nothing (all-zero file data), so even a
// DVD-sized skeleton fits comfortably in RAM after decompression.

pub struct ZstReader {
    data:             Vec<u8>,
    sector_size:      u64,
    user_data_offset: u64,
}

impl ZstReader {
    pub fn open(path: &Path) -> Result<Self, String> {
        let f = File::open(path).map_err(|e| format!("Cannot open ZST: {e}"))?;
        let data = zstd::decode_all(f).map_err(|e| format!("ZST decompress: {e}"))?;
        const SYNC: [u8; 12] = [0x00,0xFF,0xFF,0xFF,0xFF,0xFF,0xFF,0xFF,0xFF,0xFF,0xFF,0x00];
        let (sector_size, user_data_offset) = if data.len() >= 16 && data[0..12] == SYNC {
            (2352u64, if data[15] == 2 { 24u64 } else { 16u64 })
        } else {
            (2048u64, 0u64)
        };
        Ok(ZstReader { data, sector_size, user_data_offset })
    }
}

impl ISO9660Reader for ZstReader {
    fn read_at(&mut self, buf: &mut [u8], lba: u64) -> io::Result<usize> {
        let pos = (lba * self.sector_size + self.user_data_offset) as usize;
        if pos >= self.data.len() { return Ok(0); }
        let avail = (self.data.len() - pos).min(buf.len());
        buf[..avail].copy_from_slice(&self.data[pos..pos + avail]);
        Ok(avail)
    }
}

fn open_zst_fs(path: &Path) -> Result<ISO9660<ZstReader>, String> {
    let reader = ZstReader::open(path)?;
    ISO9660::new(reader).map_err(|e| format!("ISO9660 (ZST): {e}"))
}

fn detect_filesystems_zst(path: &Path) -> Vec<String> {
    if open_zst_fs(path).is_ok() { vec!["ISO 9660".to_string()] } else { vec![] }
}

fn open_xdvdfs_fs(track: &DataTrack) -> Result<xdvdfs_filesystem::XDVDFSFs<File>, String> {
    let bin = File::open(&track.bin_path).map_err(|e| format!("Cannot open: {e}"))?;
    xdvdfs_filesystem::XDVDFSFs::new(bin, track.track_offset)
}

fn open_xdvdfs_chd(path: &Path) -> Result<xdvdfs_filesystem::XDVDFSFs<ChdStream>, String> {
    let chd = open_chd_file(path)?;
    let reader = ChdStream::new(chd);
    xdvdfs_filesystem::XDVDFSFs::new(reader, 0)
}

fn open_iso_fs(track: &DataTrack) -> Result<ISO9660<MultiTrackBinReader>, String> {
    let bin = File::open(&track.bin_path).map_err(|e| format!("Cannot open: {e}"))?;
    let reader = if track.descramble {
        MultiTrackBinReader::single_descrambled(bin, track.track_offset, track.user_data_offset, track.stride, track.lba_offset)
    } else {
        MultiTrackBinReader::single(bin, track.track_offset, track.user_data_offset, track.stride, track.lba_offset)
    };
    ISO9660::new(reader).map_err(|e| format!("Invalid disc image: {e}"))
}

// The ISO 9660 volume of a track-descriptor image. CUE and GDI discs can keep
// their files in several data tracks (Photo CD, Video CD, Dreamcast, later
// sessions), so those are opened together; `track` is the one the rest were
// detected from.
fn open_iso_image(path: &str, track: &DataTrack) -> Result<ISO9660<MultiTrackBinReader>, String> {
    let tracks = match ext_of(Path::new(path)).as_str() {
        "cue" => parse_cue_all_data_tracks(Path::new(path))?,
        "gdi" => parse_gdi_volume_tracks(Path::new(path))?,
        _ => Vec::new(),
    };
    if tracks.len() < 2 { return open_iso_fs(track); }
    let root = iso_root_track(&tracks)
        .or_else(|| tracks.iter().rposition(has_pvd))
        .unwrap_or(0);
    ISO9660::new(MultiTrackBinReader::for_tracks(&tracks, root)?).map_err(|e| format!("Invalid disc image: {e}"))
}

// Returns true when filesystem is None (auto-detect) OR explicitly matches target.
fn fs_matches(fs: &Option<String>, target: &str) -> bool {
    fs.as_deref().map_or(true, |s| s == target)
}

fn fs_matches_udf(fs: &Option<String>) -> bool {
    fs.as_deref().map_or(true, |s| s.starts_with("UDF"))
}

fn fs_matches_gcm(fs: &Option<String>) -> bool {
    fs.as_deref().map_or(true, |s| s == "GameCube GCM" || s == "Wii GCM")
}

// Parse a track-descriptor image (cue/mds/nrg/ccd/cdi/gdi/b5t/b6t/cif) into its
// primary data track. Single source of truth for the format→parser mapping that
// list/extract/scan all need.
fn parse_track(path: &str) -> Result<DataTrack, String> {
    let p = Path::new(path);
    let lower = path.to_lowercase();
    if lower.ends_with(".cue") { parse_cue_for_data_track(p) }
    else if lower.ends_with(".mds") { parse_mds_for_data_track(p) }
    else if lower.ends_with(".nrg") { parse_nrg_for_data_track(p) }
    else if lower.ends_with(".ccd") { parse_ccd_for_data_track(p) }
    else if lower.ends_with(".gdi") { parse_gdi_for_data_track(p) }
    else if lower.ends_with(".b5t") || lower.ends_with(".b6t") { parse_b5t_for_data_track(p) }
    else if lower.ends_with(".cif") { parse_cif_for_data_track(p) }
    else { parse_cdi_for_data_track(p) }
}

// Which content-detected filesystem applies to a parsed data track. Centralizes
// the detection order/conditions that list and extract both walk; view-selectors
// (El Torito, Path Table) are handled by the callers since they differ (Path Table
// is a list-only view), so the only shared difference is list vs extract.
enum TrackFs { Cdi, Pce, ThreeDo, Xdvdfs, Gcm, Hfs, Udf, Iso }

fn detect_track_fs(track: &DataTrack, filesystem: &Option<String>) -> TrackFs {
    if cdi_filesystem::is_cdi_disc(&track.bin_path, track.track_offset, track.user_data_offset, track.lba_offset, track.descramble) {
        return TrackFs::Cdi;
    }
    if pce_filesystem::is_pce_disc(&track.bin_path, track.track_offset, track.user_data_offset) {
        return TrackFs::Pce;
    }
    if threedo_filesystem::is_threedo_disc(&track.bin_path, track.track_offset, track.user_data_offset) {
        return TrackFs::ThreeDo;
    }
    if fs_matches(filesystem, "XDVDFS") && track.user_data_offset == 0 && xdvdfs_filesystem::is_xdvdfs_disc(&track.bin_path, track.track_offset) {
        return TrackFs::Xdvdfs;
    }
    if fs_matches_gcm(filesystem) && track.user_data_offset == 0 && gcm_filesystem::detect_gcm_disc(&track.bin_path).is_some() {
        return TrackFs::Gcm;
    }
    if fs_matches(filesystem, "HFS") && hfs_filesystem::is_hfs_disc(&track.bin_path, track.track_offset, track.user_data_offset) {
        return TrackFs::Hfs;
    }
    if fs_matches_udf(filesystem) && udf_filesystem::is_udf_disc(&track.bin_path, track.track_offset, track.user_data_offset) {
        return TrackFs::Udf;
    }
    TrackFs::Iso
}



#[derive(Serialize)]
struct FolderListing {
    entries: Vec<DiscEntry>,
    /// Why part of the folder is missing, when it is damaged.
    damage: Option<String>,
}

#[tauri::command]
async fn list_folder(image_path: String, dir_path: String, filesystem: Option<String>, show_resource_forks: bool) -> Result<FolderListing, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let (entries, damage) = listing::watch(|| list_disc_contents(image_path, dir_path, filesystem, show_resource_forks));
        Ok(FolderListing { entries: entries?, damage })
    }).await.map_err(|e| format!("Cannot read this folder: {e}"))?
}

fn list_disc_contents(image_path: String, dir_path: String, filesystem: Option<String>, show_resource_forks: bool) -> Result<Vec<DiscEntry>, String> {
    let path = image_path.as_str();
    if let Some(volume) = lindbergh::select(Path::new(path), filesystem.as_deref())? {
        return lindbergh::list(Path::new(path), &volume, &dir_path);
    }

    if needs_raw_volume(path) {
        let mut raw = open_raw_volume(path)?;
        let name = raw_volume_fs(&mut raw, filesystem.as_deref());
        return with_raw_volume!(raw, fs, Some(name.as_str()), fs.list_directory(&dir_path));
    }

    // If image_path is a real directory (e.g. a mounted disc volume), list it directly.
    if Path::new(path).is_dir() {
        let target = if dir_path == "/" {
            PathBuf::from(path)
        } else {
            Path::new(path).join(dir_path.trim_start_matches('/'))
        };
        let rd = fs::read_dir(&target).map_err(|e| format!("Cannot read directory: {e}"))?;
        let mut entries = Vec::new();
        for entry in rd {
            let entry = entry.map_err(|e| format!("Read error: {e}"))?;
            let name = entry.file_name().to_string_lossy().into_owned();
            let meta = entry.metadata().map_err(|e| format!("Metadata error: {e}"))?;
            let is_dir = meta.is_dir();
            let size_bytes = if is_dir { 0 } else { meta.len() };
            let modified = meta.modified().ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| unix_secs_to_string(d.as_secs()))
                .unwrap_or_default();
            entries.push(DiscEntry {
                is_xa: false,
                deleted: false,
                name, is_dir, lba: 0, size: size_bytes, size_bytes, modified,
            });
        }
        entries.sort_by(|a, b| {
            if a.is_dir != b.is_dir { return if a.is_dir { std::cmp::Ordering::Less } else { std::cmp::Ordering::Greater }; }
            a.name.to_lowercase().cmp(&b.name.to_lowercase())
        });
        return Ok(entries);
    }

    let lower = path.to_lowercase();
    let ns = match filesystem.as_deref() {
        Some("Joliet") => NameSpace::Joliet,
        Some("Rock Ridge") => NameSpace::RockRidge,
        _ => NameSpace::Iso,
    };

    // KryoFlux flux dump: decode the stream set to a sector image, mount FAT.
    if lower.ends_with(".raw") && kryoflux::is_kryoflux_stream(Path::new(path)) {
        let img = kryoflux::floppy_image(Path::new(path))?;
        return fat_filesystem::FatFs::new(std::io::Cursor::new(img))?.list_directory(&dir_path);
    }

    if lower.ends_with(".cue") || lower.ends_with(".mds") || lower.ends_with(".nrg") || lower.ends_with(".ccd") || lower.ends_with(".cdi") || lower.ends_with(".gdi") || lower.ends_with(".b5t") || lower.ends_with(".b6t") || lower.ends_with(".cif") {
        let track = parse_track(path)?;
        if filesystem.as_deref() == Some("El Torito") {
            el_torito_list(&track, &dir_path)
        } else if filesystem.as_deref() == Some("Path Table") {
            path_table_list(&track, &dir_path)
        } else {
            match detect_track_fs(&track, &filesystem) {
                TrackFs::Cdi => open_cdi_fs(&track)?.list_directory(&dir_path),
                TrackFs::Pce => open_pce_fs(&track)?.list_directory(&dir_path),
                TrackFs::ThreeDo => open_threedo_fs(&track)?.list_directory(&dir_path),
                TrackFs::Xdvdfs => open_xdvdfs_fs(&track)?.list_directory(&dir_path),
                TrackFs::Gcm => open_gcm_fs(&track)?.list_directory(&dir_path),
                TrackFs::Hfs => open_hfs_fs(&track)?.list_directory(&dir_path),
                TrackFs::Udf => open_udf_fs(&track)?.list_directory(&dir_path),
                TrackFs::Iso =>
                    collect_entries(&open_iso_image(path, &track)?, &dir_path, ns, show_resource_forks),
            }
        }
    } else if lower.ends_with(".chd") {
        // Not every caller names a filesystem — expanding a sidebar node and the
        // post-mount refresh both leave it out. Falling through to ISO 9660 then
        // reports a parse error on a disc that simply is not ISO, so detect it.
        let filesystem = filesystem.or_else(|| detect_filesystems_chd(Path::new(path)).into_iter().next());
        if filesystem.as_deref() == Some("3DO OperaFS") {
            open_threedo_chd(Path::new(path))?.list_directory(&dir_path)
        } else if filesystem.as_deref() == Some("XDVDFS") {
            open_xdvdfs_chd(Path::new(path))?.list_directory(&dir_path)
        } else if filesystem.as_deref() == Some("GameCube GCM") || filesystem.as_deref() == Some("Wii GCM") {
            open_gcm_chd(Path::new(path))?.list_directory(&dir_path)
        } else {
            collect_entries(&open_chd_iso(Path::new(path))?, &dir_path, ns, show_resource_forks)
        }
    } else if lower.ends_with(".cso") || lower.ends_with(".ciso") || lower.ends_with(".zso") {
        collect_entries(&open_cso_fs(Path::new(path))?, &dir_path, ns, show_resource_forks)
    } else if lower.ends_with(".ecm") {
        collect_entries(&open_ecm_fs(Path::new(path))?, &dir_path, ns, show_resource_forks)
    } else if lower.ends_with(".uif") {
        collect_entries(&open_uif_fs(Path::new(path))?, &dir_path, ns, show_resource_forks)
    } else if is_aaru_ext(&lower) {
        Err("AaruFormat full browsing is not yet supported".to_string())
    } else if lower.ends_with(".skeleton") {
        collect_entries(&open_skeleton_fs(Path::new(path))?, &dir_path, ns, show_resource_forks)
    } else if lower.ends_with(".skeleton.zst") || lower.ends_with(".iso.zst") || lower.ends_with(".img.zst") {
        collect_entries(&open_zst_fs(Path::new(path))?, &dir_path, ns, show_resource_forks)
    } else if lower.ends_with(".wbfs") {
        with_wbfs_gcm!(Path::new(path), fs, fs.list_directory(&dir_path))
    } else if lower.ends_with(".gcz") {
        with_gcz_gcm!(Path::new(path), fs, fs.list_directory(&dir_path))
    } else if lower.ends_with(".rvz") || lower.ends_with(".wia") {
        with_wia_gcm!(Path::new(path), fs, fs.list_directory(&dir_path))
    } else if lower.ends_with(".wua") {
        zarchive::ZArchive::open(Path::new(path))?.list_directory(&dir_path)
    } else if is_nds_path(&lower) {
        nitro_filesystem::NitroFs::open(Path::new(path))?.list_directory(&dir_path)
    } else if lower.ends_with(".cab") {
        cab_archive::CabArchive::open(Path::new(path))?.list_directory(&dir_path)
    } else if lower.ends_with(".vpk") {
        vpk_archive::VpkArchive::open(Path::new(path))?.list_directory(&dir_path)
    } else if is_zip_path(&lower) {
        zip_archive::ZipArchive::open(Path::new(path))?.list_directory(&dir_path)
    } else if is_tar_path(&lower) {
        tar_archive::TarArchive::open(Path::new(path))?.list_directory(&dir_path)
    } else if lower.ends_with(".wux") || lower.ends_with(".wud") {
        let p = Path::new(path);
        let norm = dir_path.trim_start_matches('/');
        if norm.is_empty() {
            Ok(vec![
                DiscEntry { name: "SI".to_string(), is_dir: true, lba: 0, size: 0, size_bytes: 0, modified: String::new(), deleted: false, is_xa: false },
                DiscEntry { name: "GM".to_string(), is_dir: true, lba: 0, size: 0, size_bytes: 0, modified: String::new(), deleted: false, is_xa: false },
            ])
        } else if norm == "SI" || norm.starts_with("SI/") {
            let inner = norm.strip_prefix("SI").unwrap();
            let inner = if inner.is_empty() { "" } else { inner };
            let (fst, _, _) = open_wiiu_si_fst(p)?;
            wiiu_fst_list_dir(&fst, inner)
        } else if norm == "GM" || norm.starts_with("GM/") {
            let inner = norm.strip_prefix("GM").unwrap();
            let inner = if inner.is_empty() { "" } else { inner };
            let (fst, _, _) = open_wiiu_gm_fst(p)?;
            wiiu_fst_list_dir(&fst, inner)
        } else {
            Err(format!("WiiU: unknown partition path: {dir_path}"))
        }
    } else if lower.ends_with(".scram") {
        let track = parse_scram_for_data_track(Path::new(path));
        if cdi_filesystem::is_cdi_disc(&track.bin_path, track.track_offset, track.user_data_offset, track.lba_offset, track.descramble) {
            open_cdi_fs(&track)?.list_directory(&dir_path)
        } else if pce_filesystem::is_pce_disc(&track.bin_path, track.track_offset, track.user_data_offset) {
            open_pce_fs(&track)?.list_directory(&dir_path)
        } else if threedo_filesystem::is_threedo_disc(&track.bin_path, track.track_offset, track.user_data_offset) {
            open_threedo_fs(&track)?.list_directory(&dir_path)
        } else if fs_matches_udf(&filesystem) && udf_filesystem::is_udf_disc(&track.bin_path, track.track_offset, track.user_data_offset) {
            open_udf_fs(&track)?.list_directory(&dir_path)
        } else if fs_matches(&filesystem, "HFS") && hfs_filesystem::is_hfs_disc(&track.bin_path, track.track_offset, track.user_data_offset) {
            open_hfs_fs(&track)?.list_directory(&dir_path)
        } else {
            collect_entries(&open_iso_fs(&track)?, &dir_path, ns, show_resource_forks)
        }
    } else if lower.ends_with(".sdram") {
        let file = File::open(path).map_err(|e| format!("Cannot open: {e}"))?;
        collect_entries(&ISO9660::new(SdramReader { file }).map_err(|e| format!("Invalid SDRAM image: {e}"))?, &dir_path, ns, show_resource_forks)
    } else if lower.ends_with(".sbram") {
        let file = File::open(path).map_err(|e| format!("Cannot open: {e}"))?;
        collect_entries(&ISO9660::new(SbramReader { file, lba_base: 0 }).map_err(|e| format!("Invalid SBRAM image: {e}"))?, &dir_path, ns, show_resource_forks)
    } else if lower.ends_with(".mdx") {
        let path_obj = Path::new(path);
        let track = parse_mdx_as_data_track(path_obj);
        if track.user_data_offset > 0 {
            // 2352-byte raw sectors: reuse existing filesystem openers.
            if cdi_filesystem::is_cdi_disc(&track.bin_path, track.track_offset, track.user_data_offset, track.lba_offset, track.descramble) {
                open_cdi_fs(&track)?.list_directory(&dir_path)
            } else if pce_filesystem::is_pce_disc(&track.bin_path, track.track_offset, track.user_data_offset) {
                open_pce_fs(&track)?.list_directory(&dir_path)
            } else if threedo_filesystem::is_threedo_disc(&track.bin_path, track.track_offset, track.user_data_offset) {
                open_threedo_fs(&track)?.list_directory(&dir_path)
            } else if hfs_filesystem::is_hfs_disc(&track.bin_path, track.track_offset, track.user_data_offset) {
                open_hfs_fs(&track)?.list_directory(&dir_path)
            } else if udf_filesystem::is_udf_disc(&track.bin_path, track.track_offset, track.user_data_offset) {
                open_udf_fs(&track)?.list_directory(&dir_path)
            } else {
                collect_entries(&open_iso_fs(&track)?, &dir_path, ns, show_resource_forks)
            }
        } else {
            // 2048-byte logical sectors: use MdxReader.
            collect_entries(&open_iso_fs_mdx(path_obj)?, &dir_path, ns, show_resource_forks)
        }
    } else {
        let path_obj = Path::new(path);
        let user_data_offset = detect_raw_sector_offset(path_obj).unwrap_or(0);
        if filesystem.as_deref() == Some("El Torito") {
            return el_torito_list(&raw_data_track(path_obj), &dir_path);
        }
        if filesystem.as_deref() == Some("Path Table") {
            return path_table_list(&raw_data_track(path_obj), &dir_path);
        }
        if user_data_offset == 0 && matches!(filesystem.as_deref(), Some("FAT12") | Some("FAT16")) {
            let file = File::open(path).map_err(|e| format!("Cannot open file: {e}"))?;
            return fat_filesystem::FatFs::new(file)?.list_directory(&dir_path);
        }
        if pce_filesystem::is_pce_disc(path_obj, 0, user_data_offset) {
            let file = File::open(path).map_err(|e| format!("Cannot open file: {e}"))?;
            return pce_filesystem::PceFs::new(file, 0, user_data_offset)?.list_directory(&dir_path);
        }
        if threedo_filesystem::is_threedo_disc(path_obj, 0, user_data_offset) {
            let file = File::open(path).map_err(|e| format!("Cannot open file: {e}"))?;
            let stride = threedo_filesystem::default_stride(user_data_offset);
            return threedo_filesystem::ThreeDOFs::new(file, 0, user_data_offset, stride)?.list_directory(&dir_path);
        }
        if fs_matches(&filesystem, "XDVDFS") && user_data_offset == 0 && xdvdfs_filesystem::is_xdvdfs_disc(path_obj, 0) {
            let file = File::open(path).map_err(|e| format!("Cannot open file: {e}"))?;
            return xdvdfs_filesystem::XDVDFSFs::new(file, 0)?.list_directory(&dir_path);
        }
        if fs_matches(&filesystem, "FATX") && user_data_offset == 0 && fatx_filesystem::is_fatx_image(path_obj) {
            let file = File::open(path).map_err(|e| format!("Cannot open file: {e}"))?;
            return fatx_filesystem::FatxFs::new(file)?.list_directory(&dir_path);
        }
        if fs_matches_gcm(&filesystem) && user_data_offset == 0 {
            if let Ok(f) = File::open(path) {
                if let Ok(part) = wii_partition::WiiPartReader::open(f) {
                    if let Ok(wfs) = gcm_filesystem::GcmFs::new(part, 0) {
                        return wfs.list_directory(&dir_path);
                    }
                }
            }
            if gcm_filesystem::detect_gcm_disc(path_obj).is_some() {
                let file = File::open(path).map_err(|e| format!("Cannot open file: {e}"))?;
                return gcm_filesystem::GcmFs::new(file, 0)?.list_directory(&dir_path);
            }
        }
        if fs_matches_udf(&filesystem) && udf_filesystem::is_udf_disc(path_obj, 0, user_data_offset) {
            let file = File::open(path).map_err(|e| format!("Cannot open file: {e}"))?;
            if let Ok(mut udf) = udf_filesystem::UdfFs::new(file, 0, user_data_offset) {
                return udf.list_directory(&dir_path);
            }
        }
        if fs_matches(&filesystem, "HFS") && hfs_filesystem::is_hfs_disc(path_obj, 0, user_data_offset) {
            let file = File::open(path).map_err(|e| format!("Cannot open file: {e}"))?;
            return hfs_filesystem::HfsFs::new(file, 0, user_data_offset)?.list_directory(&dir_path);
        }
        let file = File::open(path).map_err(|e| format!("Cannot open file: {e}"))?;
        if user_data_offset > 0 {
            let reader = MultiTrackBinReader::single(file, 0, user_data_offset, RAW_SECTOR_SIZE, 0);
            let fs = ISO9660::new(reader).map_err(|e| format!("Invalid disc image: {e}"))?;
            collect_entries(&fs, &dir_path, ns, show_resource_forks)
        } else {
            let fs = ISO9660::new(file).map_err(|e| format!("Invalid disc image: {e}"))?;
            collect_entries(&fs, &dir_path, ns, show_resource_forks)
        }
    }
}

#[tauri::command]
async fn save_file(image_path: String, file_path: String, dest_path: String, filesystem: Option<String>, apple_double: bool, xa_mode: u8) -> Result<(), String> {
    // NOTE: must stay `async` — a synchronous command runs on the UI thread and
    // would freeze the interface for the duration of a large file extraction.
    let dest_path = sanitize_dest_leaf(&dest_path);
    APPLE_DOUBLE.with(|c| c.set(apple_double));
    XA_MODE.with(|c| c.set(xa_mode));
    let r = extract_single_file(image_path.clone(), file_path.clone(), dest_path.clone(), filesystem.clone());
    APPLE_DOUBLE.with(|c| c.set(false));
    XA_MODE.with(|c| c.set(XA_CONTENT));
    if r.is_ok() {
        // Preserve the on-disc modified time: look the entry up in its parent
        // directory listing (works uniformly across every filesystem).
        let trimmed = file_path.trim_end_matches('/');
        if let Some((parent, leaf)) = trimmed.rsplit_once('/') {
            let parent = if parent.is_empty() { "/".to_string() } else { parent.to_string() };
            if let Ok(list) = list_disc_contents(image_path, parent, filesystem, true) {
                if let Some(en) = list.iter().find(|e| e.name == leaf) {
                    apply_entry_mtime(Path::new(&dest_path), &en.modified);
                }
            }
        }
    }
    r
}

// ── Timestamp preservation ─────────────────────────────────────────────────────

// Parse a listing datetime ("YYYY-MM-DD HH:MM:SS") to Unix seconds. Treated as
// UTC — the source timezone is already dropped by the per-filesystem decoders.
fn parse_entry_datetime(s: &str) -> Option<i64> {
    if s.len() < 19 { return None; }
    let num = |r: std::ops::Range<usize>| s.get(r)?.parse::<i64>().ok();
    let (y, mo, d) = (num(0..4)?, num(5..7)?, num(8..10)?);
    let (h, mi, se) = (num(11..13)?, num(14..16)?, num(17..19)?);
    if !(1..=12).contains(&mo) || !(1..=31).contains(&d) || h > 23 || mi > 59 || se > 60 {
        return None;
    }
    // Days from civil (Howard Hinnant's algorithm).
    let y2 = if mo <= 2 { y - 1 } else { y };
    let era = if y2 >= 0 { y2 } else { y2 - 399 } / 400;
    let yoe = y2 - era * 400;
    let doy = (153 * (if mo > 2 { mo - 3 } else { mo + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146097 + doe - 719468;
    Some(days * 86400 + h * 3600 + mi * 60 + se)
}

// Best-effort: stamp an extracted file/folder with the on-disc modified time.
fn apply_entry_mtime(dest: &Path, modified: &str) {
    if let Some(secs) = parse_entry_datetime(modified) {
        let _ = filetime::set_file_mtime(dest, filetime::FileTime::from_unix_time(secs, 0));
    }
}

// ── Disc date report ("Latest Date" toolbar feature) ──────────────────────────
//
// Dates a disc for archival purposes: the PVD's volume timestamps plus the
// newest file/folder date found anywhere in the directory tree — the newest
// entry usually pins down when the disc was mastered.

const DATE_SCAN_MAX_ENTRIES: u32 = 500_000;

#[derive(Default, Serialize)]
struct DateReport {
    pvd_created: String,
    pvd_modified: String,
    latest_path: String,
    latest_date: String,
    entries_scanned: u32,
    unreadable_directories: u32,
    scan_limit_reached: bool,
    latest_file_date: String,
    latest_file_path: String,
    latest_directory_date: String,
    latest_directory_path: String,
    absolute_latest_date: String,
    absolute_latest_sources: Vec<String>,
}

impl DateReport {
    fn entry(&mut self, date: &str, path: String, is_dir: bool) {
        self.entries_scanned += 1;
        if date.is_empty() { return; }
        if date > self.latest_date.as_str() {
            self.latest_date = date.into();
            self.latest_path = path.clone();
        }
        let (latest, latest_path) = if is_dir {
            (&mut self.latest_directory_date, &mut self.latest_directory_path)
        } else {
            (&mut self.latest_file_date, &mut self.latest_file_path)
        };
        if date > latest.as_str() { *latest = date.into(); *latest_path = path; }
    }

    fn finish(&mut self) {
        // Filesystem listings expose local calendar times without timezone
        // offsets. Compare the displayed calendar values consistently; retain
        // PVD offsets in their individual fields rather than assume UTC.
        let candidates = [
            ("Latest file date", &self.latest_file_date),
            ("Latest directory date", &self.latest_directory_date),
            ("PVD creation date", &self.pvd_created),
            ("PVD modification date", &self.pvd_modified),
        ];
        self.absolute_latest_date = candidates.iter().filter_map(|(_, date)| date.get(..19)).max().unwrap_or("").into();
        self.absolute_latest_sources = candidates.iter()
            .filter(|(_, date)| !date.is_empty() && date.get(..19) == Some(self.absolute_latest_date.as_str()))
            .map(|(label, _)| (*label).into()).collect();
    }
}

// Decode a 17-byte ISO 9660 "dec-datetime" (PVD volume dates: ASCII digits +
// a 15-minute-unit timezone offset byte).
fn decode_pvd_datetime(b: &[u8]) -> String {
    if b.len() < 17 || !b[..14].iter().all(|c| c.is_ascii_digit()) {
        return String::new();
    }
    let s = String::from_utf8_lossy(&b[..14]);
    if &s[0..4] == "0000" {
        return String::new();
    }
    let tz_q = b[16] as i8 as i32; // quarter hours from GMT
    let tz = if tz_q == 0 {
        " UTC".to_string()
    } else {
        let mins = tz_q * 15;
        format!(" UTC{}{}:{:02}", if mins >= 0 { "+" } else { "-" }, (mins.abs() / 60), mins.abs() % 60)
    };
    format!("{}-{}-{} {}:{}:{}{}", &s[0..4], &s[4..6], &s[6..8], &s[8..10], &s[10..12], &s[12..14], tz)
}

// A small number of early PlayStation master/prototype images encode the year
// 2000 as zero in both the PVD and ISO root record. Recover it only when every
// other timestamp component and the timezone agree, so an unknown or malformed
// PVD remains unreported rather than guessed.
fn decode_pvd_datetime_with_root(pvd: &[u8]) -> String {
    let Some(timestamp) = pvd.get(813..830) else { return String::new(); };
    let normal = decode_pvd_datetime(timestamp);
    if !normal.is_empty() || pvd.len() < 847 || timestamp.get(..4) != Some(b"0000")
        || !timestamp[..14].iter().all(|c| c.is_ascii_digit())
    {
        return normal;
    }
    let root = &pvd[156..190];
    let decimal = |bytes: &[u8]| std::str::from_utf8(bytes).ok()?.parse::<u8>().ok();
    let matches_root = decimal(&timestamp[4..6]) == Some(root[19])
        && decimal(&timestamp[6..8]) == Some(root[20])
        && decimal(&timestamp[8..10]) == Some(root[21])
        && decimal(&timestamp[10..12]) == Some(root[22])
        && decimal(&timestamp[12..14]) == Some(root[23]);
    if root[0] < 34 || root[25] & 2 == 0 || root[32] != 1 || root[33] != 0
        || !matches_root || timestamp[16] != root[24]
    {
        return String::new();
    }
    let year = if root[18] == 0 { 2000 } else { 1900 + root[18] as u16 };
    let tz_q = timestamp[16] as i8 as i32;
    let tz = if tz_q == 0 {
        " UTC".to_string()
    } else {
        let mins = tz_q * 15;
        format!(" UTC{}{}:{:02}", if mins >= 0 { "+" } else { "-" }, mins.abs() / 60, mins.abs() % 60)
    };
    format!("{year:04}-{}-{} {}:{}:{}{}",
        std::str::from_utf8(&timestamp[4..6]).unwrap_or(""),
        std::str::from_utf8(&timestamp[6..8]).unwrap_or(""),
        std::str::from_utf8(&timestamp[8..10]).unwrap_or(""),
        std::str::from_utf8(&timestamp[10..12]).unwrap_or(""),
        std::str::from_utf8(&timestamp[12..14]).unwrap_or(""),
        tz)
}

// Directory listings omit the root itself (and hide the '.' / '..' aliases).
// Its ISO recording date lives in the PVD's root directory record, separately
// from the volume creation/modification dates. Include it as the path '/'.
fn scan_iso_root_date(pvd: &[u8], prefix: &str, report: &mut DateReport) {
    if pvd.len() < 190 || &pvd[..7] != b"\x01CD001\x01" { return; }
    let root = &pvd[156..190];
    if root[0] < 34 || root[25] & 2 == 0 || root[32] != 1 || root[33] != 0 { return; }
    let d = &root[18..25];
    // Match the local on-disc time shown for other directory entries.
    let date = format!("{:04}-{:02}-{:02} {:02}:{:02}:{:02}", 1900 + d[0] as u16, d[1], d[2], d[3], d[4], d[5]);
    if parse_entry_datetime(&date).is_some() {
        report.entry(&date, format!("{prefix}/"), true);
    }
}

// Walk one filesystem tree for the newest entry date (files and folders).
// "YYYY-MM-DD HH:MM:SS" strings compare correctly lexicographically.
fn scan_latest_entry<F: ExtractFs>(
    fs: &mut F,
    prefix: &str,
    report: &mut DateReport,
) {
    let mut stack = vec![String::from("/")];
    while let Some(dir) = stack.pop() {
        if report.entries_scanned >= DATE_SCAN_MAX_ENTRIES {
            report.scan_limit_reached = true;
            break;
        }
        let (list, damage) = listing::watch(|| fs.ls(&dir));
        if damage.is_some() || list.is_err() { report.unreadable_directories += 1; }
        let Ok(list) = list else { continue };
        for e in list {
            if matches!(e.name.as_str(), "" | "." | "..") {
                continue;
            }
            let p = if dir == "/" { format!("/{}", e.name) } else { format!("{}/{}", dir, e.name) };
            if report.entries_scanned >= DATE_SCAN_MAX_ENTRIES {
                report.scan_limit_reached = true;
                return;
            }
            report.entry(&e.modified, format!("{prefix}{p}"), e.is_dir);
            if e.is_dir && !e.deleted {
                stack.push(p);
            }
        }
    }
}

// Scan whichever filesystem lives on this data track.
fn scan_track_dates(
    track: &DataTrack,
    prefix: &str,
    filesystem: &Option<String>,
    report: &mut DateReport,
) {
    let scanned = match detect_track_fs(track, filesystem) {
        TrackFs::Cdi => open_cdi_fs(track).map(|mut fs| scan_latest_entry(&mut fs, prefix, report)),
        TrackFs::Pce => open_pce_fs(track).map(|mut fs| scan_latest_entry(&mut fs, prefix, report)),
        TrackFs::ThreeDo => open_threedo_fs(track).map(|mut fs| scan_latest_entry(&mut fs, prefix, report)),
        TrackFs::Xdvdfs => open_xdvdfs_fs(track).map(|mut fs| scan_latest_entry(&mut fs, prefix, report)),
        TrackFs::Gcm => open_gcm_fs(track).map(|mut fs| scan_latest_entry(&mut fs, prefix, report)),
        TrackFs::Hfs => open_hfs_fs(track).map(|mut fs| scan_latest_entry(&mut fs, prefix, report)),
        TrackFs::Udf => open_udf_fs(track).map(|mut fs| scan_latest_entry(&mut fs, prefix, report)),
        TrackFs::Iso => open_iso_fs(track).map(|fs| {
            let ns = match filesystem.as_deref() {
                Some("Joliet") => NameSpace::Joliet,
                Some("Rock Ridge") => NameSpace::RockRidge,
                _ => NameSpace::Iso,
            };
            let mut ie = IsoExtract { fs: &fs, ns };
            scan_latest_entry(&mut ie, prefix, report);
        }),
    };
    if scanned.is_err() {
        report.unreadable_directories += 1;
    }
}

#[tauri::command(async)]
fn disc_date_report(image_path: String, filesystem: Option<String>) -> Result<DateReport, String> {
    let lower = image_path.to_lowercase();
    let path = Path::new(&image_path);
    let volumes = if filesystem.is_none() { lindbergh::discover(path) }
        else { lindbergh::select(path, filesystem.as_deref())?.into_iter().collect() };
    if !volumes.is_empty() {
        let mut report = DateReport::default();
        for volume in volumes {
            let prefix = format!("[{}] ", volume.label());
            let reader = volume.open(path)?;
            if let Some(pvd) = volume.read(path, 16) {
                let created = decode_pvd_datetime_with_root(&pvd);
                let modified = decode_pvd_datetime(&pvd[830..847]);
                if created > report.pvd_created { report.pvd_created = created; }
                if modified > report.pvd_modified { report.pvd_modified = modified; }
                scan_iso_root_date(&pvd, &prefix, &mut report);
            }
            let mut view = IsoExtract { fs: &reader, ns: NameSpace::Iso };
            scan_latest_entry(&mut view, &prefix, &mut report);
        }
        report.finish();
        return Ok(report);
    }

    // Multi-track images: enumerate every data track (one per session on
    // multi-session discs) so the scan covers the entire disc.
    let tracks: Vec<DataTrack> = if lower.ends_with(".cdi") {
        parse_cdi_all_data_tracks(path).unwrap_or_default().into_iter().map(|(t, _)| t).collect()
    } else if lower.ends_with(".cue") {
        parse_cue_all_data_tracks(path).unwrap_or_default()
    } else {
        vec![]
    };

    let mut report = DateReport::default();

    if !tracks.is_empty() {
        let multi = tracks.len() > 1;
        for (i, t) in tracks.iter().enumerate() {
            let prefix = if multi { format!("[Data track {}] ", i + 1) } else { String::new() };
            // Per-session PVD: keep the newest volume dates across sessions.
            if let Ok(mut f) = File::open(&t.bin_path) {
                if let Some(d) = read_track_logical(&mut f, t, 16 + t.lba_offset) {
                    if d[0] == 1 && &d[1..6] == b"CD001" {
                        let c = decode_pvd_datetime_with_root(&d);
                        let m = decode_pvd_datetime(&d[830..847]);
                        if c > report.pvd_created { report.pvd_created = c; }
                        if m > report.pvd_modified { report.pvd_modified = m; }
                        scan_iso_root_date(&d, &prefix, &mut report);
                    }
                }
            }
            scan_track_dates(t, &prefix, &filesystem, &mut report);
        }
    } else {
        // Flat/other images: PVD via the universal sector reader, tree via the
        // regular listing dispatch (always from the root — not the current view).
        if let Ok(sec) = read_sector_impl(&image_path, 16) {
            let off = sec.user_data_offset as usize;
            if sec.bytes.len() >= off + 2048 {
                let d = &sec.bytes[off..off + 2048];
                if d[0] == 1 && &d[1..6] == b"CD001" {
                    report.pvd_created = decode_pvd_datetime_with_root(d);
                    report.pvd_modified = decode_pvd_datetime(&d[830..847]);
                    scan_iso_root_date(d, "", &mut report);
                }
            }
        }
        let mut stack = vec![String::from("/")];
        'directories: while let Some(dir) = stack.pop() {
            if report.entries_scanned >= DATE_SCAN_MAX_ENTRIES {
                report.scan_limit_reached = true;
                break;
            }
            let Ok(list) = list_disc_contents(image_path.clone(), dir.clone(), filesystem.clone(), false) else {
                report.unreadable_directories += 1;
                continue;
            };
            for e in list {
                if matches!(e.name.as_str(), "" | "." | "..") {
                    continue;
                }
                let p = if dir == "/" { format!("/{}", e.name) } else { format!("{}/{}", dir, e.name) };
                if report.entries_scanned >= DATE_SCAN_MAX_ENTRIES {
                    report.scan_limit_reached = true;
                    break 'directories;
                }
                report.entry(&e.modified, p.clone(), e.is_dir);
                if e.is_dir && !e.deleted {
                    stack.push(p);
                }
            }
        }
    }
    report.finish();
    Ok(report)
}

// ── Opening a disc image from the OS (file associations, "Open with") ─────────
//
// Windows and Linux hand the path over as a launch argument; macOS instead sends
// an Apple Event, surfaced by Tauri as RunEvent::Opened. Either way the path lands
// here, and the frontend collects it once the webview is ready — the window may not
// exist yet at launch, so it can't simply be pushed.
struct PendingOpen(Mutex<Option<String>>);

// Pick the disc image out of a process argv. Skips argv[0] and anything that looks
// like a flag, and requires the path to exist, so dev-server switches and stray
// arguments can't be mistaken for a file to open.
fn image_arg(argv: &[String]) -> Option<String> {
    argv.iter()
        .skip(1)
        .find(|a| !a.starts_with('-') && Path::new(a).is_file())
        .cloned()
}

// Record a path for the frontend to pick up, and tell it if it is already running.
fn queue_open(app: &tauri::AppHandle, path: String) {
    use tauri::{Emitter, Manager};
    if let Some(state) = app.try_state::<PendingOpen>() {
        if let Ok(mut slot) = state.0.lock() {
            *slot = Some(path.clone());
        }
    }
    let _ = app.emit("open-disc-image", path);
    if let Some(w) = app.get_webview_window("main") {
        let _ = w.set_focus();
    }
}

// Hand over (and clear) any path the OS asked us to open.
#[tauri::command]
fn take_pending_open(state: tauri::State<'_, PendingOpen>) -> Option<String> {
    state.0.lock().ok().and_then(|mut s| s.take())
}

// The disc's own name — the volume label a CD shows when mounted (e.g. "TOKI_MIDI").
// It lives in the filesystem, not the image filename, and each filesystem keeps it
// somewhere different. Returns an empty string when the disc carries no label, so
// callers can fall back to the file name.
/// Pull a PS3 disc's own title out of PS3_GAME/PARAM.SFO, falling back to the
/// title ID in PS3_DISC.SFB. Returns None when neither file is there, which is
/// the normal case for any non-PS3 UDF disc.
fn ps3_disc_title(track: &DataTrack) -> Option<String> {
    let tmp = std::env::temp_dir().join(format!("dx_sfo_{}", std::process::id()));
    let tmp_str = tmp.to_string_lossy().into_owned();

    let read_one = |path: &str| -> Option<Vec<u8>> {
        let mut fs = open_udf_fs(track).ok()?;
        fs.extract_file(path, &tmp_str).ok()?;
        let bytes = fs::read(&tmp).ok();
        let _ = fs::remove_file(&tmp);
        bytes
    };

    let sfo = read_one("/PS3_GAME/PARAM.SFO").and_then(|b| ps3_meta::parse_sfo(&b).ok());
    let sfb = read_one("/PS3_DISC.SFB").and_then(|b| ps3_meta::parse_sfb(&b).ok());
    if sfo.is_none() && sfb.is_none() {
        return None;
    }
    let title = ps3_meta::disc_title(sfo.as_ref(), sfb.as_ref());
    (!title.is_empty()).then_some(title)
}

/// Lets the three reader types be treated alike for the signature check.
trait ThreeDoSigned {
    fn status(&mut self) -> threedo_filesystem::SignatureStatus;
    fn detail(&self) -> Option<threedo_filesystem::SignatureDetail>;
}

impl<F: std::io::Read + std::io::Seek> ThreeDoSigned for threedo_filesystem::ThreeDOFs<F> {
    fn status(&mut self) -> threedo_filesystem::SignatureStatus {
        self.signature_status()
    }
    fn detail(&self) -> Option<threedo_filesystem::SignatureDetail> {
        self.signature_detail()
    }
}

/// Whether a 3DO disc was signed, for the path bar. The result is the label,
/// optionally followed by "|<n>" giving how many payload signatures verified.
/// Empty for every other disc.
#[tauri::command(async)]
fn threedo_signature_status(image_path: String, filesystem: Option<String>) -> String {
    // A data-only cue is opened without naming a filesystem, and every 3DO disc
    // here is exactly that, so detect rather than give up when none is passed.
    let filesystem = match filesystem.filter(|f| !f.is_empty()) {
        Some(f) => f,
        None => get_disc_filesystems(image_path.clone())
            .ok()
            .and_then(|f| f.into_iter().next())
            .unwrap_or_default(),
    };
    if filesystem != "3DO OperaFS" {
        return String::new();
    }
    let path = Path::new(&image_path);
    let lower = image_path.to_lowercase();

    // The count of payload signatures checked rides along with the verdict, so
    // "Signed" can say how much was actually verified.
    let checked = |mut fs: Box<dyn ThreeDoSigned>| {
        let status = fs.status();
        (status, fs.detail())
    };
    let result = if lower.ends_with(".chd") {
        open_threedo_chd(path).map(|fs| checked(Box::new(fs)))
    } else if lower.ends_with(".cue") || lower.ends_with(".mds") || lower.ends_with(".nrg")
        || lower.ends_with(".ccd") || lower.ends_with(".cdi") || lower.ends_with(".gdi")
        || lower.ends_with(".b5t") || lower.ends_with(".b6t") || lower.ends_with(".cif")
    {
        parse_track(&image_path).and_then(|t| open_threedo_fs(&t).map(|fs| checked(Box::new(fs))))
    } else {
        let t = raw_data_track(path);
        open_threedo_fs(&t).map(|fs| checked(Box::new(fs)))
    };

    let Ok((status, detail)) = result else { return String::new() };
    match (status.label(), detail) {
        ("", _) => String::new(),
        (label, Some(d)) if d.verified > 0 => format!("{label}|{}", d.verified),
        (label, _) => label.to_string(),
    }
}

/// Filename decoding for HFS volumes: 0 auto, 1 Mac OS Roman, 2 Shift-JIS.
#[tauri::command]
fn set_hfs_encoding(mode: u8) {
    hfs_filesystem::ENCODING_OVERRIDE.store(mode, std::sync::atomic::Ordering::Relaxed);
}

#[tauri::command(async)]
fn disc_volume_label(image_path: String, filesystem: Option<String>) -> String {
    let path = Path::new(&image_path);
    if let Ok(Some(volume)) = lindbergh::select(path, filesystem.as_deref()) { return volume.id; }
    let lower = image_path.to_lowercase();

    // Track-based images (cue/mds/nrg/...) go through the same dispatch the
    // browser uses, so the label matches whichever filesystem is being shown.
    let track = if lower.ends_with(".cue") || lower.ends_with(".mds") || lower.ends_with(".nrg")
        || lower.ends_with(".ccd") || lower.ends_with(".cdi") || lower.ends_with(".gdi")
        || lower.ends_with(".b5t") || lower.ends_with(".b6t") || lower.ends_with(".cif")
    {
        parse_track(&image_path).ok()
    } else if !lower.ends_with(".chd") && !lower.ends_with(".iso.zst") {
        Some(raw_data_track(path))
    } else {
        None
    };

    let label = match track {
        Some(t) => match detect_track_fs(&t, &filesystem) {
            TrackFs::Cdi => open_cdi_fs(&t).map(|f| f.volume_id.clone()).unwrap_or_default(),
            TrackFs::Hfs => open_hfs_fs(&t).map(|f| f.volume_name.clone()).unwrap_or_default(),
            TrackFs::Udf => {
                let vol = open_udf_fs(&t).map(|f| f.volume_name.clone()).unwrap_or_default();
                // PS3 discs leave the UDF label generic or blank; the name a
                // player would recognise is inside PARAM.SFO instead.
                if vol.trim().is_empty() || vol.trim().eq_ignore_ascii_case("PS3VOLUME") {
                    ps3_disc_title(&t).unwrap_or(vol)
                } else {
                    vol
                }
            }
            TrackFs::Iso => open_iso_image(&image_path, &t).map(|f| f.volume_identifier().to_string()).unwrap_or_default(),
            // GameCube/Wii, Xbox and 3DO carry a title rather than a volume label;
            // nothing dependable to show, so fall back to the file name.
            _ => String::new(),
        },
        None => String::new(),
    };
    label.trim().trim_end_matches('\u{0}').trim().to_string()
}

// Count the CD-ROM XA streaming files under `dir_path`, so a bulk extraction can
// ask how to handle them rather than silently picking a width. Only the ISO 9660
// lister reports `is_xa`, so other filesystems correctly yield zero and are never
// prompted. One sector is read per file, which is affordable on an explicit action.
#[tauri::command(async)]
fn count_xa_files(image_path: String, dir_path: String, filesystem: Option<String>) -> u32 {
    let mut count = 0u32;
    let mut scanned = 0u32;
    let mut stack = vec![if dir_path.is_empty() { "/".to_string() } else { dir_path }];
    while let Some(dir) = stack.pop() {
        if scanned > 200_000 {
            break; // runaway guard, same spirit as the date scan
        }
        let Ok(list) = list_disc_contents(image_path.clone(), dir.clone(), filesystem.clone(), false) else {
            continue;
        };
        for e in list {
            if matches!(e.name.as_str(), "" | "." | "..") {
                continue;
            }
            scanned += 1;
            let p = if dir == "/" { format!("/{}", e.name) } else { format!("{}/{}", dir, e.name) };
            if e.is_dir {
                if !e.deleted { stack.push(p); }
            } else if e.is_xa {
                count += 1;
            }
        }
    }
    count
}

// If a .bin belongs to a cue sheet in the same folder, return that .cue so the
// app can open the whole disc (all tracks) instead of one bare track file.
#[tauri::command(async)]
fn find_cue_for_bin(bin_path: String) -> Option<String> {
    let p = Path::new(&bin_path);
    if !p.extension().is_some_and(|e| e.eq_ignore_ascii_case("bin")) {
        return None;
    }
    let dir = p.parent()?;
    let bin_name = p.file_name()?.to_str()?.to_lowercase();
    for e in fs::read_dir(dir).ok()?.flatten() {
        let path = e.path();
        if !path.extension().is_some_and(|x| x.eq_ignore_ascii_case("cue")) {
            continue;
        }
        if let Ok(text) = fs::read_to_string(&path) {
            let referenced = text.lines().any(|l| {
                let t = l.trim();
                t.to_uppercase().starts_with("FILE ")
                    && extract_quoted(t).is_some_and(|n| n.to_lowercase() == bin_name)
            });
            if referenced {
                return Some(path.to_string_lossy().into_owned());
            }
        }
    }
    None
}

fn preview_dir() -> PathBuf {
    std::env::temp_dir().join("disc-xplorer-preview")
}

// Best-effort wipe of the preview folder (previews are read-only, so clear the
// bit first — Windows refuses to delete read-only files). Runs at startup (in
// case the last exit was a crash) and when the main window closes.
fn cleanup_preview_dir() {
    let dir = preview_dir();
    if let Ok(rd) = fs::read_dir(&dir) {
        for entry in rd.flatten() {
            if let Ok(meta) = entry.metadata() {
                let mut p = meta.permissions();
                #[allow(clippy::permissions_set_readonly_false)]
                p.set_readonly(false);
                let _ = fs::set_permissions(entry.path(), p);
            }
        }
    }
    let _ = fs::remove_dir_all(&dir);
}

// Extract a file into the preview temp folder; optionally read-only (so a
// viewer's edits can't masquerade as changes to the disc image).
fn extract_to_preview(image_path: String, file_path: String, filesystem: Option<String>, readonly: bool) -> Result<PathBuf, String> {
    let name = Path::new(&file_path)
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or("Invalid file name")?;
    let dir = preview_dir();
    fs::create_dir_all(&dir).map_err(|e| format!("Cannot create preview folder: {e}"))?;
    let dest = dir.join(sanitize_component(name));
    if dest.exists() {
        // Earlier previews are read-only; clear the bit so overwrite succeeds.
        if let Ok(meta) = fs::metadata(&dest) {
            let mut p = meta.permissions();
            #[allow(clippy::permissions_set_readonly_false)]
            p.set_readonly(false);
            let _ = fs::set_permissions(&dest, p);
        }
    }
    // This thread may have run an extraction with other settings before.
    APPLE_DOUBLE.with(|c| c.set(false));
    XA_MODE.with(|c| c.set(XA_CONTENT));
    extract_single_file(image_path, file_path, dest.to_string_lossy().into_owned(), filesystem)?;
    if readonly {
        if let Ok(meta) = fs::metadata(&dest) {
            let mut p = meta.permissions();
            p.set_readonly(true);
            let _ = fs::set_permissions(&dest, p);
        }
    }
    Ok(dest)
}

// Extract a file to a temp location, mark it read-only, and open it with the
// system's default application.
#[tauri::command(async)]
fn open_file_preview(app: tauri::AppHandle, image_path: String, file_path: String, filesystem: Option<String>) -> Result<(), String> {
    use tauri_plugin_opener::OpenerExt;
    let dest = extract_to_preview(image_path, file_path, filesystem, true)?;
    app.opener()
        .open_path(dest.to_string_lossy(), None::<&str>)
        .map_err(|e| format!("Cannot open preview: {e}"))
}

// Extract a nested disc image to a temp location and return its path so the
// frontend can open it in Disc Xplorer itself.
#[tauri::command(async)]
fn extract_nested_image(image_path: String, file_path: String, filesystem: Option<String>) -> Result<String, String> {
    let dest = extract_to_preview(image_path, file_path, filesystem, false)?;
    Ok(dest.to_string_lossy().into_owned())
}

// Extraction core: resolves the image format and writes the selected file (any
// filesystem, fork, or XA mode) to `dest_path`.
fn extract_single_file(image_path: String, file_path: String, dest_path: String, filesystem: Option<String>) -> Result<(), String> {
    dispatch_single_file(image_path, file_path, filesystem, &mut entry_tools::Output::Disk(&dest_path))
}

fn dispatch_single_file(image_path: String, file_path: String, filesystem: Option<String>, target: &mut entry_tools::Output<'_>) -> Result<(), String> {
    let path = image_path.as_str();
    if let Some(volume) = lindbergh::select(Path::new(path), filesystem.as_deref())? {
        return target.iso_volume(&volume.open(Path::new(path))?, &file_path, volume.base / 2048);
    }

    if needs_raw_volume(path) {
        let mut raw = open_raw_volume(path)?;
        let name = raw_volume_fs(&mut raw, filesystem.as_deref());
        return with_raw_volume!(raw, fs, Some(name.as_str()), target.copy(&mut fs, &file_path));
    }

    if Path::new(path).is_dir() {
        let src = Path::new(path).join(file_path.trim_start_matches('/'));
        target.host(&src)?;
        return Ok(());
    }

    let lower = path.to_lowercase();
    let ns = match filesystem.as_deref() {
        Some("Joliet") => NameSpace::Joliet,
        Some("Rock Ridge") => NameSpace::RockRidge,
        _ => NameSpace::Iso,
    };

    // KryoFlux flux dump: decode the stream set to a sector image, mount FAT.
    if lower.ends_with(".raw") && kryoflux::is_kryoflux_stream(Path::new(path)) {
        let img = kryoflux::floppy_image(Path::new(path))?;
        return target.copy(&mut fat_filesystem::FatFs::new(std::io::Cursor::new(img))?, &file_path);
    }

    if lower.ends_with(".cue") || lower.ends_with(".mds") || lower.ends_with(".nrg") || lower.ends_with(".ccd") || lower.ends_with(".cdi") || lower.ends_with(".gdi") || lower.ends_with(".b5t") || lower.ends_with(".b6t") || lower.ends_with(".cif") {
        let track = parse_track(path)?;
        if filesystem.as_deref() == Some("El Torito") {
            target.el_torito(&track, &file_path)
        } else {
            match detect_track_fs(&track, &filesystem) {
                TrackFs::Cdi => target.copy(&mut open_cdi_fs(&track)?, &file_path),
                TrackFs::Pce => target.copy(&mut open_pce_fs(&track)?, &file_path),
                TrackFs::ThreeDo => target.copy(&mut open_threedo_fs(&track)?, &file_path),
                TrackFs::Xdvdfs => target.copy(&mut open_xdvdfs_fs(&track)?, &file_path),
                TrackFs::Gcm => target.copy(&mut open_gcm_fs(&track)?, &file_path),
                TrackFs::Hfs => target.copy(&mut open_hfs_fs(&track)?, &file_path),
                TrackFs::Udf => target.copy(&mut open_udf_fs(&track)?, &file_path),
                TrackFs::Iso =>
                    target.iso(&open_iso_image(path, &track)?, &file_path, ns),
            }
        }
    } else if lower.ends_with(".chd") {
        // Callers do not always name a filesystem; detect rather than assume ISO.
        let filesystem = filesystem.or_else(|| detect_filesystems_chd(Path::new(path)).into_iter().next());
        if filesystem.as_deref() == Some("3DO OperaFS") {
            target.copy(&mut open_threedo_chd(Path::new(path))?, &file_path)
        } else if filesystem.as_deref() == Some("XDVDFS") {
            target.copy(&mut open_xdvdfs_chd(Path::new(path))?, &file_path)
        } else if filesystem.as_deref() == Some("GameCube GCM") || filesystem.as_deref() == Some("Wii GCM") {
            target.copy(&mut open_gcm_chd(Path::new(path))?, &file_path)
        } else {
            target.iso(&open_chd_iso(Path::new(path))?, &file_path, ns)
        }
    } else if lower.ends_with(".cso") || lower.ends_with(".ciso") || lower.ends_with(".zso") {
        target.iso(&open_cso_fs(Path::new(path))?, &file_path, ns)
    } else if lower.ends_with(".ecm") {
        target.iso(&open_ecm_fs(Path::new(path))?, &file_path, ns)
    } else if lower.ends_with(".uif") {
        target.iso(&open_uif_fs(Path::new(path))?, &file_path, ns)
    } else if is_aaru_ext(&lower) {
        Err("AaruFormat full browsing is not yet supported".to_string())
    } else if lower.ends_with(".skeleton") {
        target.iso(&open_skeleton_fs(Path::new(path))?, &file_path, ns)
    } else if lower.ends_with(".skeleton.zst") || lower.ends_with(".iso.zst") || lower.ends_with(".img.zst") {
        target.iso(&open_zst_fs(Path::new(path))?, &file_path, ns)
    } else if lower.ends_with(".wbfs") {
        with_wbfs_gcm!(Path::new(path), fs, target.copy(&mut fs, &file_path))
    } else if lower.ends_with(".gcz") {
        with_gcz_gcm!(Path::new(path), fs, target.copy(&mut fs, &file_path))
    } else if lower.ends_with(".rvz") || lower.ends_with(".wia") {
        with_wia_gcm!(Path::new(path), fs, target.copy(&mut fs, &file_path))
    } else if lower.ends_with(".wua") {
        target.copy(&mut zarchive::ZArchive::open(Path::new(path))?, &file_path)
    } else if is_nds_path(&lower) {
        target.copy(&mut nitro_filesystem::NitroFs::open(Path::new(path))?, &file_path)
    } else if lower.ends_with(".cab") {
        target.copy(&mut cab_archive::CabArchive::open(Path::new(path))?, &file_path)
    } else if lower.ends_with(".vpk") {
        target.copy(&mut vpk_archive::VpkArchive::open(Path::new(path))?, &file_path)
    } else if is_zip_path(&lower) {
        target.copy(&mut zip_archive::ZipArchive::open(Path::new(path))?, &file_path)
    } else if is_tar_path(&lower) {
        target.copy(&mut tar_archive::TarArchive::open(Path::new(path))?, &file_path)
    } else if lower.ends_with(".wux") || lower.ends_with(".wud") {
        let p = Path::new(path);
        let norm = file_path.trim_start_matches('/');
        if norm == "GM" || norm.starts_with("GM/") {
            let inner = norm.strip_prefix("GM").unwrap();
            let inner = if inner.is_empty() { "".to_string() } else { inner.to_string() };
            let (fst, mut reader, key) = open_wiiu_gm_fst(p)?;
            target.wiiu_gm(&fst, &mut reader, &inner, &key)
        } else {
            let inner = if norm == "SI" || norm.starts_with("SI/") {
                let s = norm.strip_prefix("SI").unwrap();
                if s.is_empty() { "".to_string() } else { s.to_string() }
            } else {
                file_path.clone()
            };
            let (fst, mut reader, key) = open_wiiu_si_fst(p)?;
            target.wiiu_si(&fst, &mut reader, &inner, key.as_ref())
        }
    } else if lower.ends_with(".scram") {
        let track = parse_scram_for_data_track(Path::new(path));
        if cdi_filesystem::is_cdi_disc(&track.bin_path, track.track_offset, track.user_data_offset, track.lba_offset, track.descramble) {
            target.copy(&mut open_cdi_fs(&track)?, &file_path)
        } else if pce_filesystem::is_pce_disc(&track.bin_path, track.track_offset, track.user_data_offset) {
            target.copy(&mut open_pce_fs(&track)?, &file_path)
        } else if threedo_filesystem::is_threedo_disc(&track.bin_path, track.track_offset, track.user_data_offset) {
            target.copy(&mut open_threedo_fs(&track)?, &file_path)
        } else if udf_filesystem::is_udf_disc(&track.bin_path, track.track_offset, track.user_data_offset) {
            target.copy(&mut open_udf_fs(&track)?, &file_path)
        } else if hfs_filesystem::is_hfs_disc(&track.bin_path, track.track_offset, track.user_data_offset) {
            target.copy(&mut open_hfs_fs(&track)?, &file_path)
        } else {
            target.iso(&open_iso_fs(&track)?, &file_path, ns)
        }
    } else if lower.ends_with(".sdram") {
        let file = File::open(path).map_err(|e| format!("Cannot open: {e}"))?;
        target.iso(&ISO9660::new(SdramReader { file }).map_err(|e| format!("Invalid SDRAM image: {e}"))?, &file_path, ns)
    } else if lower.ends_with(".sbram") {
        let file = File::open(path).map_err(|e| format!("Cannot open: {e}"))?;
        target.iso(&ISO9660::new(SbramReader { file, lba_base: 0 }).map_err(|e| format!("Invalid SBRAM image: {e}"))?, &file_path, ns)
    } else if lower.ends_with(".mdx") {
        let path_obj = Path::new(path);
        let track = parse_mdx_as_data_track(path_obj);
        if track.user_data_offset > 0 {
            if cdi_filesystem::is_cdi_disc(&track.bin_path, track.track_offset, track.user_data_offset, track.lba_offset, track.descramble) {
                target.copy(&mut open_cdi_fs(&track)?, &file_path)
            } else if pce_filesystem::is_pce_disc(&track.bin_path, track.track_offset, track.user_data_offset) {
                target.copy(&mut open_pce_fs(&track)?, &file_path)
            } else if threedo_filesystem::is_threedo_disc(&track.bin_path, track.track_offset, track.user_data_offset) {
                target.copy(&mut open_threedo_fs(&track)?, &file_path)
            } else if hfs_filesystem::is_hfs_disc(&track.bin_path, track.track_offset, track.user_data_offset) {
                target.copy(&mut open_hfs_fs(&track)?, &file_path)
            } else if udf_filesystem::is_udf_disc(&track.bin_path, track.track_offset, track.user_data_offset) {
                target.copy(&mut open_udf_fs(&track)?, &file_path)
            } else {
                target.iso(&open_iso_fs(&track)?, &file_path, ns)
            }
        } else {
            target.iso(&open_iso_fs_mdx(path_obj)?, &file_path, ns)
        }
    } else {
        let path_obj = Path::new(path);
        let user_data_offset = detect_raw_sector_offset(path_obj).unwrap_or(0);
        if filesystem.as_deref() == Some("El Torito") {
            return target.el_torito(&raw_data_track(path_obj), &file_path);
        }
        if user_data_offset == 0 && matches!(filesystem.as_deref(), Some("FAT12") | Some("FAT16")) {
            let file = File::open(path).map_err(|e| format!("Cannot open file: {e}"))?;
            return target.copy(&mut fat_filesystem::FatFs::new(file)?, &file_path);
        }
        if pce_filesystem::is_pce_disc(path_obj, 0, user_data_offset) {
            let file = File::open(path).map_err(|e| format!("Cannot open file: {e}"))?;
            return target.copy(&mut pce_filesystem::PceFs::new(file, 0, user_data_offset)?, &file_path);
        }
        if threedo_filesystem::is_threedo_disc(path_obj, 0, user_data_offset) {
            let file = File::open(path).map_err(|e| format!("Cannot open file: {e}"))?;
            let stride = threedo_filesystem::default_stride(user_data_offset);
            return target.copy(&mut threedo_filesystem::ThreeDOFs::new(file, 0, user_data_offset, stride)?, &file_path);
        }
        if fs_matches(&filesystem, "XDVDFS") && user_data_offset == 0 && xdvdfs_filesystem::is_xdvdfs_disc(path_obj, 0) {
            let file = File::open(path).map_err(|e| format!("Cannot open file: {e}"))?;
            return target.copy(&mut xdvdfs_filesystem::XDVDFSFs::new(file, 0)?, &file_path);
        }
        if fs_matches(&filesystem, "FATX") && user_data_offset == 0 && fatx_filesystem::is_fatx_image(path_obj) {
            let file = File::open(path).map_err(|e| format!("Cannot open file: {e}"))?;
            return target.copy(&mut fatx_filesystem::FatxFs::new(file)?, &file_path);
        }
        if fs_matches_gcm(&filesystem) && user_data_offset == 0 {
            if let Ok(f) = File::open(path) {
                if let Ok(part) = wii_partition::WiiPartReader::open(f) {
                    if let Ok(mut wfs) = gcm_filesystem::GcmFs::new(part, 0) {
                        return target.copy(&mut wfs, &file_path);
                    }
                }
            }
            if gcm_filesystem::detect_gcm_disc(path_obj).is_some() {
                let file = File::open(path).map_err(|e| format!("Cannot open file: {e}"))?;
                return target.copy(&mut gcm_filesystem::GcmFs::new(file, 0)?, &file_path);
            }
        }
        if fs_matches_udf(&filesystem) && udf_filesystem::is_udf_disc(path_obj, 0, user_data_offset) {
            let file = File::open(path).map_err(|e| format!("Cannot open file: {e}"))?;
            if let Ok(mut udf) = udf_filesystem::UdfFs::new(file, 0, user_data_offset) {
                return target.copy(&mut udf, &file_path);
            }
        }
        if fs_matches(&filesystem, "HFS") && hfs_filesystem::is_hfs_disc(path_obj, 0, user_data_offset) {
            let file = File::open(path).map_err(|e| format!("Cannot open file: {e}"))?;
            return target.copy(&mut hfs_filesystem::HfsFs::new(file, 0, user_data_offset)?, &file_path);
        }
        if user_data_offset > 0 {
            let file = File::open(path).map_err(|e| format!("Cannot open file: {e}"))?;
            let reader = MultiTrackBinReader::single(file, 0, user_data_offset, RAW_SECTOR_SIZE, 0);
            let fs = ISO9660::new(reader).map_err(|e| format!("Invalid disc image: {e}"))?;
            target.iso(&fs, &file_path, ns)
        } else {
            with_fs!(image_path, fs, target.iso(&fs, &file_path, ns))
        }
    }
}

#[tauri::command]
async fn save_directory(cancel_state: tauri::State<'_, ExtractCancelState>, image_path: String, dir_path: String, dest_path: String, filesystem: Option<String>, apple_double: bool, xa_mode: u8) -> Result<ExtractReport, String> {
    // NOTE: must stay `async` — a synchronous command runs on the UI thread and
    // would freeze the interface (and prevent the progress modal from painting)
    // for the duration of the extraction.
    // AppleDouble sidecars for resource forks, and the CD-XA extraction mode (both
    // read by extract_file_from_fs). Extraction is synchronous, so these
    // thread-locals stay valid throughout.
    APPLE_DOUBLE.with(|c| c.set(apple_double));
    XA_MODE.with(|c| c.set(xa_mode));
    cancel_state.0.store(false, std::sync::atomic::Ordering::SeqCst);
    let mut job = ExtractJob::new(cancel_state.0.clone());
    extract_directory(&image_path, &dir_path, &dest_path, filesystem, &mut job)?;
    Ok(job.report)
}

fn extract_directory(path: &str, dir_path: &str, dest_path: &str, filesystem: Option<String>, job: &mut ExtractJob) -> Result<(), String> {
    let dest_path = sanitize_dest_leaf(dest_path);

    if let Some(volume) = lindbergh::select(Path::new(path), filesystem.as_deref())? {
        let fs = volume.open(Path::new(path))?;
        return extract_tree!(job, IsoExtract { fs: &fs, ns: NameSpace::Iso }, dir_path, &dest_path);
    }

    if needs_raw_volume(path) {
        let mut raw = open_raw_volume(path)?;
        let name = raw_volume_fs(&mut raw, filesystem.as_deref());
        return with_raw_volume!(raw, fs, Some(name.as_str()), extract_tree!(job, fs, dir_path, &dest_path));
    }

    if Path::new(path).is_dir() {
        let src = if dir_path == "/" {
            PathBuf::from(path)
        } else {
            Path::new(path).join(dir_path.trim_start_matches('/'))
        };
        copy_dir_recursive(&src, Path::new(&dest_path), job)?;
        return Ok(());
    }

    let lower = path.to_lowercase();
    let ns = match filesystem.as_deref() {
        Some("Joliet") => NameSpace::Joliet,
        Some("Rock Ridge") => NameSpace::RockRidge,
        _ => NameSpace::Iso,
    };

    // KryoFlux flux dump: decode the stream set to a sector image, mount FAT.
    if lower.ends_with(".raw") && kryoflux::is_kryoflux_stream(Path::new(path)) {
        let img = kryoflux::floppy_image(Path::new(path))?;
        return extract_tree!(job, fat_filesystem::FatFs::new(std::io::Cursor::new(img))?, dir_path, &dest_path);
    }

    if lower.ends_with(".cue") || lower.ends_with(".mds") || lower.ends_with(".nrg") || lower.ends_with(".ccd") || lower.ends_with(".cdi") || lower.ends_with(".gdi") || lower.ends_with(".b5t") || lower.ends_with(".b6t") || lower.ends_with(".cif") {
        let track = parse_track(path)?;
        if filesystem.as_deref() == Some("El Torito") {
            el_torito_extract_dir(&track, &dest_path, job)
        } else if filesystem.as_deref() == Some("Path Table") {
            Err("Path Table is a directory index; extract files via the ISO 9660 view".to_string())
        } else {
            match detect_track_fs(&track, &filesystem) {
                TrackFs::Cdi => extract_tree!(job, open_cdi_fs(&track)?, dir_path, &dest_path),
                TrackFs::Pce => extract_tree!(job, open_pce_fs(&track)?, dir_path, &dest_path),
                TrackFs::ThreeDo => extract_tree!(job, open_threedo_fs(&track)?, dir_path, &dest_path),
                TrackFs::Xdvdfs => extract_tree!(job, open_xdvdfs_fs(&track)?, dir_path, &dest_path),
                TrackFs::Gcm => extract_tree!(job, open_gcm_fs(&track)?, dir_path, &dest_path),
                TrackFs::Hfs => extract_tree!(job, open_hfs_fs(&track)?, dir_path, &dest_path),
                TrackFs::Udf => extract_tree!(job, open_udf_fs(&track)?, dir_path, &dest_path),
                TrackFs::Iso =>
                    extract_tree!(job, IsoExtract { fs: &open_iso_image(path, &track)?, ns }, dir_path, &dest_path),
            }
        }
    } else if lower.ends_with(".chd") {
        // Callers do not always name a filesystem; detect rather than assume ISO.
        let filesystem = filesystem.or_else(|| detect_filesystems_chd(Path::new(path)).into_iter().next());
        if filesystem.as_deref() == Some("3DO OperaFS") {
            extract_tree!(job, open_threedo_chd(Path::new(path))?, dir_path, &dest_path)
        } else if filesystem.as_deref() == Some("XDVDFS") {
            extract_tree!(job, open_xdvdfs_chd(Path::new(path))?, dir_path, &dest_path)
        } else if filesystem.as_deref() == Some("GameCube GCM") || filesystem.as_deref() == Some("Wii GCM") {
            extract_tree!(job, open_gcm_chd(Path::new(path))?, dir_path, &dest_path)
        } else {
            extract_tree!(job, IsoExtract { fs: &open_chd_iso(Path::new(path))?, ns }, dir_path, &dest_path)
        }
    } else if lower.ends_with(".cso") || lower.ends_with(".ciso") || lower.ends_with(".zso") {
        extract_tree!(job, IsoExtract { fs: &open_cso_fs(Path::new(path))?, ns }, dir_path, &dest_path)
    } else if lower.ends_with(".ecm") {
        extract_tree!(job, IsoExtract { fs: &open_ecm_fs(Path::new(path))?, ns }, dir_path, &dest_path)
    } else if lower.ends_with(".uif") {
        extract_tree!(job, IsoExtract { fs: &open_uif_fs(Path::new(path))?, ns }, dir_path, &dest_path)
    } else if is_aaru_ext(&lower) {
        Err("AaruFormat full browsing is not yet supported".to_string())
    } else if lower.ends_with(".skeleton") {
        extract_tree!(job, IsoExtract { fs: &open_skeleton_fs(Path::new(path))?, ns }, dir_path, &dest_path)
    } else if lower.ends_with(".skeleton.zst") || lower.ends_with(".iso.zst") || lower.ends_with(".img.zst") {
        extract_tree!(job, IsoExtract { fs: &open_zst_fs(Path::new(path))?, ns }, dir_path, &dest_path)
    } else if lower.ends_with(".wbfs") {
        with_wbfs_gcm!(Path::new(path), fs, extract_tree!(job, fs, dir_path, &dest_path))
    } else if lower.ends_with(".gcz") {
        with_gcz_gcm!(Path::new(path), fs, extract_tree!(job, fs, dir_path, &dest_path))
    } else if lower.ends_with(".rvz") || lower.ends_with(".wia") {
        with_wia_gcm!(Path::new(path), fs, extract_tree!(job, fs, dir_path, &dest_path))
    } else if lower.ends_with(".wua") {
        zarchive::ZArchive::open(Path::new(path))?.extract_directory(dir_path, &dest_path, job)
    } else if is_nds_path(&lower) {
        nitro_filesystem::NitroFs::open(Path::new(path))?.extract_directory(dir_path, &dest_path, job)
    } else if lower.ends_with(".cab") {
        cab_archive::CabArchive::open(Path::new(path))?.extract_directory(dir_path, &dest_path, job)
    } else if lower.ends_with(".vpk") {
        vpk_archive::VpkArchive::open(Path::new(path))?.extract_directory(dir_path, &dest_path, job)
    } else if is_zip_path(&lower) {
        zip_archive::ZipArchive::open(Path::new(path))?.extract_directory(dir_path, &dest_path, job)
    } else if is_tar_path(&lower) {
        tar_archive::TarArchive::open(Path::new(path))?.extract_directory(dir_path, &dest_path, job)
    } else if lower.ends_with(".wux") || lower.ends_with(".wud") {
        let p = Path::new(path);
        let norm = dir_path.trim_start_matches('/');
        if norm.is_empty() {
            // The root lists two partitions, each with its own file table. One
            // can be unreadable (a missing key) while the other is fine.
            let mut opened = false;
            for partition in ["SI", "GM"] {
                let dest = format!("{dest_path}/{partition}");
                match extract_directory(path, partition, &dest, None, job) {
                    Ok(()) => opened = true,
                    Err(e) if extract_job::is_fatal(&e) || (partition == "GM" && !opened) => return Err(e),
                    Err(e) => job.fail(&format!("/{partition}"), e),
                }
            }
            return Ok(());
        }
        if norm == "GM" || norm.starts_with("GM/") {
            let inner = norm.strip_prefix("GM").unwrap();
            let inner = if inner.is_empty() { "".to_string() } else { inner.to_string() };
            let (fst, mut reader, key) = open_wiiu_gm_fst(p)?;
            wiiu_gm_fst_extract_dir(&fst, &mut reader, &inner, &dest_path, &key, job)
        } else {
            let inner = if norm == "SI" || norm.starts_with("SI/") {
                let s = norm.strip_prefix("SI").unwrap();
                if s.is_empty() { "".to_string() } else { s.to_string() }
            } else {
                dir_path.to_string()
            };
            let (fst, mut reader, key) = open_wiiu_si_fst(p)?;
            wiiu_fst_extract_dir(&fst, &mut reader, &inner, &dest_path, key.as_ref(), job)
        }
    } else if lower.ends_with(".scram") {
        let track = parse_scram_for_data_track(Path::new(path));
        if cdi_filesystem::is_cdi_disc(&track.bin_path, track.track_offset, track.user_data_offset, track.lba_offset, track.descramble) {
            extract_tree!(job, open_cdi_fs(&track)?, dir_path, &dest_path)
        } else if pce_filesystem::is_pce_disc(&track.bin_path, track.track_offset, track.user_data_offset) {
            extract_tree!(job, open_pce_fs(&track)?, dir_path, &dest_path)
        } else if threedo_filesystem::is_threedo_disc(&track.bin_path, track.track_offset, track.user_data_offset) {
            extract_tree!(job, open_threedo_fs(&track)?, dir_path, &dest_path)
        } else if udf_filesystem::is_udf_disc(&track.bin_path, track.track_offset, track.user_data_offset) {
            extract_tree!(job, open_udf_fs(&track)?, dir_path, &dest_path)
        } else if hfs_filesystem::is_hfs_disc(&track.bin_path, track.track_offset, track.user_data_offset) {
            extract_tree!(job, open_hfs_fs(&track)?, dir_path, &dest_path)
        } else {
            extract_tree!(job, IsoExtract { fs: &open_iso_fs(&track)?, ns }, dir_path, &dest_path)
        }
    } else if lower.ends_with(".sdram") {
        let file = File::open(path).map_err(|e| format!("Cannot open: {e}"))?;
        extract_tree!(job, IsoExtract { fs: &ISO9660::new(SdramReader { file }).map_err(|e| format!("Invalid SDRAM image: {e}"))?, ns }, dir_path, &dest_path)
    } else if lower.ends_with(".sbram") {
        let file = File::open(path).map_err(|e| format!("Cannot open: {e}"))?;
        extract_tree!(job, IsoExtract { fs: &ISO9660::new(SbramReader { file, lba_base: 0 }).map_err(|e| format!("Invalid SBRAM image: {e}"))?, ns }, dir_path, &dest_path)
    } else if lower.ends_with(".mdx") {
        let path_obj = Path::new(path);
        let track = parse_mdx_as_data_track(path_obj);
        if track.user_data_offset > 0 {
            if cdi_filesystem::is_cdi_disc(&track.bin_path, track.track_offset, track.user_data_offset, track.lba_offset, track.descramble) {
                extract_tree!(job, open_cdi_fs(&track)?, dir_path, &dest_path)
            } else if pce_filesystem::is_pce_disc(&track.bin_path, track.track_offset, track.user_data_offset) {
                extract_tree!(job, open_pce_fs(&track)?, dir_path, &dest_path)
            } else if threedo_filesystem::is_threedo_disc(&track.bin_path, track.track_offset, track.user_data_offset) {
                extract_tree!(job, open_threedo_fs(&track)?, dir_path, &dest_path)
            } else if hfs_filesystem::is_hfs_disc(&track.bin_path, track.track_offset, track.user_data_offset) {
                extract_tree!(job, open_hfs_fs(&track)?, dir_path, &dest_path)
            } else if udf_filesystem::is_udf_disc(&track.bin_path, track.track_offset, track.user_data_offset) {
                extract_tree!(job, open_udf_fs(&track)?, dir_path, &dest_path)
            } else {
                extract_tree!(job, IsoExtract { fs: &open_iso_fs(&track)?, ns }, dir_path, &dest_path)
            }
        } else {
            extract_tree!(job, IsoExtract { fs: &open_iso_fs_mdx(path_obj)?, ns }, dir_path, &dest_path)
        }
    } else {
        let path_obj = Path::new(path);
        let user_data_offset = detect_raw_sector_offset(path_obj).unwrap_or(0);
        if filesystem.as_deref() == Some("El Torito") {
            return el_torito_extract_dir(&raw_data_track(path_obj), &dest_path, job);
        }
        if filesystem.as_deref() == Some("Path Table") {
            return Err("Path Table is a directory index; extract files via the ISO 9660 view".to_string());
        }
        if user_data_offset == 0 && matches!(filesystem.as_deref(), Some("FAT12") | Some("FAT16")) {
            let file = File::open(path).map_err(|e| format!("Cannot open file: {e}"))?;
            return extract_tree!(job, fat_filesystem::FatFs::new(file)?, dir_path, &dest_path);
        }
        if pce_filesystem::is_pce_disc(path_obj, 0, user_data_offset) {
            let file = File::open(path).map_err(|e| format!("Cannot open file: {e}"))?;
            return extract_tree!(job, pce_filesystem::PceFs::new(file, 0, user_data_offset)?, dir_path, &dest_path);
        }
        if threedo_filesystem::is_threedo_disc(path_obj, 0, user_data_offset) {
            let file = File::open(path).map_err(|e| format!("Cannot open file: {e}"))?;
            let stride = threedo_filesystem::default_stride(user_data_offset);
            return extract_tree!(job, threedo_filesystem::ThreeDOFs::new(file, 0, user_data_offset, stride)?, dir_path, &dest_path);
        }
        if fs_matches(&filesystem, "XDVDFS") && user_data_offset == 0 && xdvdfs_filesystem::is_xdvdfs_disc(path_obj, 0) {
            let file = File::open(path).map_err(|e| format!("Cannot open file: {e}"))?;
            return extract_tree!(job, xdvdfs_filesystem::XDVDFSFs::new(file, 0)?, dir_path, &dest_path);
        }
        if fs_matches(&filesystem, "FATX") && user_data_offset == 0 && fatx_filesystem::is_fatx_image(path_obj) {
            let file = File::open(path).map_err(|e| format!("Cannot open file: {e}"))?;
            return extract_tree!(job, fatx_filesystem::FatxFs::new(file)?, dir_path, &dest_path);
        }
        if fs_matches_gcm(&filesystem) && user_data_offset == 0 {
            if let Ok(f) = File::open(path) {
                if let Ok(part) = wii_partition::WiiPartReader::open(f) {
                    if let Ok(wfs) = gcm_filesystem::GcmFs::new(part, 0) {
                        return extract_tree!(job, wfs, dir_path, &dest_path);
                    }
                }
            }
            if gcm_filesystem::detect_gcm_disc(path_obj).is_some() {
                let file = File::open(path).map_err(|e| format!("Cannot open file: {e}"))?;
                return extract_tree!(job, gcm_filesystem::GcmFs::new(file, 0)?, dir_path, &dest_path);
            }
        }
        if fs_matches_udf(&filesystem) && udf_filesystem::is_udf_disc(path_obj, 0, user_data_offset) {
            let file = File::open(path).map_err(|e| format!("Cannot open file: {e}"))?;
            if let Ok(udf) = udf_filesystem::UdfFs::new(file, 0, user_data_offset) {
                return extract_tree!(job, udf, dir_path, &dest_path);
            }
        }
        if fs_matches(&filesystem, "HFS") && hfs_filesystem::is_hfs_disc(path_obj, 0, user_data_offset) {
            let file = File::open(path).map_err(|e| format!("Cannot open file: {e}"))?;
            return extract_tree!(job, hfs_filesystem::HfsFs::new(file, 0, user_data_offset)?, dir_path, &dest_path);
        }
        if user_data_offset > 0 {
            let file = File::open(path).map_err(|e| format!("Cannot open file: {e}"))?;
            let reader = MultiTrackBinReader::single(file, 0, user_data_offset, RAW_SECTOR_SIZE, 0);
            let fs = ISO9660::new(reader).map_err(|e| format!("Invalid disc image: {e}"))?;
            extract_tree!(job, IsoExtract { fs: &fs, ns }, dir_path, &dest_path)
        } else {
            with_fs!(path, fs, extract_tree!(job, IsoExtract { fs: &fs, ns }, dir_path, &dest_path))
        }
    }
}

// Tauri's macOS updater replaces the bundle but intentionally does not relaunch
// it. Keep the restart in the native process so an update takes effect uniformly
// on every desktop platform without another frontend plugin.
#[tauri::command]
fn relaunch_after_update(app: tauri::AppHandle) {
    app.restart();
}

fn check_update_path(path: &Path) -> Result<(), String> {
    if path.components().any(|part| part.as_os_str() == "AppTranslocation") {
        return Err("Move Disc Xplorer to Applications, then reopen it to update.".into());
    }
    Ok(())
}

#[tauri::command]
fn check_update_install_location() -> Result<(), String> {
    if cfg!(target_os = "macos") {
        check_update_path(&std::env::current_exe().map_err(|error| error.to_string())?)?;
    }
    Ok(())
}

#[cfg(test)]
mod update_location_tests {
    use super::*;

    #[test]
    fn update_location_rejects_read_only_macos_translocation() {
        assert!(check_update_path(Path::new("/private/var/folders/tmp/AppTranslocation/uuid/d/Disc Xplorer.app/Contents/MacOS/tauri-app")).is_err());
        for path in ["/Applications/Disc Xplorer.app/Contents/MacOS/tauri-app", "/Users/test/AppTranslocationNotes/Disc Xplorer.app/Contents/MacOS/tauri-app", "C:/Program Files/Disc Xplorer/tauri-app.exe"] {
            assert!(check_update_path(Path::new(path)).is_ok(), "{path}");
        }
    }
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    #[allow(unused_mut)]
    let mut builder = tauri::Builder::default();
    // Must be registered before anything else so a second launch exits early.
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    {
        builder = builder.plugin(tauri_plugin_single_instance::init(|app, argv, _cwd| {
            if let Some(path) = image_arg(&argv) {
                queue_open(app, path);
            }
        }));
    }
    builder
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_shell::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .manage(skeleton::SkeletonState::default())
        .manage(entry_tools::HashJobs::default())
        .manage(MountedImages(Mutex::new(Vec::new())))
        .manage(EmulatedDrives(Mutex::new(Vec::new())))
        .manage(SectorViewParamStore(Mutex::new(std::collections::HashMap::new())))
        .manage(WiiUKeyState(Mutex::new(None)))
        .manage(RedumperDumpState::default())
        .manage(ConvCancelState(Arc::new(std::sync::atomic::AtomicBool::new(false))))
        .manage(ExtractCancelState(Arc::new(std::sync::atomic::AtomicBool::new(false))))
        .manage(PendingOpen(Mutex::new(
            image_arg(&std::env::args().collect::<Vec<_>>()),
        )))
        .setup(|_app| {
            // Clear previews left behind by a crashed previous session.
            cleanup_preview_dir();
            Ok(())
        })
        .on_window_event(|window, event| {
            if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                if window.label() == "main" && disc_dump::prevent_close(window.app_handle()) {
                    api.prevent_close();
                }
            }
            if let tauri::WindowEvent::Destroyed = event {
                if window.label() == "main" {
                    cleanup_preview_dir();
                }
                let state = window.app_handle().state::<MountedImages>();
                let devices = state.0.lock().unwrap().clone();
                detach_all(&devices);
                #[cfg(target_os = "linux")]
                {
                    let edrives = window.app_handle().state::<EmulatedDrives>();
                    for drive in edrives.0.lock().unwrap().iter() {
                        let _ = syscmd("cdemu").args(["unload", &drive.slot]).output();
                    }
                }
            }
        })
        .manage(ctdb::Jobs::default())
        .invoke_handler(tauri::generate_handler![
            list_folder, save_file, save_directory,
            entry_tools::sector_location, entry_tools::calculate_file_hashes, entry_tools::cancel_file_hashes,
            get_cue_tracks, get_gdi_tracks, save_audio_track, save_tagged_audio_track, disc_cdtext, list_optical_drives,
            audio_export::save_browse_audio_tracks, audio_export::save_flac_album,
            ctdb::verify_audio_rip, ctdb::cancel_audio_verification, ctdb::save_audio_verification_report,
            audio_metadata::lookup_audio_releases, audio_metadata::fetch_album_cover,
            get_mds_tracks, mount_disc_image, unmount_disc_image,
            get_disc_filesystems, read_sector, subchannel::read_subchannels, find_diff_sector, get_platform, eject_disc,
            check_cdemu_installed, install_cdemu,
            get_dpm_data, get_dpm_for_sector,
            get_cdi_tracks,
            emulate_drive, eject_emulated_drive, list_emulated_drives,
            open_sector_view_window,
            widen_sector_view_for_compare, claim_sector_view_params,
            export_sector_range,
            disc_damaged_lba_ranges,
            write_text_file, audio_track_wav,
            set_wiiu_key_path, get_wiiu_key_path,
            get_redumper_version, start_redumper_dump, cancel_redumper_dump,
            get_dump_job, refine_redumper_dump, inspect_redumper_dump, refine_existing_redumper_dump, preview_redumper_command, disc_dump::show_dump_audio_files,
            ps3_iso_info, ps3_check_space, ps3_convert, path_exists,
            wiiu_conv_info, wiiu_convert, wiiu_compress_wux, convert_image, conv_cancel, extract_cancel,
            open_file_preview, extract_nested_image, find_cue_for_bin, disc_date_report,
            take_pending_open, count_xa_files, disc_volume_label, disc_info::disc_info, skeleton::create_skeleton, skeleton::cancel_skeleton, set_hfs_encoding,
            plan_batch_conversion, plan_batch_extraction,
            threedo_signature_status,
            relaunch_after_update, check_update_install_location
        ])
        .build(tauri::generate_context!())
        .expect("error while building tauri application")
        .run(|_app, _event| {
            if let tauri::RunEvent::ExitRequested { api, .. } = &_event {
                if disc_dump::prevent_close(_app) { api.prevent_exit(); }
            }
            // macOS delivers "Open with" through an Apple Event rather than argv.
            #[cfg(target_os = "macos")]
            if let tauri::RunEvent::Opened { urls } = &_event {
                if let Some(path) = urls.iter().find_map(|u| u.to_file_path().ok()) {
                    queue_open(_app, path.to_string_lossy().into_owned());
                }
            }
        });
}

#[cfg(test)]
mod sanitize_tests {
    use super::{sanitize_component, sanitize_dest_leaf};

    #[test]
    fn dest_leaf_sanitizes_only_last_component() {
        // Parent (user's chosen location) is untouched; only the leaf is scrubbed.
        assert_eq!(sanitize_dest_leaf("/Users/me/Downloads/What's new™:NS"),
                   "/Users/me/Downloads/What's new™_NS");
        // A bare leaf with no parent.
        assert_eq!(sanitize_dest_leaf("CON"), "_CON");
        // A clean path is returned unchanged.
        assert_eq!(sanitize_dest_leaf("/a/b/file.txt"), "/a/b/file.txt");
    }

    #[test]
    fn maps_separators_and_illegal_chars() {
        // The real-world HFS case: ':' (from an HFS '/') becomes safe on disk.
        assert_eq!(sanitize_component("What's new in Expander™:NS"), "What's new in Expander™_NS");
        assert_eq!(sanitize_component("a/b\\c"), "a_b_c");
        assert_eq!(sanitize_component("a<b>c:d\"e|f?g*h"), "a_b_c_d_e_f_g_h");
    }

    #[test]
    fn blocks_traversal_and_empty() {
        assert_eq!(sanitize_component(".."), "_");
        assert_eq!(sanitize_component("."), "_");
        assert_eq!(sanitize_component("..."), "_");
        // Separators stripped → collapses to one harmless component (no traversal).
        assert_eq!(sanitize_component("../../etc/passwd"), ".._.._etc_passwd");
        assert_eq!(sanitize_component("/abs/path"), "_abs_path");
        assert_eq!(sanitize_component(""), "_");
    }

    #[test]
    fn handles_windows_quirks() {
        assert_eq!(sanitize_component("trailing. "), "trailing");
        assert_eq!(sanitize_component("CON"), "_CON");
        assert_eq!(sanitize_component("com1.txt"), "_com1.txt");
        assert_eq!(sanitize_component("normal_name.txt"), "normal_name.txt");
    }
}

#[cfg(test)]
mod damage_tests {
    use super::*;
    use std::io::{Seek, SeekFrom, Write};

    #[test]
    fn cue_damage_geometry_includes_every_data_track() {
        let dir = std::env::temp_dir().join(format!(
            "disc-xplorer-damage-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
        ));
        std::fs::create_dir(&dir).unwrap();
        let first = dir.join("track 1.bin");
        let second = dir.join("track 2.bin");

        let mut first_file = File::create(&first).unwrap();
        first_file.set_len(2 * RAW_SECTOR_SIZE).unwrap();
        first_file.write_all(&[0, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0, 0, 2, 0]).unwrap();

        let mut second_file = File::create(&second).unwrap();
        second_file.set_len(152 * RAW_SECTOR_SIZE).unwrap();
        second_file.seek(SeekFrom::Start(150 * RAW_SECTOR_SIZE)).unwrap();
        // Track 2's INDEX 01 starts 150 sectors into its own file at disc LBA 452.
        second_file.write_all(&[0, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0, 0, 8, 2]).unwrap();

        let cue = dir.join("multi-data.cue");
        std::fs::write(&cue, concat!(
            "FILE \"track 1.bin\" BINARY\n",
            "  TRACK 01 MODE2/2352\n",
            "    INDEX 01 00:00:00\n",
            "FILE \"track 2.bin\" BINARY\n",
            "  TRACK 02 MODE2/2352\n",
            "    INDEX 00 00:00:00\n",
            "    INDEX 01 00:02:00\n",
        )).unwrap();

        let tracks = raw_sync_geometry(cue.to_str().unwrap()).unwrap();
        assert_eq!(tracks.len(), 2);
        assert_eq!((tracks[0].lba_base, tracks[0].total), (0, 2));
        assert_eq!((tracks[1].lba_base, tracks[1].total), (452, 2));

        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn multi_bin_reader_routes_old_session_extents_to_their_track() {
        let dir = std::env::temp_dir().join(format!(
            "disc-xplorer-multisession-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
        ));
        std::fs::create_dir(&dir).unwrap();
        let first = dir.join("first.bin");
        let last = dir.join("last.bin");

        for (path, sector, marker) in [(&first, 50u64, 0x11u8), (&last, 16u64, 0x22u8)] {
            let mut file = File::create(path).unwrap();
            file.set_len(64 * RAW_SECTOR_SIZE).unwrap();
            file.seek(SeekFrom::Start(sector * RAW_SECTOR_SIZE + 16)).unwrap();
            file.write_all(&[marker]).unwrap();
        }

        let mut reader = MultiTrackBinReader {
            tracks: vec![
                TrackFile { file: File::open(&first).unwrap(), track_offset: 0, user_data_offset: 16, stride: RAW_SECTOR_SIZE, lba_offset: 0, start_lba: 0, sector_count: 64, descramble: false },
                TrackFile { file: File::open(&last).unwrap(), track_offset: 0, user_data_offset: 16, stride: RAW_SECTOR_SIZE, lba_offset: 1000, start_lba: 1000, sector_count: 64, descramble: false },
            ],
            root_idx: 1,
            multi_bin: true,
        };

        let mut byte = [0u8; 1];
        reader.read_at(&mut byte, 16).unwrap();
        assert_eq!(byte[0], 0x22, "volume descriptors come from the newest session");
        reader.read_at(&mut byte, 50).unwrap();
        assert_eq!(byte[0], 0x11, "old-session extents stay on the earlier BIN");

        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn green_book_form2_quality_bytes_are_not_reported_as_damage() {
        let mut sector = [0u8; RAW_SECTOR_SIZE as usize];
        sector[..12].copy_from_slice(&CD_SYNC);
        sector[15] = 2;
        sector[18] = 0x20;
        sector[22] = 0x20;
        sector[2348..2352].copy_from_slice(&0xDEAD_BEEFu32.to_le_bytes());
        let mut scratch = [0u8; RAW_SECTOR_SIZE as usize];

        assert!(sector_bad(&sector, false, false, &mut scratch));
        assert!(!sector_bad(&sector, false, true, &mut scratch));

        sector[15] = 1;
        assert!(sector_bad(&sector, false, true, &mut scratch),
            "CD-i still validates Mode 1 and Mode 2 Form 1 sectors");
    }

    #[test]
    fn mds_damage_geometry_uses_declared_data_tracks_and_2448_stride() {
        let dir = std::env::temp_dir().join(format!(
            "disc-xplorer-mds-damage-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
        ));
        std::fs::create_dir(&dir).unwrap();
        let mds_path = dir.join("multi.mds");
        let mdf_path = dir.join("multi.mdf");

        let mut mds = vec![0u8; 0x400];
        mds[..MDS_SIGNATURE.len()].copy_from_slice(MDS_SIGNATURE);
        mds[0x14..0x16].copy_from_slice(&1u16.to_le_bytes());
        mds[0x50..0x54].copy_from_slice(&0x60u32.to_le_bytes());
        mds[0x60 + 0x0A] = 3;
        mds[0x60 + 0x14..0x60 + 0x18].copy_from_slice(&0x100u32.to_le_bytes());

        let configure_track = |mds: &mut [u8], block: usize, mode: u8, point: u8,
                               file_offset: u64, extra: u32, sectors: u32| {
            mds[block] = mode;
            mds[block + 1] = 8; // 96-byte subchannel follows each raw sector.
            mds[block + 4] = point;
            mds[block + 0x0C..block + 0x10].copy_from_slice(&extra.to_le_bytes());
            mds[block + 0x10..block + 0x12].copy_from_slice(&2448u16.to_le_bytes());
            mds[block + 0x28..block + 0x30].copy_from_slice(&file_offset.to_le_bytes());
            let extra = extra as usize;
            mds[extra + 4..extra + 8].copy_from_slice(&sectors.to_le_bytes());
        };
        configure_track(&mut mds, 0x100, 0xAA, 1, 0, 0x300, 2);
        configure_track(&mut mds, 0x150, 0xA9, 2, 2 * 2448, 0x308, 3);
        configure_track(&mut mds, 0x1A0, 0xAA, 3, 5 * 2448, 0x310, 3);
        std::fs::write(&mds_path, mds).unwrap();

        let mut mdf = File::create(&mdf_path).unwrap();
        mdf.set_len(8 * 2448).unwrap();
        for (offset, msf) in [(0, [0x00, 0x02, 0x00]), (5 * 2448, [0x00, 0x02, 0x10])] {
            mdf.seek(SeekFrom::Start(offset)).unwrap();
            mdf.write_all(&CD_SYNC).unwrap();
            mdf.write_all(&msf).unwrap();
            mdf.write_all(&[1]).unwrap();
        }

        let tracks = raw_sync_geometry(mds_path.to_str().unwrap()).unwrap();
        assert_eq!(tracks.len(), 2);
        assert_eq!((tracks[0].base, tracks[0].stride, tracks[0].total, tracks[0].lba_base),
                   (0, 2448, 2, 0));
        assert_eq!((tracks[1].base, tracks[1].stride, tracks[1].total, tracks[1].lba_base),
                   (5 * 2448, 2448, 3, 10));

        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn cso_reader_honors_high_bit_plain_flag_and_crosses_blocks() {
        let dir = std::env::temp_dir().join(format!(
            "disc-xplorer-cso-{}-{}", std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos(),
        ));
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("two-block.cso");
        let mut file = File::create(&path).unwrap();
        let mut header = [0u8; 24];
        header[..4].copy_from_slice(CSO_MAGIC);
        header[4..8].copy_from_slice(&24u32.to_le_bytes());
        header[8..16].copy_from_slice(&2048u64.to_le_bytes());
        header[16..20].copy_from_slice(&1024u32.to_le_bytes());
        header[20] = 1;
        file.write_all(&header).unwrap();
        for index in [0x8000_0024u32, 0x8000_0424u32, 0x0000_0824u32] {
            file.write_all(&index.to_le_bytes()).unwrap();
        }
        file.write_all(&vec![0x11; 1024]).unwrap();
        file.write_all(&vec![0x22; 1024]).unwrap();
        drop(file);

        let mut reader = CsoReader::open(&path).unwrap();
        let mut data = [0u8; 2048];
        assert_eq!(reader.read_at(&mut data, 0).unwrap(), 2048);
        assert!(data[..1024].iter().all(|&byte| byte == 0x11));
        assert!(data[1024..].iter().all(|&byte| byte == 0x22));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn skeleton_reader_translates_absolute_multisession_extents() {
        let path = std::env::temp_dir().join(format!(
            "disc-xplorer-skeleton-{}-{}", std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos(),
        ));
        let mut file = File::create(&path).unwrap();
        file.set_len(20 * RAW_SECTOR_SIZE).unwrap();
        file.seek(SeekFrom::Start(5 * RAW_SECTOR_SIZE + 16)).unwrap();
        file.write_all(&[0xA5]).unwrap();
        drop(file);
        let file_len = fs::metadata(&path).unwrap().len();
        let mut reader = SkeletonReader {
            file: File::open(&path).unwrap(), file_len,
            sector_size: RAW_SECTOR_SIZE, user_data_offset: 16, lba_offset: 1000,
        };
        let mut byte = [0u8; 1];
        assert_eq!(reader.read_at(&mut byte, 1005).unwrap(), 1);
        assert_eq!(byte[0], 0xA5);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn cue_finds_plain_cdi_data_in_audio_pregap() {
        let dir = std::env::temp_dir().join(format!(
            "disc-xplorer-plain-cdi-pregap-{}-{}", std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos(),
        ));
        std::fs::create_dir(&dir).unwrap();
        let bin = dir.join("track.bin");
        let mut file = File::create(&bin).unwrap();
        file.set_len(20 * RAW_SECTOR_SIZE).unwrap();
        file.seek(SeekFrom::Start(16 * RAW_SECTOR_SIZE + 24)).unwrap();
        file.write_all(&[1]).unwrap();
        file.write_all(b"CD-I ").unwrap();
        drop(file);
        let cue = dir.join("disc.cue");
        std::fs::write(&cue, concat!(
            "FILE \"track.bin\" BINARY\n",
            "  TRACK 01 AUDIO\n",
            "    INDEX 00 00:00:00\n",
            "    INDEX 01 00:00:20\n",
        )).unwrap();
        let track = parse_cue_for_data_track(&cue).unwrap();
        assert_eq!(track.track_offset, 0);
        assert!(!track.descramble);
        assert!(track.form2_edc_reserved);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn flat_fat_floppy_is_detected_and_navigable() {
        let path = std::env::temp_dir().join(format!(
            "disc-xplorer-fat-floppy-{}-{}.img", std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos(),
        ));
        let mut file = File::create(&path).unwrap();
        file.set_len(1_474_560).unwrap();
        let mut boot = [0u8; 512];
        boot[11..13].copy_from_slice(&512u16.to_le_bytes());
        boot[13] = 1;
        boot[14..16].copy_from_slice(&1u16.to_le_bytes());
        boot[16] = 2;
        boot[17..19].copy_from_slice(&224u16.to_le_bytes());
        boot[19..21].copy_from_slice(&2880u16.to_le_bytes());
        boot[21] = 0xF0;
        boot[22..24].copy_from_slice(&9u16.to_le_bytes());
        file.write_all(&boot).unwrap();
        drop(file);
        assert_eq!(detect_filesystems_raw(&path), vec!["FAT12"]);
        assert!(list_disc_contents(
            path.to_string_lossy().into_owned(), "/".to_string(), Some("FAT12".to_string()), false,
        ).unwrap().is_empty());
        std::fs::remove_file(path).unwrap();
    }

}

#[cfg(test)]
mod xa_extraction_tests {
    use super::*;

    #[test]
    fn user_data_len_follows_each_sector_form() {
        // Form 2 (submode bit 0x20) carries 2324 bytes of user data; Form 1 carries
        // 2048, the rest of the sector being EDC and ECC parity.
        assert_eq!(xa_user_data_len(0x62), 2324); // real-time + Form 2 + video
        assert_eq!(xa_user_data_len(0x64), 2324); // real-time + Form 2 + audio
        assert_eq!(xa_user_data_len(0xe3), 2324); // EOF + real-time + Form 2 + video
        assert_eq!(xa_user_data_len(0x08), 2048); // plain Form 1 data
        assert_eq!(xa_user_data_len(0x48), 2048); // real-time Form 1
    }

    // Extract a file and return (bytes, first 4 bytes) using the real extraction path.
    fn extract(image: &str, path: &str, fs: Option<&str>, keep_subheader: bool) -> Vec<u8> {
        extract_mode(image, path, fs, if keep_subheader { XA_SUBHEADER } else { XA_CONTENT })
    }

    fn extract_mode(image: &str, path: &str, fs: Option<&str>, mode: u8) -> Vec<u8> {
        XA_MODE.with(|c| c.set(mode));
        let dest = std::env::temp_dir().join("dx_xa_test.bin");
        extract_single_file(image.to_string(), path.to_string(),
                            dest.to_string_lossy().into_owned(), fs.map(str::to_string))
            .expect("extraction failed");
        let data = fs::read(&dest).unwrap();
        let _ = fs::remove_file(&dest);
        XA_MODE.with(|c| c.set(XA_CONTENT));
        data
    }

    fn find(image: &str, dir: &str, prefix: &str, fs: Option<&str>) -> String {
        let list = list_disc_contents(image.to_string(), dir.to_string(), fs.map(str::to_string), false)
            .expect("listing failed");
        let e = list.iter().find(|e| e.name.starts_with(prefix))
            .unwrap_or_else(|| panic!("{prefix} not found in {dir}"));
        if dir == "/" { format!("/{}", e.name) } else { format!("{dir}/{}", e.name) }
    }

    // CD Extra MPEG clip, uniformly Form 2 (the case in issue #5).
    // DX_CDEXTRA=<test.cue> cargo test --release xa_extraction -- --ignored --nocapture
    #[test]
    #[ignore]
    fn cd_extra_mpeg_is_the_exact_authored_stream() {
        let image = std::env::var("DX_CDEXTRA").expect("set DX_CDEXTRA");
        // This reference disc is a Mac/PC hybrid, so name the ISO 9660 view
        // explicitly rather than taking whichever filesystem detects first.
        let fs = Some("ISO 9660");
        let path = find(&image, "/PICTURES", "JACKET01.00S", fs);
        println!("extracting {path}");

        let content = extract(&image, &path, fs, false);
        println!("  file content : {} bytes, first4={:02x?}", content.len(), &content[..4]);
        // 49 Form 2 sectors x 2324 bytes of user data.
        assert_eq!(content.len(), 49 * 2324);
        // The authored stream starts with an MPEG pack header.
        assert_eq!(&content[..4], &[0x00, 0x00, 0x01, 0xBA]);

        let with_sub = extract_mode(&image, &path, fs, XA_SUBHEADER);
        println!("  + subheader  : {} bytes, first4={:02x?}", with_sub.len(), &with_sub[..4]);
        assert_eq!(with_sub.len(), 49 * 2336);

        // Raw mode must reproduce whole sectors, sync mark included — this is what
        // Windows (and so USBODE / 86Box) hands back for a Form 2 file.
        let raw = extract_mode(&image, &path, fs, XA_RAW);
        println!("  raw          : {} bytes, first4={:02x?}", raw.len(), &raw[..4]);
        assert_eq!(raw.len(), 49 * 2352);
        assert_eq!(&raw[..4], &[0x00, 0xFF, 0xFF, 0xFF], "raw must start with the CD sync mark");
    }

    // PSX XA audio: dumpsxiso parity is the whole file at 2336 B/sector (subheader +
    // user data + EDC), because XA-ADPCM needs the subheader's channel number to
    // demux interleaved streams. Guards the fix from issue #2.
    // DX_PSX=<cue> cargo test --release psx_xa -- --ignored --nocapture
    #[test]
    #[ignore]
    fn psx_xa_subheader_mode_matches_dumpsxiso() {
        let image = std::env::var("DX_PSX").expect("set DX_PSX");
        let fs = Some("ISO 9660");
        let path = find(&image, "/XA/DCH/GAME", "S00.XA", fs);
        let with_sub = extract(&image, &path, fs, true);
        let content  = extract(&image, &path, fs, false);
        println!("{path}: +subheader={} content={}", with_sub.len(), content.len());
        // 160 sectors. Subheader mode is a flat 2336 across the file, which is what
        // dumpsxiso writes. Content mode is per-sector: this file is 155 Form 2
        // sectors interleaved with 5 Form 1 — even a PSX .XA is not uniform, which
        // is exactly why the width has to be read from each sector.
        assert_eq!(with_sub.len(), 160 * 2336, "dumpsxiso parity broken");
        assert_eq!(content.len(), 155 * 2324 + 5 * 2048);
    }

    // A file that mixes Form 1 and Form 2 sectors — the case a fixed per-file slice
    // gets wrong. DX_MIXEDXA=<cue> DX_MIXEDXA_DIR=/CDI DX_MIXEDXA_NAME=CONTROLS
    #[test]
    #[ignore]
    fn mixed_form_file_uses_each_sectors_own_width() {
        let image = std::env::var("DX_MIXEDXA").expect("set DX_MIXEDXA");
        let dir = std::env::var("DX_MIXEDXA_DIR").expect("set DX_MIXEDXA_DIR");
        let name = std::env::var("DX_MIXEDXA_NAME").expect("set DX_MIXEDXA_NAME");
        let fs = Some("ISO 9660");
        let path = find(&image, &dir, &name, fs);
        println!("extracting {path}");
        let content = extract(&image, &path, fs, false);
        // 405 Form 2 sectors + 28 Form 1 sectors on the reference disc.
        let expected = 405 * 2324 + 28 * 2048;
        println!("  mixed-form file: {} bytes (expected {expected})", content.len());
        assert_eq!(content.len(), expected);
    }
}

#[cfg(test)]
mod hfs_encoding_tests {
    use super::*;

    fn volume_and_names(image: &str) -> (String, Vec<String>) {
        let track = parse_cue_for_data_track(Path::new(image)).expect("cue");
        let mut fs = open_hfs_fs(&track).expect("open hfs");
        let names = fs.list_directory("/").expect("list").into_iter().map(|e| e.name).collect();
        (fs.volume_name.clone(), names)
    }

    // Japanese hybrid CD: names are Shift-JIS but the MDB script-code hint is zero,
    // so only the catalog sniff can get this right.
    // DX_HFS_JP=<cue> cargo test --release hfs_encoding -- --ignored --nocapture
    #[test]
    #[ignore]
    fn japanese_volume_decodes_as_shift_jis() {
        let image = std::env::var("DX_HFS_JP").expect("set DX_HFS_JP");
        let (volume, names) = volume_and_names(&image);
        println!("volume: {volume}");
        assert!(volume.starts_with("ときメモ"), "volume name not Shift-JIS: {volume}");
        // Spacer files on this disc use the ideographic space U+3000, not MacRoman bytes.
        assert!(names.iter().any(|n| n.starts_with('\u{3000}')), "no U+3000 names decoded");
        assert!(names.iter().any(|n| n == "メッセージ"), "expected メッセージ in {names:?}");
    }

    // A Western hybrid CD must keep decoding as MacRoman — the sniff has to stay
    // conservative enough not to claim ASCII/accented names are Japanese.
    // DX_HFS_ROMAN=<cue> cargo test --release hfs_encoding -- --ignored --nocapture
    #[test]
    #[ignore]
    fn western_volume_stays_macroman() {
        let image = std::env::var("DX_HFS_ROMAN").expect("set DX_HFS_ROMAN");
        let (volume, names) = volume_and_names(&image);
        println!("volume: {volume}");
        assert_eq!(volume, "Cheats Hacks & Hints");
        assert!(names.iter().any(|n| n == "DOOM II"), "expected DOOM II in {names:?}");
    }
}


#[cfg(test)]
mod launch_arg_tests {
    use super::*;

    #[test]
    fn picks_the_disc_image_out_of_argv() {
        let exe = std::env::current_exe().unwrap().to_string_lossy().into_owned();
        let real = std::env::temp_dir().join("dx_launch_arg.iso");
        fs::write(&real, b"x").unwrap();
        let real_s = real.to_string_lossy().into_owned();

        // argv[0] is the executable and must never be treated as a file to open,
        // even though it exists on disk.
        assert_eq!(image_arg(&[exe.clone()]), None);
        // A real path after it is picked up.
        assert_eq!(image_arg(&[exe.clone(), real_s.clone()]), Some(real_s.clone()));
        // Flags are skipped (dev/CI runs pass their own switches).
        assert_eq!(image_arg(&[exe.clone(), "--flag".into(), real_s.clone()]), Some(real_s.clone()));
        // A path that doesn't exist is not opened.
        assert_eq!(image_arg(&[exe.clone(), "/no/such/file.iso".into()]), None);
        // Nothing usable at all.
        assert_eq!(image_arg(&[exe]), None);

        let _ = fs::remove_file(&real);
    }
}

#[cfg(test)]
mod audio_track_tests {
    use super::*;

    fn track(num: u32, bin: &str, start_lba: u64, num_sectors: u64, pregap: u64, next_pregap: u64) -> TrackInfo {
        TrackInfo {
            number: num,
            is_data: false,
            mode: "AUDIO".into(),
            start_lba,
            num_sectors,
            session: 1,
            bin_path: bin.into(),
            pregap_sectors: pregap,
            next_pregap_sectors: next_pregap,
        }
    }

    // Sparse stand-in for a BIN of a given sector count; audio_segments only ever
    // asks these files how big they are.
    fn bin(dir: &Path, name: &str, sectors: u64) -> String {
        let p = dir.join(name);
        File::create(&p).unwrap().set_len(sectors * RAW_SECTOR_SIZE).unwrap();
        p.to_string_lossy().into_owned()
    }

    fn scratch(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("dx_gap_{name}"));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    // Sector ranges per segment, so expectations read in disc terms rather than bytes.
    fn sectors(segs: &[Segment]) -> Vec<(String, u64, u64)> {
        segs.iter()
            .map(|(p, off, len)| {
                let name = Path::new(p).file_name().unwrap().to_string_lossy().into_owned();
                (name, off / RAW_SECTOR_SIZE, len / RAW_SECTOR_SIZE)
            })
            .collect()
    }

    // One BIN per track: the gap sits at the head of the track's own file, so
    // append-previous is the one case that has to reach into the next file.
    #[test]
    fn gap_modes_on_a_per_track_bin() {
        let d = scratch("per_track");
        let b1 = bin(&d, "t1.bin", 10_000);
        let b2 = bin(&d, "t2.bin", 12_804);
        // Track 2 carries a 149-sector pregap, as "Music for the Fun of It" does.
        let ts = vec![
            track(1, &b1, 0, 10_000, 0, 0),
            track(2, &b2, 149, 12_804, 149, 0),
        ];

        assert_eq!(
            sectors(&audio_segments(&ts, 1, GapMode::LeaveOut)),
            vec![("t2.bin".into(), 149, 12_655)],
            "leave out: the gap is written nowhere"
        );
        assert_eq!(
            sectors(&audio_segments(&ts, 1, GapMode::AppendNext)),
            vec![("t2.bin".into(), 0, 12_804)],
            "append next: the track's file, whole"
        );
        assert_eq!(
            sectors(&audio_segments(&ts, 0, GapMode::AppendPrevious)),
            vec![("t1.bin".into(), 0, 10_000), ("t2.bin".into(), 0, 149)],
            "append previous: track 1 collects track 2's gap from track 2's file"
        );
        // The last track has no successor to collect a gap from.
        assert_eq!(
            sectors(&audio_segments(&ts, 1, GapMode::AppendPrevious)),
            vec![("t2.bin".into(), 149, 12_655)]
        );
        let _ = fs::remove_dir_all(&d);
    }

    // One shared BIN: a track's span already ends with the next track's gap, so
    // moving gaps must not write the same sectors into two files.
    #[test]
    fn gap_modes_on_a_shared_bin_never_duplicate_or_drop_sectors() {
        let d = scratch("shared");
        let b = bin(&d, "disc.bin", 100_000);
        let ts = vec![
            track(2, &b, 20_000, 15_000, 150, 75),
            track(3, &b, 35_000, 12_000, 75, 0),
        ];

        let prev: Vec<_> = (0..2).map(|i| sectors(&audio_segments(&ts, i, GapMode::AppendPrevious))).collect();
        assert_eq!(prev[0], vec![("disc.bin".into(), 20_000, 15_000)]);
        assert_eq!(prev[1], vec![("disc.bin".into(), 35_000, 12_000)]);

        let next: Vec<_> = (0..2).map(|i| sectors(&audio_segments(&ts, i, GapMode::AppendNext))).collect();
        assert_eq!(next[0], vec![("disc.bin".into(), 19_850, 15_075)], "gains its own gap, gives up the tail");
        assert_eq!(next[1], vec![("disc.bin".into(), 34_925, 12_075)]);

        for m in [prev, next] {
            let (_, s2, l2) = m[0][0].clone();
            let (_, s3, _) = m[1][0].clone();
            assert_eq!(s2 + l2, s3, "tracks meet exactly — no overlap, no hole");
        }

        let out = sectors(&audio_segments(&ts, 0, GapMode::LeaveOut));
        assert_eq!(out, vec![("disc.bin".into(), 20_000, 14_925)], "leave out: drops track 3's gap");
        let _ = fs::remove_dir_all(&d);
    }

    // A cue with no INDEX 00 leaves the index at 0, which on a shared BIN is a real
    // position rather than "no gap" — reading it naively would drag the whole disc
    // in front of the track.
    #[test]
    fn a_shared_bin_track_without_index00_has_no_gap() {
        let d = scratch("no_index00");
        let b = bin(&d, "disc.bin", 100_000);
        let ts = vec![track(4, &b, 50_000, 10_000, 0, 0)];
        assert_eq!(
            audio_segments(&ts, 0, GapMode::AppendNext),
            audio_segments(&ts, 0, GapMode::AppendPrevious)
        );
        let _ = fs::remove_dir_all(&d);
    }

    // Every audio track must decode to real audio, not just a WAV header. The
    // length formula differs by dump layout (one BIN per track vs one shared BIN)
    // and the shared-BIN case used to yield zero bytes for every track but the
    // first, which is what "only Track 01 plays" looked like from the UI.
    //
    // DX_AUDIO_CUE=<cue> cargo test --release audio_track -- --ignored --nocapture
    #[test]
    #[ignore]
    fn every_audio_track_decodes_to_real_audio() {
        let image = std::env::var("DX_AUDIO_CUE").expect("set DX_AUDIO_CUE");
        let tracks = get_cue_tracks(image.clone()).expect("cue");
        let audio: Vec<_> = tracks.iter().filter(|t| !t.is_data).collect();
        assert!(audio.len() > 1, "need a multi-track disc to be meaningful");

        let dest = std::env::temp_dir().join("dx_audio_regression.wav");
        let d = dest.to_string_lossy().into_owned();
        for t in audio.iter().take(6) {
            save_audio_track(image.clone(), t.number, d.clone(), "wav".into(), None)
                .unwrap_or_else(|e| panic!("track {}: {e}", t.number));
            let len = fs::metadata(&dest).unwrap().len();
            println!("  track {:>2}: {:>12} bytes", t.number, len);
            // 44 bytes is a bare WAV header — the exact symptom of the old bug.
            assert!(len > 44, "track {} decoded to a header only ({len} bytes)", t.number);
            // Sanity: the payload should match the track length the cue reported.
            let expected = t.num_sectors.min(t.num_sectors) * RAW_SECTOR_SIZE;
            assert!(len >= expected / 2, "track {} is implausibly short: {len}", t.number);
        }
        let _ = fs::remove_file(&dest);
    }

    // An Enhanced CD carries audio in session 1 and data in session 2, and
    // "Extract All Contents" has to produce both. It writes the tracks into an
    // "Audio Tracks" folder that does not exist yet, which File::create will not
    // create on its own — extracting such a disc used to yield the files alone,
    // with the music silently dropped.
    //
    // DX_ENHANCED_CUE=<cue> cargo test --release enhanced_cd -- --ignored --nocapture
    #[test]
    #[ignore]
    fn enhanced_cd_yields_both_its_sessions() {
        let image = std::env::var("DX_ENHANCED_CUE").expect("set DX_ENHANCED_CUE");
        let tracks = get_cue_tracks(image.clone()).expect("cue");
        let audio: Vec<_> = tracks.iter().filter(|t| !t.is_data).collect();
        let data: Vec<_> = tracks.iter().filter(|t| t.is_data).collect();
        let sessions: std::collections::BTreeSet<_> = tracks.iter().map(|t| t.session).collect();
        println!("{} audio, {} data, sessions {sessions:?}", audio.len(), data.len());
        assert!(audio.len() > 1 && data.len() == 1, "expected a multi-track audio session plus one data track");
        assert_eq!(sessions.len(), 2, "an Enhanced CD is two sessions");

        // The data session must still present a filesystem, or the files half of
        // the extraction has nothing to walk.
        let fs_list = get_disc_filesystems(image.clone()).expect("filesystems");
        println!("filesystems: {fs_list:?}");
        assert!(!fs_list.is_empty(), "no browsable filesystem on the data track");

        // The data session must have readable files, or the files half of the
        // extraction produces an empty folder. "Path Table" is an index rather
        // than a namespace and save_directory rejects it, so it must never be
        // the one a caller falls back to.
        assert_ne!(fs_list[0], "Path Table", "the default filesystem must be extractable");
        let root = list_disc_contents(image.clone(), "/".into(), Some(fs_list[0].clone()), false)
            .expect("listing the data track");
        println!("{} entries at the root of {}", root.len(), fs_list[0]);
        assert!(!root.is_empty(), "the data track listed no files");

        // Reproduce the layout "Extract All Contents" writes: the disc folder
        // holds the files, and the tracks go in an "Audio Tracks" subfolder
        // beneath it. None of these directories exist beforehand.
        let base = std::env::temp_dir().join("dx_enhanced_test");
        let _ = fs::remove_dir_all(&base);
        let disc_dir = base.join("Music for the Fun of It");
        let audio_dir = disc_dir.join("Audio Tracks");
        assert!(!audio_dir.exists(), "precondition: the folder must be missing");

        // One real file out of the data session, to prove both halves land in
        // the same disc folder without colliding.
        let first_file = root.iter().find(|e| !e.is_dir).map(|e| e.name.clone());
        if let Some(name) = &first_file {
            let dest = disc_dir.join(name);
            fs::create_dir_all(&disc_dir).unwrap();
            extract_single_file(image.clone(), format!("/{name}"),
                                dest.to_string_lossy().into_owned(), Some(fs_list[0].clone()))
                .unwrap_or_else(|e| panic!("extracting /{name}: {e}"));
            println!("  file {name}: {} bytes", fs::metadata(&dest).unwrap().len());
        }

        // Every audio track, as the extraction does — not just the first.
        //
        // Individual tracks legitimately differ from their cue length: the
        // default gap mode appends each track's pregap to the track before it,
        // so on this disc track 01 gains track 02's 149-sector pregap and track
        // 10 loses its own to track 09 with no track 11 audio to take one from.
        // What must hold is that the gap handling only *moves* audio — the total
        // has to come out byte-for-byte.
        const WAV_HEADER: u64 = 44;
        let mut total_ripped = 0u64;
        let mut total_expected = 0u64;
        for t in &audio {
            let name = format!("Track {:02}", t.number);
            let dest = audio_dir.join(format!("{name}.wav"));
            save_audio_track(image.clone(), t.number, dest.to_string_lossy().into_owned(),
                             "wav".into(), None)
                .unwrap_or_else(|e| panic!("track {}: {e}", t.number));
            let len = fs::metadata(&dest).unwrap().len();
            let expected = t.num_sectors * RAW_SECTOR_SIZE;
            println!("  {name}: {len} bytes (cue says {expected})");
            assert!(len > WAV_HEADER, "{name} decoded to a bare WAV header");
            total_ripped += len - WAV_HEADER;
            total_expected += expected;
        }
        println!("  total: {total_ripped} ripped vs {total_expected} on the disc");
        assert_eq!(total_ripped, total_expected,
                   "gap handling must move audio between tracks, never lose or duplicate it");

        let ripped = fs::read_dir(&audio_dir).unwrap().count();
        assert_eq!(ripped, audio.len(), "expected one file per audio track");
        // The tracks must not have landed among the disc's own files.
        assert!(disc_dir.join("Audio Tracks").is_dir());
        assert!(!disc_dir.join("Track 01.wav").exists(), "tracks leaked into the disc root");
        if let Some(name) = &first_file {
            assert!(disc_dir.join(name).exists(), "the data file was clobbered");
        }
        let _ = fs::remove_dir_all(&base);
    }

    // The command as the UI calls it, against a cue on disk. The module tests
    // cover the parsing; this covers the dispatch and the real file.
    //
    // DX_CDTEXT_CUE=<cue> cargo test --release cdtext_real_cue -- --ignored --nocapture
    #[test]
    #[ignore]
    fn cdtext_real_cue_yields_track_names() {
        let image = std::env::var("DX_CDTEXT_CUE").expect("set DX_CDTEXT_CUE");
        let tracks = get_cue_tracks(image.clone()).expect("cue");
        let last = tracks.iter().map(|t| t.number).max().unwrap_or(0) as u8;

        let t = disc_cdtext(image.clone(), Some(last));
        println!("disc: {:?} / {:?}", t.disc.title, t.disc.performer);
        for n in 1..=last {
            println!("  track {n:>2}: {:?}", t.track_title(n));
        }
        assert!(t.disc.title.is_some(), "no disc title");
        assert!(t.track_title(1).is_some(), "no title for track 1");
        assert_eq!(t.tracks.len(), last as usize, "every track should be named");

        // A disc without CD-TEXT must come back empty rather than erroring.
        let plain = disc_cdtext("/nonexistent/disc.cue".into(), None);
        assert!(plain.is_empty());
    }

    // An audio CD has no filesystem, which is what tells "Extract All Contents"
    // to put the tracks straight in the disc folder rather than in an
    // "Audio Tracks" subfolder beside a set of files that do not exist. If this
    // ever reported a filesystem, extraction would try to walk one and fail.
    //
    // DX_AUDIO_ONLY_CUE=<cue> cargo test --release audio_only_disc -- --ignored --nocapture
    #[test]
    #[ignore]
    fn audio_only_disc_reports_no_filesystem() {
        let image = std::env::var("DX_AUDIO_ONLY_CUE").expect("set DX_AUDIO_ONLY_CUE");
        let tracks = get_cue_tracks(image.clone()).expect("cue");
        assert!(tracks.iter().all(|t| !t.is_data), "this disc is supposed to be audio only");
        // Must distinguish "no filesystems" from "the call failed": the UI falls
        // back to ISO 9660 when this rejects, which would send an audio CD down
        // the filesystem path and fail with "No data track found in CUE sheet".
        let result = get_disc_filesystems(image);
        println!("{} tracks, get_disc_filesystems -> {result:?}", tracks.len());
        let fs_list = result.expect("must return Ok for an audio CD, not an error");
        assert!(fs_list.is_empty(), "an audio CD must report no filesystem, got {fs_list:?}");
    }
}

#[cfg(test)]
mod gcz_real_disc_tests {
    use super::*;
    use std::io::Write;

    // Compresses a real GameCube ISO to GCZ the way Dolphin does, then checks the
    // disc reads back identically through the GCZ layer. Kept out of the default
    // run because it rewrites ~1.5 GB and takes minutes.
    //
    // DX_GC_ISO=<iso> cargo test --release gcz_real_disc -- --ignored --nocapture
    #[test]
    #[ignore]
    fn gcz_of_a_real_gamecube_disc_lists_the_same_files_as_the_iso() {
        let iso = std::env::var("DX_GC_ISO").expect("set DX_GC_ISO to a GameCube ISO");
        let iso = iso.as_str();
        let src = fs::read(iso).unwrap();
        println!("source ISO: {} bytes", src.len());

        // Compress it exactly as Dolphin would: fixed blocks, deflate each, store
        // verbatim any block that fails to shrink.
        let bs = 16384usize;
        let blocks = src.len().div_ceil(bs);
        let mut data = Vec::new();
        let mut ptrs: Vec<u64> = Vec::new();
        let mut stored = 0;
        for b in 0..blocks {
            let end = ((b + 1) * bs).min(src.len());
            let mut chunk = src[b * bs..end].to_vec();
            chunk.resize(bs, 0);
            let mut e = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::fast());
            e.write_all(&chunk).unwrap();
            let comp = e.finish().unwrap();
            if comp.len() < chunk.len() {
                ptrs.push(data.len() as u64);
                data.extend_from_slice(&comp);
            } else {
                ptrs.push(data.len() as u64 | (1u64 << 63));
                data.extend_from_slice(&chunk);
                stored += 1;
            }
        }

        let mut out = Vec::new();
        out.extend_from_slice(&0xB10B_C001u32.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&(data.len() as u64).to_le_bytes());
        out.extend_from_slice(&((blocks * bs) as u64).to_le_bytes());
        out.extend_from_slice(&(bs as u32).to_le_bytes());
        out.extend_from_slice(&(blocks as u32).to_le_bytes());
        for p in &ptrs { out.extend_from_slice(&p.to_le_bytes()); }
        out.extend_from_slice(&vec![0u8; blocks * 4]);
        out.extend_from_slice(&data);

        let dir = std::env::temp_dir().join("dx_gcz_real");
        let _ = fs::create_dir_all(&dir);
        let gcz = dir.join("prorally.gcz");
        fs::write(&gcz, &out).unwrap();
        println!("GCZ: {} blocks ({stored} stored verbatim), {} bytes -> {:.1}%",
            blocks, out.len(), out.len() as f64 / src.len() as f64 * 100.0);

        // Same disc through both paths must produce the same tree.
        let mut from_iso = gcm_filesystem::GcmFs::new(File::open(iso).unwrap(), 0).unwrap();
        let mut from_gcz = gcm_filesystem::GcmFs::new(gcz_reader::GczReader::open(&gcz).unwrap(), 0).unwrap();

        for dir_path in ["/", "/opening.bnr"] {
            let a = from_iso.list_directory(dir_path);
            let b = from_gcz.list_directory(dir_path);
            match (&a, &b) {
                (Ok(x), Ok(y)) => {
                    let na: Vec<_> = x.iter().map(|e| (&e.name, e.size_bytes)).collect();
                    let nb: Vec<_> = y.iter().map(|e| (&e.name, e.size_bytes)).collect();
                    assert_eq!(na, nb, "listing of {dir_path} differs");
                    if dir_path == "/" { println!("root: {} entries, identical", x.len()); }
                }
                (Err(_), Err(_)) => {}
                _ => panic!("{dir_path}: one path succeeded and the other did not"),
            }
        }

        // And a real file must extract byte-identically through the GCZ layer.
        let root = from_iso.list_directory("/").unwrap();
        let f = root.iter().find(|e| !e.is_dir && e.size_bytes > 0 && e.size_bytes < 4_000_000)
            .expect("a small file to extract");
        let pa = dir.join("a.bin"); let pb = dir.join("b.bin");
        from_iso.extract_file(&format!("/{}", f.name), pa.to_str().unwrap()).unwrap();
        from_gcz.extract_file(&format!("/{}", f.name), pb.to_str().unwrap()).unwrap();
        assert_eq!(fs::read(&pa).unwrap(), fs::read(&pb).unwrap(), "{} differs", f.name);
        println!("extracted {} ({} bytes) byte-identical through GCZ", f.name, f.size_bytes);
        let _ = fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod rvz_tests {
    use super::*;

    // Reads a real RVZ end to end: the header the disc header overlay provides,
    // the FST, a file extraction, and every chunk in the image (which is what
    // exercises the junk-regeneration PRNG). Opt-in because it decodes ~1.5 GB.
    //
    // DX_RVZ=<file> cargo test --release rvz_reads -- --ignored --nocapture
    #[test]
    #[ignore]
    fn rvz_reads_a_real_disc() {
        let path = std::env::var("DX_RVZ").expect("set DX_RVZ to a .rvz or .wia file");
        let p = Path::new(&path);
        let mut r = wia_reader::WiaReader::open(p).unwrap();

        let mut head = vec![0u8; 0x440];
        r.read_exact(&mut head).unwrap();
        let magic = u32::from_be_bytes(head[0x1C..0x20].try_into().unwrap());
        assert_eq!(magic, 0xC233_9F3D, "GameCube disc magic must survive the header overlay");
        println!("{} — {}",
            String::from_utf8_lossy(&head[0..6]),
            String::from_utf8_lossy(&head[0x20..0x40]).trim_end_matches('\u{0}'));

        let mut fs_ = gcm_filesystem::GcmFs::new(wia_reader::WiaReader::open(p).unwrap(), 0).unwrap();
        let root = fs_.list_directory("/").unwrap();
        assert!(!root.is_empty(), "the FST must list something");
        println!("root entries: {}", root.len());

        let f = root.iter().find(|e| !e.is_dir && e.size_bytes > 0).unwrap();
        let out = std::env::temp_dir().join("dx_rvz_extract.bin");
        fs_.extract_file(&format!("/{}", f.name), out.to_str().unwrap()).unwrap();
        assert_eq!(fs::metadata(&out).unwrap().len(), f.size_bytes as u64, "{}", f.name);
        let _ = fs::remove_file(&out);

        let mut r2 = wia_reader::WiaReader::open(p).unwrap();
        let mut buf = vec![0u8; 1 << 20];
        let mut total = 0u64;
        loop {
            let n = r2.read(&mut buf).unwrap();
            if n == 0 { break; }
            total += n as u64;
        }
        assert_eq!(total, r2.total_bytes(), "every chunk must decode");
        println!("full read: {total} bytes, all chunks decoded");
    }
}



#[cfg(test)]
mod archive_tests {
    use super::*;
    use std::process::Command;

    // Build the fixtures with the system's own zip/tar, so the readers are checked
    // against archives real tools produced rather than ones written to match the
    // reader's assumptions.
    fn fixtures(tag: &str) -> Option<PathBuf> {
        let dir = std::env::temp_dir().join(format!("dx_arch_{tag}"));
        let _ = fs::remove_dir_all(&dir);
        let src = dir.join("src");
        // A path longer than tar's original 100-byte name field, to exercise the
        // ustar prefix and GNU long-name records.
        let deep = src.join("a/very/deeply/nested/directory/chain/that/runs/past/the/one/hundred/byte/name/limit");
        fs::create_dir_all(&deep).ok()?;
        fs::write(src.join("readme.txt"), b"hello from a real archive").ok()?;
        // Compressible and incompressible payloads, so both stored and deflated
        // members appear.
        fs::write(src.join("repeats.txt"), "ab".repeat(50_000)).ok()?;
        let noise: Vec<u8> = (0..200_000u32).map(|i| (i.wrapping_mul(2_654_435_761) >> 13) as u8).collect();
        fs::write(src.join("noise.bin"), &noise).ok()?;
        fs::write(deep.join("deep.txt"), b"payload at the end of a long path").ok()?;
        Some(dir)
    }

    fn ran(cmd: &mut Command) -> bool {
        matches!(cmd.status(), Ok(s) if s.success())
    }

    fn check(open_list: &[(&str, &Path)], root: &Path) {
        for (label, archive) in open_list {
            let mut listed = Vec::new();
            let mut extract_to = std::env::temp_dir().join(format!("dx_arch_out_{label}"));
            let _ = fs::remove_dir_all(&extract_to);

            if *label == "zip" {
                let mut a = zip_archive::ZipArchive::open(archive).unwrap();
                listed = a.list_directory("/").unwrap();
                a.extract_directory("/", extract_to.to_str().unwrap(), &mut Default::default()).unwrap();
            } else {
                let mut a = tar_archive::TarArchive::open(archive).unwrap();
                listed = a.list_directory("/").unwrap();
                a.extract_directory("/", extract_to.to_str().unwrap(), &mut Default::default()).unwrap();
            }

            assert!(listed.iter().any(|e| e.name == "readme.txt"), "{label}: root listing");
            for rel in ["readme.txt", "repeats.txt", "noise.bin"] {
                let got = fs::read(extract_to.join(rel)).unwrap_or_else(|e| panic!("{label}/{rel}: {e}"));
                let want = fs::read(root.join(rel)).unwrap();
                assert_eq!(got, want, "{label}: {rel} differs");
            }
            let deep = "a/very/deeply/nested/directory/chain/that/runs/past/the/one/hundred/byte/name/limit/deep.txt";
            assert_eq!(
                fs::read(extract_to.join(deep)).unwrap(),
                b"payload at the end of a long path",
                "{label}: long path"
            );
            let _ = fs::remove_dir_all(&extract_to);
        }
    }

    #[test]
    fn reads_archives_written_by_the_system_tools() {
        let Some(dir) = fixtures("mixed") else { return };
        let src = dir.join("src");

        let zip = dir.join("test.zip");
        let have_zip = ran(Command::new("zip").arg("-qr").arg(&zip).arg(".").current_dir(&src));
        let tar = dir.join("test.tar");
        let have_tar = ran(Command::new("tar").arg("-cf").arg(&tar).arg("-C").arg(&src).arg("."));
        let tgz = dir.join("test.tgz");
        let have_tgz = ran(Command::new("tar").arg("-czf").arg(&tgz).arg("-C").arg(&src).arg("."));

        let mut list: Vec<(&str, &Path)> = Vec::new();
        if have_zip { list.push(("zip", &zip)); }
        if have_tar { list.push(("tar", &tar)); }
        if have_tgz { list.push(("tgz", &tgz)); }
        assert!(!list.is_empty(), "neither zip nor tar is available to build fixtures");

        check(&list, &src);
        let _ = fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod container_tests {
    use super::*;

    // Opt-in checks against real third-party archives, since none can be
    // generated locally:
    //   DX_CAB=<file> cargo test --lib cab_reads -- --ignored --nocapture
    //   DX_VPK=<file> cargo test --lib vpk_reads -- --ignored --nocapture
    #[test]
    #[ignore]
    fn cab_reads_a_real_cabinet() {
        let path = std::env::var("DX_CAB").expect("set DX_CAB to a .cab file");
        let p = Path::new(&path);
        assert!(cab_archive::is_cab(p));
        let mut c = cab_archive::CabArchive::open(p).unwrap();
        let root = c.list_directory("/").unwrap();
        assert!(!root.is_empty(), "the cabinet must list something");

        let out = std::env::temp_dir().join("dx_cab_out");
        let _ = fs::remove_dir_all(&out);
        c.extract_directory("/", out.to_str().unwrap(), &mut Default::default()).unwrap();
        for e in root.iter().filter(|e| !e.is_dir) {
            let got = fs::read(out.join(&e.name)).unwrap();
            // A file spanning several MSZIP blocks only comes out at its declared
            // length if each block was primed with the previous one's output.
            assert_eq!(got.len(), e.size_bytes as usize, "{}", e.name);
            println!("{}: {} bytes", e.name, got.len());
        }
        let _ = fs::remove_dir_all(&out);
    }

    #[test]
    #[ignore]
    fn vpk_reads_a_real_pak() {
        let path = std::env::var("DX_VPK").expect("set DX_VPK to a .vpk file");
        let p = Path::new(&path);
        assert!(vpk_archive::is_vpk(p));
        let mut v = vpk_archive::VpkArchive::open(p).unwrap();
        let root = v.list_directory("/").unwrap();
        assert!(!root.is_empty());
        println!("root: {:?}", root.iter().map(|e| &e.name).collect::<Vec<_>>());

        let out = std::env::temp_dir().join("dx_vpk_out");
        let _ = fs::remove_dir_all(&out);
        v.extract_directory("/", out.to_str().unwrap(), &mut Default::default()).unwrap();
        let mut count = 0;
        let mut stack = vec![out.clone()];
        while let Some(d) = stack.pop() {
            for e in fs::read_dir(&d).unwrap().flatten() {
                if e.path().is_dir() { stack.push(e.path()); } else { count += 1; }
            }
        }
        assert!(count > 0, "nothing was extracted");
        println!("extracted {count} files");
        let _ = fs::remove_dir_all(&out);
    }
}

#[cfg(test)]
mod batch_tests {
    use super::*;

    /// Keys are matched by file stem first; the IRD title-ID path needs a real
    /// IRD and is covered by the folder test below.
    #[test]
    fn keys_are_indexed_by_stem() {
        let d = std::env::temp_dir().join("dx_keys_idx");
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        fs::write(d.join("Some Game (USA).dkey"), b"00112233445566778899aabbccddeeff").unwrap();
        fs::write(d.join("Other.key"), [0u8; 16]).unwrap();
        fs::write(d.join("notes.txt"), b"ignored").unwrap();

        let (by_stem, by_title) = index_keys(&d);
        assert!(by_stem.contains_key("some game (usa)"), "matched case-insensitively");
        assert!(by_stem.contains_key("other"));
        assert!(!by_stem.keys().any(|k| k.contains("notes")), "only key files count");
        assert!(by_title.is_empty(), "no IRDs, so no title IDs");
        let _ = fs::remove_dir_all(&d);
    }

    // Plans a real folder and checks each conflict policy does what it says.
    // DX_BATCH_SRC=<folder> cargo test --lib batch_plan -- --ignored --nocapture
    #[test]
    #[ignore]
    fn batch_plan_handles_conflicts() {
        let src = std::env::var("DX_BATCH_SRC").expect("set DX_BATCH_SRC to a folder of images");
        let out = std::env::temp_dir().join("dx_batch_out");
        let _ = fs::remove_dir_all(&out);
        fs::create_dir_all(&out).unwrap();
        let outs = out.to_string_lossy().into_owned();

        let plan = plan_batch_conversion(vec![src.clone()], outs.clone(), None, true, "rename".into(), None).unwrap();
        println!("{} images, need {} MB, {} MB free",
            plan.items.len(), plan.bytes_needed / 1_000_000, plan.free_space / 1_000_000);
        assert!(!plan.items.is_empty(), "nothing found to convert");
        assert_eq!(plan.conflicts, 0, "a clean output folder has no conflicts");

        // Occupy the first output name, then check each policy.
        fs::write(&plan.items[0].out_path, b"existing").unwrap();

        let renamed = plan_batch_conversion(vec![src.clone()], outs.clone(), None, true, "rename".into(), None).unwrap();
        assert_eq!(renamed.conflicts, 1);
        assert_ne!(renamed.items[0].out_path, plan.items[0].out_path, "rename picks a free name");
        assert!(renamed.items[0].problem.is_none(), "renaming is not a problem");

        let skipped = plan_batch_conversion(vec![src.clone()], outs.clone(), None, true, "skip".into(), None).unwrap();
        assert!(skipped.items[0].problem.as_deref().unwrap_or("").contains("exists"));

        let over = plan_batch_conversion(vec![src], outs, None, true, "overwrite".into(), None).unwrap();
        assert_eq!(over.items[0].out_path, plan.items[0].out_path, "overwrite keeps the name");
        assert!(over.items[0].problem.is_none());

        let _ = fs::remove_dir_all(&out);
    }
}

#[cfg(test)]
mod convert_real_disc_tests {
    use super::*;

    // These move gigabytes around, so they stay out of the default run. Each
    // takes its source from an environment variable:
    //
    //   DX_CSO=<file> DX_ISO=<file> DX_RVZ=<file> \
    //     cargo test --release convert_real_disc -- --ignored --nocapture

    fn scratch(name: &str) -> PathBuf {
        let p = std::env::temp_dir().join(name);
        let _ = fs::remove_file(&p);
        p
    }

    fn convert(src: &Path, out: &Path, target: &str) {
        let (mut reader, total) = open_image_stream(src).unwrap();
        let cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
        match target {
            "cso" => convert::to_cso(&mut *reader, total, out, CisoCodec::Deflate, &cancel, |_, _| {}).unwrap(),
            "zso" => convert::to_cso(&mut *reader, total, out, CisoCodec::Lz4, &cancel, |_, _| {}).unwrap(),
            _ => convert::to_raw(&mut *reader, total, out, &cancel, |_, _| {}).unwrap(),
        }
    }

    /// The strongest statement available about the CSO writer: compressing a
    /// real disc and expanding it again returns the original bytes exactly.
    #[test]
    #[ignore]
    fn an_iso_survives_a_round_trip_through_cso() {
        let iso = PathBuf::from(std::env::var("DX_ISO").expect("set DX_ISO"));
        let cso = scratch("dx_rt.cso");
        let back = scratch("dx_rt.iso");

        convert(&iso, &cso, "cso");
        let original = fs::metadata(&iso).unwrap().len();
        let packed = fs::metadata(&cso).unwrap().len();
        println!("{original} -> {packed} ({}%)", packed * 100 / original);
        assert!(packed < original, "CSO should be smaller than its source");

        convert(&cso, &back, "raw");
        assert_eq!(fs::metadata(&back).unwrap().len(), original);

        // Compare in chunks; these images do not fit comfortably in memory.
        let mut a = BufReader::new(File::open(&iso).unwrap());
        let mut b = BufReader::new(File::open(&back).unwrap());
        let (mut ba, mut bb) = (vec![0u8; 1 << 20], vec![0u8; 1 << 20]);
        let mut at = 0u64;
        loop {
            let n = a.read(&mut ba).unwrap();
            if n == 0 { break; }
            b.read_exact(&mut bb[..n]).unwrap();
            assert!(ba[..n] == bb[..n], "bytes differ at offset {at}");
            at += n as u64;
        }
        let _ = fs::remove_file(&cso);
        let _ = fs::remove_file(&back);
    }

    /// A CSO produced by someone else's tool must expand to an image our own
    /// ISO 9660 reader agrees with, file for file.
    /// The same round trip through ZSO. LZ4 trades size for decode speed, so
    /// the ratio is expected to be worse than CSO's; what matters is that the
    /// bytes come back.
    #[test]
    #[ignore]
    fn an_iso_survives_a_round_trip_through_zso() {
        let iso = PathBuf::from(std::env::var("DX_ISO").expect("set DX_ISO"));
        let zso = scratch("dx_rt.zso");
        let back = scratch("dx_rt_z.iso");

        convert(&iso, &zso, "zso");
        let original = fs::metadata(&iso).unwrap().len();
        let packed = fs::metadata(&zso).unwrap().len();
        println!("{original} -> {packed} ({}%)", packed * 100 / original);
        assert!(packed < original, "ZSO should be smaller than its source");

        convert(&zso, &back, "raw");
        assert_eq!(fs::metadata(&back).unwrap().len(), original);

        let mut a = BufReader::new(File::open(&iso).unwrap());
        let mut b = BufReader::new(File::open(&back).unwrap());
        let (mut ba, mut bb) = (vec![0u8; 1 << 20], vec![0u8; 1 << 20]);
        let mut at = 0u64;
        loop {
            let n = a.read(&mut ba).unwrap();
            if n == 0 { break; }
            b.read_exact(&mut bb[..n]).unwrap();
            assert!(ba[..n] == bb[..n], "bytes differ at offset {at}");
            at += n as u64;
        }
        let _ = fs::remove_file(&zso);
        let _ = fs::remove_file(&back);
    }

    #[test]
    #[ignore]
    fn a_real_cso_expands_to_an_iso_listing_the_same_files() {
        let cso = PathBuf::from(std::env::var("DX_CSO").expect("set DX_CSO"));
        let iso = scratch("dx_from_cso.iso");
        convert(&cso, &iso, "raw");

        fn names<T: ISO9660Reader>(fs: &ISO9660<T>) -> Vec<(String, u64)> {
            let mut v: Vec<(String, u64)> = collect_entries(fs, "/", NameSpace::Iso, false)
                .unwrap()
                .into_iter()
                .map(|e| (e.name, e.size))
                .collect();
            v.sort();
            v
        }
        let a = names(&open_cso_fs(&cso).unwrap());
        assert!(!a.is_empty(), "CSO listed no files");
        assert_eq!(a, names(&open_iso_fs(&raw_data_track(&iso)).unwrap()));
        println!("{} entries matched", a.len());
        let _ = fs::remove_file(&iso);
    }

    /// Merge a real split dump into one BIN, split it back out, and check every
    /// track came back byte-identical. Point DX_CUE at a multi-file cue sheet.
    #[test]
    #[ignore]
    fn a_real_split_dump_survives_merge_then_split() {
        let cue = PathBuf::from(std::env::var("DX_CUE").expect("set DX_CUE"));
        let sheet = bincue::parse(&cue).unwrap();
        assert!(sheet.files.len() > 1, "DX_CUE should be a split (multi-file) dump");
        let cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));

        let work = std::env::temp_dir().join("dx_bincue_real");
        let _ = fs::remove_dir_all(&work);
        fs::create_dir_all(&work).unwrap();

        let merged = work.join("Merged.cue");
        bincue::merge(&sheet, &merged, false, &cancel, |_, _| {}).unwrap();
        assert_eq!(
            fs::metadata(work.join("Merged.bin")).unwrap().len(),
            sheet.total_bytes(),
            "merged BIN should be the sum of the parts"
        );

        let back = bincue::parse(&merged).unwrap();
        assert_eq!(back.files.len(), 1);
        assert_eq!(back.track_count(), sheet.track_count());

        let out = work.join("split");
        fs::create_dir_all(&out).unwrap();
        let stem = cue.file_stem().unwrap().to_string_lossy().into_owned();
        bincue::split(&back, &out.join(format!("{stem}.cue")), false, &cancel, |_, _| {}).unwrap();

        let count = sheet.track_count();
        for file in &sheet.files {
            for track in &file.tracks {
                let name = bincue::track_filename(&stem, track.number, count);
                let after = out.join(&name);
                let a = fs::metadata(&file.path).unwrap().len();
                let b = fs::metadata(&after)
                    .unwrap_or_else(|e| panic!("missing {name}: {e}"))
                    .len();
                assert_eq!(a, b, "track {} changed length", track.number);
                assert_eq!(
                    file_digest(&file.path),
                    file_digest(&after),
                    "track {} differs", track.number
                );
            }
        }
        println!("{} tracks round-tripped, {} bytes", count, sheet.total_bytes());
        let _ = fs::remove_dir_all(&work);
    }

    fn file_digest(path: &Path) -> blake3::Hash {
        let mut f = File::open(path).unwrap();
        let mut h = blake3::Hasher::new();
        let mut buf = vec![0u8; 1 << 20];
        loop {
            let n = f.read(&mut buf).unwrap();
            if n == 0 { break; }
            h.update(&buf[..n]);
        }
        h.finalize()
    }

    /// The GameCube/Wii containers, which are the ones most likely to expose a
    /// bug in the stream adapters: RVZ reassembles the disc from partitions, and
    /// WBFS and GCZ both address it in their own block sizes. Point DX_DISC at
    /// any of .rvz, .wia, .wbfs or .gcz.
    #[test]
    #[ignore]
    fn a_wii_container_converts_to_an_iso_the_gcm_reader_accepts() {
        let disc = PathBuf::from(std::env::var("DX_DISC").expect("set DX_DISC"));
        if needs_reencryption(&disc) {
            // A Wii RVZ must be refused, not converted badly.
            let planned = plan_op(&disc, "iso").unwrap();
            assert_eq!(planned.problem.as_deref(), Some(REENCRYPT_MSG));
            println!("refused, as expected: {:?}", disc.file_name().unwrap());
            return;
        }
        let iso = scratch("dx_from_disc.iso");
        let declared = open_image_stream(&disc).unwrap().1;
        convert(&disc, &iso, "raw");
        assert_eq!(fs::metadata(&iso).unwrap().len(), declared);

        // Wii discs are encrypted per partition and GameCube discs are not, so
        // read the result the same way the app reads any raw image: try the
        // partition layer, fall back to reading the disc directly.
        let root = wii_partition::WiiPartReader::open(File::open(&iso).unwrap())
            .and_then(|p| gcm_filesystem::GcmFs::new(p, 0))
            .and_then(|mut f| f.ls("/"))
            .or_else(|_| {
                gcm_filesystem::GcmFs::new(File::open(&iso).unwrap(), 0)
                    .and_then(|mut f| f.ls("/"))
            })
            .unwrap();
        assert!(!root.is_empty(), "converted ISO listed no files");
        println!("{} -> {declared} bytes, {} entries at the root",
                 disc.extension().unwrap().to_string_lossy(), root.len());
        let _ = fs::remove_file(&iso);
    }
}

#[cfg(test)]
mod chd_real_disc_tests {
    use super::*;

    /// Extract a real CHD to CUE/BIN and check the result against the CHD
    /// itself: same byte count as the track table promises, and a filesystem
    /// that lists identically to the one read straight out of the CHD.
    ///
    /// DX_CHD=<file> cargo test --release chd_real_disc -- --ignored --nocapture
    #[test]
    #[ignore]
    fn a_real_chd_extracts_to_a_readable_cue_bin() {
        let chd = PathBuf::from(std::env::var("DX_CHD").expect("set DX_CHD"));
        let (tracks, frame_bytes) = chd_track_table(&chd).unwrap();
        println!("{} track(s), {frame_bytes}-byte frames", tracks.len());
        for t in &tracks {
            println!("  track {} {} frames={} at frame {}", t.number, t.track_type, t.frames, t.chd_frame);
        }

        let dir = std::env::temp_dir().join("dx_chd_real");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let out_cue = dir.join("Disc.cue");

        let mut reader = ChdStream::new(open_chd_file(Path::new(&chd)).unwrap());
        let cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let per_track = std::env::var("DX_PER_TRACK").is_ok();
        chd_cue::extract(&mut reader, &tracks, frame_bytes, &out_cue, per_track, false, &cancel, |_, _| {}).unwrap();

        // Per-track output names its BINs after the tracks, so the size check
        // and the listing below only apply to the single-BIN layout.
        if per_track {
            let cue = fs::read_to_string(&out_cue).unwrap();
            println!("{cue}");
            let sheet = bincue::parse(&out_cue).unwrap();
            assert_eq!(sheet.files.len(), tracks.len(), "one FILE per track");
            assert_eq!(sheet.total_bytes(), chd_cue::output_size(&tracks));
            println!("per-track output verified");
            let _ = fs::remove_dir_all(&dir);
            return;
        }

        let bin = dir.join("Disc.bin");
        assert_eq!(
            fs::metadata(&bin).unwrap().len(),
            chd_cue::output_size(&tracks),
            "BIN size should match the track table"
        );
        println!("{}", fs::read_to_string(&out_cue).unwrap());

        // The extracted cue must describe a disc our own reader can browse, and
        // it must list what the CHD lists. Comparing the two is the check that
        // the sector offsets and the mode are right, not just the byte count.
        fn names<T: ISO9660Reader>(fs: &ISO9660<T>) -> Vec<(String, u64)> {
            let mut v: Vec<(String, u64)> = collect_entries(fs, "/", NameSpace::Iso, false)
                .unwrap()
                .into_iter()
                .map(|e| (e.name, e.size))
                .collect();
            v.sort();
            v
        }
        let from_chd = names(&open_chd_iso(&chd).unwrap());
        assert!(!from_chd.is_empty(), "CHD listed no files");
        let track = parse_cue_for_data_track(&out_cue).unwrap();
        let from_cue = names(&open_iso_fs(&track).unwrap());
        assert_eq!(from_chd, from_cue, "extracted CUE/BIN lists different files");
        println!("{} entries matched", from_chd.len());
        let _ = fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod batch_skip_tests {
    use super::*;

    /// A folder can hold cue sheets with no BIN beside them: Redump publishes
    /// cue-sheet-only archives, and one of those dropped into a collection means
    /// thousands of unusable entries next to a handful of real ones. They are
    /// still worth listing, since a missing BIN is not obvious from the folder,
    /// but they must never stop the run: the batch converts what it can and
    /// reports the rest as skipped.
    ///
    /// DX_DIR=<folder> cargo test --release batch_skip -- --ignored --nocapture
    #[test]
    #[ignore]
    fn cue_sheets_without_bins_are_skipped_not_run() {
        let dir = std::env::var("DX_DIR").expect("set DX_DIR");
        let out = std::env::temp_dir().join("dx_batch_skip");
        let _ = fs::create_dir_all(&out);

        let plan = plan_batch_conversion(
            vec![dir],
            out.to_string_lossy().into_owned(),
            None,
            true,
            "rename".into(),
            Some("merge".into()),
        )
        .unwrap();

        let runnable: Vec<_> = plan.items.iter().filter(|i| i.problem.is_none()).collect();
        let missing: Vec<_> = plan
            .items
            .iter()
            .filter(|i| i.problem.as_deref().map_or(false, |p| p.contains("Missing BIN")))
            .collect();
        println!(
            "{} listed, {} runnable, {} missing their BINs",
            plan.items.len(),
            runnable.len(),
            missing.len()
        );

        assert!(!runnable.is_empty(), "nothing runnable, so the check proves nothing");
        assert!(!missing.is_empty(), "no missing-BIN entries, so the check proves nothing");
        assert_eq!(
            runnable.len() + missing.len(),
            plan.items.len(),
            "every entry is either runnable or explained"
        );
        // Every runnable job must really be runnable: its BINs must exist.
        for item in &runnable {
            assert!(
                bincue::parse(Path::new(&item.path)).is_ok(),
                "{} was queued but does not parse",
                item.name
            );
        }
        // And the space estimate must not count the ones being skipped.
        let runnable_bytes: u64 = runnable.iter().map(|i| i.out_size).sum();
        assert_eq!(plan.bytes_needed, runnable_bytes, "skipped items inflate the estimate");
        println!("{} to write", plan.bytes_needed);
        let _ = fs::remove_dir_all(&out);
    }
}

#[cfg(test)]
mod batch_extract_tests {
    use super::*;

    /// A CUE/BIN pair is one disc in two files. Listing the .bin separately
    /// would extract the same disc twice under two names.
    #[test]
    fn a_bin_beside_its_cue_is_not_a_disc_of_its_own() {
        let dir = std::env::temp_dir().join("dx_extract_sibling");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("Game.cue"), "").unwrap();
        fs::write(dir.join("Game.img"), "").unwrap();
        fs::write(dir.join("Other.iso"), "").unwrap();

        let mut found = Vec::new();
        collect_files(&dir, false, &is_extractable_image, &mut found);
        let mut names: Vec<String> = found
            .iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        names.sort();
        assert_eq!(names, vec!["Game.cue", "Other.iso"]);
        let _ = fs::remove_dir_all(&dir);
    }

    /// Each mode asks a different question of a disc, and getting that wrong is
    /// silent: "Files only" on an audio CD would queue the disc, run, and leave
    /// an empty folder behind rather than saying there was nothing to take.
    ///
    /// DX_AUDIO=<folder with an audio CD> DX_DATA=<folder with a data disc>
    ///   cargo test --release batch_extract -- --ignored --nocapture
    #[test]
    #[ignore]
    fn each_mode_skips_the_discs_it_cannot_serve() {
        let out = std::env::temp_dir().join("dx_extract_modes");
        let _ = fs::create_dir_all(&out);
        let plan = |dir: String, take: &str| {
            plan_batch_extraction(
                vec![dir],
                out.to_string_lossy().into_owned(),
                true,
                "rename".into(),
                take.into(),
            )
            .unwrap()
        };
        let ready = |p: &BatchExtractPlan| p.items.iter().filter(|i| i.problem.is_none()).count();
        let reason = |p: &BatchExtractPlan| {
            p.items.first().and_then(|i| i.problem.clone()).unwrap_or_default()
        };

        // An audio CD: no filesystem, so "Files only" has nothing to do.
        let audio = std::env::var("DX_AUDIO").expect("set DX_AUDIO");
        assert!(ready(&plan(audio.clone(), "with")) > 0, "audio disc should run with audio");
        assert!(ready(&plan(audio.clone(), "only")) > 0, "audio disc should run audio-only");
        let files_only = plan(audio, "none");
        assert_eq!(ready(&files_only), 0, "audio disc has no files to take");
        assert!(reason(&files_only).contains("No filesystem"), "{}", reason(&files_only));

        // A data disc with no audio tracks: the mirror case.
        let data = std::env::var("DX_DATA").expect("set DX_DATA");
        assert!(ready(&plan(data.clone(), "with")) > 0, "data disc should run");
        assert!(ready(&plan(data.clone(), "none")) > 0, "data disc should run files-only");
        let audio_only = plan(data, "only");
        assert_eq!(ready(&audio_only), 0, "data disc has no audio to take");
        assert!(reason(&audio_only).contains("No audio"), "{}", reason(&audio_only));
        println!("every mode skipped what it could not serve");
        let _ = fs::remove_dir_all(&out);
    }

    /// DX_DIR=<folder> cargo test --release batch_extract -- --ignored --nocapture
    #[test]
    #[ignore]
    fn plans_a_real_folder_of_discs() {
        let dir = std::env::var("DX_DIR").expect("set DX_DIR");
        let out = std::env::temp_dir().join("dx_extract_plan");
        let _ = fs::create_dir_all(&out);
        let plan = plan_batch_extraction(
            vec![dir],
            out.to_string_lossy().into_owned(),
            true,
            "rename".into(),
            "with".into(),
        )
        .unwrap();

        println!("{} discs, {} bytes", plan.items.len(), plan.bytes_needed);
        for i in plan.items.iter().take(12) {
            println!(
                "  {:<44} fs={:?} audio={} -> {}{}",
                i.name,
                i.filesystems,
                i.audio_tracks.len(),
                Path::new(&i.dest_path).file_name().unwrap().to_string_lossy(),
                i.problem.as_deref().map(|p| format!("  [{p}]")).unwrap_or_default(),
            );
        }
        // Every disc must land somewhere of its own, or two extractions merge.
        let mut dests: Vec<&String> = plan.items.iter().map(|i| &i.dest_path).collect();
        dests.sort();
        let before = dests.len();
        dests.dedup();
        assert_eq!(before, dests.len(), "two discs share a destination folder");
        let _ = fs::remove_dir_all(&out);
    }
}

#[cfg(test)]
mod wii_detection_tests {
    use super::*;

    /// What `get_disc_filesystems` reports for a real image.
    ///
    /// DX_IMG=<file> cargo test --release wii_detection -- --ignored --nocapture
    #[test]
    #[ignore]
    fn reports_the_right_filesystems() {
        let img = std::env::var("DX_IMG").expect("set DX_IMG");
        let name = Path::new(&img).file_name().unwrap().to_string_lossy().into_owned();
        let found = get_disc_filesystems(img.clone()).unwrap_or_default();
        println!("{name}\n  -> {found:?}");

        // Whatever else it finds, a disc is only Wii if a Wii partition really
        // opens on it. This is the assertion the PS4 BD-ROM used to fail.
        if found.iter().any(|f| f == "Wii GCM") {
            let f = File::open(&img).unwrap();
            assert!(
                wii_partition::WiiPartReader::open(f).is_ok(),
                "{name} was called Wii GCM but has no readable Wii partition"
            );
        }
    }
}

#[cfg(test)]
mod raw_reader_tests {
    use super::*;

    /// Wrap a real image the way the Windows raw-volume path will, so the
    /// reader-based detection and listing are exercised on a platform that can
    /// actually run them. Only opening `\\.\D:` is left untested by this.
    fn aligned(path: &str) -> raw_volume::AlignedReader<File> {
        let f = File::open(path).unwrap();
        let len = f.metadata().unwrap().len();
        raw_volume::AlignedReader::new(f, len)
    }

    /// DX_IMG=<file> cargo test --release raw_reader -- --ignored --nocapture
    #[test]
    #[ignore]
    fn detects_and_lists_through_the_aligned_reader() {
        let img = std::env::var("DX_IMG").expect("set DX_IMG");
        let name = Path::new(&img).file_name().unwrap().to_string_lossy().into_owned();

        let found = detect_filesystems_reader(&mut aligned(&img));
        println!("{name}\n  detected: {found:?}");
        assert!(!found.is_empty(), "nothing detected through the aligned reader");

        // And the same answer the normal file path gives, so the wrapper is not
        // changing what the app sees.
        let direct = get_disc_filesystems(img.clone()).unwrap_or_default();
        println!("  directly: {direct:?}");
        assert_eq!(found[0], direct[0], "aligned reader disagrees with direct read");

        let root = match found[0].as_str() {
            "Wii GCM" => open_wii_reader(aligned(&img)).unwrap().ls("/").unwrap(),
            "GameCube GCM" => open_gamecube_reader(aligned(&img)).unwrap().ls("/").unwrap(),
            _ => {
                println!("  (listing check only covers GCM discs)");
                return;
            }
        };
        assert!(!root.is_empty(), "listed nothing");
        println!("  {} entries at the root, first: {}", root.len(), root[0].name);
    }
}

#[cfg(test)]
mod hfs_real_disc_tests {
    use super::*;

    /// Detect and list a real Mac disc. Covers both layouts: an Apple partition
    /// map naming an Apple_HFS partition, and a bare volume with no map at all.
    ///
    /// DX_IMG=<cue or iso> cargo test --release hfs_real_disc -- --ignored --nocapture
    #[test]
    #[ignore]
    fn detects_and_lists_a_mac_disc() {
        let img = std::env::var("DX_IMG").expect("set DX_IMG");
        let name = Path::new(&img).file_name().unwrap().to_string_lossy().into_owned();
        let found = get_disc_filesystems(img.clone()).unwrap_or_default();
        println!("{name}\n  -> {found:?}");
        assert!(found.iter().any(|f| f == "HFS"), "{name}: HFS not detected");

        let entries = list_disc_contents(img, "/".into(), Some("HFS".into()), false)
            .unwrap_or_else(|e| panic!("{name}: listing failed: {e}"));
        assert!(!entries.is_empty(), "{name}: HFS listed nothing");
        println!("  {} entries, first: {}", entries.len(), entries[0].name);
    }
}

#[cfg(test)]
mod detection_sweep {
    use super::*;

    /// Walk a folder of disc images and report what each one detects.
    ///
    /// Written to check that removing the "assume ISO 9660" fallback did not
    /// leave real discs reporting nothing. A disc that detects nothing is not
    /// automatically wrong — an audio CD has no filesystem — so this prints
    /// rather than asserts, and the eye does the rest.
    ///
    /// DX_DIR=<folder> cargo test --release detection_sweep -- --ignored --nocapture
    #[test]
    #[ignore]
    fn what_every_image_detects() {
        let dir = std::env::var("DX_DIR").expect("set DX_DIR");
        let mut files = Vec::new();
        collect_files(Path::new(&dir), true, &is_extractable_image, &mut files);
        files.sort();

        let (mut empty, mut ok) = (Vec::new(), 0);
        for f in &files {
            let found = get_disc_filesystems(f.to_string_lossy().into_owned()).unwrap_or_default();
            let name = f.file_name().unwrap().to_string_lossy().into_owned();
            if found.is_empty() {
                empty.push(name);
            } else {
                ok += 1;
                println!("  {name:<58} {found:?}");
            }
        }
        println!("\n{} detected, {} detected nothing", ok, empty.len());
        for n in &empty {
            println!("  NOTHING: {n}");
        }
    }
}

#[cfg(test)]
mod sector_read_tests {
    use super::*;

    /// The Sector Viewer and the sector exporter read by LBA, so they need the
    /// track's real sector size. Both used to assume 2352, which is 96 bytes
    /// short on an image carrying subchannel data: by LBA 16 they were 1536
    /// bytes adrift and showed the wrong sector entirely.
    ///
    /// LBA 16 is the ISO 9660 volume descriptor on any ISO disc, so it is a
    /// self-checking target: read it correctly and the sector says CD001.
    ///
    /// DX_IMG=<image> cargo test --release sector_read -- --ignored --nocapture
    #[test]
    #[ignore]
    fn reading_lba_16_lands_on_the_volume_descriptor() {
        let img = std::env::var("DX_IMG").expect("set DX_IMG");
        let name = Path::new(&img).file_name().unwrap().to_string_lossy().into_owned();
        let s = read_sector_impl(&img, 16).unwrap_or_else(|e| panic!("{name}: {e}"));
        // The user-data area starts after the sync and header on a raw sector.
        let u = s.user_data_offset as usize;
        let id = String::from_utf8_lossy(&s.bytes[u + 1..u + 6]).to_string();
        println!(
            "  {name}: sector_size={} udo={u} LBA 16 -> type={:#04x} id={id:?}",
            s.sector_size, s.bytes[u]
        );
        assert_eq!(id, "CD001", "{name}: sector 16 is not the volume descriptor");
    }
}

#[cfg(test)]
mod sector_compare_tests;

#[cfg(test)]
mod date_report_tests;
#[cfg(test)]
mod multi_track_tests;
#[cfg(test)]
mod damaged_disc_tests;
