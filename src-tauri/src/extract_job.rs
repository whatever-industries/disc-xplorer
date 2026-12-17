//! One folder extraction: cancellation, plus the files that could not be read.
//!
//! A single unreadable file must not cost the rest of the disc, and must not go
//! unnoticed either. Extractors run each file through [`ExtractJob::file`], which
//! records a failure and carries on; the report goes back to the interface.

use serde::Serialize;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

pub(crate) const CANCELLED: &str = "__cancelled__";

/// Prefix of errors from the destination itself, such as a full disk. Every
/// later file would fail the same way, so these end the extraction.
pub(crate) const OUTPUT_FAILED: &str = "Cannot write output: ";

/// Whether an error ends the whole extraction rather than one file.
pub(crate) fn is_fatal(error: &str) -> bool {
    error == CANCELLED || error.starts_with(OUTPUT_FAILED)
}

/// A wholly unreadable disc can hold hundreds of thousands of files. All are
/// counted, but only this many are named.
const MAX_LISTED: usize = 500;

#[derive(Serialize, Clone, Debug, PartialEq)]
pub(crate) struct FailedFile {
    pub path: String,
    pub error: String,
}

#[derive(Serialize, Default, Debug)]
pub(crate) struct ExtractReport {
    pub failed: Vec<FailedFile>,
    pub failed_count: usize,
}

#[derive(Default)]
pub(crate) struct ExtractJob {
    cancel: Arc<AtomicBool>,
    pub report: ExtractReport,
}

impl ExtractJob {
    pub fn new(cancel: Arc<AtomicBool>) -> Self {
        Self { cancel, report: ExtractReport::default() }
    }

    pub fn check_cancelled(&self) -> Result<(), String> {
        if self.cancel.load(Ordering::SeqCst) { Err(CANCELLED.to_string()) } else { Ok(()) }
    }

    pub fn fail(&mut self, path: &str, error: String) {
        self.report.failed_count += 1;
        if self.report.failed.len() < MAX_LISTED {
            self.report.failed.push(FailedFile { path: path.to_string(), error });
        }
    }

    /// Extract one file. `Err` means stop: cancelled, or the destination failed.
    /// Returns whether the file was written.
    pub fn file(&mut self, path: &str, extract: impl FnOnce() -> Result<(), String>) -> Result<bool, String> {
        self.check_cancelled()?;
        match extract() {
            Ok(()) => Ok(true),
            Err(e) if is_fatal(&e) => Err(e),
            Err(e) => {
                self.fail(path, e);
                Ok(false)
            }
        }
    }
}
