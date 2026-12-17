//! A damaged disc shows what can still be read, says that something is missing,
//! and never hangs or crashes the app.
use super::*;
use super::extraction_collision_tests::Scratch;
use super::extraction_integrity_tests::{gamecube, hfs};

fn both32(b: &mut [u8], at: usize, n: u32) {
    b[at..at + 4].copy_from_slice(&n.to_le_bytes());
    b[at + 4..at + 8].copy_from_slice(&n.to_be_bytes());
}

fn record(name: &[u8], lba: u32, size: u32, flags: u8) -> Vec<u8> {
    let mut b = vec![0; (33 + name.len()).next_multiple_of(2)];
    b[0] = b.len() as u8;
    both32(&mut b, 2, lba);
    both32(&mut b, 10, size);
    b[18..25].copy_from_slice(&[126, 10, 20, 0, 0, 0, 0]);
    b[25] = flags;
    b[28] = 1;
    b[31] = 1;
    b[32] = name.len() as u8;
    b[33..33 + name.len()].copy_from_slice(name);
    b
}

/// An ISO whose root is the blocks from 24 on, one per item. Files hold "data".
fn iso(root: &[Vec<Vec<u8>>]) -> Vec<u8> {
    let mut bytes = fs::read(Path::new(env!("CARGO_MANIFEST_DIR")).join("crates/iso9660/test.iso")).unwrap();
    bytes.resize(64 * 2048, 0);
    both32(&mut bytes, 16 * 2048 + 80, 64);
    both32(&mut bytes, 16 * 2048 + 158, 24);
    both32(&mut bytes, 16 * 2048 + 166, root.len() as u32 * 2048);
    bytes[24 * 2048..].fill(0);
    for (i, records) in root.iter().enumerate() {
        let records = records.concat();
        bytes[(24 + i) * 2048..][..records.len()].copy_from_slice(&records);
    }
    bytes[50 * 2048..50 * 2048 + 4].copy_from_slice(b"data");
    bytes
}

fn dots(size: u32) -> [Vec<u8>; 2] {
    [record(&[0], 24, size, 2), record(&[1], 24, size, 2)]
}

fn file(name: &[u8]) -> Vec<u8> { record(name, 50, 4, 0) }

fn list(image: &Path, dir: &str, filesystem: &str) -> (Vec<String>, bool) {
    let (entries, damage) = listing::watch(|| list_disc_contents(
        image.to_str().unwrap().into(), dir.into(), Some(filesystem.into()), false));
    (entries.unwrap().into_iter().map(|e| e.name).collect(), damage.is_some())
}

fn extract_all(image: &Path, dest: &Path) -> Vec<String> {
    let mut job = ExtractJob::default();
    extract_directory(image.to_str().unwrap(), "/", dest.to_str().unwrap(), None, &mut job).unwrap();
    job.report.failed.into_iter().map(|f| f.path).collect()
}

#[test]
fn an_unreadable_folder_block_costs_only_itself() {
    let scratch = Scratch::new();
    let image = scratch.0.join("disc.iso");
    let mut first = dots(3 * 2048).to_vec();
    first.push(file(b"A.TXT;1"));
    let mut bytes = iso(&[first, vec![file(b"LOST.TXT;1")], vec![file(b"C.TXT;1")]]);
    fs::write(&image, &bytes).unwrap();
    assert_eq!(list(&image, "/", "ISO 9660"), (["A.TXT", "LOST.TXT", "C.TXT"].map(String::from).into(), false));
    assert!(extract_all(&image, &scratch.0.join("whole")).is_empty());

    for garbage in [0x0B, 0x55, 0xFF] {
        bytes[25 * 2048..26 * 2048].fill(garbage);
        fs::write(&image, &bytes).unwrap();
        assert_eq!(list(&image, "/", "ISO 9660"), (["A.TXT", "C.TXT"].map(String::from).into(), true), "{garbage:#x}");
        let out = scratch.0.join(format!("out{garbage}"));
        assert_eq!(extract_all(&image, &out), ["/"]);
        assert_eq!(fs::read(out.join("C.TXT")).unwrap(), b"data");
    }
}

#[test]
fn odd_file_names_do_not_fail_the_folder() {
    let scratch = Scratch::new();
    let image = scratch.0.join("disc.iso");
    let mut root = dots(2048).to_vec();
    // ".;1" is how GameShark discs record a file without a name.
    root.extend([file(b".;1"), file(b"B.TXT;X"), file(b"C.TXT;1")]);
    fs::write(&image, iso(&[root])).unwrap();
    let (names, damaged) = list(&image, "/", "ISO 9660");
    assert_eq!((names.len(), names[0].as_str(), names[2].as_str(), damaged), (3, "(no name)", "C.TXT", false));
    for name in &names {
        let out = scratch.0.join("out");
        extract_single_file(image.to_str().unwrap().into(), format!("/{name}"), out.to_str().unwrap().into(), None).unwrap();
        assert_eq!(fs::read(&out).unwrap(), b"data", "{name}");
    }
}

