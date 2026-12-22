//! Discs whose files are spread over several data tracks, split or in one BIN.
use super::*;
use super::extraction_collision_tests::Scratch;

fn bcd(n: u64) -> u8 { (n / 10 * 16 + n % 10) as u8 }

/// A raw Mode 1 sector as it sits on the disc at `lba`.
fn sector(lba: u64, data: &[u8]) -> Vec<u8> {
    let mut s = vec![0u8; 2352];
    s[1..11].fill(0xFF);
    let at = lba + 150;
    s[12..16].copy_from_slice(&[bcd(at / 4500), bcd(at / 75 % 60), bcd(at % 75), 1]);
    s[16..16 + data.len()].copy_from_slice(data);
    s
}

fn record(name: &[u8], lba: u64, size: u32, dir: bool) -> Vec<u8> {
    let mut r = vec![0u8; 33 + name.len() + (1 - name.len() % 2)];
    r[0] = r.len() as u8;
    r[2..6].copy_from_slice(&(lba as u32).to_le_bytes());
    r[6..10].copy_from_slice(&(lba as u32).to_be_bytes());
    r[10..14].copy_from_slice(&size.to_le_bytes());
    r[14..18].copy_from_slice(&size.to_be_bytes());
    r[18..24].copy_from_slice(&[100, 1, 1, 0, 0, 0]);
    r[25] = if dir { 2 } else { 0 };
    r[28] = 1;
    r[31] = 1;
    r[32] = name.len() as u8;
    r[33..33 + name.len()].copy_from_slice(name);
    r
}

fn descriptor(label: &str, root: u64) -> Vec<u8> {
    let mut d = vec![0u8; 2048];
    d[..7].copy_from_slice(b"\x01CD001\x01");
    d[8..72].fill(b' ');
    d[40..40 + label.len()].copy_from_slice(label.as_bytes());
    d[80..84].copy_from_slice(&1000u32.to_le_bytes());
    d[84..88].copy_from_slice(&1000u32.to_be_bytes());
    for (at, v) in [(120, 1u16), (124, 1), (128, 2048)] {
        d[at..at + 2].copy_from_slice(&v.to_le_bytes());
        d[at + 2..at + 4].copy_from_slice(&v.to_be_bytes());
    }
    d[156..190].copy_from_slice(&record(&[0], root, 2048, true));
    d[190..813].fill(b' ');
    d[813..881].fill(b'0');
    d[881] = 1;
    d
}

/// `count` sectors from `start`, holding a volume when `files` is given and the
/// listed (lba, bytes) contents either way.
fn track(start: u64, count: u64, volume: Option<(&str, u64, &[(&str, u64)])>, contents: &[(u64, &str)]) -> Vec<u8> {
    let mut data: std::collections::HashMap<u64, Vec<u8>> = contents.iter().map(|(l, t)| (*l, t.as_bytes().to_vec())).collect();
    if let Some((label, root, files)) = volume {
        data.insert(start + 16, descriptor(label, root));
        let mut end = vec![0u8; 2048];
        end[..7].copy_from_slice(b"\xFFCD001\x01");
        data.insert(start + 17, end);
        if !files.is_empty() {
            let mut dir = [record(&[0], root, 2048, true), record(&[1], root, 2048, true)].concat();
            for (name, lba) in files { dir.extend(record(format!("{name};1").as_bytes(), *lba, 5, false)); }
            dir.resize(2048, 0);
            data.insert(root, dir);
        }
    }
    (start..start + count).flat_map(|l| sector(l, data.get(&l).map_or(&[][..], |d| d))).collect()
}

/// Label, then each file with its contents or "unreadable".
fn browse(image: &Path) -> (String, Vec<(String, String)>) {
    let image = image.to_str().unwrap().to_string();
    let filesystems = get_disc_filesystems(image.clone()).unwrap();
    assert_eq!(filesystems[0], "ISO 9660");
    let out = Path::new(&image).with_extension("out");
    let files = list_disc_contents(image.clone(), "/".into(), None, false).unwrap().into_iter().map(|e| {
        let got = tauri::async_runtime::block_on(save_file(image.clone(), format!("/{}", e.name), out.to_string_lossy().into(), None, false, 0));
        (e.name, if got.is_ok() { fs::read_to_string(&out).unwrap() } else { "unreadable".into() })
    }).collect();
    (disc_volume_label(image, None), files)
}

