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

// ---------------------------------------------------------------------------
// Input stream
// ---------------------------------------------------------------------------

#[implement(IInStream, IStreamGetSize)]
pub struct InFileStream {
    file: Mutex<File>,
}

impl InFileStream {
    pub fn open(path: &str, reject_reparse: bool) -> Option<IInStream> {
        open_input(path, reject_reparse).map(|file| InFileStream { file: Mutex::new(file) }.into())
    }
}

impl ISequentialInStream_Impl for InFileStream_Impl {
    unsafe fn Read(&self, data: *mut c_void, size: u32, processed: *mut u32) -> HRESULT {
        if !processed.is_null() {
            *processed = 0;
        }
        if size == 0 {
            return S_OK;
        }
        let buffer = std::slice::from_raw_parts_mut(data as *mut u8, size as usize);
        match self.file.lock().unwrap().read(buffer) {
            Ok(n) => {
                if !processed.is_null() {
                    *processed = n as u32;
                }
                S_OK
            }
            Err(e) => io_hr(&e),
        }
    }
}

impl IInStream_Impl for InFileStream_Impl {
    unsafe fn Seek(&self, offset: i64, origin: u32, new_position: *mut u64) -> HRESULT {
        let target = match origin {
            0 if offset >= 0 => SeekFrom::Start(offset as u64),
            0 => return hr_from_win32(131), // ERROR_NEGATIVE_SEEK
            1 => SeekFrom::Current(offset),
            2 => SeekFrom::End(offset),
            _ => return E_INVALIDARG,
        };
        match self.file.lock().unwrap().seek(target) {
            Ok(position) => {
                if !new_position.is_null() {
                    *new_position = position;
                }
                S_OK
            }
            Err(e) => io_hr(&e),
        }
    }
}

impl IStreamGetSize_Impl for InFileStream_Impl {
    unsafe fn GetSize(&self, size: *mut u64) -> HRESULT {
        if size.is_null() {
            return E_POINTER;
        }
        match self.file.lock().unwrap().metadata() {
            Ok(meta) => {
                *size = meta.len();
                S_OK
            }
            Err(e) => io_hr(&e),
        }
    }
}

/// Numbered split volumes (`a.7z.001`, `a.7z.002` …) read as one seekable stream, so the
/// archive inside opens in place instead of being joined to disk first.
#[implement(IInStream, IStreamGetSize)]
pub struct MultiVolumeStream {
    parts: Vec<(File, u64)>, // (volume, offset of its first byte)
    total: u64,
    position: Mutex<u64>,
}

impl MultiVolumeStream {
    pub fn open(paths: &[String]) -> Option<(IInStream, u64)> {
        let mut parts = Vec::with_capacity(paths.len());
        let mut total = 0u64;
        for (i, path) in paths.iter().enumerate() {
            let file = open_input(path, i > 0)?;
            let len = file.metadata().ok()?.len();
            parts.push((file, total));
            total = total.checked_add(len)?;
        }
        VOLUMES.store(parts.len() as u32, Ordering::Relaxed);
        VOLUME.store(1, Ordering::Relaxed);
        Some((MultiVolumeStream { parts, total, position: Mutex::new(0) }.into(), total))
    }
}

impl ISequentialInStream_Impl for MultiVolumeStream_Impl {
    unsafe fn Read(&self, data: *mut c_void, size: u32, processed: *mut u32) -> HRESULT {
        if !processed.is_null() {
            *processed = 0;
        }
        let mut position = self.position.lock().unwrap();
        if size == 0 || *position >= self.total {
            return S_OK;
        }
        let index = self.parts.partition_point(|(_, start)| *start <= *position) - 1;
        VOLUME.store(index as u32 + 1, Ordering::Relaxed);
        let (file, start) = &self.parts[index];
        let end = self.parts.get(index + 1).map_or(self.total, |(_, next)| *next);
        let want = (size as u64).min(end - *position) as usize;
        let buffer = std::slice::from_raw_parts_mut(data as *mut u8, want);
        let mut file = file;
        let result = file.seek(SeekFrom::Start(*position - start)).and_then(|_| file.read(buffer));
        match result {
            Ok(n) => {
                *position += n as u64;
                if !processed.is_null() {
                    *processed = n as u32;
                }
                S_OK
            }
            Err(e) => io_hr(&e),
        }
    }
}

impl IInStream_Impl for MultiVolumeStream_Impl {
    unsafe fn Seek(&self, offset: i64, origin: u32, new_position: *mut u64) -> HRESULT {
        let mut position = self.position.lock().unwrap();
        let base = match origin {
            0 => 0i128,
            1 => *position as i128,
            2 => self.total as i128,
            _ => return E_INVALIDARG,
        };
        let target = base + offset as i128;
        if target < 0 {
            return hr_from_win32(131); // ERROR_NEGATIVE_SEEK
        }
        *position = target.min(u64::MAX as i128) as u64;
        if !new_position.is_null() {
            *new_position = *position;
        }
        S_OK
    }
}

impl IStreamGetSize_Impl for MultiVolumeStream_Impl {
    unsafe fn GetSize(&self, size: *mut u64) -> HRESULT {
        if size.is_null() {
            return E_POINTER;
        }
        *size = self.total;
        S_OK
    }
}

// ---------------------------------------------------------------------------
// Output stream
// ---------------------------------------------------------------------------

/// Small writes are gathered up to this size before they reach the file.
const OUT_BUFFER: usize = 256 << 10;

#[derive(Default)]
pub struct OutState {
    file: Option<File>,
    buffer: Vec<u8>,
    crc: crc32fast::Hasher,
    written: u64,
    write_error: u32,
}

impl OutState {
    fn flush(&mut self) -> std::io::Result<()> {
        if !self.buffer.is_empty() {
            if let Some(file) = self.file.as_mut() {
                file.write_all(&self.buffer)?;
            }
            self.buffer.clear();
        }
        Ok(())
    }

