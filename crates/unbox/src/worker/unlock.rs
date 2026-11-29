//! Passwords: opening with header passwords, settling the password before
//! extraction, and the password book.

use super::*;
use unbox_core::password::{is_stored_method, STORED_GUESS_LIMIT};

/// Guesses for an inner archive: the outer password first, it is the likeliest.
pub(super) fn password_guesses(outer: &ArchivePassword, guesses: &[String]) -> Vec<String> {
    let mut all: Vec<String> = outer.current_text().into_iter().collect();
    for g in guesses {
        if !all.contains(g) {
            all.push(g.clone());
        }
    }
    all
}

pub(super) enum OpenFailure {
    Canceled,
    /// The user left this (inner) archive as it is.
    Skipped,
    Unrecognized,
}

pub(super) struct Opened {
    pub(super) archive: IInArchive,
    pub(super) handler: String,
    pub(super) callback: IArchiveOpenCallback,
    pub(super) state: Arc<Mutex<OpenState>>,
}

/// Open the archive. When opening needs a password (encrypted headers), a wrong guess
/// or answer makes the open fail; the next guess is tried, then the user is asked again
/// until the archive opens or the task is canceled.
#[allow(clippy::too_many_arguments)]
pub(super) fn open_with_password(
    lib: &SevenZip,
    stream: &IInStream,
    path: &str,
    ext: &str,
    code_page: u32,
    hints: &[String],
    require_hint: bool,
    password: Option<&Arc<ArchivePassword>>,
) -> Result<Opened, OpenFailure> {
    loop {
        if let Some(p) = password {
            p.begin_attempt();
        }
        let (callback, state) = OpenCallback::create(path, password.cloned());
        // Once a handler asks for a password the format is known: no other handler is tried.
        let stop = || control().canceled() || password.is_some_and(|p| p.asked());
        if let Some((archive, handler)) = lib.open(stream, ext, &callback, code_page, hints, require_hint, &stop) {
            return Ok(Opened { archive, handler, callback, state });
        }
        if control().canceled() {
            return Err(OpenFailure::Canceled);
        }
        match password {
            Some(p) if p.skipped() => return Err(OpenFailure::Skipped),
            // Encrypted headers that do not decode: a wrong password or damaged data.
            Some(p) if p.asked() => p.reject(false),
            _ => return Err(OpenFailure::Unrecognized),
        }
    }
}

pub(super) enum Verified {
    Yes,
    Canceled,
    /// The user left this (inner) archive as it is.
    Skipped,
}

/// How many encrypted items a password typed by the user is tried on before it is
/// called wrong: a damaged item must not make a right password look wrong.
pub(super) const PROBE_ITEMS: usize = 3;

/// Settle the password before extraction by decoding encrypted items: guesses are
/// tried silently, then the user is asked until a password decodes one.
pub(super) fn verify_password(archive: &IInArchive, count: u32, password: &ArchivePassword) -> Verified {
    if password.has_current() {
        return Verified::Yes; // The encrypted headers already proved it.
    }
    // The cheapest items to decode: the first ones of a solid stream, else the smallest.
    let mut solid = PropVariant::default();
    unsafe {
        let _ = archive.GetArchiveProperty(prop::SOLID, &mut solid);
    }
    let solid = solid.as_bool();
    // (sort key, index, size, stored): stored items are decoded whole, see `probe_password`.
    let mut candidates: Vec<(u64, u32, Option<u64>, bool)> = Vec::new();
    for index in 0..count {
        if !item_property(archive, index, prop::ENCRYPTED).as_bool() || item_property(archive, index, prop::IS_DIR).as_bool() {
            continue;
        }
        let size = item_property(archive, index, prop::SIZE).as_u64();
        if size == Some(0) {
            continue;
        }
        let stored = item_property(archive, index, prop::METHOD).as_string().is_some_and(|m| is_stored_method(&m));
        candidates.push((if solid { index as u64 } else { size.unwrap_or(u64::MAX) }, index, size, stored));
    }
    candidates.sort_unstable();
    if solid {
        // Items of one solid block share a fate; a later block is a second opinion.
        candidates.truncate(1);
    }
    candidates.truncate(PROBE_ITEMS);
    if candidates.is_empty() {
        // Nothing to verify against: a password, if any, comes from the user only.
        password.drop_guesses();
        return Verified::Yes;
    }
    // Guesses are checked on the cheapest item only. A stored item proves a key only once
    // it is decoded to the end, so when that is large the guesses are not worth the time:
    // the user is asked instead of a wrong guess being taken for the password.
    let (_, _, first_size, first_stored) = candidates[0];
    if first_stored && first_size.is_none_or(|s| s > STORED_GUESS_LIMIT) {
        password.drop_guesses();
    }
    loop {
        let Some(candidate) = password.get() else {
            return if password.skipped() { Verified::Skipped } else { Verified::Canceled };
        };
        let tries = if password.current_from_user() { candidates.len() } else { 1 };
        let mut definite = false;
        let mut correct = false;
        for &(_, index, _, stored) in candidates.iter().take(tries) {
            match probe_password(archive, index, candidate.clone(), stored) {
                Probe::Correct | Probe::Unknown => {
                    correct = true;
                    break;
                }
                Probe::Wrong { definite: d } => {
                    definite |= d;
                    if d {
                        break;
                    }
                }
            }
        }
        let mut candidate = candidate;
        candidate.iter_mut().for_each(|c| unsafe { std::ptr::write_volatile(c, 0) });
        if correct {
            return Verified::Yes;
        }
        if control().canceled() {
            return Verified::Canceled;
        }
        password.reject(definite);
    }
}

/// Count the password that opened an archive in the password book (adding it when the
/// user typed it; name guesses stay out).
pub(super) fn remember_password(password: &ArchivePassword) {
    if let Some(text) = password.current_text() {
        crate::passwords::record(&text, password.current_from_user());
    }
}