fn expect(label: &str, files: &[(&str, &str)]) -> (String, Vec<(String, String)>) {
    (label.into(), files.iter().map(|(a, b)| (a.to_string(), b.to_string())).collect())
}

/// Browse a split sheet, then the same disc merged by the app into one BIN.
fn browse_split_and_merged(dir: &Path, sheet: &str) -> [(String, Vec<(String, String)>); 2] {
    fs::write(dir.join("disc.cue"), sheet).unwrap();
    let parsed = bincue::parse(&dir.join("disc.cue")).unwrap();
    let bytes: Vec<u8> = parsed.files.iter().flat_map(|f| fs::read(&f.path).unwrap()).collect();
    fs::write(dir.join("merged.bin"), bytes).unwrap();
    fs::write(dir.join("merged.cue"), bincue::merged_cuesheet("merged", &parsed)).unwrap();
    [browse(&dir.join("disc.cue")), browse(&dir.join("merged.cue"))]
}

#[test]
fn a_gdi_reads_files_from_every_track_of_the_main_area() {
    let dir = Scratch::new();
    fs::write(dir.0.join("track 01.bin"), track(0, 40, Some(("CDAREA", 20, &[("WARNING.TXT", 21)])), &[(21, "short")])).unwrap();
    fs::write(dir.0.join("track02.raw"), vec![0u8; 2352 * 4]).unwrap();
    fs::write(dir.0.join("track 03.bin"), track(45_000, 40, Some(("GAME", 45_020, &[("HERE.BIN", 45_021), ("FAR.BIN", 50_003)])), &[(45_021, "third")])).unwrap();
    fs::write(dir.0.join("TRACK05.BIN"), track(50_000, 40, None, &[(50_003, "fifth")])).unwrap();
    let gdi = dir.0.join("disc.gdi");
    fs::write(&gdi, "4\r\n1 0 4 2352 \"track 01.bin\" 0\r\n2 600 0 2352 track02.raw 0\r\n 3 45000 4 2352 \"track 03.bin\" 0\r\n5  50000 4 2352 track05.bin 0\r\n").unwrap();
    assert_eq!(browse(&gdi), expect("GAME", &[("HERE.BIN", "third"), ("FAR.BIN", "fifth")]));

    let gdi = gdi.to_str().unwrap().to_string();
    let tracks: Vec<_> = get_gdi_tracks(gdi.clone()).unwrap().into_iter().map(|t| (t.number, t.mode, t.num_sectors, t.session)).collect();
    assert_eq!(tracks, [(1, "MODE1/2352".into(), 40, 1), (2, "AUDIO".into(), 4, 1), (3, "MODE1/2352".into(), 40, 2), (5, "MODE1/2352".into(), 40, 2)]);
    let ranges: Vec<_> = raw_sync_geometry(&gdi).unwrap().iter().map(|t| (t.lba_base, t.total)).collect();
    assert_eq!(ranges, [(0, 40), (45_000, 40), (50_000, 40)]);
}

#[test]
fn a_second_session_that_only_repeats_the_descriptor_is_not_the_root() {
    let dir = Scratch::new();
    fs::write(dir.0.join("1.bin"), track(0, 60, Some(("GAME", 28, &[("GAME.BIN", 40)])), &[(40, "first")])).unwrap();
    fs::write(dir.0.join("2.bin"), track(11_460, 40, Some(("GAME", 28, &[])), &[])).unwrap();
    let sheet = "REM SESSION 01\r\nFILE \"1.bin\" BINARY\r\n  TRACK 01 MODE1/2352\r\n    INDEX 01 00:00:00\r\nREM SESSION 02\r\nFILE \"2.bin\" BINARY\r\n  TRACK 02 MODE1/2352\r\n    INDEX 01 00:00:00\r\n";
    let want = expect("GAME", &[("GAME.BIN", "first")]);
    assert_eq!(browse_split_and_merged(&dir.0, sheet), [want.clone(), want]);
}

