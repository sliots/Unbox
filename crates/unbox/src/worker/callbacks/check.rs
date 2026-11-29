//! Test callback ("测试压缩包"): decode everything, write nothing.

use super::*;

/// How many broken entries a test run names; the rest are only counted.
pub(super) const TEST_NAMED: usize = 20;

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
pub(super) struct TestState {
    pub(super) current: Option<u32>,
    pub(super) outcome: TestOutcome,
}

/// Decodes every entry in test mode: 7-Zip checks each one's CRC (or the format's own
/// check) without anything being written.
#[implement(IArchiveExtractCallback, ICryptoGetTextPassword, ICryptoGetTextPassword2)]
pub struct TestCallback {
    pub(super) archive: IInArchive,
    pub(super) names: Vec<String>,
    pub(super) password: Option<Arc<ArchivePassword>>,
    pub(super) progress: Progress,
    pub(super) total: AtomicU64,
    pub(super) state: Arc<Mutex<TestState>>,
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
