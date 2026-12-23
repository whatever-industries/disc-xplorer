//! Read-only operations shared by the headless CLI and its MCP adapter.
use super::{
    cdtext, disc_date_report, disc_info, entry_tools, ext_of, extract_quoted, find_diff_flat,
    flat_info, CueCacheScope, get_disc_filesystems, list_disc_contents, listing, read_sector_impl, resolve_cue_file, subchannel, DiscEntry,
};
use clap::Args;
use rmcp::schemars::{self, JsonSchema};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Component, Path, PathBuf};

pub const API_VERSION: u8 = 1;
const DEFAULT_PAGE: usize = 50;
const MAX_PAGE: usize = 200;
const DEFAULT_WINDOW: u64 = 4_096;
const MAX_WINDOW: u64 = 65_536;
const DEFAULT_HASH_BYTES: u64 = 128 * 1024 * 1024;
const MAX_HASH_BYTES: u64 = 1024 * 1024 * 1024;
const DEFAULT_READ_BYTES: usize = 4096;
const MAX_READ_BYTES: usize = 64 * 1024;
// A file is decoded from its start, so an offset costs as much as a hash of it.
const MAX_READ_OFFSET: u64 = MAX_HASH_BYTES;
const MAX_SCAN: usize = 200_000;
const MAX_DEPTH: usize = 128;
const IMAGE_FORMATS: &[&str] = &[
    "iso", "img", "bin", "cue", "cso", "ciso", "zso", "gcz", "chd", "nrg", "wbfs", "rvz", "wia",
    "uif", "skeleton", "zip", "cab", "tar",
];

#[derive(Debug, Serialize)]
pub struct ApiError {
    pub code: &'static str,
    pub message: String,
}