#[test]
fn the_newest_complete_session_is_the_root_and_can_use_older_files() {
    let dir = Scratch::new();
    fs::write(dir.0.join("1.bin"), track(0, 60, Some(("OLD", 28, &[("OLD.BIN", 40)])), &[(40, "first")])).unwrap();
    fs::write(dir.0.join("2.bin"), track(11_460, 60, Some(("NEW", 11_480, &[("OLD.BIN", 40), ("NEW.BIN", 11_490)])), &[(11_490, "newer")])).unwrap();
    let sheet = "REM SESSION 01\r\nFILE \"1.bin\" BINARY\r\n  TRACK 01 MODE1/2352\r\n    INDEX 01 00:00:00\r\nREM SESSION 02\r\nFILE \"2.bin\" BINARY\r\n  TRACK 02 MODE1/2352\r\n    INDEX 01 00:00:00\r\n";
    let want = expect("NEW", &[("OLD.BIN", "first"), ("NEW.BIN", "newer")]);
    assert_eq!(browse_split_and_merged(&dir.0, sheet), [want.clone(), want]);
    // The first session's files are all in the newer volume: nothing more to offer.
    assert_eq!(views(&dir.0.join("disc.cue")), Vec::<String>::new());
    assert_eq!(views(&dir.0.join("merged.cue")), Vec::<String>::new());
}

fn views(cue: &Path) -> Vec<String> {
    get_disc_filesystems(cue.to_string_lossy().into()).unwrap().into_iter().filter(|f| f.starts_with("ISO 9660 (")).collect()
}

#[test]
fn an_earlier_session_with_a_volume_of_its_own_opens_as_its_own_view() {
    let dir = Scratch::new();
    fs::write(dir.0.join("1.bin"), track(0, 60, Some(("BOOT", 28, &[("BOOT.BIN", 40)])), &[(40, "first")])).unwrap();
    fs::write(dir.0.join("2.bin"), track(11_460, 60, Some(("NEW", 11_480, &[("NEW.BIN", 11_490)])), &[(11_490, "newer")])).unwrap();
    let sheet = "REM SESSION 01\r\nFILE \"1.bin\" BINARY\r\n  TRACK 01 MODE1/2352\r\n    INDEX 01 00:00:00\r\nREM SESSION 02\r\nFILE \"2.bin\" BINARY\r\n  TRACK 02 MODE1/2352\r\n    INDEX 01 00:00:00\r\n";
    let want = expect("NEW", &[("NEW.BIN", "newer")]);
    assert_eq!(browse_split_and_merged(&dir.0, sheet), [want.clone(), want]);
    for cue in ["disc.cue", "merged.cue"] {
        let image = dir.0.join(cue).to_string_lossy().into_owned();
        assert_eq!(views(Path::new(&image)), ["ISO 9660 (Track 1)"], "{cue}");
        let view = Some("ISO 9660 (Track 1)".to_string());
        let names: Vec<_> = list_disc_contents(image.clone(), "/".into(), view.clone(), false).unwrap().into_iter().map(|e| e.name).collect();
        assert_eq!(names, ["BOOT.BIN"], "{cue}");
        assert_eq!(disc_volume_label(image.clone(), view.clone()), "BOOT", "{cue}");
        let out = dir.0.join("saved");
        tauri::async_runtime::block_on(save_file(image.clone(), "/BOOT.BIN".into(), out.to_string_lossy().into(), view.clone(), false, 0)).unwrap();
        assert_eq!(fs::read_to_string(&out).unwrap(), "first", "{cue}");
        let folder = dir.0.join("folder");
        let mut job = ExtractJob::default();
        extract_directory(&image, "/", folder.to_str().unwrap(), view, &mut job).unwrap();
        assert_eq!(fs::read_to_string(folder.join("BOOT.BIN")).unwrap(), "first", "{cue}");
        fs::remove_dir_all(&folder).unwrap();
    }
}

