//! Extraction must never lose data quietly: names stay inside the destination,
//! one bad file costs only itself, and a file is complete or reported.
use super::*;
use super::extraction_collision_tests::Scratch;
use crate::extract_job::{CANCELLED, OUTPUT_FAILED};
use std::io::Cursor;

/// GameCube image: `names` in the root, each file 16 bytes of its own index.
/// `missing` gets an offset past the end of the image, so it cannot be read.
pub(super) fn gamecube(names: &[&[u8]], missing: Option<usize>) -> Vec<u8> {
    const FST: usize = 0x800;
    const DATA: usize = 0x1000;
    let mut disc = vec![0u8; DATA + 16 * names.len()];
    disc[0x1C..0x20].copy_from_slice(&0xC233_9F3Du32.to_be_bytes());
    let mut strings = Vec::new();
    let mut fst = vec![1, 0, 0, 0, 0, 0, 0, 0];
    fst.extend((names.len() as u32 + 1).to_be_bytes());
    for (i, name) in names.iter().enumerate() {
        let at = DATA + 16 * i;
        fst.extend((strings.len() as u32).to_be_bytes());
        fst.extend((if missing == Some(i) { 0x100_0000 } else { at as u32 }).to_be_bytes());
        fst.extend(16u32.to_be_bytes());
        strings.extend_from_slice(name);
        strings.push(0);
        disc[at..at + 16].fill(i as u8 + 1);
    }
    fst.extend(strings);
    disc[0x424..0x428].copy_from_slice(&(FST as u32).to_be_bytes());
    disc[0x428..0x42C].copy_from_slice(&(fst.len() as u32).to_be_bytes());
    disc[FST..FST + fst.len()].copy_from_slice(&fst);
    disc
}

/// GCZ container with every block stored uncompressed.
fn gcz(disc: &[u8]) -> Vec<u8> {
    const BLOCK: usize = 2048;
    let blocks = disc.len().div_ceil(BLOCK);
    let mut out = 0xB10B_C001u32.to_le_bytes().to_vec();
    out.extend(0u32.to_le_bytes());
    out.extend((disc.len() as u64).to_le_bytes());
    out.extend((disc.len() as u64).to_le_bytes());
    out.extend((BLOCK as u32).to_le_bytes());
    out.extend((blocks as u32).to_le_bytes());
    for i in 0..blocks { out.extend(((i * BLOCK) as u64 | 1 << 63).to_le_bytes()); }
    out.extend(vec![0; blocks * 4]);
    out.extend_from_slice(disc);
    out
}

fn run(image: &Path, dest: &Path) -> Result<ExtractReport, String> {
    let mut job = ExtractJob::default();
    extract_directory(image.to_str().unwrap(), "/", dest.to_str().unwrap(), None, &mut job)?;
    Ok(job.report)
}

#[test]
fn container_extraction_keeps_hostile_names_inside_the_destination() {
    let scratch = Scratch::new();
    let absolute = scratch.0.join("absolute.txt");
    let image = scratch.0.join("disc.gcz");
    fs::write(&image, gcz(&gamecube(&[b"good.txt", b"../../escaped.txt", absolute.to_str().unwrap().as_bytes(), b"a:b.txt"], None))).unwrap();
    let dest = scratch.0.join("one/two/out");
    let report = run(&image, &dest).unwrap();
    assert!(!scratch.0.join("one/escaped.txt").exists() && !scratch.0.join("escaped.txt").exists());
    assert!(!absolute.exists());
    assert_eq!(fs::read(dest.join("good.txt")).unwrap(), [1; 16]);
    assert_eq!(fs::read(dest.join("a_b.txt")).unwrap(), [4; 16]);
    // A name holding a separator cannot be looked up again, so it is reported.
    assert_eq!(report.failed_count, 2);
}

