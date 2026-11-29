//! Pipe: one decoded stream handed from one extraction to the next in memory
//! (the TAR inside a .tar.gz never touches the disk).

use super::*;

/// Decoded bytes the producer may run ahead of the consumer.
pub(super) const PIPE_CAPACITY: usize = 32 << 20;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ReaderState {
    Reading,
    /// The consumer has all it needs; the rest of the stream is discarded.
    Done,
    Failed,
}

pub(super) struct PipeState {
    pub(super) chunks: std::collections::VecDeque<Vec<u8>>,
    pub(super) head: usize,
    pub(super) queued: usize,
    /// `Some(true)`: the stream ended normally; `Some(false)`: the producer failed.
    pub(super) writer: Option<bool>,
    pub(super) reader: ReaderState,
}

pub struct Pipe {
    pub(super) state: Mutex<PipeState>,
    pub(super) changed: std::sync::Condvar,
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
    pub(super) pipe: Arc<Pipe>,
    pub(super) prefix: Mutex<(Vec<u8>, usize)>,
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
pub(super) struct PipeWriter {
    pub(super) pipe: Arc<Pipe>,
    pub(super) budget: Arc<OutputBudget>,
    pub(super) on_written: Arc<dyn Fn(u64) + Send + Sync>,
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
    pub(super) result: Mutex<Option<i32>>,
    pub(super) pushed: AtomicU64,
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
    pub(super) pipe: Arc<Pipe>,
    pub(super) budget: Arc<OutputBudget>,
    pub(super) progress: Arc<Progress>,
    pub(super) current_name: Arc<Mutex<String>>,
    pub(super) total: u64,
    pub(super) shared: Arc<StreamShared>,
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
