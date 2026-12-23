use super::*;

pub(super) struct Scratch(pub(super) PathBuf);
impl Scratch {
    pub(super) fn new() -> Self {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let time = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let path = std::env::temp_dir().join(format!("dx-extraction-{}-{time}-{n}", std::process::id()));
        fs::create_dir(&path).unwrap();
        Self(path)
    }
}
impl Drop for Scratch {
    fn drop(&mut self) { let _ = fs::remove_dir_all(&self.0); }
}

#[test]
fn archives_reject_collisions_before_writing_any_files() {
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/extraction");
    for kind in ["zip", "tar"] {
        for name in ["collision", "folders", "file-directory"] {
            let scratch = Scratch::new();
            let output = scratch.0.join("out");
            fs::create_dir(&output).unwrap();
            fs::write(output.join("sentinel"), b"keep me").unwrap();
            let input = fixtures.join(format!("{name}.{kind}"));
            let result = if kind == "zip" {
                zip_archive::ZipArchive::open(&input).unwrap().extract_directory("/", output.to_str().unwrap(), &mut Default::default())
            } else {
                tar_archive::TarArchive::open(&input).unwrap().extract_directory("/", output.to_str().unwrap(), &mut Default::default())
            };
            assert!(result.unwrap_err().contains("conflicting destination names"), "{name}.{kind}");
            assert_eq!(fs::read_dir(&output).unwrap().count(), 1, "nothing written for {name}.{kind}");
            assert_eq!(fs::read(output.join("sentinel")).unwrap(), b"keep me");
        }
    }
}

#[test]
fn archives_still_extract_distinct_files_and_subdirectories() {
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/extraction");
    for kind in ["zip", "tar"] {
        let scratch = Scratch::new();
        let output = scratch.0.join("out");
        let input = fixtures.join(format!("control.{kind}"));
        if kind == "zip" {
            zip_archive::ZipArchive::open(&input).unwrap().extract_directory("/", output.to_str().unwrap(), &mut Default::default()).unwrap();
        } else {
            tar_archive::TarArchive::open(&input).unwrap().extract_directory("/", output.to_str().unwrap(), &mut Default::default()).unwrap();
        }
        assert_eq!(fs::read(output.join("first.txt")).unwrap(), b"first source file");
        assert_eq!(fs::read(output.join("dir/second.txt")).unwrap(), b"second source file");
    }
}

/// Takes a set number of bytes, then stops the reader.
struct Take { left: usize, bytes: Vec<u8> }
impl std::io::Write for Take {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        let n = data.len().min(self.left);
        self.bytes.extend_from_slice(&data[..n]);
        self.left -= n;
        if n < data.len() { Err(std::io::Error::other("enough")) } else { Ok(n) }
    }
    fn flush(&mut self) -> std::io::Result<()> { Ok(()) }
}

fn lines() -> Vec<u8> {
    (0..9000).flat_map(|n| format!("line {:06}\n", n % 250).into_bytes()).collect()
}

#[test]
fn every_archive_method_decodes_and_can_stop_after_the_start() {
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/extraction");
    let start = |copy: &mut dyn FnMut(&mut Take) -> Result<(), String>| {
        let mut out = Take { left: 100, bytes: Vec::new() };
        assert!(copy(&mut out).is_err());
        assert_eq!(out.bytes, &lines()[..100]);
    };

    let mut zip = zip_archive::ZipArchive::open(&fixtures.join("methods.zip")).unwrap();
    let names: Vec<_> = zip.list_directory("/").unwrap().into_iter().map(|e| e.name).collect();
    assert!(names.len() >= 3);
    for name in names {
        let mut whole = Vec::new();
        zip.copy_file_to(&name, &mut whole).unwrap();
        assert_eq!(whole, lines(), "{name}");
        start(&mut |out| zip.copy_file_to(&name, out));
    }

    // Blocks after the first refer back into the ones before them.
    let mut cab = cab_archive::CabArchive::open(&fixtures.join("blocks.cab")).unwrap();
    for (name, want) in [("/FIRST.TXT", b"first file".to_vec()), ("/DIR/LINES.TXT", lines()), ("/LAST.TXT", b"last file".to_vec())] {
        let mut whole = Vec::new();
        cab.copy_file_to(name, &mut whole).unwrap();
        assert_eq!(whole, want, "{name}");
    }
    start(&mut |out| cab.copy_file_to("/DIR/LINES.TXT", out));
    let scratch = Scratch::new();
    let output = scratch.0.join("out");
    cab.extract_directory("/", output.to_str().unwrap(), &mut Default::default()).unwrap();
    assert_eq!(fs::read(output.join("DIR/LINES.TXT")).unwrap(), lines());

    // Damage at the end does not stop the start from being read, which only
    // holds when nothing decodes the whole entry first.
    let mut bytes = fs::read(fixtures.join("blocks.cab")).unwrap();
    bytes.truncate(bytes.len() - 20);
    let cut = scratch.0.join("cut.cab");
    fs::write(&cut, bytes).unwrap();
    let mut cab = cab_archive::CabArchive::open(&cut).unwrap();
    start(&mut |out| cab.copy_file_to("/DIR/LINES.TXT", out));
    assert!(cab.copy_file_to("/LAST.TXT", &mut Vec::new()).is_err());
}