impl ApiError {
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    fn input(message: impl Into<String>) -> Self {
        Self::new("invalid_argument", message)
    }
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(out, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for ApiError {}

type Result<T> = std::result::Result<T, ApiError>;

pub fn success(result: Value) -> Value {
    json!({ "api_version": API_VERSION, "result": result })
}

pub fn failure(error: ApiError) -> Value {
    json!({ "api_version": API_VERSION, "error": error })
}

/// Scope for input paths. CLI paths are selected directly by the caller.
#[derive(Debug, Clone, Default)]
pub struct Inspection {
    roots: Vec<ApprovedRoot>,
}

#[derive(Debug, Clone)]
struct ApprovedRoot {
    requested: PathBuf,
    resolved: PathBuf,
}

impl Inspection {
    pub fn scoped(roots: Vec<PathBuf>) -> Result<Self> {
        if roots.is_empty() {
            return Err(ApiError::input("Pass at least one --root directory."));
        }
        let roots = roots
            .into_iter()
            .map(|root| {
                let requested = std::path::absolute(&root)
                    .map_err(|error| ApiError::new("invalid_root", error.to_string()))?;
                let resolved = requested.canonicalize().map_err(|error| {
                    ApiError::new("invalid_root", format!("{}: {error}", root.display()))
                })?;
                if !resolved.is_dir() {
                    return Err(ApiError::new(
                        "invalid_root",
                        "Each --root must be a directory.",
                    ));
                }
                Ok(ApprovedRoot {
                    requested,
                    resolved,
                })
            })
            .collect::<Result<_>>()?;
        Ok(Self { roots })
    }

    fn checked_file(&self, path: &Path) -> Result<PathBuf> {
        let path = self.checked_path(path)?;
        if !path.is_file() {
            return Err(ApiError::new(
                "file_unavailable",
                "The input must be a regular file.",
            ));
        }
        Ok(path)
    }

    fn checked_path(&self, path: &Path) -> Result<PathBuf> {
        let outside = || {
            ApiError::new(
                "outside_root",
                "The input or a companion is outside the approved roots.",
            )
        };
        if !self.roots.is_empty()
            && (path.components().any(|part| part == Component::ParentDir)
                || !self.roots.iter().any(|root| {
                    path.starts_with(&root.requested) || path.starts_with(&root.resolved)
                }))
        {
            return Err(outside());
        }
        let canonical = path.canonicalize().map_err(|error| {
            let code = if error.kind() == std::io::ErrorKind::NotFound {
                "file_not_found"
            } else {
                "file_unavailable"
            };
            ApiError::new(
                code,
                "The requested input or companion file is unavailable.",
            )
        })?;
        if !self.roots.is_empty()
            && !self
                .roots
                .iter()
                .any(|root| canonical.starts_with(&root.resolved))
        {
            return Err(outside());
        }
        Ok(canonical)
    }

    fn check_sidecars(&self, image: &Path) -> Result<()> {
        if self.roots.is_empty() {
            return Ok(());
        }
        let stem = image
            .file_stem()
            .and_then(|stem| stem.to_str())
            .unwrap_or_default();
        let folder = image
            .parent()
            .ok_or_else(|| ApiError::input("Invalid image path."))?;
        let entries =
            fs::read_dir(folder).map_err(|e| ApiError::new("file_unavailable", e.to_string()))?;
        for entry in entries {
            let path = entry
                .map_err(|e| ApiError::new("file_unavailable", e.to_string()))?
                .path();
            if matches!(
                ext_of(&path).as_str(),
                "sub" | "lsd" | "sbi" | "key" | "dkey" | "ird"
            ) && path
                .file_stem()
                .and_then(|stem| stem.to_str())
                .is_some_and(|name| name.eq_ignore_ascii_case(stem))
            {
                self.checked_file(&path)?;
            }
        }
        Ok(())
    }

    /// The BIN files a CUE opens, each as the CUE reaches it and as it resolves,
    /// or why the CUE cannot be inspected.
    fn check_cue(&self, cue: &Path) -> Result<BTreeMap<PathBuf, PathBuf>> {
        let invalid = || {
            ApiError::new(
                "unsupported_layout",
                "This interface requires a CUE with local, quoted BIN filenames.",
            )
        };
        if !cue
            .metadata()
            .is_ok_and(|metadata| metadata.len() <= 1024 * 1024)
        {
            return Err(ApiError::new(
                "limit_exceeded",
                "The CUE exceeds the 1 MiB inspection limit.",
            ));
        }
        let text = cdtext::read_cue(cue)
            .map_err(|e| ApiError::new("file_unavailable", e.to_string()))?;
        let parent = cue.parent().ok_or_else(invalid)?;
        let mut bins = BTreeMap::new();
        for line in text.lines() {
            let line = line.trim_start();
            let Some(directive) = line.split_whitespace().next() else {
                continue;
            };
            let bin = directive.eq_ignore_ascii_case("FILE");
            if !bin && !directive.to_ascii_uppercase().starts_with("CDTEXTFILE") {
                continue;
            }
            let name = extract_quoted(line).ok_or_else(invalid)?;
            let path = Path::new(name);
            let mut components = path.components();
            if name.contains(['/', '\\', ':'])
                || !matches!(components.next(), Some(Component::Normal(_)))
                || components.next().is_some()
                || (bin && ext_of(path) != "bin")
            {
                return Err(invalid());
            }
            if bin {
                let bin = resolve_cue_file(parent, name);
                if !bins.contains_key(&bin) {
                    if bins.len() >= 99 {
                        return Err(ApiError::new(
                            "limit_exceeded",
                            "A CUE may reference up to 99 BIN files.",
                        ));
                    }
                    let resolved = self.checked_file(&bin)?;
                    bins.insert(bin, resolved);
                }
            } else {
                let cdtext = parent.join(path);
                // Optional CD-TEXT references can legitimately be missing.
                match fs::symlink_metadata(&cdtext) {
                    Ok(_) => {
                        let cdtext = self.checked_file(&cdtext)?;
                        if !cdtext
                            .metadata()
                            .is_ok_and(|metadata| metadata.len() <= 1024 * 1024)
                        {
                            return Err(ApiError::new(
                                "limit_exceeded",
                                "CD-TEXT exceeds the 1 MiB inspection limit.",
                            ));
                        }
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => return Err(ApiError::new("file_unavailable", error.to_string())),
                }
            }
        }
        if bins.is_empty() {
            return Err(invalid());
        }
        Ok(bins)
    }

    fn image(&self, path: &Path) -> Result<String> {
        if !self.roots.is_empty() && !path.is_absolute() {
            return Err(ApiError::input("Use an absolute image path with MCP."));
        }
        let path = self.checked_file(path)?;
        let text = path
            .to_str()
            .ok_or_else(|| ApiError::input("The image path must be UTF-8."))?;
        let ext = ext_of(&path);
        if !IMAGE_FORMATS.contains(&ext.as_str()) {
            return Err(ApiError::new(
                "unsupported_image",
                "This image format is unavailable in the inspection API.",
            ));
        }
        self.check_sidecars(&path)?;
        if ext == "cue" {
            // Readers look for companions beside the name in the CUE, which may
            // be a link to a file kept elsewhere.
            for bin in self.check_cue(&path)?.keys() {
                self.check_sidecars(bin)?;
            }
        }
        Ok(text.into())
    }

    pub fn inspect(&self, args: ImageArgs) -> Result<Value> {
        let image = self.image(&args.image)?;
        let info =
            disc_info::collect_info(&image).map_err(|e| ApiError::new("inspection_failed", e))?;
        let path = Path::new(&image);
        let text = (ext_of(path) == "cue").then(|| {
            let last = info
                .tracks
                .iter()
                .filter_map(|track| u8::try_from(track.number).ok())
                .max();
            cdtext::from_cue(path, last)
        });
        Ok(json!({ "format": ext_of(path), "disc_info": info, "cd_text": text }))
    }

    pub fn list_images(&self, args: ListImagesArgs) -> Result<Value> {
        let limit = page_limit(args.limit)?;
        let mut stack = match args.directory {
            Some(directory) => {
                if !self.roots.is_empty() && !directory.is_absolute() {
                    return Err(ApiError::input("Use an absolute directory path with MCP."));
                }
                let directory = self.checked_path(&directory)?;
                if !directory.is_dir() {
                    return Err(ApiError::input("The directory must be a folder of images."));
                }
                vec![directory]
            }
            None if self.roots.is_empty() => {
                return Err(ApiError::input("Name a directory to search."))
            }
            None => self.roots.iter().map(|root| root.resolved.clone()).collect(),
        };
        let recursive = args.recursive.unwrap_or(true);
        let _cue_cache = CueCacheScope::new();
        let (mut scanned, mut unreadable, mut limited) = (0, 0, false);
        // Keyed by path, so overlapping roots do not repeat an image.
        let mut images = BTreeMap::new();
        while let Some(folder) = stack.pop().filter(|_| !limited) {
            let Ok(entries) = fs::read_dir(&folder) else {
                unreadable += 1;
                continue;
            };
            let mut found = Vec::new();
            for entry in entries {
                if scanned >= MAX_SCAN {
                    limited = true;
                    break;
                }
                scanned += 1;
                let Ok(entry) = entry else {
                    unreadable += 1;
                    continue;
                };
                // Links are not followed: they can loop or lead outside a root.
                let Ok(kind) = entry.file_type() else { continue };
                let path = entry.path();
                let hidden = entry.file_name().to_string_lossy().starts_with('.');
                if hidden {
                    continue;
                }
                if kind.is_dir() && recursive {
                    stack.push(path);
                } else if kind.is_file() && IMAGE_FORMATS.contains(&ext_of(&path).as_str()) {
                    found.push(path);
                }
            }
            found.retain(|path| args.name.as_deref().is_none_or(|p| matches_name(p, &file_name(path))));
            // A disc is listed once, not once per track. A cue that is not
            // listed, or cannot be opened, hides nothing.
            let has_tracks = found.iter().any(|path| ext_of(path) == "bin");
            let tracks: BTreeSet<_> = found
                .iter()
                .filter(|path| has_tracks && ext_of(path) == "cue")
                .filter_map(|cue| self.check_cue(cue).ok())
                .flat_map(BTreeMap::into_values)
                .collect();
            for path in found {
                if tracks.contains(&path) {
                    continue;
                }
                let name = file_name(&path);
                let Some(text) = path.to_str().map(str::to_owned) else { continue };
                let size = path.metadata().map(|m| m.len()).ok();
                images.insert(
                    text,
                    json!({ "name": name, "format": ext_of(&path), "size_bytes": size }),
                );
            }
        }
        let offset = args.offset.unwrap_or(0);
        let end = offset.saturating_add(limit);
        let total = images.len();
        let page: Vec<_> = images
            .into_iter()
            .skip(offset)
            .take(limit)
            .map(|(path, mut image)| {
                image["path"] = json!(path);
                image
            })
            .collect();
        Ok(json!({ "images": page, "total_found": total,
            "next_offset": (end < total).then_some(end),
            "complete": !limited && unreadable == 0,
            "scan_limit_reached": limited, "unreadable_directories": unreadable }))
    }

    // Readers open the default volume for a name they do not know, which would
    // pass off its files as those of the volume that was asked for.
    fn filesystem(&self, image: &str, name: Option<String>) -> Result<Option<String>> {
        let Some(name) = name else { return Ok(None) };
        let known = get_disc_filesystems(image.into())
            .map_err(|e| ApiError::new("inspection_failed", e))?;
        if known.contains(&name) {
            return Ok(Some(name));
        }
        Err(ApiError::new(
            "unknown_filesystem",
            format!("This image has no \"{name}\". Available: {}.", known.join(", ")),
        ))
    }

    pub fn find_files(&self, args: FindArgs) -> Result<Value> {
        let image = self.image(&args.image)?;
        let filesystem = self.filesystem(&image, args.filesystem)?;
        if filesystem.as_deref() == Some("Path Table") {
            return Err(ApiError::input(
                "Path Table only lists folders. Search ISO 9660 instead.",
            ));
        }
        if args.name.is_empty() {
            return Err(ApiError::input("Give part of a name, or a pattern such as *.TXT."));
        }
        let limit = page_limit(args.limit)?;
        let top = dir(args.directory.as_deref())?;
        let (mut scanned, mut limited) = (0, false);
        let mut found = Vec::new();
        let mut damaged = Vec::new();
        // Each folder with its own sector and those of the ones it is inside.
        let mut above = Vec::new();
        let mut parent = String::from("/");
        for part in top.split('/').filter(|part| !part.is_empty()) {
            let entries = list_disc_contents(image.clone(), parent.clone(), filesystem.clone(), false)
                .map_err(|e| ApiError::new("directory_unavailable", e))?;
            above.extend(entries.iter().find(|e| e.is_dir && e.name == part).map(|e| e.lba));
            parent = join(&parent, part);
        }
        let mut stack: Vec<(String, Vec<u32>)> = vec![(top.clone(), above)];
        'folders: while let Some((folder, parents)) = stack.pop() {
            let (entries, damage) = listing::watch(|| {
                list_disc_contents(image.clone(), folder.clone(), filesystem.clone(), false)
            });
            let entries = match entries {
                Ok(entries) => entries,
                Err(e) if folder == top => {
                    return Err(ApiError::new("directory_unavailable", e))
                }
                Err(e) => {
                    damaged.push(json!({ "path": folder, "damage": e }));
                    continue;
                }
            };
            if let Some(damage) = damage {
                damaged.push(json!({ "path": folder, "damage": damage }));
            }
            for entry in entries {
                if entry.deleted || matches!(entry.name.as_str(), "" | "." | "..") {
                    continue;
                }
                if scanned >= MAX_SCAN {
                    limited = true;
                    break 'folders;
                }
                scanned += 1;
                let path = join(&folder, &entry.name);
                if entry.is_dir {
                    // 0 means the format has no sector to compare.
                    if (entry.lba != 0 && parents.contains(&entry.lba)) || parents.len() >= MAX_DEPTH {
                        damaged.push(json!({ "path": path, "damage": "This folder leads back to one it is inside." }));
                    } else {
                        let mut parents = parents.clone();
                        parents.push(entry.lba);
                        stack.push((path.clone(), parents));
                    }
                }
                if matches_name(&args.name, &entry.name) {
                    found.push((path, entry));
                }
            }
        }
        found.sort_by(|a, b| a.0.cmp(&b.0));
        let offset = args.offset.unwrap_or(0);
        let end = offset.saturating_add(limit);
        let total = found.len();
        let page: Vec<_> = found
            .into_iter()
            .skip(offset)
            .take(limit)
            .map(|(path, entry)| json!({ "path": path, "entry": entry }))
            .collect();
        let damaged_count = damaged.len();
        damaged.truncate(20);
        Ok(json!({ "matches": page, "total_found": total,
            "next_offset": (end < total).then_some(end),
            "complete": !limited && damaged_count == 0, "scan_limit_reached": limited,
            "damaged_directories": damaged, "damaged_directory_count": damaged_count }))
    }

    pub fn read_file(&self, args: ReadFileArgs) -> Result<Value> {
        let image = self.image(&args.image)?;
        let file = file(&args.file)?;
        let filesystem = self.filesystem(&image, args.filesystem)?;
        let offset = args.offset.unwrap_or(0);
        let length = args.length.unwrap_or(DEFAULT_READ_BYTES);
        if !(1..=MAX_READ_BYTES).contains(&length) {
            return Err(ApiError::input("Length must be between 1 and 65536 bytes."));
        }
        if offset > MAX_READ_OFFSET {
            return Err(ApiError::input("The offset must be at most 1 GiB."));
        }
        let (bytes, more, size) =
            entry_tools::read_file_range(image, file.clone(), filesystem, offset, length)
                .map_err(|e| ApiError::new("read_failed", e))?;
        // A character split by the end of a page of text belongs to the next one.
        let whole = match std::str::from_utf8(&bytes) {
            Err(e) if more && e.error_len().is_none() && e.valid_up_to() > 0 => e.valid_up_to(),
            _ => bytes.len(),
        };
        let text = (!args.hex.unwrap_or(false))
            .then(|| std::str::from_utf8(&bytes[..whole]).ok())
            .flatten()
            // Text on old discs is often padded out with zero bytes.
            .map(|text| text.trim_end_matches('\0'))
            .filter(|text| bytes.is_empty() || !text.is_empty())
            .filter(|text| !text.contains(|c: char| c.is_ascii_control() && !matches!(c, '\t' | '\n' | '\r' | '\x0c' | '\x1a')));
        let (encoding, content, returned) = match text {
            Some(text) => ("utf-8", text.to_owned(), whole),
            None => ("hex", hex(&bytes), bytes.len()),
        };
        let padding = text.map_or(0, |text| whole - text.len());
        let next = offset + returned as u64;
        let (next_offset, limited) = continuation(next, more);
        Ok(json!({ "file": file, "file_size": size, "offset": offset,
            "bytes_returned": returned, "encoding": encoding, "content": content,
            "zero_padding_bytes": padding,
            "next_offset": next_offset, "read_limit_reached": limited }))
    }

    pub fn list(&self, args: ListArgs) -> Result<Value> {
        let image = self.image(&args.image)?;
        let filesystem = self.filesystem(&image, args.filesystem)?;
        let directory = dir(args.directory.as_deref())?;
        let limit = page_limit(args.limit)?;
        let (entries, damage) = listing::watch(|| {
            list_disc_contents(
                image,
                directory.clone(),
                filesystem,
                args.resource_forks.unwrap_or(false),
            )
        });
        let mut entries = entries.map_err(|e| ApiError::new("directory_unavailable", e))?;
        entries.retain(|entry| args.include_deleted.unwrap_or(false) || !entry.deleted);
        entries.sort_by(|a, b| (&a.name, a.deleted, a.lba).cmp(&(&b.name, b.deleted, b.lba)));
        let offset = args.offset.unwrap_or(0);
        let end = offset.saturating_add(limit);
        let next_offset = (end < entries.len()).then_some(end);
        let entries: Vec<_> = entries.into_iter().skip(offset).take(limit).collect();
        Ok(json!({ "directory": directory, "entries": entries, "next_offset": next_offset, "damage": damage }))
    }

    pub fn dates(&self, args: DatesArgs) -> Result<Value> {
        let image = self.image(&args.image)?;
        let filesystem = self.filesystem(&image, args.filesystem)?;
        let report = disc_date_report(image, filesystem)
            .map_err(|e| ApiError::new("date_scan_failed", e))?;
        let complete = !report.scan_limit_reached && report.unreadable_directories == 0;
        Ok(json!({ "report": report, "complete": complete,
            "time_basis": "On-disc calendar times. PVD offsets are shown where recorded." }))
    }

    pub fn hashes(&self, args: HashArgs) -> Result<Value> {
        let image = self.image(&args.image)?;
        let file = file(&args.file)?;
        let limit = hash_limit(args.max_bytes)?;
        let filesystem = self.filesystem(&image, args.filesystem)?;
        let hashes =
            entry_tools::hash_file_for_automation(image, file.clone(), filesystem, limit)
                .map_err(|e| {
                    let code = if e.contains("hash byte limit") {
                        "limit_exceeded"
                    } else {
                        "hash_failed"
                    };
                    ApiError::new(code, e)
                })?;
        Ok(json!({ "file": file, "hashes": hashes }))
    }

    pub fn location(&self, args: FileArgs) -> Result<Value> {
        let image = self.image(&args.image)?;
        let file = file(&args.file)?;
        let filesystem = self.filesystem(&image, args.filesystem)?;
        let location = entry_tools::locate_file(image, file.clone(), filesystem)
            .map_err(|e| ApiError::new("location_unavailable", e))?;
        Ok(json!({ "file": file, "location": location }))
    }

    pub fn sector(&self, args: SectorArgs) -> Result<Value> {
        let image = self.image(&args.image)?;
        let basis = sector_basis(&image)?;
        let length = args.length.unwrap_or(256);
        if length > 4096 {
            return Err(ApiError::input("Sector reads return at most 4096 bytes."));
        }
        let read_error = |e| ApiError::new("sector_unavailable", e);
        let first = read_sector_impl(&image, 0).map_err(read_error)?;
        if args.lba >= first.total_sectors {
            return Err(ApiError::new(
                "sector_unavailable",
                "The LBA is beyond the image.",
            ));
        }
        let sector = if args.lba == 0 {
            first
        } else {
            read_sector_impl(&image, args.lba).map_err(read_error)?
        };
        let offset = args.offset.unwrap_or(0);
        let remaining = sector
            .bytes
            .get(offset..)
            .ok_or_else(|| ApiError::input("The byte offset is beyond this sector."))?;
        let bytes = &remaining[..length.min(remaining.len())];
        Ok(
            json!({ "lba": args.lba, "lba_basis": basis, "sector_size": sector.sector_size,
            "user_data_offset": sector.user_data_offset, "total_sectors": sector.total_sectors,
            "offset": offset, "bytes_returned": bytes.len(), "hex": hex(bytes) }),
        )
    }

    pub fn subchannels(&self, args: SubchannelArgs) -> Result<Value> {
        let image = self.image(&args.image)?;
        let basis = sector_basis(&image)?;
        let report = subchannel::inspect_record(Path::new(&image), args.lba, args.disc_lba)
            .map_err(|e| ApiError::new("subchannel_unavailable", e))?;
        Ok(json!({ "lba": args.lba, "lba_basis": basis, "report": report }))
    }

    pub fn sector_difference(&self, args: SectorDiffArgs) -> Result<Value> {
        let a = self.image(&args.image_a)?;
        let b = self.image(&args.image_b)?;
        let basis_a = sector_basis(&a)?;
        let basis_b = sector_basis(&b)?;
        let limit = args.limit.unwrap_or(DEFAULT_WINDOW);
        if !(1..=MAX_WINDOW).contains(&limit) {
            return Err(ApiError::input(
                "Sector comparison limit must be between 1 and 65536.",
            ));
        }
        let read_error = |e| ApiError::new("sector_unavailable", e);
        let total_a = read_sector_impl(&a, 0).map_err(read_error)?.total_sectors;
        let total_b = read_sector_impl(&b, 0).map_err(read_error)?.total_sectors;
        let start = args.from_lba.unwrap_or(0);
        let end = start.saturating_add(limit).min(total_a.max(total_b));
        let shared = total_a.min(total_b);
        let common_end = end.min(shared);
        let mut difference = None;
        if start < common_end {
            difference = diff_common_sectors(&a, &b, start, common_end).map_err(read_error)?;
        }
        let tail = start.max(shared);
        if difference.is_none() && tail < end {
            difference = Some(tail);
        }
        let kind = difference.map(|lba| {
            if lba >= total_a {
                "only_in_b"
            } else if lba >= total_b {
                "only_in_a"
            } else {
                "different_bytes"
            }
        });
        let next_lba = (difference.is_none() && end < total_a.max(total_b)).then_some(end);
        Ok(
            json!({ "first_difference_lba": difference, "difference_kind": kind,
            "total_sectors_a": total_a, "total_sectors_b": total_b,
            "lba_basis_a": basis_a, "lba_basis_b": basis_b,
            "sectors_checked": difference.map_or(end.saturating_sub(start), |lba| lba - start + 1),
            "next_lba": next_lba }),
        )
    }

    pub fn compare_directories(&self, args: CompareArgs) -> Result<Value> {
        let image_a = self.image(&args.image_a)?;
        let image_b = self.image(&args.image_b)?;
        let directory_a = dir(args.directory_a.as_deref())?;
        let directory_b = dir(args.directory_b.as_deref().or(args.directory_a.as_deref()))?;
        let limit = page_limit(args.limit)?;
        let mut budget = hash_limit(args.max_bytes)?;
        let verify_contents = args.verify_contents.unwrap_or(false);
        let filesystem_a = self.filesystem(&image_a, args.filesystem_a)?;
        let filesystem_b = self.filesystem(&image_b, args.filesystem_b)?;
        let (a, damage_a) = directory_map(&image_a, &directory_a, &filesystem_a)?;
        let (mut b, damage_b) = directory_map(&image_b, &directory_b, &filesystem_b)?;
        let mut names: BTreeMap<String, (Option<DiscEntry>, Option<DiscEntry>)> = a
            .into_iter()
            .map(|(name, entry)| {
                let other = b.remove(&name);
                (name, (Some(entry), other))
            })
            .collect();
        names.extend(
            b.into_iter()
                .map(|(name, entry)| (name, (None, Some(entry)))),
        );
        let mut rows = Vec::new();
        let offset = args.offset.unwrap_or(0);
        let end = offset.saturating_add(limit);
        let next_offset = (end < names.len()).then_some(end);
        for (name, (a, b)) in names.into_iter().skip(offset).take(limit) {
            let mut issue = None;
            let status = match (&a, &b) {
                // Missing from a folder that was only partly read proves nothing.
                (Some(_), None) if damage_b.is_some() => {
                    issue = Some("Image B's directory is damaged, so this entry may be there but unreadable.".to_owned());
                    "not_verified"
                }
                (None, Some(_)) if damage_a.is_some() => {
                    issue = Some("Image A's directory is damaged, so this entry may be there but unreadable.".to_owned());
                    "not_verified"
                }
                (Some(_), None) => "only_in_a",
                (None, Some(_)) => "only_in_b",
                (Some(a), Some(b)) if a.is_dir != b.is_dir => "different_type",
                (Some(a), Some(_)) if a.is_dir => "directory",
                (Some(a), Some(b)) if a.size_bytes != b.size_bytes => "different_size",
                (Some(a), Some(b)) if !verify_contents => {
                    if a.modified == b.modified {
                        "same_metadata"
                    } else {
                        "different_metadata"
                    }
                }
                (Some(a), Some(b)) => {
                    let left = a.size_bytes;
                    let right = b.size_bytes;
                    if left + right > budget {
                        issue =
                            Some("Hash budget exceeded. Compare this file separately.".to_owned());
                        "not_verified"
                    } else {
                        budget -= left + right;
                        let hash_a = entry_tools::hash_file_for_automation(
                            image_a.clone(),
                            join(&directory_a, &name),
                            filesystem_a.clone(),
                            left,
                        );
                        let hash_b = entry_tools::hash_file_for_automation(
                            image_b.clone(),
                            join(&directory_b, &name),
                            filesystem_b.clone(),
                            right,
                        );
                        match (hash_a, hash_b) {
                            (Ok(a), Ok(b)) if a.sha256 == b.sha256 => "same_contents",
                            (Ok(_), Ok(_)) => "different_contents",
                            (Err(error), _) | (_, Err(error)) => {
                                issue = Some(error);
                                "not_verified"
                            }
                        }
                    }
                }
                (None, None) => unreachable!("Every name came from at least one directory"),
            };
            rows.push(json!({ "name": name, "status": status, "entry_a": a, "entry_b": b, "issue": issue }));
        }
        Ok(
            json!({ "directory_a": directory_a, "directory_b": directory_b,
            "entries": rows, "next_offset": next_offset, "verified_contents_requested": verify_contents,
            "damage_a": damage_a, "damage_b": damage_b }),
        )
    }
}

fn sector_basis(image: &str) -> Result<&'static str> {
    let extension = ext_of(Path::new(image));
    if matches!(extension.as_str(), "zip" | "cab" | "tar") {
        return Err(ApiError::new(
            "unsupported_layout",
            "This archive does not expose disc sectors.",
        ));
    }
    if matches!(extension.as_str(), "cue" | "nrg") {
        Ok("first_data_track")
    } else {
        Ok("image")
    }
}

fn diff_common_sectors(
    a: &str,
    b: &str,
    start: u64,
    end: u64,
) -> std::result::Result<Option<u64>, String> {
    if let (Some(a), Some(b)) = (flat_info(a), flat_info(b)) {
        if a.sector_size == b.sector_size {
            return find_diff_flat(&a, &b, start, end - 1, true);
        }
    }
    for lba in start..end {
        if read_sector_impl(a, lba)?.bytes != read_sector_impl(b, lba)?.bytes {
            return Ok(Some(lba));
        }
    }
    Ok(None)
}

fn page_limit(limit: Option<usize>) -> Result<usize> {
    let limit = limit.unwrap_or(DEFAULT_PAGE);
    if (1..=MAX_PAGE).contains(&limit) {
        Ok(limit)
    } else {
        Err(ApiError::input("Page size must be between 1 and 200."))
    }
}

fn hash_limit(limit: Option<u64>) -> Result<u64> {
    let limit = limit.unwrap_or(DEFAULT_HASH_BYTES);
    if limit <= MAX_HASH_BYTES {
        Ok(limit)
    } else {
        Err(ApiError::input(
            "The hash byte budget must be at most 1 GiB.",
        ))
    }
}

fn dir(directory: Option<&str>) -> Result<String> {
    let directory = directory.unwrap_or("/");
    if directory == "/" {
        return Ok(directory.into());
    }
    internal_path(directory.trim_end_matches('/'))
}

fn file(path: &str) -> Result<String> {
    internal_path(path)
}

fn internal_path(path: &str) -> Result<String> {
    if path.starts_with('/')
        && path.len() > 1
        && !path.contains(['\\', '\0'])
        && path[1..]
            .split('/')
            .all(|part| !matches!(part, "" | "." | ".."))
    {
        Ok(path.into())
    } else {
        Err(ApiError::input(
            "Use an absolute path inside the image, such as /FOLDER/FILE.BIN.",
        ))
    }
}

fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8] = b"0123456789abcdef";
    bytes
        .iter()
        .flat_map(|b| {
            [
                DIGITS[(*b >> 4) as usize] as char,
                DIGITS[(*b & 15) as usize] as char,
            ]
        })
        .collect()
}