#[test]
fn container_names_that_are_not_utf8_still_extract() {
    let scratch = Scratch::new();
    let image = scratch.0.join("disc.gcz");
    fs::write(&image, gcz(&gamecube(&[b"\x83\x65\x83\x58\x83\x67.bin"], None))).unwrap();
    assert_eq!(run(&image, &scratch.0.join("out")).unwrap().failed_count, 0);
    assert_eq!(fs::read(scratch.0.join("out/テスト.bin")).unwrap(), [1; 16]);
}

#[test]
fn one_unreadable_file_is_reported_and_the_rest_are_extracted() {
    let scratch = Scratch::new();
    let image = scratch.0.join("disc.gcz");
    fs::write(&image, gcz(&gamecube(&[b"a.bin", b"b.bin", b"c.bin"], Some(1)))).unwrap();
    let out = scratch.0.join("out");
    let report = run(&image, &out).unwrap();
    assert_eq!(report.failed_count, 1);
    assert_eq!(report.failed[0].path, "/b.bin");
    assert_eq!(fs::read(out.join("a.bin")).unwrap(), [1; 16]);
    assert_eq!(fs::read(out.join("c.bin")).unwrap(), [3; 16]);
    assert!(!out.join("b.bin").exists());
}

#[test]
fn archives_also_continue_past_an_unreadable_member() {
    let scratch = Scratch::new();
    let mut bytes = fs::read(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/extraction/control.zip")).unwrap();
    bytes[0] ^= 0xFF; // first.txt's local header
    let image = scratch.0.join("bad.zip");
    fs::write(&image, bytes).unwrap();
    let report = run(&image, &scratch.0.join("out")).unwrap();
    assert_eq!(report.failed.iter().map(|f| f.path.as_str()).collect::<Vec<_>>(), ["/first.txt"]);
    assert_eq!(fs::read(scratch.0.join("out/dir/second.txt")).unwrap(), b"second source file");
}

// An unreadable subfolder, then readable siblings.
struct BadFolder;
impl ExtractFs for BadFolder {
    fn ls(&mut self, path: &str) -> Result<Vec<DiscEntry>, String> {
        let entry = |name: &str, is_dir| DiscEntry { name: name.into(), is_dir, lba: 0, size: 1, size_bytes: 1, modified: String::new(), deleted: false, is_xa: false };
        match path {
            "/" => Ok(vec![entry("bad", true), entry("file", false)]),
            _ => Err("unreadable".into()),
        }
    }
    fn get(&mut self, path: &str, dest: &str) -> Result<(), String> { fs::write(dest, path).map_err(|e| e.to_string()) }
}

#[test]
fn unreadable_folders_are_reported_but_the_requested_one_must_open() {
    let scratch = Scratch::new();
    let mut job = ExtractJob::default();
    extract_dir_tree(BadFolder, &mut job, "/", scratch.0.to_str().unwrap()).unwrap();
    assert_eq!((job.report.failed_count, job.report.failed[0].path.as_str()), (1, "/bad"));
    assert!(scratch.0.join("file").exists());
    assert_eq!(extract_dir_tree(BadFolder, &mut job, "/bad", scratch.0.to_str().unwrap()).unwrap_err(), "unreadable");
}

#[test]
fn destination_failures_and_cancellation_stop_the_job() {
    let mut job = ExtractJob::default();
    assert!(job.file("/full", || Err(format!("{OUTPUT_FAILED}No space left"))).is_err());
    assert_eq!(job.file("/stop", || Err(CANCELLED.into())).unwrap_err(), CANCELLED);
    assert_eq!(job.report.failed_count, 0);
    for _ in 0..600 { assert!(!job.file("/bad", || Err("Read error".into())).unwrap()); }
    assert_eq!((job.report.failed_count, job.report.failed.len()), (600, 500));
    let cancel = Arc::new(std::sync::atomic::AtomicBool::new(true));
    assert_eq!(ExtractJob::new(cancel).file("/never", || panic!("ran after cancel")).unwrap_err(), CANCELLED);
}

#[test]
fn a_copy_that_fails_partway_leaves_no_truncated_file() {
    let scratch = Scratch::new();
    let path = scratch.0.join("out.bin");
    let error = entry_tools::write_to_path(path.to_str().unwrap(), |out| {
        out.write_all(b"half").unwrap();
        Err("Read error: bad sector".into())
    }).unwrap_err();
    assert_eq!(error, "Read error: bad sector");
    assert!(!path.exists());
}

#[test]
fn comparing_containers_reads_the_disc_and_not_the_container() {
    let scratch = Scratch::new();
    let disc = gamecube(&[b"a.bin", b"b.bin"], None);
    let mut changed = disc.clone();
    changed[0x1000] ^= 0xFF; // sector 2
    let write = |name: &str, bytes: &[u8]| {
        let path = scratch.0.join(name);
        fs::write(&path, bytes).unwrap();
        path.to_string_lossy().into_owned()
    };
    // Long enough that the container's own header and tables add whole sectors:
    // its file size must not be taken for the disc's.
    let mut padded = disc.clone();
    padded.resize(200 * 2048, 0);
    changed.resize(200 * 2048, 0);
    let plain = write("disc.iso", &padded);
    let same = write("same.gcz", &gcz(&padded));
    let other = write("other.gcz", &gcz(&changed));
    for (a, b) in [(&plain, &same), (&same, &plain)] {
        assert_eq!(find_diff_sector(a.clone(), b.clone(), 0, true, true).unwrap(), None);
    }
    for (a, b) in [(&plain, &other), (&other, &same)] {
        assert_eq!(find_diff_sector(a.clone(), b.clone(), 0, true, true).unwrap(), Some(2));
        assert_eq!(find_diff_sector(a.clone(), b.clone(), 3, false, true).unwrap(), Some(2));
    }
    let info = flat_info(&same).unwrap();
    assert_eq!(info.total_sectors, read_sector_impl(&same, 0).unwrap().total_sectors);
    let mut first = [0; 2048];
    info.open().unwrap().read_exact(&mut first).unwrap();
    assert_eq!(first.to_vec(), read_sector_impl(&same, 0).unwrap().bytes);
}

/// FAT12 floppy with A.BIN: 700 bytes in clusters 2 and 3.
fn fat12(second_cluster: u16) -> Vec<u8> {
    let mut img = vec![0u8; 512 * 32];
    img[11..13].copy_from_slice(&512u16.to_le_bytes());
    img[13] = 1; img[14] = 1; img[16] = 1; img[17] = 16; img[19] = 32; img[21] = 0xF0; img[22] = 1;
    let v = second_cluster | 0xFFF << 12;
    img[512 + 3..512 + 5].copy_from_slice(&v.to_le_bytes()); // cluster 2, low nibble of 3
    img[512 + 5] = 0xFF;
    img[1024..1035].copy_from_slice(b"A       BIN");
    img[1024 + 26] = 2;
    img[1024 + 28..1024 + 32].copy_from_slice(&700u32.to_le_bytes());
    img[1536..1536 + 700].fill(0x42);
    img
}

#[test]
fn fat_files_are_complete_or_refused() {
    let copy = |img: Vec<u8>| {
        let mut out = Vec::new();
        fat_filesystem::FatFs::new(Cursor::new(img)).unwrap().copy_file_to("/A.BIN", &mut out).map(|_| out)
    };
    assert_eq!(copy(fat12(3)).unwrap(), vec![0x42; 700]);
    assert!(copy(fat12(0xFFF)).unwrap_err().contains("cluster chain ends 188 bytes"));
    let mut truncated = fat12(3);
    truncated.truncate(1536 + 600);
    assert!(copy(truncated).unwrap_err().contains("image ends inside this file"));
}

/// HFS volume (no partition map) on raw sectors, 512-byte allocation blocks.
/// FRAG.BIN has five one-block extents; the catalog has four. Both therefore
/// depend on the extents overflow file. `overflow: false` leaves that file empty.
pub(super) fn hfs(overflow: bool) -> Vec<u8> {
    const FIRST_BLOCK: usize = 8;
    let mut vol = vec![0u8; 2048 * 24];
    let p16 = |b: &mut [u8], at: usize, v: u16| b[at..at + 2].copy_from_slice(&v.to_be_bytes());
    let p32 = |b: &mut [u8], at: usize, v: u32| b[at..at + 4].copy_from_slice(&v.to_be_bytes());
    let extents = |b: &mut [u8], at: usize, blocks: &[u16]| for (i, &block) in blocks.iter().enumerate() {
        b[at + i * 4..at + i * 4 + 2].copy_from_slice(&block.to_be_bytes());
        b[at + i * 4 + 3] = 1;
    };
    let mdb = &mut vol[1024..1536];
    p16(mdb, 0, 0x4244); p16(mdb, 0x12, 40); p32(mdb, 0x14, 512); p16(mdb, 0x1C, FIRST_BLOCK as u16);
    mdb[0x24..0x29].copy_from_slice(b"\x04TEST");
    p32(mdb, 0x82, 1024); extents(mdb, 0x86, &[8, 9]);
    p32(mdb, 0x92, 2048); extents(mdb, 0x96, &[0, 2, 4]);
    let mut node = |block: usize, next: u32, records: &[Vec<u8>]| {
        let at = (FIRST_BLOCK + block) * 512;
        let b = &mut vol[at..at + 512];
        p32(b, 0, next);
        // Headers have a single record of 106 bytes; the rest are leaves.
        (b[8], b[9]) = if records[0].len() == 106 { (1, 0) } else { (0xFF, 1) };
        p16(b, 10, records.len() as u16);
        let mut pos = 14;
        for (i, rec) in records.iter().enumerate() {
            p16(b, 510 - i * 2, pos as u16);
            b[pos..pos + rec.len()].copy_from_slice(rec);
            pos += rec.len();
        }
        p16(b, 510 - records.len() * 2, pos as u16);
    };
    let header = |first_leaf: u32| {
        let mut rec = vec![0u8; 106];
        p32(&mut rec, 10, first_leaf); p16(&mut rec, 18, 512);
        vec![rec]
    };
    let file = |name: &[u8], id: u32, size: u32, blocks: &[u16]| {
        let mut rec = vec![6 + name.len() as u8, 0, 0, 0, 0, 2, name.len() as u8];
        rec.extend_from_slice(name);
        if rec.len() % 2 == 1 { rec.push(0); }
        let mut data = vec![0u8; 102];
        data[0] = 2;
        p32(&mut data, 20, id); p32(&mut data, 26, size); extents(&mut data, 74, blocks);
        rec.extend(data);
        vec![rec]
    };
    let more = |id: u32, start: u16, blocks: &[u16]| {
        let mut rec = vec![0u8; 20];
        rec[0] = 7;
        p32(&mut rec, 2, id); p16(&mut rec, 6, start); extents(&mut rec, 8, blocks);
        rec
    };
    node(0, 0, &header(1));
    node(2, 3, &file(b"FRAG.BIN", 20, 2500, &[10, 12, 14])); // catalog node 1
    node(6, 0, &file(b"LAST.BIN", 21, 100, &[20]));          // catalog node 3
    node(8, 0, &header(1));
    if overflow { node(9, 0, &[more(4, 3, &[6]), more(20, 3, &[16, 18])]); }
    for (i, block) in [10, 12, 14, 16, 18, 20].into_iter().enumerate() {
        let at = (FIRST_BLOCK + block) * 512;
        vol[at..at + 512].fill(i as u8 + 1);
    }
    let mut raw = Vec::new();
    for sector in vol.chunks(2048) {
        raw.extend([0u8; 16]); raw.extend_from_slice(sector); raw.extend([0u8; 288]);
    }
    raw
}

#[test]
fn hfs_files_and_catalogs_in_many_pieces_are_read_in_full() {
    let scratch = Scratch::new();
    let path = scratch.0.join("mac.bin");
    let open = || hfs_filesystem::HfsFs::new(File::open(&path).unwrap(), 0, 16).unwrap();
    fs::write(&path, hfs(true)).unwrap();
    let mut volume = open();
    let names: Vec<_> = volume.list_directory("/").unwrap().into_iter().map(|e| e.name).collect();
    assert_eq!(names, ["FRAG.BIN", "LAST.BIN"]);
    let mut out = Vec::new();
    volume.copy_file_to("/FRAG.BIN", &mut out).unwrap();
    let mut expected: Vec<u8> = (1..=5u8).flat_map(|i| [i; 512]).collect();
    expected.truncate(2500);
    assert_eq!(out, expected);
    assert_eq!(volume.entry_location("/FRAG.BIN").unwrap().ranges.len(), 5);

    // Without the overflow records the file cannot be whole, so it is refused.
    fs::write(&path, hfs(false)).unwrap();
    assert!(open().copy_file_to("/FRAG.BIN", &mut Vec::new()).unwrap_err().contains("Incomplete HFS allocation map"));
}

#[cfg(unix)]
#[test]
fn copying_a_plain_folder_also_continues_past_what_it_cannot_read() {
    use std::os::unix::fs::PermissionsExt;
    let scratch = Scratch::new();
    let src = scratch.0.join("src");
    fs::create_dir_all(src.join("locked")).unwrap();
    for name in ["a", "b", "c"] { fs::write(src.join(name), name).unwrap(); }
    let allow = |mode| for name in ["b", "locked"] { fs::set_permissions(src.join(name), fs::Permissions::from_mode(mode)).unwrap(); };
    allow(0);
    let readable_anyway = File::open(src.join("b")).is_ok(); // running as root
    let report = run(&src, &scratch.0.join("out"));
    allow(0o700);
    if readable_anyway { return; }
    assert_eq!(report.unwrap().failed_count, 2);
    assert_eq!(fs::read(scratch.0.join("out/a")).unwrap(), b"a");
    assert_eq!(fs::read(scratch.0.join("out/c")).unwrap(), b"c");
}

/// DX_IMG=<image> DX_SCRATCH=<dir> cargo test --release real_whole_disc -- --ignored --nocapture
/// Everything the app lists must come out of a whole-disc extraction, at full length.
#[test]
#[ignore]
fn real_whole_disc_extraction_matches_the_listing() {
    let image = std::env::var("DX_IMG").expect("set DX_IMG");
    let out = PathBuf::from(std::env::var("DX_SCRATCH").expect("set DX_SCRATCH")).join("whole-disc");
    assert!(!out.exists(), "DX_SCRATCH/whole-disc already exists");
    let report = run(Path::new(&image), &out).unwrap();
    assert_eq!(report.failed, []);
    let (mut stack, mut files, mut bytes) = (vec![("/".to_string(), out.clone())], 0, 0);
    while let Some((dir, dest)) = stack.pop() {
        for e in list_disc_contents(image.clone(), dir.clone(), None, false).unwrap() {
            let path = format!("{}/{}", dir.trim_end_matches('/'), e.name);
            let dest = dest.join(sanitize_component(&e.name));
            if e.is_dir { stack.push((path, dest)); continue; }
            assert_eq!(fs::metadata(&dest).unwrap_or_else(|err| panic!("{path}: {err}")).len(), e.size_bytes, "{path}");
            files += 1;
            bytes += e.size_bytes;
        }
    }
    assert!(files > 0);
    println!("{files} files, {bytes} bytes");
    if std::env::var_os("DX_KEEP").is_none() { fs::remove_dir_all(&out).unwrap(); }
}