    /// Flush and close; `false` when the buffered tail could not be written.
    fn close(&mut self) -> bool {
        let flushed = match self.flush() {
            Ok(()) => true,
            Err(e) => {
                self.write_error = e.raw_os_error().unwrap_or(29) as u32;
                false
            }
        };
        if let Some(file) = self.file.take() {
            closer::close_later(file);
        }
        self.buffer = Vec::new();
        flushed
    }
}

/// Real-time antivirus scans a freshly written file when its handle is closed, so with
/// many small files the closes dominate. They are handed to a few background threads;
/// `drain` waits for all of them before anyone uses the tree.
pub mod closer {
    use std::fs::File;
    use std::sync::mpsc::{sync_channel, SyncSender};
    use std::sync::{Condvar, Mutex, OnceLock};

    const THREADS: usize = 4;
    static PENDING: Mutex<usize> = Mutex::new(0);
    static IDLE: Condvar = Condvar::new();
    static QUEUE: OnceLock<SyncSender<File>> = OnceLock::new();

    fn done() {
        let mut pending = PENDING.lock().unwrap();
        *pending -= 1;
        if *pending == 0 {
            IDLE.notify_all();
        }
    }

    pub fn close_later(file: File) {
        let queue = QUEUE.get_or_init(|| {
            // Bounded, so a slow scanner holds back the writer instead of piling up handles.
            let (sender, receiver) = sync_channel::<File>(256);
            let receiver = std::sync::Arc::new(Mutex::new(receiver));
            for _ in 0..THREADS {
                let receiver = receiver.clone();
                std::thread::spawn(move || loop {
                    let next = receiver.lock().unwrap().recv();
                    let Ok(file) = next else { break };
                    drop(file);
                    done();
                });
            }
            sender
        });
        *PENDING.lock().unwrap() += 1;
        if let Err(e) = queue.send(file) {
            drop(e.0);
            done();
        }
    }

    /// Block until every handed-off file is closed.
    pub fn drain() {
        let mut pending = PENDING.lock().unwrap();
        while *pending > 0 {
            pending = IDLE.wait(pending).unwrap();
        }
    }
}

#[implement(ISequentialOutStream)]
struct OutFileStream {
    state: Arc<Mutex<OutState>>,
    budget: Arc<OutputBudget>,
    on_written: Arc<dyn Fn(u64) + Send + Sync>,
}

impl ISequentialOutStream_Impl for OutFileStream_Impl {
    unsafe fn Write(&self, data: *const c_void, size: u32, processed: *mut u32) -> HRESULT {
        if !processed.is_null() {
            *processed = 0;
        }
        if !control().check() {
            return E_ABORT;
        }
        let mut state = self.state.lock().unwrap();
        if state.file.is_none() {
            return E_FAIL;
        }
        if !self.budget.consume(size as u64) {
            return E_ABORT; // Over budget: stop the task.
        }
        let buffer: &[u8] = if size == 0 { &[] } else { std::slice::from_raw_parts(data as *const u8, size as usize) };
        let result = if buffer.len() >= OUT_BUFFER / 2 {
            state.flush().and_then(|_| state.file.as_mut().unwrap().write_all(buffer))
        } else {
            let room = state.buffer.len() + buffer.len() <= OUT_BUFFER;
            let flushed = if room { Ok(()) } else { state.flush() };
            flushed.map(|_| {
                if state.buffer.capacity() == 0 {
                    state.buffer.reserve(OUT_BUFFER);
                }
                state.buffer.extend_from_slice(buffer);
            })
        };
        let (written, hr) = match &result {
            Ok(()) => (buffer.len(), S_OK),
            Err(e) => {
                state.write_error = e.raw_os_error().unwrap_or(29) as u32; // ERROR_WRITE_FAULT
                (0, io_hr(e))
            }
        };
        self.budget.settle(size as u64, written as u64);
        if written > 0 {
            state.crc.update(&buffer[..written]);
            state.written += written as u64;
            drop(state);
            (self.on_written)(written as u64);
        }
        if !processed.is_null() {
            *processed = written as u32;
        }
        hr
    }
}

// ---------------------------------------------------------------------------
// Pipe: one decoded stream handed from one extraction to the next in memory
// (the TAR inside a .tar.gz never touches the disk)
// ---------------------------------------------------------------------------

/// Decoded bytes the producer may run ahead of the consumer.
const PIPE_CAPACITY: usize = 32 << 20;

#[derive(Clone, Copy, PartialEq, Eq)]
enum ReaderState {
    Reading,
    /// The consumer has all it needs; the rest of the stream is discarded.
    Done,
    Failed,
}

struct PipeState {
    chunks: std::collections::VecDeque<Vec<u8>>,
    head: usize,
    queued: usize,
    /// `Some(true)`: the stream ended normally; `Some(false)`: the producer failed.
    writer: Option<bool>,
    reader: ReaderState,
}

pub struct Pipe {
    state: Mutex<PipeState>,
    changed: std::sync::Condvar,
}

impl Pipe {
    pub fn new() -> Arc<Self> {
        Arc::new(Pipe {
            state: Mutex::new(PipeState { chunks: Default::default(), head: 0, queued: 0, writer: None, reader: ReaderState::Reading }),
            changed: std::sync::Condvar::new(),
        })
    }

    /// Hand `data` to the consumer; `false` when the producer must stop.
    fn push(&self, data: &[u8]) -> bool {
        let mut state = self.state.lock().unwrap();
        loop {
            match state.reader {
                ReaderState::Failed => return false,
                ReaderState::Done => return true,
                ReaderState::Reading if state.queued < PIPE_CAPACITY => break,
                ReaderState::Reading => {}
            }
            if control().canceled() {
                return false;
            }
            state = self.changed.wait_timeout(state, std::time::Duration::from_millis(100)).unwrap().0;
        }
        state.queued += data.len();
        state.chunks.push_back(data.to_vec());
        self.changed.notify_all();
        true
    }

