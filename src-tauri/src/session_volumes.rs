//! Earlier sessions that hold a volume of their own. A disc written in several
//! sessions usually carries one volume that grows, each session listing the
//! files of the ones before it. Some start a new volume instead (Bleem! for
//! Dreamcast boots from a second session whose files the third does not list),
//! and those files can only be reached from their own session's descriptor.
use super::*;

const PREFIX: &str = "ISO 9660 (Track ";
// Far more than a CD holds. A volume this large is not walked to decide.
const ENTRY_LIMIT: usize = 200_000;

fn view_name(track: u32) -> String { format!("{PREFIX}{track})") }

fn track_number(filesystem: &str) -> Option<u32> {
    filesystem.strip_prefix(PREFIX)?.strip_suffix(')')?.parse().ok()
}

// The sheet's data tracks with the number and session of each, or None when the
// two readings of the sheet disagree about which tracks those are.
fn numbered(cue: &Path) -> Option<Vec<(u32, u32, DataTrack)>> {
    let info: Vec<TrackInfo> = get_cue_tracks(cue.to_string_lossy().into_owned()).ok()?
        .into_iter().filter(|t| t.is_data && t.mode != "CDI/PREGAP").collect();
    let data = parse_cue_all_data_tracks(cue).ok()?;
    if info.len() != data.len() || info.iter().zip(&data).any(|(i, d)| Path::new(&i.bin_path) != d.bin_path) { return None; }
    Some(info.into_iter().zip(data).map(|(i, d)| (i.number, i.session, d)).collect())
}

/// Views for the earlier sessions of a cue sheet whose volume the one shown by
/// default leaves out, after that one.
pub(super) fn names(cue: &Path) -> Vec<String> {
    separate(cue).unwrap_or_default().into_iter().map(view_name).collect()
}

fn separate(cue: &Path) -> Option<Vec<u32>> {
    let tracks = numbered(cue)?;
    if tracks.len() < 2 { return None; }
    let data: Vec<DataTrack> = tracks.iter().map(|t| t.2.clone()).collect();
    let root = iso_root_track(&data)?;
    let shown = ISO9660::new(MultiTrackBinReader::for_tracks(&data, root).ok()?).ok()?;
    let mut found = Vec::new();
    for (i, (number, session, track)) in tracks.iter().enumerate().take(root) {
        if *session == tracks[root].1 || !has_pvd(track)
            || !MultiTrackBinReader::for_tracks(&data, i).is_ok_and(|mut r| r.has_root_directory()) { continue; }
        let start = u32::try_from(track.lba_offset).ok()?;
        let end = start.saturating_add(u32::try_from(track.sector_count).unwrap_or(u32::MAX));
        if shown.uses_sectors(start..end, ENTRY_LIMIT) == Some(false) { found.push(*number); }
    }
    Some(found)
}

/// The volume a view from `names` stands for, read from its own session.
pub(super) fn open(path: &str, filesystem: Option<&str>) -> Result<Option<ISO9660<MultiTrackBinReader>>, String> {
    let Some(number) = filesystem.and_then(track_number) else { return Ok(None) };
    let gone = || format!("Track {number}'s volume is no longer available.");
    if ext_of(Path::new(path)) != "cue" { return Err(gone()); }
    let tracks = numbered(Path::new(path)).ok_or_else(gone)?;
    let i = tracks.iter().position(|t| t.0 == number).ok_or_else(gone)?;
    let data: Vec<DataTrack> = tracks.into_iter().map(|t| t.2).collect();
    ISO9660::new(MultiTrackBinReader::for_tracks(&data, i)?).map(Some).map_err(|e| format!("Invalid disc image: {e}"))
}