#[test]
fn a_damaged_archive_leaves_an_existing_file_alone() {
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/extraction");
    let scratch = Scratch::new();
    let dest = scratch.0.join("out.txt");
    let kept = |result: Result<(), String>| {
        assert!(result.is_err());
        assert_eq!(fs::read(&dest).unwrap(), b"keep me");
    };
    fs::write(&dest, b"keep me").unwrap();
    let dest_text = dest.to_str().unwrap();

    // Enough of the entry survives for some of it to be decoded first.
    let mut bytes = fs::read(fixtures.join("control.tar")).unwrap();
    bytes.truncate(512 + 5);
    let tar = scratch.0.join("cut.tar");
    fs::write(&tar, bytes).unwrap();
    kept(tar_archive::TarArchive::open(&tar).unwrap().extract_file("/first.txt", dest_text));

    let mut bytes = fs::read(fixtures.join("blocks.cab")).unwrap();
    bytes.truncate(bytes.len() - 20);
    let cab = scratch.0.join("cut.cab");
    fs::write(&cab, bytes).unwrap();
    kept(cab_archive::CabArchive::open(&cab).unwrap().extract_file("/DIR/LINES.TXT", dest_text));

    // A Zstandard entry that holds more than its listed size.
    let mut bytes = fs::read(fixtures.join("methods.zip")).unwrap();
    let at = bytes.windows(4).rposition(|w| w == b"PK\x01\x02").unwrap();
    assert_eq!(bytes[at + 10], 93);
    bytes[at + 24..at + 28].copy_from_slice(&1u32.to_le_bytes());
    let zip = scratch.0.join("small.zip");
    fs::write(&zip, bytes).unwrap();
    kept(zip_archive::ZipArchive::open(&zip).unwrap().extract_file("/zstd.txt", dest_text));

    // A complete Deflate stream whose entry claims to run past the archive.
    let mut bytes = fs::read(fixtures.join("methods.zip")).unwrap();
    let at = bytes.windows(4).position(|w| w == b"PK\x01\x02").unwrap();
    assert_eq!(bytes[at + 10], 8);
    bytes[at + 20..at + 24].copy_from_slice(&1_000_000u32.to_le_bytes());
    fs::write(&zip, bytes).unwrap();
    kept(zip_archive::ZipArchive::open(&zip).unwrap().extract_file("/deflate.txt", dest_text));
}