fn file_name(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// Whether `name` holds `pattern`, or fits all of it when it has * or ?.
/// Case is ignored.
fn matches_name(pattern: &str, name: &str) -> bool {
    let (pattern, name) = (pattern.to_lowercase(), name.to_lowercase());
    if !pattern.contains(['*', '?']) {
        return name.contains(&pattern);
    }
    let (pattern, name): (Vec<_>, Vec<_>) = (pattern.chars().collect(), name.chars().collect());
    let (mut p, mut n) = (0, 0);
    // The last * seen, and how much of the name it covers so far.
    let mut star = None;
    while n < name.len() {
        if pattern.get(p) == Some(&'*') {
            star = Some((p, n));
            p += 1;
        } else if pattern.get(p).is_some_and(|c| *c == '?' || *c == name[n]) {
            p += 1;
            n += 1;
        } else if let Some((at, covered)) = star {
            star = Some((at, covered + 1));
            p = at + 1;
            n = covered + 1;
        } else {
            return false;
        }
    }
    pattern[p..].iter().all(|c| *c == '*')
}

/// Where to read next, and whether more of the file lies past the last offset
/// that can be asked for.
fn continuation(next: u64, more: bool) -> (Option<u64>, bool) {
    let limited = more && next > MAX_READ_OFFSET;
    ((more && !limited).then_some(next), limited)
}

fn join(directory: &str, name: &str) -> String {
    format!("{}/{name}", directory.trim_end_matches('/'))
}

fn directory_map(
    image: &str,
    directory: &str,
    filesystem: &Option<String>,
) -> Result<(BTreeMap<String, DiscEntry>, Option<String>)> {
    let (entries, damage) = listing::watch(|| {
        list_disc_contents(image.into(), directory.into(), filesystem.clone(), false)
    });
    let entries = entries.map_err(|error| ApiError::new("directory_unavailable", error))?;
    let mut map = BTreeMap::new();
    for entry in entries.into_iter().filter(|entry| !entry.deleted) {
        if map.insert(entry.name.clone(), entry).is_some() {
            return Err(ApiError::new(
                "ambiguous_entry",
                "The directory contains multiple live entries with the same name.",
            ));
        }
    }
    Ok((map, damage))
}

#[derive(Args, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ListImagesArgs {
    /// Folder to search. MCP requires an absolute path and searches every root by default.
    pub directory: Option<PathBuf>,
    /// Part of a file name, or a pattern with * and ?. Case is ignored.
    #[arg(long)]
    pub name: Option<String>,
    /// Search folders inside the folder too, default true.
    #[arg(long, num_args = 0..=1, default_missing_value = "true")]
    pub recursive: Option<bool>,
    /// Offset from next_offset on the previous page.
    #[arg(long)]
    pub offset: Option<usize>,
    /// Page size, default 50, maximum 200.
    #[arg(long)]
    pub limit: Option<usize>,
}

