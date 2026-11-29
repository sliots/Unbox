//! Extract callback: safe output creation and bookkeeping.

use super::*;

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
pub(super) enum Disposition {
    Unseen,
    Delivered,
    UnsafeRejected,
    SkippedOrFiltered,
    Failed,
}

pub(super) struct Current {
    pub(super) index: u32,
    pub(super) disk_path: String,
    pub(super) is_dir: bool,
    pub(super) out: Option<Arc<Mutex<OutState>>>,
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

pub(super) struct ExtractState {
    pub(super) disposition: Vec<Disposition>,
    pub(super) to_extract: Vec<bool>,
    pub(super) outcome: ExtractOutcome,
    pub(super) current: Option<Current>,
    /// The parent chain of the last created file, kept pinned for its siblings.
    pub(super) parent: Option<(String, PinnedDirectories)>,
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
    pub(super) state: Mutex<ExtractState>,
    pub(super) completed: AtomicU64,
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
    pub(super) config: ExtractConfig,
    pub(super) shared: Arc<ExtractShared>,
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

pub(super) fn relative_to(full: &str, root: &str) -> String {
    let root = format!("{}\\", root.trim_end_matches('\\'));
    if full.len() > root.len() && unbox_core::starts_with_ignore_case(full, &root) && full.is_char_boundary(root.len()) {
        full[root.len()..].to_string()
    } else {
        full.to_string()
    }
}

/// Files at least this large get their disk space reserved up front.
pub(super) const PREALLOCATE_FROM: u64 = 1 << 20;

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