    /// Fill `out` with the next bytes; `Ok(0)` at the end of the stream.
    fn pull(&self, out: &mut [u8]) -> Result<usize, ()> {
        let mut state = self.state.lock().unwrap();
        loop {
            if let Some(front) = state.chunks.front() {
                let n = (front.len() - state.head).min(out.len());
                out[..n].copy_from_slice(&front[state.head..state.head + n]);
                let exhausted = state.head + n == front.len();
                if exhausted {
                    state.chunks.pop_front();
                    state.head = 0;
                } else {
                    state.head += n;
                }
                state.queued -= n;
                self.changed.notify_all();
                return Ok(n);
            }
            match state.writer {
                Some(true) => return Ok(0),
                Some(false) => return Err(()),
                None if control().canceled() => return Err(()),
                None => state = self.changed.wait_timeout(state, std::time::Duration::from_millis(100)).unwrap().0,
            }
        }
    }

    /// Read until `out` is full or the stream ends.
    pub fn pull_exact(&self, out: &mut [u8]) -> Result<usize, ()> {
        let mut filled = 0;
        while filled < out.len() {
            match self.pull(&mut out[filled..])? {
                0 => break,
                n => filled += n,
            }
        }
        Ok(filled)
    }

    /// The producer is done (`ok`) or failed. Only the first call counts.
    pub fn close_writer(&self, ok: bool) {
        let mut state = self.state.lock().unwrap();
        state.writer.get_or_insert(ok);
        self.changed.notify_all();
    }

    pub fn close_reader(&self, failed: bool) {
        let mut state = self.state.lock().unwrap();
        state.reader = if failed { ReaderState::Failed } else { ReaderState::Done };
        state.chunks.clear();
        state.queued = 0;
        self.changed.notify_all();
    }
}

/// The consumer side of a `Pipe`, with the bytes already peeked at put back in front.
#[implement(ISequentialInStream)]
pub struct PipeReader {
    pipe: Arc<Pipe>,
    prefix: Mutex<(Vec<u8>, usize)>,
}

impl PipeReader {
    pub fn create(pipe: Arc<Pipe>, prefix: Vec<u8>) -> ISequentialInStream {
        PipeReader { pipe, prefix: Mutex::new((prefix, 0)) }.into()
    }
}

impl ISequentialInStream_Impl for PipeReader_Impl {
    unsafe fn Read(&self, data: *mut c_void, size: u32, processed: *mut u32) -> HRESULT {
        if !processed.is_null() {
            *processed = 0;
        }
        if size == 0 {
            return S_OK;
        }
        let out = std::slice::from_raw_parts_mut(data as *mut u8, size as usize);
        let mut prefix = self.prefix.lock().unwrap();
        let (bytes, used) = &mut *prefix;
        let n = if *used < bytes.len() {
            let n = (bytes.len() - *used).min(out.len());
            out[..n].copy_from_slice(&bytes[*used..*used + n]);
            *used += n;
            n
        } else {
            drop(prefix);
            match self.pipe.pull(out) {
                Ok(n) => n,
                Err(()) => return E_ABORT,
            }
        };
        if !processed.is_null() {
            *processed = n as u32;
        }
        S_OK
    }
}

#[implement(ISequentialOutStream)]
struct PipeWriter {
    pipe: Arc<Pipe>,
    budget: Arc<OutputBudget>,
    on_written: Arc<dyn Fn(u64) + Send + Sync>,
}

impl ISequentialOutStream_Impl for PipeWriter_Impl {
    unsafe fn Write(&self, data: *const c_void, size: u32, processed: *mut u32) -> HRESULT {
        if !processed.is_null() {
            *processed = 0;
        }
        if !control().check() || !self.budget.consume(size as u64) {
            return E_ABORT;
        }
        let buffer: &[u8] = if size == 0 { &[] } else { std::slice::from_raw_parts(data as *const u8, size as usize) };
        if !self.pipe.push(buffer) {
            self.budget.settle(size as u64, 0);
            return E_ABORT;
        }
        self.budget.settle(size as u64, size as u64);
        (self.on_written)(size as u64);
        if !processed.is_null() {
            *processed = size;
        }
        S_OK
    }
}

#[derive(Default)]
pub struct StreamShared {
    result: Mutex<Option<i32>>,
    pushed: AtomicU64,
}

impl StreamShared {
    /// The single-stream extraction as an `ExtractOutcome` (nothing delivered to disk).
    pub fn outcome(&self) -> ExtractOutcome {
        let mut outcome = ExtractOutcome { completed_bytes: self.pushed.load(Ordering::Acquire), ..Default::default() };
        match *self.result.lock().unwrap() {
            Some(op_result::OK) => {}
            Some(result) => {
                outcome.has_error = true;
                match result {
                    op_result::WRONG_PASSWORD => outcome.wrong_password = true,
                    op_result::CRC_ERROR => outcome.crc_error = true,
                    op_result::DATA_ERROR => outcome.data_error = true,
                    op_result::UNSUPPORTED_METHOD => outcome.unsupported = true,
                    _ => {}
                }
            }
            None => outcome.missing = 1,
        }
        outcome
    }

    /// The decoder itself reported bad data (not merely a stop asked by the consumer).
    pub fn decoder_failed(&self) -> bool {
        self.result.lock().unwrap().is_some_and(|r| r != op_result::OK)
    }
}

/// Extract the single stream of a compressed file (gzip, xz, zstd …) into a `Pipe`.
#[implement(IArchiveExtractCallback)]
pub struct StreamCallback {
    pipe: Arc<Pipe>,
    budget: Arc<OutputBudget>,
    progress: Arc<Progress>,
    current_name: Arc<Mutex<String>>,
    total: u64,
    shared: Arc<StreamShared>,
}