#[derive(Args, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct FindArgs {
    /// Path to an image. MCP requires absolute paths.
    pub image: PathBuf,
    /// Part of a file or folder name, or a pattern with * and ?. Case is ignored.
    pub name: String,
    /// Directory inside the image to search below, default /.
    #[arg(long)]
    pub directory: Option<String>,
    /// Name from the image's filesystems list. Default is the one the disc opens into.
    #[arg(long)]
    pub filesystem: Option<String>,
    /// Offset from next_offset on the previous page.
    #[arg(long)]
    pub offset: Option<usize>,
    /// Page size, default 50, maximum 200.
    #[arg(long)]
    pub limit: Option<usize>,
}

#[derive(Args, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ReadFileArgs {
    /// Path to an image. MCP requires absolute paths.
    pub image: PathBuf,
    /// Absolute path inside the image.
    pub file: String,
    /// Name from the image's filesystems list. Default is the one the disc opens into.
    #[arg(long)]
    pub filesystem: Option<String>,
    /// First byte to return, default zero, maximum 1 GiB.
    #[arg(long)]
    pub offset: Option<u64>,
    /// Number of bytes, default 4096, maximum 65536.
    #[arg(long)]
    pub length: Option<usize>,
    /// Return hexadecimal even when the bytes are readable text.
    #[arg(long, num_args = 0..=1, default_missing_value = "true")]
    pub hex: Option<bool>,
}