#[test]
fn video_and_photo_cds_read_later_tracks_and_stored_gaps_but_not_audio() {
    let dir = Scratch::new();
    let files: &[(&str, u64)] = &[("MENU.BIN", 30), ("GAP.BIN", 65), ("MOVIE.BIN", 220), ("AUDIO.BIN", 260)];
    fs::write(dir.0.join("1.bin"), track(0, 60, Some(("MOVIE", 28, files)), &[(30, "first")])).unwrap();
    // Track 2 stores its 150-sector gap, with a file inside it.
    fs::write(dir.0.join("2.bin"), track(60, 190, None, &[(65, "ingap"), (220, "later")])).unwrap();
    fs::write(dir.0.join("3.bin"), vec![0x11u8; 2352 * 80]).unwrap();
    let sheet = "FILE \"1.bin\" BINARY\r\n  TRACK 01 MODE1/2352\r\n    INDEX 01 00:00:00\r\nFILE \"2.bin\" BINARY\r\n  TRACK 02 MODE1/2352\r\n    INDEX 00 00:00:00\r\n    INDEX 01 00:02:00\r\nFILE \"3.bin\" BINARY\r\n  TRACK 03 AUDIO\r\n    INDEX 01 00:00:00\r\n";
    let want = expect("MOVIE", &[("MENU.BIN", "first"), ("GAP.BIN", "ingap"), ("MOVIE.BIN", "later"), ("AUDIO.BIN", "unreadable")]);
    assert_eq!(browse_split_and_merged(&dir.0, sheet), [want.clone(), want]);
}

#[test]
fn a_gdi_that_numbers_its_main_area_from_zero_is_not_read_from_the_cd_area() {
    let dir = Scratch::new();
    fs::write(dir.0.join("1.bin"), track(0, 60, Some(("CDAREA", 33, &[("WARNING.TXT", 40)])), &[(40, "short")])).unwrap();
    // The same sectors a disc starting at zero would have, placed at 45000.
    let raw = track(0, 60, Some(("GAME", 33, &[("GAME.BIN", 40)])), &[(40, "third")]);
    let moved: Vec<u8> = raw.chunks(2352).enumerate().flat_map(|(i, s)| sector(45_000 + i as u64, &s[16..2064])).collect();
    fs::write(dir.0.join("3.bin"), moved).unwrap();
    fs::write(dir.0.join("5.bin"), track(50_000, 40, None, &[])).unwrap();
    let gdi = dir.0.join("disc.gdi");
    fs::write(&gdi, "3\n1 0 4 2352 1.bin 0\n3 45000 4 2352 3.bin 0\n5 50000 4 2352 5.bin 0\n").unwrap();
    assert_eq!(browse(&gdi), expect("GAME", &[("GAME.BIN", "third")]));
}

#[test]
fn a_folder_with_no_name_is_not_listed_but_an_odd_file_name_is() {
    let dir = Scratch::new();
    let mut bytes = track(0, 60, Some(("BLEEM", 28, &[("\n", 40), ("SET.INI", 41)])), &[(40, "first"), (41, "other")]);
    // After "." and "..", put the empty hidden folder a Bleem! disc has.
    let at = 28 * 2352 + 16 + 2 * record(&[0], 28, 2048, true).len();
    let mut nameless = record(&[], 0, 0, true);
    nameless[25] = 3;
    bytes.copy_within(at..28 * 2352 + 16 + 2048 - nameless.len(), at + nameless.len());
    bytes[at..at + nameless.len()].copy_from_slice(&nameless);
    fs::write(dir.0.join("1.bin"), bytes).unwrap();
    let cue = dir.0.join("disc.cue");
    fs::write(&cue, "FILE \"1.bin\" BINARY\r\n  TRACK 01 MODE1/2352\r\n    INDEX 01 00:00:00\r\n").unwrap();
    assert_eq!(browse(&cue), expect("BLEEM", &[("\n", "first"), ("SET.INI", "other")]));
}