#[cfg(unix)]
#[test]
fn an_existing_file_is_safe_behind_a_link_and_in_a_locked_folder() {
    use std::os::unix::fs::{symlink, PermissionsExt};
    let half = |out: &mut dyn std::io::Write| { out.write_all(b"half").map_err(|e| e.to_string())?; Err("bad sector".to_string()) };
    let whole = |out: &mut dyn std::io::Write| out.write_all(b"new").map_err(|e| e.to_string());
    let scratch = Scratch::new();
    let folder = scratch.0.join("folder");
    let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
    fs::create_dir(&folder).unwrap();
    let (file, link) = (folder.join("file.txt"), scratch.0.join("link.txt"));
    fs::write(&file, b"keep me").unwrap();
    symlink(&file, &link).unwrap();

    assert!(entry_tools::write_to_path(link.to_str().unwrap(), half).is_err());
    assert_eq!(fs::read(&file).unwrap(), b"keep me");
    entry_tools::write_to_path(link.to_str().unwrap(), whole).unwrap();
    assert_eq!(fs::read(&file).unwrap(), b"new");
    assert!(fs::symlink_metadata(&link).unwrap().is_symlink());

    // Nobody else can read the copy while it is made, and it ends up with the
    // permissions of the file it replaces.
    fs::set_permissions(&file, fs::Permissions::from_mode(0o640)).unwrap();
    entry_tools::write_to_path(file.to_str().unwrap(), |out| {
        out.write_all(b"new").map_err(|e| e.to_string())?;
        let partial = fs::read_dir(&folder).unwrap().flatten().find(|e| e.file_name().to_string_lossy().ends_with(".part")).unwrap();
        assert_eq!(mode(&partial.path()), 0o600);
        Ok(())
    }).unwrap();
    assert_eq!(mode(&file), 0o640);

    // A link to a file that is not there yet.
    let (missing, dangling) = (folder.join("missing.txt"), scratch.0.join("dangling.txt"));
    symlink(&missing, &dangling).unwrap();
    assert!(entry_tools::write_to_path(dangling.to_str().unwrap(), half).is_err());
    assert!(fs::symlink_metadata(&dangling).unwrap().is_symlink());
    assert!(!missing.exists());

    // The file could be written, but there is nowhere to prepare its successor.
    fs::set_permissions(&folder, fs::Permissions::from_mode(0o555)).unwrap();
    // Nothing in the copy itself fails, so only preparing it can.
    let refused = entry_tools::write_to_path(file.to_str().unwrap(), |out| out.write_all(b"newer").map_err(|e| e.to_string()));
    fs::set_permissions(&folder, fs::Permissions::from_mode(0o755)).unwrap();
    assert!(refused.is_err());
    assert_eq!(fs::read(&file).unwrap(), b"new");
    assert_eq!(fs::read_dir(&folder).unwrap().count(), 1);
}

#[test]
fn a_zip_index_that_ends_early_is_reported() {
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/extraction");
    let scratch = Scratch::new();
    let mut bytes = fs::read(fixtures.join("control.zip")).unwrap();
    let second = bytes.windows(4).rposition(|w| w == b"PK\x01\x02").unwrap();
    bytes[second] = 0;
    let path = scratch.0.join("damaged.zip");
    fs::write(&path, bytes).unwrap();
    let mut zip = zip_archive::ZipArchive::open(&path).unwrap();
    let (list, damage) = listing::watch(|| zip.list_directory("/").unwrap());
    assert_eq!(list.len(), 1);
    assert!(damage.is_some());
    let mut job = ExtractJob::default();
    zip.extract_directory("/", scratch.0.join("out").to_str().unwrap(), &mut job).unwrap();
    assert_eq!(job.report.failed_count, 1);

    let mut whole = zip_archive::ZipArchive::open(&fixtures.join("control.zip")).unwrap();
    assert!(listing::watch(|| whole.list_directory("/").unwrap()).1.is_none());
    whole.extract_directory("/", scratch.0.join("whole").to_str().unwrap(), &mut Default::default()).unwrap();
}

