//! Open callback: volumes and header passwords.

use super::*;

#[derive(Default)]
pub struct OpenState {
    pub opened_volumes: Vec<String>,
    pub identities: Vec<VolumeIdentity>,
}

#[implement(IArchiveOpenCallback, IArchiveOpenVolumeCallback, ICryptoGetTextPassword)]
pub struct OpenCallback {
    pub(super) first_volume: String,
    pub(super) password: Option<Arc<ArchivePassword>>,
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

impl ICryptoGetTextPassword_Impl for OpenCallback_Impl {
    unsafe fn CryptoGetTextPassword(&self, password: *mut *mut u16) -> HRESULT {
        if password.is_null() {
            return E_POINTER;
        }
        *password = std::ptr::null_mut();
        give_password(&self.password, password)
    }
}