impl StreamCallback {
    pub fn create(
        pipe: Arc<Pipe>,
        budget: Arc<OutputBudget>,
        progress: Arc<Progress>,
        current_name: Arc<Mutex<String>>,
        total: u64,
    ) -> (IArchiveExtractCallback, Arc<StreamShared>) {
        let shared = Arc::new(StreamShared::default());
        (StreamCallback { pipe, budget, progress, current_name, total, shared: shared.clone() }.into(), shared)
    }
}

impl IArchiveExtractCallback_Impl for StreamCallback_Impl {
    unsafe fn SetTotal(&self, _total: u64) -> HRESULT {
        S_OK
    }
    unsafe fn SetCompleted(&self, _complete: *const u64) -> HRESULT {
        if !control().check() || self.budget.exceeded() {
            E_ABORT
        } else {
            S_OK
        }
    }
    unsafe fn GetStream(&self, index: u32, stream: *mut *mut c_void, ask_mode: i32) -> HRESULT {
        if stream.is_null() {
            return E_POINTER;
        }
        *stream = std::ptr::null_mut();
        if index != 0 || ask_mode != ask::EXTRACT {
            return S_OK;
        }
        let shared = self.shared.clone();
        let progress = self.progress.clone();
        let name = self.current_name.clone();
        let total = self.total;
        let writer: ISequentialOutStream = PipeWriter {
            pipe: self.pipe.clone(),
            budget: self.budget.clone(),
            on_written: Arc::new(move |n| {
                let completed = shared.pushed.fetch_add(n, Ordering::AcqRel) + n;
                let file = name.lock().unwrap().clone();
                progress.report(&file, completed, total);
            }),
        }
        .into();
        *stream = writer.into_raw();
        S_OK
    }
    unsafe fn PrepareOperation(&self, _ask_mode: i32) -> HRESULT {
        S_OK
    }
    unsafe fn SetOperationResult(&self, result: i32) -> HRESULT {
        *self.shared.result.lock().unwrap() = Some(result);
        self.pipe.close_writer(result == op_result::OK);
        S_OK
    }
}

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

// ---------------------------------------------------------------------------
// Open callback
// ---------------------------------------------------------------------------

#[derive(Default)]
pub struct OpenState {
    pub opened_volumes: Vec<String>,
    pub identities: Vec<VolumeIdentity>,
}

#[implement(IArchiveOpenCallback, IArchiveOpenVolumeCallback, ICryptoGetTextPassword)]
pub struct OpenCallback {
    first_volume: String,
    password: Option<Arc<ArchivePassword>>,
    pub state: Arc<Mutex<OpenState>>,
}

impl OpenState {
    /// Record a source volume read outside the open callback (a numbered split set).
    pub fn record(&mut self, path: &str) {
        if !self.opened_volumes.iter().any(|v| v == path) {
            self.opened_volumes.push(path.to_string());
            let identity = crate::win::capture_identity(path);
            if identity.valid {
                self.identities.push(identity);
            }
        }
    }
}

impl OpenCallback {
    pub fn create(first_volume: &str, password: Option<Arc<ArchivePassword>>) -> (IArchiveOpenCallback, Arc<Mutex<OpenState>>) {
        let state = Arc::new(Mutex::new(OpenState::default()));
        {
            let mut s = state.lock().unwrap();
            s.opened_volumes.push(first_volume.to_string());
            let identity = crate::win::capture_identity(first_volume);
            if identity.valid {
                s.identities.push(identity);
            }
        }
        let callback = OpenCallback { first_volume: first_volume.to_string(), password, state: state.clone() };
        (callback.into(), state)
    }
}

impl IArchiveOpenCallback_Impl for OpenCallback_Impl {
    unsafe fn SetTotal(&self, _files: *const u64, _bytes: *const u64) -> HRESULT {
        S_OK
    }
    unsafe fn SetCompleted(&self, _files: *const u64, _bytes: *const u64) -> HRESULT {
        if control().canceled() {
            E_ABORT
        } else {
            S_OK
        }
    }
}

impl IArchiveOpenVolumeCallback_Impl for OpenCallback_Impl {
    unsafe fn GetProperty(&self, prop_id: u32, value: *mut PropVariant) -> HRESULT {
        if value.is_null() {
            return E_POINTER;
        }
        std::ptr::write(value, PropVariant::default());
        if prop_id == prop::NAME {
            let name = Path::new(&self.first_volume).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            (*value).set_string(&name);
        }
        S_OK
    }

    unsafe fn GetStream(&self, name: *const u16, stream: *mut *mut c_void) -> HRESULT {
        if name.is_null() || stream.is_null() {
            return E_POINTER;
        }
        *stream = std::ptr::null_mut();
        let leaf = crate::win::from_wide_ptr(name);
        if !unbox_core::sanitize::is_safe_relative_syntax(&leaf) || leaf == "." || leaf.contains(['\\', '/']) {
            return S_FALSE;
        }
        let dir = match self.first_volume.rfind(['\\', '/']) {
            Some(slash) => &self.first_volume[..=slash],
            None => "",
        };
        let full = format!("{dir}{leaf}");
        let Some(input) = InFileStream::open(&full, true) else { return S_FALSE };
        if unbox_core::naming::is_same_volume_family(Path::new(&self.first_volume), Path::new(&full)) {
            let mut state = self.state.lock().unwrap();
            if !state.opened_volumes.contains(&full) {
                state.opened_volumes.push(full.clone());
                let identity = crate::win::capture_identity(&full);
                if identity.valid {
                    state.identities.push(identity);
                }
            }
        }
        *stream = input.into_raw();
        S_OK
    }
}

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