#[derive(Args, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ImageArgs {
    /// Path to an image. MCP requires absolute paths.
    pub image: PathBuf,
}

#[derive(Args, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DatesArgs {
    pub image: PathBuf,
    /// Name from the image's filesystems list. Default is the one the disc opens into.
    #[arg(long)]
    pub filesystem: Option<String>,
}

#[derive(Args, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ListArgs {
    pub image: PathBuf,
    /// Directory inside the image, default /.
    #[arg(long)]
    pub directory: Option<String>,
    /// Name from the image's filesystems list. Default is the one the disc opens into.
    #[arg(long)]
    pub filesystem: Option<String>,
    /// Offset from next_offset on the previous page.
    #[arg(long)]
    pub offset: Option<usize>,
    /// Page size, default 50, maximum 200.
    #[arg(long)]
    pub limit: Option<usize>,
    #[arg(long, num_args = 0..=1, default_missing_value = "true")]
    pub include_deleted: Option<bool>,
    #[arg(long, num_args = 0..=1, default_missing_value = "true")]
    pub resource_forks: Option<bool>,
}

#[derive(Args, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct FileArgs {
    pub image: PathBuf,
    /// Absolute path inside the image.
    pub file: String,
    /// Name from the image's filesystems list. Default is the one the disc opens into.
    #[arg(long)]
    pub filesystem: Option<String>,
}

