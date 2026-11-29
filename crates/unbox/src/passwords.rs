//! The password book on disk: `%LOCALAPPDATA%\UnzipProxy\passwords.dat`, encrypted for
//! the current Windows user with DPAPI, so another account (or a copied file) cannot
//! read it.

use std::path::PathBuf;
use unbox_core::passbook::PasswordBook;
use windows_sys::Win32::Foundation::LocalFree;
use windows_sys::Win32::Security::Cryptography::{CryptProtectData, CryptUnprotectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB};

fn path() -> PathBuf {
    crate::app::settings_path().with_file_name("passwords.dat")
}

fn blob(data: &[u8]) -> CRYPT_INTEGER_BLOB {
    CRYPT_INTEGER_BLOB { cbData: data.len() as u32, pbData: data.as_ptr() as *mut u8 }
}

fn take(out: CRYPT_INTEGER_BLOB) -> Vec<u8> {
    let bytes = unsafe { std::slice::from_raw_parts(out.pbData, out.cbData as usize) }.to_vec();
    unsafe {
        LocalFree(out.pbData as _);
    }
    bytes
}

fn protect(data: &[u8]) -> Option<Vec<u8>> {
    let mut out = CRYPT_INTEGER_BLOB { cbData: 0, pbData: std::ptr::null_mut() };
    let ok = unsafe {
        CryptProtectData(
            &blob(data),
            std::ptr::null(),
            std::ptr::null(),
            std::ptr::null(),
            std::ptr::null(),
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut out,
        )
    };
    (ok != 0).then(|| take(out))
}

fn unprotect(data: &[u8]) -> Option<Vec<u8>> {
    let mut out = CRYPT_INTEGER_BLOB { cbData: 0, pbData: std::ptr::null_mut() };
    let ok = unsafe {
        CryptUnprotectData(
            &blob(data),
            std::ptr::null_mut(),
            std::ptr::null(),
            std::ptr::null(),
            std::ptr::null(),
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut out,
        )
    };
    (ok != 0).then(|| take(out))
}

/// The book on disk. `None` when the file exists but cannot be read (damaged, or the
/// user's DPAPI key is unavailable): it must then not be overwritten with an empty book.
pub fn load() -> Option<PasswordBook> {
    match std::fs::read(path()) {
        Ok(data) => unprotect(&data).and_then(|plain| serde_json::from_slice(&plain).ok()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Some(PasswordBook::default()),
        Err(_) => None,
    }
}

fn save(book: &PasswordBook) -> bool {
    let path = path();
    let Ok(plain) = serde_json::to_vec(book) else { return false };
    let Some(sealed) = protect(&plain) else { return false };
    let temp = path.with_extension("dat.tmp");
    std::fs::write(&temp, sealed).is_ok() && std::fs::rename(&temp, &path).is_ok()
}

/// Exclusive access to the book across Unbox processes (workers, the book window, the
/// command line): an open handle to `passwords.lock` that shares nothing. Released on drop.
fn lock() -> Option<std::fs::File> {
    use std::os::windows::fs::OpenOptionsExt;
    let path = path().with_extension("lock");
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    for _ in 0..100 {
        match std::fs::OpenOptions::new().read(true).write(true).create(true).truncate(false).share_mode(0).open(&path) {
            Ok(file) => return Some(file),
            Err(_) => std::thread::sleep(std::time::Duration::from_millis(30)),
        }
    }
    None
}

/// Change the book on disk: read the current book, apply `change`, save when it returns
/// `true`, all under the lock so concurrent changes are not lost. Returns the book after
/// the change, or `None` (nothing written) when the book cannot be read or saved.
pub fn update(change: impl FnOnce(&mut PasswordBook) -> bool) -> Option<PasswordBook> {
    let _lock = lock()?;
    let mut book = load()?;
    if change(&mut book) && !save(&book) {
        return None;
    }
    Some(book)
}

pub fn clear() -> bool {
    let Some(_lock) = lock() else { return false };
    match std::fs::remove_file(path()) {
        Ok(()) => true,
        Err(e) => e.kind() == std::io::ErrorKind::NotFound,
    }
}

/// Count a successful use; a password the user typed is added to the book.
pub fn record(password: &str, typed: bool) {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let _ = update(|book| book.record(password, now, typed));
}
