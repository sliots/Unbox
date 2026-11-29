//! File streams: input (one file or numbered split volumes) and output, with
//! the background closer.

use super::*;

#[implement(IInStream, IStreamGetSize)]
pub struct InFileStream {
    pub(super) file: Mutex<File>,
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
    pub(super) parts: Vec<(File, u64)>, // (volume, offset of its first byte)
    pub(super) total: u64,
    pub(super) position: Mutex<u64>,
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
pub(super) const OUT_BUFFER: usize = 256 << 10;

#[derive(Default)]
pub struct OutState {
    pub(super) file: Option<File>,
    pub(super) buffer: Vec<u8>,
    pub(super) crc: crc32fast::Hasher,
    pub(super) written: u64,
    pub(super) write_error: u32,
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
    pub(super) fn close(&mut self) -> bool {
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
pub(super) struct OutFileStream {
    pub(super) state: Arc<Mutex<OutState>>,
    pub(super) budget: Arc<OutputBudget>,
    pub(super) on_written: Arc<dyn Fn(u64) + Send + Sync>,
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
