//! Reading damaged discs.
//!
//! A bad sector in a folder must not hide the rest of it, and must not go
//! unnoticed. Readers return what they could read and leave a note here; the
//! interface shows it, and folder extraction reports it as a failure.

use std::cell::RefCell;
use std::collections::HashSet;
use std::io::{self, Read};

/// Larger than any table or compressed block a real image holds.
pub(crate) const MAX_BLOCK: u64 = 256 << 20;

/// Read exactly `len` bytes, where `len` comes from the image. A damaged length
/// runs out of data instead of reserving that much memory, which would end the app.
pub(crate) fn read_vec(reader: &mut (impl Read + ?Sized), len: u64) -> io::Result<Vec<u8>> {
    let mut out = Vec::with_capacity(len.min(16 << 20) as usize);
    reader.take(len).read_to_end(&mut out)?;
    if (out.len() as u64) < len {
        return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "the image ends before this data does"));
    }
    Ok(out)
}

/// Copy exactly `len` bytes without holding them all in memory.
pub(crate) fn copy_exact(reader: &mut (impl Read + ?Sized), len: u64, out: &mut dyn io::Write) -> io::Result<()> {
    if io::copy(&mut reader.take(len), out)? < len {
        return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "the image ends before this data does"));
    }
    Ok(())
}

thread_local! {
    static DAMAGE: RefCell<Option<String>> = const { RefCell::new(None) };
}

/// Record that the listing being built on this thread is incomplete.
pub(crate) fn damaged(reason: impl Into<String>) {
    DAMAGE.with(|d| { d.borrow_mut().get_or_insert_with(|| reason.into()); });
}

/// Run `list` and return its result along with any damage it ran into.
pub(crate) fn watch<T>(list: impl FnOnce() -> T) -> (T, Option<String>) {
    let outer = DAMAGE.with(|d| d.take());
    let result = list();
    (result, DAMAGE.with(|d| d.replace(outer)))
}

/// Give deleted entries a name of their own when a current file, or another
/// deleted one, already has it. Otherwise one of the two cannot be opened.
pub(crate) fn rename_deleted<T>(entries: &mut [T], field: impl Fn(&mut T) -> (&mut String, bool)) {
    let mut taken = HashSet::new();
    for e in entries.iter_mut() {
        let (name, deleted) = field(e);
        if !deleted { taken.insert(name.to_lowercase()); }
    }
    for e in entries {
        let (name, deleted) = field(e);
        if !deleted { continue; }
        let original = name.clone();
        let (stem, ext) = match original.rfind('.') {
            Some(dot) if dot > 0 => original.split_at(dot),
            _ => (original.as_str(), ""),
        };
        let mut n = 1;
        while !taken.insert(name.to_lowercase()) {
            *name = if n == 1 { format!("{stem} (deleted){ext}") } else { format!("{stem} (deleted {n}){ext}") };
            n += 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deleted_entries_never_share_a_name() {
        let mut list: Vec<(String, bool)> = [("A.TXT", true), ("a.txt", false), ("A.TXT", true), ("GONE", true), (".x", true), (".X", true)]
            .map(|(n, d)| (n.to_string(), d)).into();
        rename_deleted(&mut list, |e| (&mut e.0, e.1));
        let names: Vec<_> = list.iter().map(|e| e.0.as_str()).collect();
        assert_eq!(names, ["A (deleted).TXT", "a.txt", "A (deleted 2).TXT", "GONE", ".x", ".X (deleted)"]);
    }

    #[test]
    fn damage_belongs_to_the_listing_that_met_it() {
        let ((), outer) = watch(|| {
            assert_eq!(watch(|| { damaged("first"); damaged("second"); 7 }), (7, Some("first".into())));
            assert_eq!(watch(|| ()).1, None);
        });
        assert_eq!(outer, None);
    }
}