#[derive(Args, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct HashArgs {
    pub image: PathBuf,
    /// Absolute path inside the image.
    pub file: String,
    /// Name from the image's filesystems list. Default is the one the disc opens into.
    #[arg(long)]
    pub filesystem: Option<String>,
    /// Maximum decoded bytes, default 128 MiB.
    #[arg(long)]
    pub max_bytes: Option<u64>,
}

#[derive(Args, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SectorArgs {
    pub image: PathBuf,
    pub lba: u64,
    /// Offset within the sector, default zero.
    #[arg(long)]
    pub offset: Option<usize>,
    /// Number of raw bytes to return as hex, default 256. Zero returns metadata.
    #[arg(long)]
    pub length: Option<usize>,
}

#[derive(Args, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SubchannelArgs {
    pub image: PathBuf,
    pub lba: u64,
    /// Inspect a disc-absolute sidecar record directly, including negative pregap LBAs.
    #[arg(long, allow_hyphen_values = true)]
    pub disc_lba: Option<i64>,
}

#[derive(Args, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SectorDiffArgs {
    pub image_a: PathBuf,
    pub image_b: PathBuf,
    /// First sector to compare, inclusive, default zero.
    #[arg(long)]
    pub from_lba: Option<u64>,
    /// Maximum sectors to examine, default 4096.
    #[arg(long)]
    pub limit: Option<u64>,
}