#[test]
fn a_folder_leading_back_to_its_parent_is_not_followed() {
    let scratch = Scratch::new();
    let image = scratch.0.join("disc.iso");
    let mut root = dots(2048).to_vec();
    root.extend([record(b"LOOP", 25, 2048, 2), file(b"Z.TXT;1")]);
    let inner = vec![record(&[0], 25, 2048, 2), record(&[1], 24, 2048, 2), record(b"AGAIN", 25, 2048, 2), file(b"IN.TXT;1")];
    let mut bytes = iso(&[root, inner]);
    both32(&mut bytes, 16 * 2048 + 166, 2048);
    fs::write(&image, bytes).unwrap();
    let out = scratch.0.join("out");
    assert_eq!(extract_all(&image, &out), ["/LOOP/AGAIN"]);
    assert!(out.join("LOOP/IN.TXT").exists() && out.join("Z.TXT").exists());
    assert!(!out.join("LOOP/AGAIN").exists());
}

#[test]
fn a_looping_or_short_path_table_still_lists() {
    let scratch = Scratch::new();
    let image = scratch.0.join("disc.iso");
    let mut bytes = iso(&[dots(2048).to_vec()]);
    let mut table = Vec::new();
    for (name, parent) in [(&b"\0"[..], 1u16), (b"ONE", 3), (b"TWO", 2), (b"OK", 1)] {
        table.extend([name.len() as u8, 0]);
        table.extend(24u32.to_le_bytes());
        table.extend(parent.to_le_bytes());
        table.extend_from_slice(name);
        if name.len() % 2 == 1 { table.push(0); }
    }
    bytes[40 * 2048..][..table.len()].copy_from_slice(&table);
    both32(&mut bytes, 16 * 2048 + 132, table.len() as u32);
    bytes[16 * 2048 + 140..16 * 2048 + 144].copy_from_slice(&40u32.to_le_bytes());
    for size in [table.len() as u32, u32::MAX] {
        both32(&mut bytes, 16 * 2048 + 132, size);
        fs::write(&image, &bytes).unwrap();
        let (names, damaged) = list(&image, "/", "Path Table");
        assert!(damaged && names.len() == 4 && names[3] == "/OK", "{} names", names.len());
    }
}

#[test]
fn folders_only_the_path_table_names_are_found_and_opened() {
    let scratch = Scratch::new();
    let image = scratch.0.join("hidden.iso");
    let folder = |lba: u32, parent: u32| vec![record(&[0], lba, 2048, 2), record(&[1], parent, 2048, 2)];
    let mut root = dots(2048).to_vec();
    root.extend([record(b"SEEN", 30, 2048, 2), file(b"ROOT.BIN")]);
    let mut bytes = iso(&[root]);
    let mut put = |lba: usize, records: Vec<Vec<u8>>| {
        let records = records.concat();
        bytes[lba * 2048..][..records.len()].copy_from_slice(&records);
    };
    put(30, folder(30, 24));
    put(31, [folder(31, 24), vec![record(b"INNER", 32, 2048, 2), file(b"SECRET.BIN")]].concat());
    put(32, [folder(32, 31), vec![file(b"DEEP.BIN")]].concat());
    // STALE names a block that holds no folder, so it is not offered.
    let mut table = Vec::new();
    for (name, lba, parent) in [(&b"\0"[..], 24u32, 1u16), (b"HIDDEN", 31, 1), (b"SEEN", 30, 1), (b"STALE", 50, 1), (b"INNER", 32, 2)] {
        table.extend([name.len() as u8, 0]);
        table.extend(lba.to_le_bytes());
        table.extend(parent.to_le_bytes());
        table.extend_from_slice(name);
        if name.len() % 2 == 1 { table.push(0); }
    }
    put(40, vec![table.clone()]);
    both32(&mut bytes, 16 * 2048 + 132, table.len() as u32);
    bytes[16 * 2048 + 140..16 * 2048 + 144].copy_from_slice(&40u32.to_le_bytes());
    fs::write(&image, &bytes).unwrap();

    let path = image.to_str().unwrap().to_string();
    assert_eq!(unlisted_folders(path.clone()), ["/HIDDEN"]);
    assert_eq!(list(&image, "/", "ISO 9660").0, ["SEEN", "ROOT.BIN"]);
    assert_eq!(list(&image, "/HIDDEN", "ISO 9660").0, ["INNER", "SECRET.BIN"]);
    assert_eq!(list(&image, "/hidden/inner", "ISO 9660").0, ["DEEP.BIN"]);
    for missing in ["/STALE", "/HIDDENX", "/HIDDEN/NOPE"] {
        assert!(list_disc_contents(path.clone(), missing.into(), Some("ISO 9660".into()), false).is_err(), "{missing}");
    }
    let dest = scratch.0.join("out");
    let mut job = ExtractJob::default();
    extract_directory(&path, "/HIDDEN", dest.to_str().unwrap(), Some("ISO 9660".into()), &mut job).unwrap();
    assert!(job.report.failed.is_empty());
    for name in ["SECRET.BIN", "INNER/DEEP.BIN"] { assert_eq!(fs::read(dest.join(name)).unwrap(), b"data"); }

    // A folder listed by a directory is not hidden, whatever else is damaged.
    bytes[40 * 2048..41 * 2048].fill(0xFF);
    fs::write(&image, &bytes).unwrap();
    assert!(unlisted_folders(path).is_empty());
}