impl ICryptoGetTextPassword_Impl for OpenCallback_Impl {
    unsafe fn CryptoGetTextPassword(&self, password: *mut *mut u16) -> HRESULT {
        if password.is_null() {
            return E_POINTER;
        }
        *password = std::ptr::null_mut();
        give_password(&self.password, password)
    }
}

// ---------------------------------------------------------------------------
// Extract callback
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub struct DeliveredItem {
    /// Actual path relative to the extraction root (after collision renames).
    pub rel_disk_path: String,
    pub disk_path: String,
    pub is_dir: bool,
    pub size: u64,
    pub crc: u32,
    /// An inner archive kept next to its unpacked content.
    pub peeled: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Disposition {
    Unseen,
    Delivered,
    UnsafeRejected,
    SkippedOrFiltered,
    Failed,
}

struct Current {
    index: u32,
    disk_path: String,
    is_dir: bool,
    out: Option<Arc<Mutex<OutState>>>,
}

#[derive(Default)]
pub struct ExtractOutcome {
    pub delivered: Vec<DeliveredItem>,
    pub unsafe_count: u32,
    pub has_error: bool,
    pub wrong_password: bool,
    pub crc_error: bool,
    pub data_error: bool,
    pub unsupported: bool,
    pub write_error: u32,
    pub missing: u32,
    pub completed_bytes: u64,
    /// Items the engine announced (streamed archives only learn this while extracting).
    pub seen: u32,
    /// Items left out by policy (streamed archives only).
    pub filtered: u32,
    /// Delivered items whose data did not decode cleanly (kept for salvage).
    pub damaged: Vec<String>,
}

/// What to do with one item of an archive read as a stream, decided when it arrives.
pub enum ItemDecision {
    Extract(String),
    Filtered,
    Unsafe,
    Ignore,
}

pub type Decide = Box<dyn Fn(&IInArchive, u32) -> ItemDecision + Send + Sync>;

/// Where the target path of each item comes from.
pub enum ItemSource {
    /// Decided before extraction for every index.
    Planned { target_paths: Vec<String>, to_extract: Vec<bool> },
    /// Decided as each item arrives (a TAR read as a stream).
    Streamed(Decide),
}

struct ExtractState {
    disposition: Vec<Disposition>,
    to_extract: Vec<bool>,
    outcome: ExtractOutcome,
    current: Option<Current>,
    /// The parent chain of the last created file, kept pinned for its siblings.
    parent: Option<(String, PinnedDirectories)>,
}

impl ExtractState {
    fn grow(&mut self, len: usize) {
        if self.disposition.len() < len {
            self.disposition.resize(len, Disposition::Unseen);
            self.to_extract.resize(len, false);
        }
        self.outcome.seen = self.outcome.seen.max(len as u32);
    }
}

pub struct ExtractShared {
    state: Mutex<ExtractState>,
    completed: AtomicU64,
}

impl ExtractShared {
    /// Final bookkeeping once `Extract` has returned.
    pub fn finish(&self) -> ExtractOutcome {
        let mut state = self.state.lock().unwrap();
        state.parent = None;
        if let Some(current) = state.current.take() {
            if let Some(out) = current.out {
                let mut out = out.lock().unwrap();
                out.close();
                if out.write_error != 0 {
                    state.outcome.write_error = out.write_error;
                }
            }
        }
        drop(state);
        closer::drain();
        let mut state = self.state.lock().unwrap();
        let missing = state
            .disposition
            .iter()
            .zip(&state.to_extract)
            .filter(|(d, wanted)| **wanted && !matches!(d, Disposition::Delivered | Disposition::UnsafeRejected | Disposition::Failed))
            .count() as u32;
        let mut outcome = std::mem::take(&mut state.outcome);
        outcome.missing = missing;
        outcome.completed_bytes = self.completed.load(Ordering::Acquire);
        outcome
    }
}

pub struct ExtractConfig {
    pub archive: IInArchive,
    pub extraction_root: String,
    pub canonical_root: String,
    pub items: ItemSource,
    pub total_bytes: u64,
    /// `None`: progress is reported by someone else (the stream feeding this archive).
    pub progress: Option<Arc<Progress>>,
    /// Updated with the item being written, when set.
    pub current_name: Option<Arc<Mutex<String>>>,
    pub password: Option<Arc<ArchivePassword>>,
    pub budget: Arc<OutputBudget>,
}

#[implement(IArchiveExtractCallback, ICryptoGetTextPassword, ICryptoGetTextPassword2)]
pub struct ExtractCallback {
    config: ExtractConfig,
    shared: Arc<ExtractShared>,
}

impl ExtractCallback {
    pub fn create(config: ExtractConfig) -> (IArchiveExtractCallback, Arc<ExtractShared>) {
        let to_extract = match &config.items {
            ItemSource::Planned { to_extract, .. } => to_extract.clone(),
            ItemSource::Streamed(_) => Vec::new(),
        };
        let shared = Arc::new(ExtractShared {
            state: Mutex::new(ExtractState {
                disposition: vec![Disposition::Unseen; to_extract.len()],
                to_extract,
                outcome: ExtractOutcome::default(),
                current: None,
                parent: None,
            }),
            completed: AtomicU64::new(0),
        });
        (ExtractCallback { config, shared: shared.clone() }.into(), shared)
    }
}

fn relative_to(full: &str, root: &str) -> String {
    let root = format!("{}\\", root.trim_end_matches('\\'));
    if full.len() > root.len() && unbox_core::starts_with_ignore_case(full, &root) && full.is_char_boundary(root.len()) {
        full[root.len()..].to_string()
    } else {
        full.to_string()
    }
}

/// Files at least this large get their disk space reserved up front.
const PREALLOCATE_FROM: u64 = 1 << 20;

impl IArchiveExtractCallback_Impl for ExtractCallback_Impl {
    unsafe fn SetTotal(&self, _total: u64) -> HRESULT {
        // The engine may report packed or unpacked bytes; the declared plan total is used.
        S_OK
    }

    unsafe fn SetCompleted(&self, _complete: *const u64) -> HRESULT {
        if !control().check() || self.config.budget.exceeded() {
            E_ABORT
        } else {
            S_OK
        }
    }

    unsafe fn GetStream(&self, index: u32, stream: *mut *mut c_void, ask_mode: i32) -> HRESULT {
        if stream.is_null() {
            return E_POINTER;
        }
        *stream = std::ptr::null_mut();
        if !control().check() || self.config.budget.exceeded() {
            return E_ABORT;
        }
        let cfg = &self.config;
        let mut state = self.shared.state.lock().unwrap();
        state.current = None;
        let i = index as usize;
        let mark = |state: &mut ExtractState, d: Disposition| {
            if let Some(slot) = state.disposition.get_mut(i) {
                *slot = d;
            }
        };

        let rel = match &cfg.items {
            ItemSource::Planned { target_paths, to_extract } => {
                if i >= to_extract.len() || !to_extract[i] || ask_mode != ask::EXTRACT || i >= target_paths.len() {
                    mark(&mut state, Disposition::SkippedOrFiltered);
                    return S_OK;
                }
                target_paths[i].clone()
            }
            ItemSource::Streamed(decide) => {
                state.grow(i + 1);
                if ask_mode != ask::EXTRACT {
                    mark(&mut state, Disposition::SkippedOrFiltered);
                    return S_OK;
                }
                match decide(&cfg.archive, index) {
                    ItemDecision::Extract(path) => {
                        state.to_extract[i] = true;
                        path
                    }
                    ItemDecision::Filtered => {
                        state.outcome.filtered += 1;
                        mark(&mut state, Disposition::SkippedOrFiltered);
                        return S_OK;
                    }
                    ItemDecision::Unsafe => {
                        state.outcome.unsafe_count += 1;
                        mark(&mut state, Disposition::UnsafeRejected);
                        return S_OK;
                    }
                    ItemDecision::Ignore => {
                        mark(&mut state, Disposition::SkippedOrFiltered);
                        return S_OK;
                    }
                }
            }
        };
        if let Some(name) = &cfg.current_name {
            *name.lock().unwrap() = rel.clone();
        }
        let is_dir = item_property(&cfg.archive, index, prop::IS_DIR).as_bool();

        let Some(full) = resolve_destination(&cfg.extraction_root, &rel) else {
            state.outcome.unsafe_count += 1;
            mark(&mut state, Disposition::UnsafeRejected);
            return S_OK;
        };

        if is_dir {
            let mut pinned = PinnedDirectories::default();
            if let Err(error) = ensure_directory(&cfg.canonical_root, &full, &mut pinned) {
                state.outcome.has_error = true;
                state.outcome.unsafe_count += 1;
                mark(&mut state, Disposition::UnsafeRejected);
                return hr_from_win32(if error == 0 { 5 } else { error });
            }
            state.current = Some(Current { index, disk_path: full, is_dir: true, out: None });
            return S_OK;
        }

        // Keep the verified parent chain pinned until the output handle is checked; the
        // chain stays pinned for the next file of the same folder, which saves walking
        // it again for every file.
        let parent = Path::new(&full).parent().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default();
        if !state.parent.as_ref().is_some_and(|(cached, _)| unbox_core::eq_ignore_case(cached, &parent)) {
            state.parent = None;
            let mut parents = PinnedDirectories::default();
            if let Err(error) = ensure_directory(&cfg.canonical_root, &parent, &mut parents) {
                state.outcome.has_error = true;
                state.outcome.unsafe_count += 1;
                mark(&mut state, Disposition::UnsafeRejected);
                return hr_from_win32(if error == 0 { 5 } else { error });
            }
            state.parent = Some((parent, parents));
        }
        let (file, actual) = match create_output_file(&full, &cfg.canonical_root) {
            Ok(created) => created,
            Err(error) => {
                state.outcome.has_error = true;
                mark(&mut state, Disposition::Failed);
                return hr_from_win32(error);
            }
        };
        if let Some(size) = item_property(&cfg.archive, index, prop::SIZE).as_u64().filter(|s| *s >= PREALLOCATE_FROM) {
            crate::win::fs::preallocate(&file, size);
        }

        let out_state = Arc::new(Mutex::new(OutState { file: Some(file), ..Default::default() }));
        let shared = self.shared.clone();
        let progress = cfg.progress.clone();
        let total = cfg.total_bytes;
        let rel_for_progress = rel.clone();
        let out: ISequentialOutStream = OutFileStream {
            state: out_state.clone(),
            budget: cfg.budget.clone(),
            on_written: Arc::new(move |n| {
                let completed = shared.completed.fetch_add(n, Ordering::AcqRel) + n;
                if let Some(progress) = &progress {
                    progress.report(&rel_for_progress, completed, total);
                }
            }),
        }
        .into();
        state.current = Some(Current { index, disk_path: actual, is_dir: false, out: Some(out_state) });
        *stream = out.into_raw();
        S_OK
    }

    unsafe fn PrepareOperation(&self, _ask_mode: i32) -> HRESULT {
        S_OK
    }

    unsafe fn SetOperationResult(&self, result: i32) -> HRESULT {
        let mut state = self.shared.state.lock().unwrap();
        let current = state.current.take();
        let root = &self.config.extraction_root;
        let mut result = result;
        if let Some(current) = &current {
            let mut item = DeliveredItem {
                rel_disk_path: relative_to(&current.disk_path, root),
                disk_path: current.disk_path.clone(),
                is_dir: current.is_dir,
                size: 0,
                crc: 0,
                peeled: false,
            };
            if let Some(out) = &current.out {
                let mut out = out.lock().unwrap();
                // Close the handle now, whatever the engine still holds.
                if !out.close() && result == op_result::OK {
                    result = -1;
                }
                item.size = out.written;
                item.crc = std::mem::take(&mut out.crc).finalize();
                if out.write_error != 0 {
                    state.outcome.write_error = out.write_error;
                }
            }
            if result != op_result::OK && !current.is_dir {
                state.outcome.damaged.push(item.rel_disk_path.clone());
            }
            state.outcome.delivered.push(item);
            if let Some(slot) = state.disposition.get_mut(current.index as usize) {
                *slot = if result == op_result::OK { Disposition::Delivered } else { Disposition::Failed };
            }
        }
        if result != op_result::OK {
            state.outcome.has_error = true;
            match result {
                op_result::WRONG_PASSWORD => {
                    state.outcome.wrong_password = true;
                    return E_ABORT;
                }
                op_result::CRC_ERROR => state.outcome.crc_error = true,
                op_result::DATA_ERROR => state.outcome.data_error = true,
                op_result::UNSUPPORTED_METHOD => state.outcome.unsupported = true,
                _ => {}
            }
        }
        S_OK
    }
}

impl ICryptoGetTextPassword_Impl for ExtractCallback_Impl {
    unsafe fn CryptoGetTextPassword(&self, password: *mut *mut u16) -> HRESULT {
        if password.is_null() {
            return E_POINTER;
        }
        *password = std::ptr::null_mut();
        give_password(&self.config.password, password)
    }
}

impl ICryptoGetTextPassword2_Impl for ExtractCallback_Impl {
    unsafe fn CryptoGetTextPassword2(&self, defined: *mut i32, password: *mut *mut u16) -> HRESULT {
        if defined.is_null() || password.is_null() {
            return E_POINTER;
        }
        *password = std::ptr::null_mut();
        *defined = 0;
        if self.config.password.is_none() {
            return S_OK;
        }
        let hr = give_password(&self.config.password, password);
        *defined = (!(*password).is_null()) as i32;
        hr
    }
}

// ---------------------------------------------------------------------------
// Password probe: decode one encrypted item into a counting sink
// ---------------------------------------------------------------------------

/// Output read before a candidate counts as verified when the item is larger: every
/// supported cipher fails a wrong key long before that (AES / ZipCrypto check values,
/// LZMA / Deflate stream errors), and small items are fully CRC-checked.
const PROBE_LIMIT: u64 = 4 << 20;

#[derive(Default)]
struct ProbeState {
    /// The probed item is being decoded (solid streams also report skipped items).
    active: bool,
    written: u64,
    capped: bool,
    result: Option<i32>,
}

#[implement(ISequentialOutStream)]
struct ProbeSink {
    state: Arc<Mutex<ProbeState>>,
}

impl ISequentialOutStream_Impl for ProbeSink_Impl {
    unsafe fn Write(&self, _data: *const c_void, size: u32, processed: *mut u32) -> HRESULT {
        if !processed.is_null() {
            *processed = size;
        }
        if control().canceled() {
            return E_ABORT;
        }
        let mut state = self.state.lock().unwrap();
        state.written += size as u64;
        if state.written >= PROBE_LIMIT {
            state.capped = true;
            return E_ABORT;
        }
        S_OK
    }
}

#[implement(IArchiveExtractCallback, ICryptoGetTextPassword, ICryptoGetTextPassword2)]
struct ProbeCallback {
    index: u32,
    password: Vec<u16>,
    state: Arc<Mutex<ProbeState>>,
}

impl Drop for ProbeCallback {
    fn drop(&mut self) {
        self.password.iter_mut().for_each(|c| unsafe { std::ptr::write_volatile(c, 0) });
    }
}

impl IArchiveExtractCallback_Impl for ProbeCallback_Impl {
    unsafe fn SetTotal(&self, _total: u64) -> HRESULT {
        S_OK
    }
    unsafe fn SetCompleted(&self, _complete: *const u64) -> HRESULT {
        if control().canceled() {
            E_ABORT
        } else {
            S_OK
        }
    }
    unsafe fn GetStream(&self, index: u32, stream: *mut *mut c_void, ask_mode: i32) -> HRESULT {
        if stream.is_null() {
            return E_POINTER;
        }
        *stream = std::ptr::null_mut();
        let active = index == self.index && ask_mode == ask::EXTRACT;
        self.state.lock().unwrap().active = active;
        if active {
            let sink: ISequentialOutStream = ProbeSink { state: self.state.clone() }.into();
            *stream = sink.into_raw();
        }
        S_OK
    }
    unsafe fn PrepareOperation(&self, _ask_mode: i32) -> HRESULT {
        S_OK
    }
    unsafe fn SetOperationResult(&self, result: i32) -> HRESULT {
        let mut state = self.state.lock().unwrap();
        if std::mem::take(&mut state.active) {
            state.result = Some(result);
        }
        S_OK
    }
}

impl ICryptoGetTextPassword_Impl for ProbeCallback_Impl {
    unsafe fn CryptoGetTextPassword(&self, password: *mut *mut u16) -> HRESULT {
        if password.is_null() {
            return E_POINTER;
        }
        *password = alloc_bstr(&self.password);
        if (*password).is_null() {
            E_OUTOFMEMORY
        } else {
            S_OK
        }
    }
}

impl ICryptoGetTextPassword2_Impl for ProbeCallback_Impl {
    unsafe fn CryptoGetTextPassword2(&self, defined: *mut i32, password: *mut *mut u16) -> HRESULT {
        if defined.is_null() {
            return E_POINTER;
        }
        *defined = 1;
        ICryptoGetTextPassword_Impl::CryptoGetTextPassword(self, password)
    }
}

pub enum Probe {
    Correct,
    /// Not decoded; `definite` when the format itself said "wrong password" (ZIP AES
    /// and RAR5 carry a check value) rather than reporting bad data.
    Wrong {
        definite: bool,
    },
    /// The engine cannot decode this item at all (unsupported method): no verdict.
    Unknown,
}

/// Decode item `index` with `password` without writing anything to disk.
pub fn probe_password(archive: &IInArchive, index: u32, password: Vec<u16>) -> Probe {
    let state = Arc::new(Mutex::new(ProbeState::default()));
    let callback: IArchiveExtractCallback = ProbeCallback { index, password, state: state.clone() }.into();
    let hr = unsafe { archive.Extract(&index, 1, 0, callback.as_raw()) };
    drop(callback);
    let state = state.lock().unwrap();
    if state.capped {
        return Probe::Correct;
    }
    match state.result {
        Some(op_result::OK) if hr == S_OK => Probe::Correct,
        Some(op_result::UNSUPPORTED_METHOD) => Probe::Unknown,
        Some(op_result::WRONG_PASSWORD) => Probe::Wrong { definite: true },
        _ => Probe::Wrong { definite: false },
    }
}

// ---------------------------------------------------------------------------
// Test callback ("测试压缩包")
// ---------------------------------------------------------------------------

/// How many broken entries a test run names; the rest are only counted.
const TEST_NAMED: usize = 20;

#[derive(Default)]
pub struct TestOutcome {
    pub files: u32,
    pub bytes: u64,
    pub damaged: Vec<String>,
    pub damaged_count: u32,
    pub wrong_password: bool,
    pub unsupported: bool,
}

#[derive(Default)]
struct TestState {
    current: Option<u32>,
    outcome: TestOutcome,
}

/// Decodes every entry in test mode: 7-Zip checks each one's CRC (or the format's own
/// check) without anything being written.
#[implement(IArchiveExtractCallback, ICryptoGetTextPassword, ICryptoGetTextPassword2)]
pub struct TestCallback {
    archive: IInArchive,
    names: Vec<String>,
    password: Option<Arc<ArchivePassword>>,
    progress: Progress,
    total: AtomicU64,
    state: Arc<Mutex<TestState>>,
}

impl TestCallback {
    /// Test every entry of `archive`; `names` are the decoded entry paths.
    pub fn run(archive: &IInArchive, names: Vec<String>, password: Option<Arc<ArchivePassword>>) -> (HRESULT, TestOutcome) {
        let state = Arc::new(Mutex::new(TestState::default()));
        let callback: IArchiveExtractCallback = TestCallback {
            archive: archive.clone(),
            names,
            password,
            progress: Progress::new(Phase::Outer, true),
            total: AtomicU64::new(0),
            state: state.clone(),
        }
        .into();
        let hr = unsafe { archive.Extract(std::ptr::null(), u32::MAX, 1, callback.as_raw()) };
        drop(callback);
        let outcome = std::mem::take(&mut state.lock().unwrap().outcome);
        (hr, outcome)
    }

    fn name(&self, index: u32) -> String {
        self.names.get(index as usize).filter(|n| !n.is_empty()).cloned().unwrap_or_else(|| format!("#{}", index + 1))
    }
}

impl IArchiveExtractCallback_Impl for TestCallback_Impl {
    unsafe fn SetTotal(&self, total: u64) -> HRESULT {
        self.total.store(total, Ordering::Relaxed);
        S_OK
    }
    unsafe fn SetCompleted(&self, complete: *const u64) -> HRESULT {
        if !control().check() {
            return E_ABORT;
        }
        if !complete.is_null() {
            let current = self.state.lock().unwrap().current;
            let name = current.map(|i| self.name(i)).unwrap_or_default();
            self.progress.report(&name, *complete, self.total.load(Ordering::Relaxed));
        }
        S_OK
    }
    unsafe fn GetStream(&self, index: u32, stream: *mut *mut c_void, ask_mode: i32) -> HRESULT {
        if stream.is_null() {
            return E_POINTER;
        }
        *stream = std::ptr::null_mut();
        if !control().check() {
            return E_ABORT;
        }
        self.state.lock().unwrap().current = (ask_mode == ask::TEST).then_some(index);
        S_OK
    }
    unsafe fn PrepareOperation(&self, _ask_mode: i32) -> HRESULT {
        S_OK
    }
    unsafe fn SetOperationResult(&self, result: i32) -> HRESULT {
        let mut state = self.state.lock().unwrap();
        let Some(index) = state.current.take() else { return S_OK };
        if !item_property(&self.archive, index, prop::IS_DIR).as_bool() {
            state.outcome.files += 1;
            state.outcome.bytes += item_property(&self.archive, index, prop::SIZE).as_u64().unwrap_or(0);
        }
        if result != op_result::OK {
            state.outcome.damaged_count += 1;
            if state.outcome.damaged.len() < TEST_NAMED {
                let name = self.name(index);
                state.outcome.damaged.push(name);
            }
            match result {
                op_result::WRONG_PASSWORD => state.outcome.wrong_password = true,
                op_result::UNSUPPORTED_METHOD => state.outcome.unsupported = true,
                _ => {}
            }
        }
        S_OK
    }
}

impl ICryptoGetTextPassword_Impl for TestCallback_Impl {
    unsafe fn CryptoGetTextPassword(&self, password: *mut *mut u16) -> HRESULT {
        if password.is_null() {
            return E_POINTER;
        }
        *password = std::ptr::null_mut();
        give_password(&self.password, password)
    }
}

impl ICryptoGetTextPassword2_Impl for TestCallback_Impl {
    unsafe fn CryptoGetTextPassword2(&self, defined: *mut i32, password: *mut *mut u16) -> HRESULT {
        if defined.is_null() || password.is_null() {
            return E_POINTER;
        }
        *password = std::ptr::null_mut();
        *defined = 0;
        if self.password.is_none() {
            return S_OK;
        }
        let hr = give_password(&self.password, password);
        *defined = (!(*password).is_null()) as i32;
        hr
    }
}
