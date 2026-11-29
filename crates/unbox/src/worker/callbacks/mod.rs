//! COM objects handed to 7z.dll: file streams, the open callback (volumes and header
//! passwords) and the extract callback (safe output creation and bookkeeping).

#![allow(non_snake_case)]

use super::control::{control, ArchivePassword};
use super::sevenzip::*;
use crate::win::fs::{create_output_file, ensure_directory, open_input, resolve_destination, PinnedDirectories};
use std::ffi::c_void;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;
use unbox_core::budget::OutputBudget;
use unbox_core::ipc::{Phase, VolumeIdentity, WorkerEvent};
use windows_core::{implement, Interface, HRESULT};

fn io_hr(error: &std::io::Error) -> HRESULT {
    error.raw_os_error().map(|c| hr_from_win32(c as u32)).unwrap_or(E_FAIL)
}

/// Hand the current password to 7z.dll as a BSTR (the copy here is wiped).
unsafe fn give_password(password: &Option<Arc<ArchivePassword>>, out: *mut *mut u16) -> HRESULT {
    let Some(password) = password else { return E_ABORT };
    let Some(mut text) = password.get() else { return E_ABORT };
    *out = alloc_bstr(&text);
    text.iter_mut().for_each(|c| std::ptr::write_volatile(c, 0));
    if (*out).is_null() {
        E_OUTOFMEMORY
    } else {
        S_OK
    }
}

mod check;
mod extract;
mod open;
mod pipe;
mod probe;
mod streams;

pub use check::*;
pub use extract::*;
pub use open::*;
pub use pipe::*;
pub use probe::*;
pub use streams::*;

// ---------------------------------------------------------------------------
// Progress throttle
// ---------------------------------------------------------------------------

/// The split volume a `MultiVolumeStream` last read (1-based) and the volume count.
static VOLUME: AtomicU32 = AtomicU32::new(0);
static VOLUMES: AtomicU32 = AtomicU32::new(0);

pub struct Progress {
    phase: Phase,
    size_known: bool,
    layer: u32,
    last: Mutex<Option<Instant>>,
}

impl Progress {
    pub fn new(phase: Phase, size_known: bool) -> Self {
        Self { phase, size_known, layer: 0, last: Mutex::new(None) }
    }

    pub fn at_layer(mut self, layer: u32) -> Self {
        self.layer = layer;
        self
    }

    pub fn report(&self, file: &str, completed: u64, total: u64) {
        let mut last = self.last.lock().unwrap();
        let now = Instant::now();
        let due = last.is_none_or(|t| now.duration_since(t).as_millis() >= 30);
        if due || (self.size_known && total > 0 && completed == total) {
            *last = Some(now);
            control().send(&WorkerEvent::Progress {
                phase: self.phase,
                current_file: file.to_string(),
                completed_bytes: completed,
                total_bytes: total,
                size_known: self.size_known,
                layer: self.layer,
                volume: if self.phase == Phase::Outer { VOLUME.load(Ordering::Relaxed) } else { 0 },
                volumes: if self.phase == Phase::Outer { VOLUMES.load(Ordering::Relaxed) } else { 0 },
            });
        }
    }
}