#[test]
fn a_broken_hfs_catalog_chain_is_searched_in_full() {
    let scratch = Scratch::new();
    let path = scratch.0.join("mac.bin");
    let names = |volume: Vec<u8>| {
        fs::write(&path, volume).unwrap();
        let mut fs = hfs_filesystem::HfsFs::new(File::open(&path).unwrap(), 0, 16).unwrap();
        let (list, damage) = listing::watch(|| fs.list_directory("/"));
        (list.map(|l| l.into_iter().map(|e| e.name).collect::<Vec<_>>()), damage.is_some())
    };
    // The first leaf is 512-byte sector 10: the third sector of CD sector 2.
    let leaf = 2 * 2352 + 16 + 2 * 512;
    for next in [1u32, 2, 9999] { // a loop, a node that isn't a leaf, and one past the end
        let mut volume = hfs(true);
        volume[leaf..leaf + 4].copy_from_slice(&next.to_be_bytes());
        assert_eq!(names(volume), (Ok(vec!["FRAG.BIN".into(), "LAST.BIN".into()]), true), "next = {next}");
    }
    let mut volume = hfs(true);
    volume[leaf..leaf + 512].fill(0xFF);
    assert_eq!(names(volume), (Ok(vec!["LAST.BIN".into()]), true));
}

#[test]
fn a_gamecube_folder_ending_before_it_starts_does_not_loop() {
    let scratch = Scratch::new();
    let image = scratch.0.join("disc.gcm");
    let mut disc = gamecube(&[b"DIR", b"FILE"], None);
    const ENTRY: usize = 0x800 + 12;
    disc[ENTRY] = 1;
    disc[ENTRY + 4..ENTRY + 12].fill(0);
    fs::write(&image, disc).unwrap();
    let fs_name = get_disc_filesystems(image.to_str().unwrap().into()).unwrap().remove(0);
    assert_eq!(list(&image, "/", &fs_name), (vec!["DIR".into(), "FILE".into()], true));
}

#[test]
fn a_damaged_wii_u_file_table_does_not_crash_or_loop() {
    let entry = |flags: u8, name: u32, size: u32| {
        let mut e = vec![flags];
        e.extend(&name.to_be_bytes()[1..]);
        e.extend([0; 4]);
        e.extend(size.to_be_bytes());
        e.extend([0; 4]);
        e
    };
    let mut table = b"FST\0\0\0\0\x20\0\0\0\0".to_vec();
    table.resize(0x20, 0);
    for e in [entry(1, 0, 4), entry(1, 1, 0), entry(0, 0xFF_FFFF, 5), entry(0, 5, 5)] { table.extend(e); }
    table.extend(b"\0dir\0last\0");
    let fst = parse_wiiu_fst(&table, 0x8000, 0).unwrap();
    let (entries, damage) = listing::watch(|| wiiu_fst_list_dir(&fst, "/").unwrap());
    assert_eq!(entries.iter().map(|e| e.name.as_str()).collect::<Vec<_>>(), ["dir", "?", "last"]);
    assert!(damage.is_some());
}

#[test]
fn sizes_in_damaged_containers_are_not_trusted() {
    let scratch = Scratch::new();
    let image = |name: &str, bytes: &[u8]| { let p = scratch.0.join(name); fs::write(&p, bytes).unwrap(); p };
    assert!(listing::read_vec(&mut io::Cursor::new(b"short"), u64::MAX).is_err());
    assert_eq!(listing::read_vec(&mut io::Cursor::new(b"enough"), 3).unwrap(), b"eno");

    let mut cso = CSO_MAGIC.to_vec();
    cso.extend(24u32.to_le_bytes());
    cso.extend(u64::MAX.to_le_bytes());
    cso.extend(2048u32.to_le_bytes());
    cso.extend([1, 0, 0, 0]);
    assert!(CsoReader::open(&image("size.cso", &cso)).is_err());
    // The second block claims to start before the first.
    cso[8..16].copy_from_slice(&2048u64.to_le_bytes());
    cso.extend(40u32.to_le_bytes());
    cso.extend(32u32.to_le_bytes());
    cso.resize(4096, 0);
    let mut reader = CsoReader::open(&image("index.cso", &cso)).unwrap();
    assert!(reader.read_at(&mut [0; 2048], 0).unwrap_err().to_string().contains("index is damaged"));

    let mut chd = b"MComprHD\0\0\0\x7c\0\0\0\x05".to_vec();
    chd.resize(124, 0);
    chd[32..40].fill(0xFF);
    chd[56..60].copy_from_slice(&4096u32.to_be_bytes());
    assert!(open_chd_file(&image("size.chd", &chd)).err().unwrap().contains("damaged"));
}