// Exercise the same walker used by the disc filesystems, without depending on
// any parser's assumptions about which names a disc can contain.
struct Tree(Vec<(&'static str, bool)>);
impl ExtractFs for Tree {
    fn ls(&mut self, path: &str) -> Result<Vec<DiscEntry>, String> {
        Ok(self.0.iter().filter_map(|(full, dir)| {
            let (parent, name) = full.rsplit_once('/').unwrap();
            (parent == path.trim_end_matches('/')).then(|| DiscEntry {
                name: name.into(), is_dir: *dir, lba: 0, size: 1, size_bytes: 1,
                modified: String::new(), deleted: false, is_xa: false,
            })
        }).collect())
    }
    fn get(&mut self, path: &str, dest: &str) -> Result<(), String> {
        fs::write(dest, path).map_err(|e| e.to_string())
    }
}

#[test]
fn disc_walker_preflights_nested_collisions_before_writing() {
    for entries in [
        vec![("/track?.txt", false), ("/track_.txt", false)],
        vec![("/Readme", false), ("/README", false)],
        vec![("/a?", false), ("/a_", true)],
        vec![("/a?", true), ("/a_", true)],
        vec![("/first", false), ("/dir", true), ("/dir/a?", false), ("/dir/a_", false)],
    ] {
        let scratch = Scratch::new();
        let cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let error = extract_dir_tree(Tree(entries), &mut ExtractJob::new(cancel.clone()), "/", scratch.0.to_str().unwrap()).unwrap_err();
        assert!(error.contains("conflicting destination names"));
        assert_eq!(fs::read_dir(&scratch.0).unwrap().count(), 0);
    }
}

#[test]
fn disc_walker_keeps_separate_directories_and_checks_cancellation() {
    let scratch = Scratch::new();
    let tree = || Tree(vec![("/.", true), ("/..", true), ("/a", true), ("/a/file", false), ("/b", true), ("/b/file", false)]);
    let cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
    extract_dir_tree(tree(), &mut ExtractJob::new(cancel.clone()), "/", scratch.0.to_str().unwrap()).unwrap();
    assert_eq!(fs::read(scratch.0.join("a/file")).unwrap(), b"/a/file");
    assert_eq!(fs::read(scratch.0.join("b/file")).unwrap(), b"/b/file");
    let cancelled = scratch.0.join("cancelled");
    cancel.store(true, std::sync::atomic::Ordering::SeqCst);
    assert_eq!(extract_dir_tree(tree(), &mut ExtractJob::new(cancel.clone()), "/", cancelled.to_str().unwrap()).unwrap_err(), "__cancelled__");
    assert!(!cancelled.join("a/file").exists());
}

// Compare whole-directory extraction against individually reading every source
// file. This exercises real names and nested directories, beyond a root listing.
fn verify_tree(reader: &mut dyn ExtractFs, output: &Path, reference: &Path) {
    let mut pending = vec![("/".to_string(), output.to_path_buf())];
    let mut files = 0;
    while let Some((source, dest)) = pending.pop() {
        for entry in reader.ls(&source).unwrap() {
            if matches!(entry.name.as_str(), "" | "." | "..") { continue; }
            let path = format!("{}/{}", source.trim_end_matches('/'), entry.name);
            let out = dest.join(sanitize_component(&entry.name));
            if entry.is_dir {
                assert!(out.is_dir());
                pending.push((path, out));
            } else {
                reader.get(&path, reference.to_str().unwrap()).unwrap();
                assert_eq!(fs::read(&out).unwrap(), fs::read(reference).unwrap(), "{path}");
                files += 1;
            }
        }
    }
    assert!(files > 0);
    println!("{files} extracted files match individual reads byte-for-byte");
}

/// DX_HFS_CUE=<real HFS cue> cargo test --release real_hfs_tree -- --ignored --nocapture
#[test]
#[ignore]
fn real_hfs_tree_preserves_every_file() {
    let image = std::env::var("DX_HFS_CUE").expect("set DX_HFS_CUE");
    let track = parse_cue_for_data_track(Path::new(&image)).unwrap();
    let scratch = Scratch::new();
    let out = scratch.0.join("out");
    let cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
    extract_dir_tree(open_hfs_fs(&track).unwrap(), &mut ExtractJob::new(cancel.clone()), "/", out.to_str().unwrap()).unwrap();
    verify_tree(&mut open_hfs_fs(&track).unwrap(), &out, &scratch.0.join("reference"));
}

struct NitroReader(nitro_filesystem::NitroFs);
impl ExtractFs for NitroReader {
    fn ls(&mut self, path: &str) -> Result<Vec<DiscEntry>, String> { self.0.list_directory(path) }
    fn get(&mut self, path: &str, dest: &str) -> Result<(), String> { self.0.extract_file(path, dest) }
}

/// DX_NDS=<real ROM> cargo test --release real_nds_tree -- --ignored --nocapture
#[test]
#[ignore]
fn real_nds_tree_preserves_every_file() {
    let image = std::env::var("DX_NDS").expect("set DX_NDS");
    let scratch = Scratch::new();
    let out = scratch.0.join("out");
    let mut reader = nitro_filesystem::NitroFs::open(Path::new(&image)).unwrap();
    reader.extract_directory("/", out.to_str().unwrap(), &mut Default::default()).unwrap();
    verify_tree(&mut NitroReader(reader), &out, &scratch.0.join("reference"));
}