#[derive(Args, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CompareArgs {
    pub image_a: PathBuf,
    pub image_b: PathBuf,
    #[arg(long)]
    pub directory_a: Option<String>,
    #[arg(long)]
    pub directory_b: Option<String>,
    /// Name from the image's filesystems list. Default is the one the disc opens into.
    #[arg(long)]
    pub filesystem_a: Option<String>,
    /// Name from the image's filesystems list. Default is the one the disc opens into.
    #[arg(long)]
    pub filesystem_b: Option<String>,
    /// Offset from next_offset on the previous page.
    #[arg(long)]
    pub offset: Option<usize>,
    #[arg(long)]
    pub limit: Option<usize>,
    /// Hash same-sized files to verify their content.
    #[arg(long, num_args = 0..=1, default_missing_value = "true")]
    pub verify_contents: Option<bool>,
    /// Combined hash budget in bytes for this page, default 128 MiB.
    #[arg(long)]
    pub max_bytes: Option<u64>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_page_never_offers_an_offset_that_would_be_refused() {
        assert_eq!(continuation(4096, true), (Some(4096), false));
        assert_eq!(continuation(4096, false), (None, false));
        assert_eq!(continuation(MAX_READ_OFFSET, true), (Some(MAX_READ_OFFSET), false));
        assert_eq!(continuation(MAX_READ_OFFSET + 1, true), (None, true));
    }
}
