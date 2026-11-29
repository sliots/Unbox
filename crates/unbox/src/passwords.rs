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

pub fn load() -> PasswordBook {
    std::fs::read(path()).ok().and_then(|data| unprotect(&data)).and_then(|plain| serde_json::from_slice(&plain).ok()).unwrap_or_default()
}

pub fn save(book: &PasswordBook) -> bool {
    let path = path();
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let Ok(plain) = serde_json::to_vec(book) else { return false };
    let Some(sealed) = protect(&plain) else { return false };
    let temp = path.with_extension("dat.tmp");
    std::fs::write(&temp, sealed).is_ok() && std::fs::rename(&temp, &path).is_ok()
}

pub fn clear() -> bool {
    match std::fs::remove_file(path()) {
        Ok(()) => true,
        Err(e) => e.kind() == std::io::ErrorKind::NotFound,
    }
}

/// Count a successful use; a password the user typed is added to the book.
pub fn record(password: &str, typed: bool) {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let mut book = load();
    if book.record(password, now, typed) {
        save(&book);
    }
}
