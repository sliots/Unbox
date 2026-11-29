//! The extraction worker: a child process that hosts 7z.dll, writes into the staging
//! directory, and reports progress and a delivery manifest to the UI process.

mod callbacks;
mod compress;
mod control;
mod sevenzip;

pub use compress::CompressList;

use crate::win::fs::{ensure_directory, resolve_canonical_directory, PinnedDirectories};
use crate::win::{default_archive_code_page, disk_free, WinCodePages};
use callbacks::*;
use control::{control, ArchivePassword};
use sevenzip::*;
use std::ffi::OsString;
use std::path::Path;
use std::sync::{Arc, Mutex};
use unbox_core::budget::{default_budget, parse_budget, OutputBudget};
use unbox_core::catalog::{classify, default_stream_name, ArchiveKind};
use unbox_core::decode::{candidate_code_pages, code_page_label, decode_one, utf8_validity};
use unbox_core::ipc::*;
use unbox_core::manifest::{Manifest, ManifestItem};
use unbox_core::raw_names::{is_tar_header, looks_like_tar, looks_like_zip, read_raw_names, sniff_archive};
use unbox_core::sanitize::{has_illegal_chars, is_mac_auxiliary, is_safe_relative_syntax, normalize_separators, sanitize_relative_path};
use windows_core::Interface;

const OUTER_TMP: &str = ".unbox_outer_tmp";
/// How many archive-in-archive layers are unpacked after the outer one.
const MAX_PEELED_LAYERS: u32 = 4;

/// Guesses for an inner archive: the outer password first, it is the likeliest.
fn password_guesses(outer: &ArchivePassword, guesses: &[String]) -> Vec<String> {
    let mut all: Vec<String> = outer.current_text().into_iter().collect();
    for g in guesses {
        if !all.contains(g) {
            all.push(g.clone());
        }
    }
    all
}

#[derive(Default)]
struct Args {
    archive: String,
    staging: String,
    dll: String,
    manifest: String,
    code_page: u32,
    budget: u64,
    inner_budget: u64,
    managed: bool,
    /// List the entries and extract only the ones the user picks.
    preview: bool,
    /// Only check the archive: decode everything, write nothing.
    test: bool,
}

fn error(message: impl Into<String>, reason: Option<&str>) {
    control().send(&WorkerEvent::Error { message: message.into(), error_reason: reason.map(str::to_string) });
}

fn parse_args(args: &[OsString]) -> Result<Args, ()> {
    let mut out = Args::default();
    let mut iter = args.iter().map(|a| a.to_string_lossy().into_owned());
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--archive" => out.archive = iter.next().unwrap_or_default(),
            "--staging" => out.staging = iter.next().unwrap_or_default(),
            "--dll" => out.dll = iter.next().unwrap_or_default(),
            "--manifest" => out.manifest = iter.next().unwrap_or_default(),
            "--cp" => out.code_page = iter.next().and_then(|v| v.parse().ok()).unwrap_or(0),
            "--managed" => out.managed = true,
            "--preview" => out.preview = true,
            "--test" => out.test = true,
            "--max-output-bytes" | "--max-inner-output-bytes" => {
                let value = iter.next().and_then(|v| parse_budget(&v)).ok_or(())?;
                if arg == "--max-output-bytes" {
                    out.budget = value;
                } else {
                    out.inner_budget = value;
                }
            }
            _ => {}
        }
    }
    Ok(out)
}

fn has_disk_space(dir: &str, minimum: u64) -> bool {
    minimum == 0 || disk_free(Path::new(dir)).is_some_and(|free| free >= minimum)
}

fn is_disk_full(hr: windows::core::HRESULT, write_error: u32) -> bool {
    const FULL: [u32; 2] = [112, 39]; // ERROR_DISK_FULL, ERROR_HANDLE_DISK_FULL
    FULL.contains(&write_error) || FULL.iter().any(|c| hr == hr_from_win32(*c))
}

// ---------------------------------------------------------------------------
// Item plan: decoded names, filters and skip decisions
// ---------------------------------------------------------------------------

#[derive(Default)]
struct ItemPlan {
    target_paths: Vec<String>,
    to_extract: Vec<bool>,
    illegal: Vec<u32>,
    policy_filtered: u32,
    declared_unicode: u32,
    legacy_names: u32,
    undecodable: u32,
    all_sizes_known: bool,
    declared_bytes: u64,
    unsafe_items: u32,
}

fn build_item_plan(archive: &IInArchive, count: u32, archive_path: &str, cp: u32, is_tar: bool, strict: bool) -> ItemPlan {
    let mut plan = ItemPlan {
        target_paths: vec![String::new(); count as usize],
        to_extract: vec![false; count as usize],
        all_sizes_known: true,
        ..Default::default()
    };
    // Raw name bytes take precedence over the engine's decoding; a count mismatch
    // means the indexes cannot be trusted, so the raw names are dropped.
    let raw = read_raw_names(Path::new(archive_path)).filter(|names| names.len() == count as usize);

    for index in 0..count {
        let i = index as usize;
        let engine_name = item_property(archive, index, prop::PATH).as_string().unwrap_or_default();
        let mut path = match raw.as_ref().map(|r| &r[i]).filter(|r| !r.raw.is_empty()) {
            Some(entry) => {
                let decoded = decode_one(&WinCodePages, &entry.raw, entry.declared_utf8, cp, strict);
                if entry.declared_utf8 {
                    plan.declared_unicode += 1;
                } else if utf8_validity(&entry.raw).1 {
                    plan.legacy_names += 1;
                }
                if decoded.ambiguous || decoded.undecodable {
                    plan.undecodable += 1;
                }
                decoded.name
            }
            None => engine_name,
        };
        if path.is_empty() && count == 1 {
            let leaf = Path::new(archive_path).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            path = default_stream_name(&classify(&leaf), &leaf);
        }

        if is_unsafe_item(archive, index, &path) {
            plan.unsafe_items += 1;
            continue;
        }
        path = normalize_separators(&path);

        let size = item_property(archive, index, prop::SIZE).as_u64();
        let is_dir = item_property(archive, index, prop::IS_DIR).as_bool();

        if is_tar {
            path = strip_dot_segments(&path);
            if path.is_empty() {
                if !is_dir {
                    plan.unsafe_items += 1;
                }
                continue; // An explicit "./" directory is the existing root.
            }
        }

        if is_mac_auxiliary(&path) {
            plan.policy_filtered += 1;
            plan.target_paths[i] = path;
            continue;
        }
        if has_illegal_chars(&path) {
            plan.illegal.push(index);
        }
        plan.target_paths[i] = path;
        plan.to_extract[i] = true;
        if !is_dir {
            match size {
                Some(size) if size <= u64::MAX - plan.declared_bytes => plan.declared_bytes += size,
                _ => plan.all_sizes_known = false,
            }
        }
    }
    plan
}

/// Links, alternate streams and paths that are not plain relative names.
fn is_unsafe_item(archive: &IInArchive, index: u32, path: &str) -> bool {
    let present = |id| item_property(archive, index, id).is_present();
    !is_safe_relative_syntax(path)
        || present(prop::SYM_LINK)
        || present(prop::NT_REPARSE)
        || present(prop::HARD_LINK)
        || present(prop::COPY_LINK)
        || present(prop::IS_ALT_STREAM)
}

/// TAR names often start with `./`; those segments name the root itself.
fn strip_dot_segments(path: &str) -> String {
    path.split('\\').filter(|s| !s.is_empty() && *s != ".").collect::<Vec<_>>().join("\\")
}

/// The decision for one entry of a TAR read as a stream, made when the entry arrives
/// (same rules as `build_item_plan`; illegal names are renamed, as for inner archives).
fn decide_streamed(archive: &IInArchive, index: u32) -> ItemDecision {
    let path = item_property(archive, index, prop::PATH).as_string().unwrap_or_default();
    if is_unsafe_item(archive, index, &path) {
        return ItemDecision::Unsafe;
    }
    let path = strip_dot_segments(&normalize_separators(&path));
    if path.is_empty() {
        let is_dir = item_property(archive, index, prop::IS_DIR).as_bool();
        return if is_dir { ItemDecision::Ignore } else { ItemDecision::Unsafe };
    }
    if is_mac_auxiliary(&path) {
        return ItemDecision::Filtered;
    }
    ItemDecision::Extract(if has_illegal_chars(&path) { sanitize_relative_path(&path) } else { path })
}

fn encoding_options(preferred: u32, archive_path: &str) -> Vec<EncodingOption> {
    let raw = read_raw_names(Path::new(archive_path)).unwrap_or_default();
    candidate_code_pages(preferred)
        .into_iter()
        .map(|cp| {
            let samples = raw
                .iter()
                .filter(|e| !e.declared_utf8 && !e.raw.is_empty())
                .filter(|e| matches!(utf8_validity(&e.raw), (true, true)))
                .map(|e| unbox_core::decode::CodePages::decode(&WinCodePages, &e.raw, cp).0)
                .filter(|s| !s.is_empty())
                .take(3)
                .collect();
            EncodingOption { cp, label: code_page_label(cp), samples }
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Passwords
// ---------------------------------------------------------------------------

enum OpenFailure {
    Canceled,
    /// The user left this (inner) archive as it is.
    Skipped,
    Unrecognized,
}

struct Opened {
    archive: IInArchive,
    handler: String,
    callback: IArchiveOpenCallback,
    state: Arc<Mutex<OpenState>>,
}

/// Open the archive. When opening needs a password (encrypted headers), a wrong guess
/// or answer makes the open fail; the next guess is tried, then the user is asked again
/// until the archive opens or the task is canceled.
#[allow(clippy::too_many_arguments)]
fn open_with_password(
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

enum Verified {
    Yes,
    Canceled,
    /// The user left this (inner) archive as it is.
    Skipped,
}

/// How many encrypted items a password typed by the user is tried on before it is
/// called wrong: a damaged item must not make a right password look wrong.
const PROBE_ITEMS: usize = 3;

/// Settle the password before extraction by decoding encrypted items: guesses are
/// tried silently, then the user is asked until a password decodes one.
fn verify_password(archive: &IInArchive, count: u32, password: &ArchivePassword) -> Verified {
    if password.has_current() {
        return Verified::Yes; // The encrypted headers already proved it.
    }
    // The cheapest items to decode: the first ones of a solid stream, else the smallest.
    let mut solid = PropVariant::default();
    unsafe {
        let _ = archive.GetArchiveProperty(prop::SOLID, &mut solid);
    }
    let solid = solid.as_bool();
    let mut candidates: Vec<(u64, u32)> = Vec::new();
    for index in 0..count {
        if !item_property(archive, index, prop::ENCRYPTED).as_bool() || item_property(archive, index, prop::IS_DIR).as_bool() {
            continue;
        }
        let size = item_property(archive, index, prop::SIZE).as_u64();
        if size == Some(0) {
            continue;
        }
        candidates.push((if solid { index as u64 } else { size.unwrap_or(u64::MAX) }, index));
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
    loop {
        let Some(candidate) = password.get() else {
            return if password.skipped() { Verified::Skipped } else { Verified::Canceled };
        };
        let tries = if password.current_from_user() { candidates.len() } else { 1 };
        let mut definite = false;
        let mut correct = false;
        for &(_, index) in candidates.iter().take(tries) {
            match probe_password(archive, index, candidate.clone()) {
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

// ---------------------------------------------------------------------------
// Inner expansion (compound TAR / split payloads)
// ---------------------------------------------------------------------------

#[derive(PartialEq, Eq)]
enum InnerKind {
    /// Not an archive, or the user left it as it is.
    NotApplicable,
    Success,
    Failed,
    Canceled,
}

struct InnerResult {
    kind: InnerKind,
    delivery_root: String,
    reason: String,
    items: Vec<DeliveredItem>,
    limit: u64,
    written: u64,
    size_known: bool,
    total_items: u32,
    policy_filtered: u32,
    unsafe_items: u32,
    missing: u32,
    completed: u64,
    /// The password that opened this archive, if it needed one.
    password: Option<Arc<ArchivePassword>>,
    /// Failed on damaged data, with what was decoded kept in `delivery_root`.
    salvage: bool,
    damaged: Vec<String>,
}

impl InnerResult {
    fn new(kind: InnerKind, reason: &str) -> Self {
        InnerResult {
            kind,
            delivery_root: String::new(),
            reason: reason.into(),
            items: Vec::new(),
            limit: 0,
            written: 0,
            size_known: true,
            total_items: 0,
            policy_filtered: 0,
            unsafe_items: 0,
            missing: 0,
            completed: 0,
            password: None,
            salvage: false,
            damaged: Vec::new(),
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn expand_inner(
    lib: &SevenZip,
    staging: &str,
    payload: &str,
    cp: u32,
    require_tar: bool,
    strict: bool,
    explicit_budget: u64,
    guesses: Vec<String>,
    layer: u32,
) -> InnerResult {
    let payload_path = Path::new(payload);
    let is_tar = looks_like_tar(payload_path);
    let is_zip = looks_like_zip(payload_path);
    let ext = payload_path.extension().map(|e| format!(".{}", e.to_string_lossy().to_lowercase())).unwrap_or_default();

    if require_tar && !is_tar {
        return InnerResult::new(InnerKind::Failed, "inner_not_tar");
    }
    let sniffed = sniff_archive(payload_path);
    if !is_tar && !is_zip && sniffed.is_none() && ![".7z", ".rar", ".zip", ".tar", ".iso"].contains(&ext.as_str()) {
        return InnerResult::new(InnerKind::NotApplicable, "");
    }
    let Some(stream) = InFileStream::open(payload, false) else {
        return InnerResult::new(InnerKind::Failed, "cannot_open_inner_stream");
    };
    let password = (!require_tar).then(|| Arc::new(ArchivePassword::with_guesses(guesses).for_inner_archive()));
    let hints: Vec<String> = if require_tar { vec!["tar".into()] } else { sniffed.map(|h| vec![h.to_string()]).unwrap_or_default() };
    let opened = open_with_password(lib, &stream, payload, &ext, cp, &hints, require_tar, password.as_ref());
    let (archive, open_cb) = match opened {
        Ok(opened) => (opened.archive, opened.callback),
        Err(OpenFailure::Canceled) => return InnerResult::new(InnerKind::Canceled, ""),
        Err(OpenFailure::Skipped) => return InnerResult::new(InnerKind::NotApplicable, ""),
        Err(OpenFailure::Unrecognized) => return InnerResult::new(InnerKind::Failed, "unrecognized_or_corrupted_inner_archive"),
    };
    let mut count = 0u32;
    if has_archive_errors(&archive) || unsafe { archive.GetNumberOfItems(&mut count) }.is_err() {
        unsafe {
            let _ = archive.Close();
        }
        return InnerResult::new(InnerKind::Failed, "corrupted_inner_archive");
    }
    if let Some(password) = &password {
        let kind = match verify_password(&archive, count, password) {
            Verified::Yes => None,
            Verified::Canceled => Some(InnerKind::Canceled),
            Verified::Skipped => Some(InnerKind::NotApplicable),
        };
        if let Some(kind) = kind {
            unsafe {
                let _ = archive.Close();
            }
            return InnerResult::new(kind, "");
        }
    }

    // Isolated delivery root committed only after the inner archive fully succeeds.
    let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    let deliver_name = format!(".unbox_deliver_{}_{stamp}", std::process::id());
    let deliver_dir = format!("{}\\{deliver_name}", staging.trim_end_matches('\\'));
    let close = |archive: &IInArchive| unsafe {
        let _ = archive.Close();
    };
    if std::fs::create_dir(&deliver_dir).is_err() {
        close(&archive);
        return InnerResult::new(InnerKind::Failed, "cannot_create_inner_delivery_root");
    }
    let Some(canonical) = resolve_canonical_directory(&deliver_dir) else {
        let _ = std::fs::remove_dir_all(&deliver_dir);
        close(&archive);
        return InnerResult::new(InnerKind::Failed, "cannot_resolve_inner_delivery_root");
    };

    let mut plan = build_item_plan(&archive, count, payload, cp, is_tar, strict);
    // Inner illegal names are batch-renamed without asking again.
    for &index in &plan.illegal {
        plan.target_paths[index as usize] = sanitize_relative_path(&plan.target_paths[index as usize]);
    }
    let limit = if explicit_budget != 0 { explicit_budget } else { default_budget(plan.declared_bytes, 128 << 20) };
    if !has_disk_space(&deliver_dir, plan.declared_bytes.max(explicit_budget)) {
        close(&archive);
        let _ = std::fs::remove_dir_all(&deliver_dir);
        return InnerResult::new(InnerKind::Failed, "insufficient_disk_space");
    }
    let budget = Arc::new(OutputBudget::new(limit));
    let (callback, shared) = ExtractCallback::create(ExtractConfig {
        archive: archive.clone(),
        extraction_root: deliver_dir.clone(),
        canonical_root: canonical,
        items: ItemSource::Planned { target_paths: plan.target_paths.clone(), to_extract: plan.to_extract.clone() },
        total_bytes: plan.declared_bytes,
        progress: Some(Arc::new(Progress::new(Phase::Inner, plan.all_sizes_known).at_layer(layer))),
        current_name: None,
        password: password.clone(),
        budget: budget.clone(),
    });
    let hr = unsafe { archive.Extract(std::ptr::null(), u32::MAX, 0, callback.as_raw()) };
    let outcome = shared.finish();
    drop(callback);
    close(&archive);
    drop(archive);
    drop(open_cb);
    drop(stream);

    let reason = if budget.exceeded() {
        "output_budget_exceeded"
    } else if is_disk_full(hr, outcome.write_error) {
        "insufficient_disk_space"
    } else if outcome.wrong_password {
        "wrong_password"
    } else if outcome.crc_error {
        "crc_error"
    } else if outcome.data_error {
        "data_error"
    } else if outcome.unsupported {
        "unsupported_method"
    } else if outcome.write_error != 0 || outcome.has_error {
        "extract_error"
    } else if hr != S_OK {
        "corrupted_inner_archive"
    } else {
        ""
    };

    let mut result = InnerResult::new(InnerKind::Success, reason);
    result.total_items = count;
    result.policy_filtered = plan.policy_filtered;
    result.unsafe_items = plan.unsafe_items + outcome.unsafe_count;
    result.limit = budget.limit();
    result.written = budget.used();
    result.size_known = plan.all_sizes_known;
    result.missing = outcome.missing;
    result.completed = outcome.completed_bytes;

    if control().canceled() {
        let _ = std::fs::remove_dir_all(&deliver_dir);
        result.kind = InnerKind::Canceled;
    } else if !reason.is_empty() {
        let _ = std::fs::remove_dir_all(&deliver_dir);
        result.kind = InnerKind::Failed;
    } else {
        result.items = outcome.delivered;
        result.delivery_root = deliver_name;
        result.password = password;
    }
    result
}

/// Lets COM objects of the TAR reader move to the thread that drives it (the process
/// is in the multithreaded apartment).
struct Movable<T>(T);
unsafe impl<T> Send for Movable<T> {}

enum Consumed {
    NotTar,
    Failed,
    Done { hr: windows::core::HRESULT, outcome: ExtractOutcome, damaged_archive: bool },
}

/// Read the TAR arriving through `pipe` and extract it below `root`.
fn consume_tar(
    tar: Movable<IInArchive>,
    pipe: Arc<Pipe>,
    root: String,
    canonical: String,
    current: Arc<Mutex<String>>,
    budget: Arc<OutputBudget>,
) -> Consumed {
    let _com = ComApartment::init();
    let tar = tar.0;
    let mut head = vec![0u8; 512];
    let Ok(got) = pipe.pull_exact(&mut head) else {
        pipe.close_reader(true);
        return Consumed::Failed;
    };
    head.truncate(got);
    if !is_tar_header(&head) {
        pipe.close_reader(true);
        return Consumed::NotTar;
    }
    let input = PipeReader::create(pipe.clone(), head);
    let opened = tar.cast::<IArchiveOpenSeq>().is_ok_and(|seq| unsafe { seq.OpenSeq(input.as_raw()) } == S_OK);
    if !opened {
        pipe.close_reader(true);
        return Consumed::Failed;
    }
    let (callback, shared) = ExtractCallback::create(ExtractConfig {
        archive: tar.clone(),
        extraction_root: root,
        canonical_root: canonical,
        items: ItemSource::Streamed(Box::new(decide_streamed)),
        total_bytes: 0,
        progress: None,
        current_name: Some(current),
        password: None,
        budget: budget.clone(),
    });
    let hr = unsafe { tar.Extract(std::ptr::null(), u32::MAX, 0, callback.as_raw()) };
    let outcome = shared.finish();
    let damaged_archive = has_archive_errors(&tar);
    drop(callback);
    unsafe {
        let _ = tar.Close();
    }
    let failed = hr != S_OK || outcome.has_error || damaged_archive || budget.exceeded();
    pipe.close_reader(failed);
    Consumed::Done { hr, outcome, damaged_archive }
}

/// Extract a compressed TAR in one pass: the decompressor (this thread) feeds the TAR
/// reader (a second thread) through an in-memory pipe. Returns the outer result as
/// `Extract` would and the TAR result as `expand_inner` would.
#[allow(clippy::too_many_arguments)]
fn stream_compound_tar(
    lib: &SevenZip,
    outer: &IInArchive,
    staging: &str,
    plan: &ItemPlan,
    cp: u32,
    _strict: bool,
    budget: Arc<OutputBudget>,
    inner_limit: u64,
) -> (windows::core::HRESULT, ExtractOutcome, InnerResult) {
    let clean = ExtractOutcome::default;
    let Some(tar) = lib.by_name("tar").and_then(|f| lib.create_configured_reader(&f.class_id, cp)) else {
        return (S_OK, clean(), InnerResult::new(InnerKind::Failed, "inner_not_tar"));
    };
    let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    let deliver_name = format!(".unbox_deliver_{}_{stamp}", std::process::id());
    let deliver_dir = format!("{}\\{deliver_name}", staging.trim_end_matches('\\'));
    if std::fs::create_dir(&deliver_dir).is_err() {
        return (S_OK, clean(), InnerResult::new(InnerKind::Failed, "cannot_create_inner_delivery_root"));
    }
    let Some(canonical) = resolve_canonical_directory(&deliver_dir) else {
        let _ = std::fs::remove_dir_all(&deliver_dir);
        return (S_OK, clean(), InnerResult::new(InnerKind::Failed, "cannot_resolve_inner_delivery_root"));
    };

    let pipe = Pipe::new();
    let current = Arc::new(Mutex::new(String::new()));
    let inner_budget = Arc::new(OutputBudget::new(inner_limit));
    let consumer = {
        let (tar, pipe, root, current, budget) = (Movable(tar), pipe.clone(), deliver_dir.clone(), current.clone(), inner_budget.clone());
        std::thread::spawn(move || Movable(consume_tar(tar, pipe, root, canonical, current, budget)))
    };
    let progress = Arc::new(Progress::new(Phase::Outer, plan.all_sizes_known));
    let (callback, shared) = StreamCallback::create(pipe.clone(), budget, progress, current, plan.declared_bytes);
    let mut hr = unsafe { outer.Extract(std::ptr::null(), u32::MAX, 0, callback.as_raw()) };
    pipe.close_writer(hr == S_OK && !shared.decoder_failed());
    drop(callback);
    let consumed = consumer.join().map(|c| c.0).unwrap_or(Consumed::Failed);
    let mut outer_outcome = shared.outcome();

    let mut result = InnerResult::new(InnerKind::Failed, "");
    result.limit = inner_budget.limit();
    result.written = inner_budget.used();
    result.size_known = plan.all_sizes_known;
    let consumer_failed = !matches!(&consumed, Consumed::Done { hr, outcome, damaged_archive }
        if *hr == S_OK && !outcome.has_error && !damaged_archive)
        || inner_budget.exceeded();
    if consumer_failed && !shared.decoder_failed() {
        // The decompressor only stopped because the TAR reader did: the TAR is at fault.
        outer_outcome = ExtractOutcome { completed_bytes: outer_outcome.completed_bytes, ..Default::default() };
        hr = S_OK;
    }
    let outer_failed = hr != S_OK || outer_outcome.has_error || outer_outcome.missing > 0;
    let outer_damaged = outer_outcome.crc_error || outer_outcome.data_error;
    match consumed {
        _ if control().canceled() => result.kind = InnerKind::Canceled,
        Consumed::Done { outcome, .. } if outer_failed => {
            // A truncated or corrupt .tar.gz: what the TAR reader got out is kept aside.
            if outer_damaged && outcome.delivered.iter().any(|i| !i.is_dir) {
                result.salvage = true;
                result.damaged = outcome.damaged;
                result.items = outcome.delivered;
                result.delivery_root = deliver_name.clone();
            }
        }
        _ if outer_failed => {}
        Consumed::NotTar => result.reason = "inner_not_tar".into(),
        Consumed::Failed => result.reason = "corrupted_inner_archive".into(),
        Consumed::Done { hr: inner_hr, outcome, damaged_archive } => {
            result.reason = if inner_budget.exceeded() {
                "output_budget_exceeded"
            } else if is_disk_full(inner_hr, outcome.write_error) {
                "insufficient_disk_space"
            } else if outcome.crc_error {
                "crc_error"
            } else if outcome.data_error {
                "data_error"
            } else if outcome.unsupported {
                "unsupported_method"
            } else if outcome.write_error != 0 || outcome.has_error {
                "extract_error"
            } else if inner_hr != S_OK || damaged_archive {
                "corrupted_inner_archive"
            } else {
                ""
            }
            .into();
            result.total_items = outcome.seen;
            result.policy_filtered = outcome.filtered;
            result.unsafe_items = outcome.unsafe_count;
            result.missing = outcome.missing;
            result.completed = outcome.completed_bytes;
            if result.reason.is_empty() {
                result.kind = InnerKind::Success;
                result.items = outcome.delivered;
                result.delivery_root = deliver_name;
            } else if is_salvageable_reason(&result.reason) && outcome.delivered.iter().any(|i| !i.is_dir) {
                result.salvage = true;
                result.damaged = outcome.damaged;
                result.items = outcome.delivered;
                result.delivery_root = deliver_name;
            }
        }
    }
    if result.kind != InnerKind::Success && !result.salvage {
        let _ = std::fs::remove_dir_all(&deliver_dir);
    }
    (hr, outer_outcome, result)
}

fn write_manifest(path: &str, delivery_root: &str, items: &[DeliveredItem]) -> bool {
    use std::io::Write;
    if path.is_empty() {
        return true;
    }
    let manifest = Manifest::new(
        delivery_root.to_string(),
        items
            .iter()
            .map(|i| ManifestItem { path: i.rel_disk_path.clone(), is_dir: i.is_dir, size: i.size, crc: i.crc, peeled: i.peeled })
            .collect(),
    );
    let Ok(mut file) = std::fs::OpenOptions::new().write(true).create_new(true).open(path) else { return false };
    serde_json::to_writer(&mut file, &manifest).is_ok() && file.flush().is_ok() && file.sync_all().is_ok()
}

/// The volumes of a numbered split set (`a.7z.001` …) whose first volume holds an
/// archive, with that archive's handler. `Ok(None)`: a plain split file, joined to disk
/// by the Split handler. `Err`: the set is visibly incomplete.
fn split_volumes(first: &str, leaf: &str) -> Result<Option<(Vec<String>, &'static str)>, String> {
    let dir = match first.rfind(['\\', '/']) {
        Some(slash) => &first[..=slash],
        None => "",
    };
    let siblings: Vec<String> = std::fs::read_dir(if dir.is_empty() { "." } else { dir })
        .map(|entries| entries.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect())
        .unwrap_or_default();
    let stem = &leaf[..leaf.len().saturating_sub(4)];
    let names = match unbox_core::naming::numbered_volumes(leaf, &siblings) {
        None => return Ok(None),
        Some(Err(n)) => {
            return Err(format!("缺少分卷「{stem}.{n:03}」。请把全部分卷放在同一文件夹后重试，源压缩包已保留。"));
        }
        Some(Ok(names)) => names,
    };
    let Some(hint @ ("7z" | "Rar5" | "Rar" | "zip")) = sniff_archive(Path::new(first)) else { return Ok(None) };
    let paths: Vec<String> = names.iter().map(|n| format!("{dir}{n}")).collect();
    if hint == "7z" {
        let mut head = [0u8; 32];
        let declared = std::fs::File::open(first)
            .and_then(|mut f| std::io::Read::read_exact(&mut f, &mut head))
            .ok()
            .and_then(|_| unbox_core::raw_names::sevenzip_declared_size(&head));
        let total: u64 = paths.iter().filter_map(|p| std::fs::metadata(p).ok()).map(|m| m.len()).sum();
        if declared.is_some_and(|size| size > total) {
            let next = format!("{stem}.{:03}", names.len() + 1);
            return Err(format!("分卷不完整：缺少「{next}」及之后的分卷。请把全部分卷放在同一文件夹后重试，源压缩包已保留。"));
        }
    }
    Ok(Some((paths, hint)))
}

// ---------------------------------------------------------------------------
// Main flow
// ---------------------------------------------------------------------------

pub fn run(raw_args: &[OsString]) -> i32 {
    if raw_args.iter().any(|a| a == "--compress") {
        return compress::run(raw_args);
    }
    let Ok(args) = parse_args(raw_args) else {
        error("Invalid output budget", None);
        return 1;
    };
    if args.archive.is_empty() || (args.staging.is_empty() && !args.test) {
        error("Missing required arguments", None);
        return 1;
    }
    if args.managed && !control::wait_for_start() {
        return 1;
    }
    control().listen(args.managed);
    let _com = ComApartment::init();

    // A test writes nothing, so it needs no staging directory.
    let mut pinned_staging = PinnedDirectories::default();
    let staging_root = if args.test {
        String::new()
    } else {
        let Some(staging_root) = resolve_canonical_directory(&args.staging) else {
            error("Cannot verify staging directory", None);
            return 7;
        };
        if ensure_directory(&staging_root, &staging_root, &mut pinned_staging).is_err() {
            error("Cannot verify staging directory", None);
            return 7;
        }
        staging_root
    };

    let dll = if args.dll.is_empty() {
        std::env::current_exe().ok().and_then(|p| p.parent().map(|d| d.join("7z.dll"))).unwrap_or_default().to_string_lossy().into_owned()
    } else {
        std::path::absolute(&args.dll).map(|p| p.to_string_lossy().into_owned()).unwrap_or(args.dll.clone())
    };
    let Some(lib) = SevenZip::load(&dll) else {
        error(format!("Failed to load 7z.dll at: {dll}"), None);
        return 2;
    };

    let settings = unbox_core::settings::UserSettings::load(&crate::app::settings_path());
    let name_guesses = unbox_core::password::guesses(Path::new(&args.archive));
    let remembered =
        if settings.remember_passwords { crate::passwords::load().ranked(unbox_core::passbook::GUESS_LIMIT) } else { Vec::new() };
    let guesses = unbox_core::passbook::merge_guesses(&name_guesses, &remembered);
    let password = Arc::new(ArchivePassword::with_guesses(guesses.clone()));

    let leaf = Path::new(&args.archive).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let route = classify(&leaf);
    let compound_tar = route.kind == ArchiveKind::TarWrapper;
    let mut split = route.kind == ArchiveKind::Split;
    let mut ext = Path::new(&args.archive).extension().map(|e| format!(".{}", e.to_string_lossy())).unwrap_or_default();
    let mut hints = route.handler_hints.clone();
    let mut volumes = Vec::new();
    if split {
        match split_volumes(&args.archive, &leaf) {
            Ok(Some((set, hint))) => {
                // An archive split into numbered volumes opens in place, read across the
                // volumes; only a plain split file is joined to disk.
                ext = Path::new(&leaf)
                    .file_stem()
                    .and_then(|s| Path::new(s).extension())
                    .map(|e| format!(".{}", e.to_string_lossy()))
                    .unwrap_or_default();
                hints = vec![hint.to_string()];
                volumes = set;
                split = false;
            }
            Ok(None) => {}
            Err(message) => {
                error(message, None);
                return 5;
            }
        }
    }
    let stream = if volumes.is_empty() {
        InFileStream::open(&args.archive, false)
    } else {
        MultiVolumeStream::open(&volumes).map(|(stream, _)| stream)
    };
    let Some(stream) = stream else {
        error(format!("Cannot open archive file: {}", args.archive), None);
        return 3;
    };
    let open_cp = if args.code_page != 0 { args.code_page } else { default_archive_code_page() };
    let opened = open_with_password(
        &lib,
        &stream,
        &args.archive,
        &ext,
        open_cp,
        &hints,
        compound_tar || split || !volumes.is_empty(),
        Some(&password),
    );
    let Opened { archive, handler, callback: open_cb, state: open_state } = match opened {
        Ok(opened) => opened,
        Err(OpenFailure::Canceled) => {
            control().send(&WorkerEvent::Canceled);
            return 0;
        }
        Err(OpenFailure::Unrecognized | OpenFailure::Skipped) => {
            error("Unsupported or unrecognized archive format", None);
            return 4;
        }
    };

    {
        let mut state = open_state.lock().unwrap();
        for volume in volumes.iter().skip(1) {
            state.record(volume);
        }
    }

    let close = |archive: &IInArchive| unsafe {
        let _ = archive.Close();
    };
    let mut count = 0u32;
    if has_archive_errors(&archive) || unsafe { archive.GetNumberOfItems(&mut count) }.is_err() {
        close(&archive);
        error("Archive is damaged or incomplete", None);
        return 5;
    }
    if !matches!(verify_password(&archive, count, &password), Verified::Yes) {
        close(&archive);
        control().send(&WorkerEvent::Canceled);
        return 0;
    }

    let mut effective_cp = open_cp;
    let mut cp_explicit = args.code_page != 0;
    let is_tar = handler.eq_ignore_ascii_case("tar");
    let mut plan = build_item_plan(&archive, count, &args.archive, effective_cp, is_tar, cp_explicit);

    // Contradictory declarations or undecodable names: let the user pick the encoding.
    if plan.undecodable > 0 || (plan.declared_unicode > 0 && plan.legacy_names > 0) {
        let event = WorkerEvent::EncodingOptions { options: encoding_options(effective_cp, &args.archive) };
        match control().ask_encoding(event) {
            Ok(chosen) => {
                // An explicit choice switches to strict decoding so the preview and the
                // written names always agree.
                if chosen != 0 {
                    effective_cp = chosen;
                    cp_explicit = true;
                    plan = build_item_plan(&archive, count, &args.archive, effective_cp, is_tar, true);
                }
            }
            Err(canceled) => {
                close(&archive);
                if canceled {
                    control().send(&WorkerEvent::Canceled);
                    return 0;
                }
                error("Encoding prompt timed out", Some("prompt_timeout"));
                return 5;
            }
        }
    }

    if args.test {
        let (hr, outcome) = TestCallback::run(&archive, plan.target_paths.clone(), Some(password.clone()));
        close(&archive);
        return report_test(hr, outcome, &password);
    }

    // Stored LZ4 frames have a provable size, which makes the budget exact.
    let mut stored_lz4 = None;
    if !plan.all_sizes_known && count == 1 && plan.to_extract[0] && handler.eq_ignore_ascii_case("lz4") {
        if let Ok(mut file) = std::fs::File::open(&args.archive) {
            let size = file.metadata().map(|m| m.len()).unwrap_or(0);
            stored_lz4 = unbox_core::lz4::scan_stored_frame(&mut file, size, &mut || control().check());
        }
        if control().canceled() {
            close(&archive);
            control().send(&WorkerEvent::Canceled);
            return 0;
        }
        if let Some(size) = stored_lz4 {
            plan.declared_bytes = size;
            plan.all_sizes_known = true;
        }
    }

    // Preview: the user picks the entries; the rest is left in the archive.
    let mut selected_only = false;
    if args.preview {
        let items: Vec<ListItem> = (0..count)
            .filter(|&i| plan.to_extract[i as usize])
            .map(|i| ListItem {
                index: i,
                path: plan.target_paths[i as usize].clone(),
                size: item_property(&archive, i, prop::SIZE).as_u64().unwrap_or(0),
                is_dir: item_property(&archive, i, prop::IS_DIR).as_bool(),
            })
            .collect();
        match control().ask_selection(WorkerEvent::Listing { items }) {
            Ok(indices) => {
                let chosen: std::collections::HashSet<u32> = indices.into_iter().collect();
                plan.declared_bytes = 0;
                for i in 0..count {
                    let slot = &mut plan.to_extract[i as usize];
                    if *slot && !chosen.contains(&i) {
                        *slot = false;
                        selected_only = true;
                    }
                    if *slot && !item_property(&archive, i, prop::IS_DIR).as_bool() {
                        let size = item_property(&archive, i, prop::SIZE).as_u64().unwrap_or(0);
                        plan.declared_bytes = plan.declared_bytes.saturating_add(size);
                    }
                }
                plan.illegal.retain(|&i| plan.to_extract[i as usize]);
            }
            Err(canceled) => {
                close(&archive);
                if canceled {
                    control().send(&WorkerEvent::Canceled);
                    return 0;
                }
                error("Selection prompt timed out", Some("prompt_timeout"));
                return 5;
            }
        }
    }

    let needed = plan.declared_bytes.max(args.budget);
    if !has_disk_space(&args.staging, needed) {
        close(&archive);
        let free = disk_free(Path::new(&args.staging)).unwrap_or(0);
        let drive = Path::new(&args.staging).components().next().map(|c| c.as_os_str().to_string_lossy().into_owned()).unwrap_or_default();
        let detail = format!("需要约 {}，{drive} 可用 {}。", unbox_core::text::format_bytes(needed), unbox_core::text::format_bytes(free));
        error(detail, Some("insufficient_disk_space"));
        return 7;
    }

    let mut user_skipped = false;
    if !plan.illegal.is_empty() {
        let items = plan
            .illegal
            .iter()
            .map(|&i| InvalidItem {
                index: i,
                raw: plan.target_paths[i as usize].clone(),
                sanitized: sanitize_relative_path(&plan.target_paths[i as usize]),
            })
            .collect();
        match control().ask_invalid_chars(WorkerEvent::InvalidCharsFound { items }) {
            Ok(InvalidCharsAction::BatchRename) => {
                for &i in &plan.illegal {
                    plan.target_paths[i as usize] = sanitize_relative_path(&plan.target_paths[i as usize]);
                }
            }
            Ok(InvalidCharsAction::Skip) => {
                for &i in &plan.illegal {
                    plan.to_extract[i as usize] = false;
                }
                user_skipped = true;
            }
            Err(canceled) => {
                close(&archive);
                if canceled {
                    control().send(&WorkerEvent::Canceled);
                    return 0;
                }
                error("Filename prompt timed out", Some("prompt_timeout"));
                return 5;
            }
        }
    }

    // Compound TAR and split volumes go to an isolated directory first; the payload
    // decides whether an inner archive is expanded.
    let needs_inner = compound_tar || split;
    // Work below the verified physical path so lexical aliases (case, 8.3 names) can
    // never fail the handle-level containment checks.
    let staging = staging_root.trim_end_matches('\\').to_string();
    let outer_root = if needs_inner { format!("{staging}\\{OUTER_TMP}") } else { staging.clone() };
    if needs_inner && std::fs::create_dir(&outer_root).is_err() {
        close(&archive);
        error("Cannot create staging sub-directory", None);
        return 7;
    }
    let Some(canonical_root) = resolve_canonical_directory(&outer_root) else {
        close(&archive);
        error("Cannot resolve staging directory", None);
        return 7;
    };

    let budget_limit = match stored_lz4 {
        Some(size) if args.budget != 0 => args.budget.min(size),
        Some(size) => size,
        None if args.budget != 0 => args.budget,
        None => default_budget(plan.declared_bytes, 256 << 20),
    };
    let budget = Arc::new(OutputBudget::new(budget_limit));
    control().send(&WorkerEvent::Init {
        total_items: count,
        total_bytes: plan.declared_bytes,
        size_known: plan.all_sizes_known,
        policy_filtered_items: plan.policy_filtered,
        code_page: effective_cp,
        budget_bytes: budget_limit,
    });

    // A .tar.gz (.tar.zst …) is decoded once: the TAR stream goes straight from the
    // decompressor into the TAR reader, never written to disk.
    let mut streamed_inner = None;
    let (hr, outcome) = if compound_tar {
        let inner_budget = if args.inner_budget != 0 { args.inner_budget } else { budget_limit };
        let (hr, outcome, inner) =
            stream_compound_tar(&lib, &archive, &staging, &plan, effective_cp, cp_explicit, budget.clone(), inner_budget);
        streamed_inner = Some(inner);
        (hr, outcome)
    } else {
        let (callback, shared) = ExtractCallback::create(ExtractConfig {
            archive: archive.clone(),
            extraction_root: outer_root.clone(),
            canonical_root,
            items: ItemSource::Planned { target_paths: plan.target_paths.clone(), to_extract: plan.to_extract.clone() },
            total_bytes: plan.declared_bytes,
            progress: Some(Arc::new(Progress::new(Phase::Outer, plan.all_sizes_known))),
            current_name: None,
            password: Some(password.clone()),
            budget: budget.clone(),
        });
        let hr = unsafe { archive.Extract(std::ptr::null(), u32::MAX, 0, callback.as_raw()) };
        let outcome = shared.finish();
        drop(callback);
        (hr, outcome)
    };

    // Release every COM object and file handle before touching the file system.
    close(&archive);
    drop(archive);
    let (opened_volumes, volume_identities) = {
        let state = open_state.lock().unwrap();
        (state.opened_volumes.clone(), state.identities.clone())
    };
    drop(open_cb);
    drop(stream);

    if control().canceled() {
        control().send(&WorkerEvent::Canceled);
        return 0;
    }

    let outcome_damaged = outcome.damaged.clone();
    let mut delivered = outcome.delivered;
    let mut completed = outcome.completed_bytes;
    let mut unsafe_items = plan.unsafe_items + outcome.unsafe_count;
    let mut missing = outcome.missing;
    let mut limit = budget.limit();
    let mut written = budget.used();
    let mut intermediate = 0u64;
    let mut size_known = plan.all_sizes_known;
    let mut phase = Phase::Outer;
    let pw = password.requested();
    let mut reason: String = if budget.exceeded() {
        "output_budget_exceeded"
    } else if is_disk_full(hr, outcome.write_error) {
        "insufficient_disk_space"
    } else if outcome.wrong_password {
        "wrong_password"
    } else if outcome.crc_error {
        if pw {
            "password_or_data_error"
        } else {
            "crc_error"
        }
    } else if outcome.data_error {
        if pw {
            "password_or_data_error"
        } else {
            "data_error"
        }
    } else if outcome.unsupported {
        "unsupported_method"
    } else if outcome.write_error != 0 || outcome.has_error {
        "extract_error"
    } else if hr != S_OK {
        if pw {
            "password_or_data_error"
        } else {
            "extract_error"
        }
    } else if stored_lz4.is_some_and(|size| written != size) {
        "data_error"
    } else {
        ""
    }
    .to_string();

    let mut hard_failure = outcome.has_error || budget.exceeded() || !reason.is_empty();
    let mut delivery_root = String::new();
    let mut policy_filtered = plan.policy_filtered;
    let mut total_items = count;

    let mut inner_passwords: Vec<Arc<ArchivePassword>> = Vec::new();
    // Damaged data: the files decoded so far, kept for the user to take (items, root, damaged).
    let mut salvage: Option<(Vec<DeliveredItem>, String, Vec<String>)> = None;
    if hard_failure && is_salvageable_reason(&reason) && !control().canceled() {
        match streamed_inner.take() {
            Some(inner) if inner.salvage => salvage = Some((inner.items, inner.delivery_root, inner.damaged)),
            Some(_) => {}
            None if !needs_inner && delivered.iter().any(|i| !i.is_dir) => {
                salvage = Some((delivered.clone(), String::new(), outcome_damaged.clone()));
            }
            None => {}
        }
    }
    if !hard_failure && needs_inner {
        let inner = match streamed_inner.take() {
            Some(inner) => Some((inner, None)),
            None if delivered.len() == 1 && !delivered[0].is_dir => {
                let payload = delivered[0].disk_path.clone();
                // The outer password (if any) is the likeliest one for the inner archive.
                let inner_guesses = password_guesses(&password, &guesses);
                let inner =
                    expand_inner(&lib, &staging, &payload, effective_cp, compound_tar, cp_explicit, args.inner_budget, inner_guesses, 0);
                Some((inner, Some(payload)))
            }
            None => None,
        };
        match inner {
            Some((inner, payload)) => match inner.kind {
                InnerKind::Success => {
                    inner_passwords.extend(inner.password.clone());
                    delivered = inner.items;
                    total_items = inner.total_items;
                    policy_filtered += inner.policy_filtered;
                    completed = inner.completed;
                    delivery_root = inner.delivery_root;
                    // Inner rejections and gaps must never be hidden by an outer success.
                    unsafe_items += inner.unsafe_items;
                    missing += inner.missing;
                    if let Some(payload) = payload {
                        let _ = std::fs::remove_file(&payload);
                    }
                    let _ = std::fs::remove_dir_all(&outer_root);
                }
                InnerKind::Failed => {
                    hard_failure = true;
                    if inner.salvage {
                        salvage = Some((inner.items.clone(), inner.delivery_root.clone(), inner.damaged.clone()));
                    }
                    reason = if inner.reason.is_empty() { "corrupted_archive".into() } else { inner.reason };
                    phase = Phase::Inner;
                    limit = inner.limit;
                    written = inner.written;
                    intermediate = if payload.is_some() { delivered[0].size } else { completed };
                    size_known = inner.size_known;
                    delivered.clear();
                }
                InnerKind::Canceled => {
                    control().send(&WorkerEvent::Canceled);
                    return 0;
                }
                InnerKind::NotApplicable => delivery_root = OUTER_TMP.into(),
            },
            None if compound_tar => {
                hard_failure = true;
                reason = "inner_payload_missing".into();
                delivered.clear();
            }
            None => delivery_root = OUTER_TMP.into(),
        }
    }

    // A lone delivered file that is an archive by content (whatever its extension) is
    // unpacked as well, layer after layer. Like the source archive, every unpacked inner
    // archive is kept (next to its content); the UI recycles it together with the source
    // when the user asked for that. If a layer cannot be unpacked, the file is delivered
    // as it is.
    let mut kept: Vec<DeliveredItem> = Vec::new();
    let mut layers = 0;
    let max_layers = if settings.unpack_nested { MAX_PEELED_LAYERS } else { 0 };
    while !hard_failure && layers < max_layers && delivered.len() == 1 && !delivered[0].is_dir {
        let item = &delivered[0];
        if item.rel_disk_path.contains(['\\', '/']) || sniff_archive(Path::new(&item.disk_path)).is_none() {
            break;
        }
        let payload = item.disk_path.clone();
        let inner_guesses = password_guesses(&password, &guesses);
        let inner = expand_inner(&lib, &staging, &payload, effective_cp, false, cp_explicit, args.inner_budget, inner_guesses, layers + 1);
        match inner.kind {
            InnerKind::Success if !inner.items.is_empty() => {
                inner_passwords.extend(inner.password.clone());
                // Move the archive just unpacked (and the ones kept before it) next to the
                // new content, then drop the previous layer's directory.
                let new_root = format!("{staging}\\{}", inner.delivery_root);
                let mut moved = Vec::new();
                for mut item in kept.drain(..).chain(std::iter::once(DeliveredItem { peeled: true, ..delivered[0].clone() })) {
                    let name = Path::new(&item.disk_path).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                    let target = unbox_core::naming::unique_target_file(Path::new(&new_root), &name, |p| p.exists());
                    if std::fs::rename(&item.disk_path, &target).is_ok() {
                        item.rel_disk_path = target.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                        item.disk_path = target.to_string_lossy().into_owned();
                        moved.push(item);
                    }
                }
                kept = moved;
                if !delivery_root.is_empty() {
                    let _ = std::fs::remove_dir_all(format!("{staging}\\{delivery_root}"));
                }
                delivered = inner.items;
                total_items = inner.total_items;
                policy_filtered += inner.policy_filtered;
                completed = inner.completed;
                delivery_root = inner.delivery_root;
                unsafe_items += inner.unsafe_items;
                missing += inner.missing;
                layers += 1;
            }
            InnerKind::Canceled => {
                control().send(&WorkerEvent::Canceled);
                return 0;
            }
            _ => break,
        }
    }

    delivered.extend(kept);

    let mut salvageable = 0u32;
    let mut damaged = Vec::new();
    let mut damaged_count = 0u32;
    if hard_failure {
        if needs_inner {
            let _ = std::fs::remove_dir_all(&outer_root);
        }
        delivered.clear();
        if let Some((items, root, bad)) = salvage.take() {
            if write_manifest(&args.manifest, &root, &items) {
                salvageable = items.iter().filter(|i| !i.is_dir).count() as u32;
                damaged_count = bad.len() as u32;
                damaged = bad.into_iter().take(5).collect();
                delivery_root = root;
            }
        }
    }

    let manifest_ok = if hard_failure { salvageable > 0 } else { write_manifest(&args.manifest, &delivery_root, &delivered) };
    if !hard_failure && !manifest_ok {
        hard_failure = true;
        reason = "manifest_write_failed".into();
    }
    drop(pinned_staging);

    if !hard_failure && settings.remember_passwords {
        remember_password(&password);
        for inner in &inner_passwords {
            remember_password(inner);
        }
    }

    let partial = user_skipped || unsafe_items > 0 || missing > 0;
    let status = if hard_failure {
        FinishStatus::Failed
    } else if partial {
        FinishStatus::Partial
    } else {
        FinishStatus::Ok
    };
    control().send(&WorkerEvent::Finished(Box::new(FinishedReport {
        status,
        total_items,
        extracted_items: delivered.len() as u32,
        skipped_items: if user_skipped { plan.illegal.len() as u32 } else { 0 },
        policy_filtered_items: policy_filtered,
        unsafe_items,
        missing_items: missing,
        completed_bytes: completed,
        empty_archive: delivered.is_empty() && !hard_failure,
        code_page: effective_cp,
        error_reason: reason,
        phase,
        limit_bytes: limit,
        written_bytes: written,
        intermediate_bytes: intermediate,
        size_known,
        delivery_root,
        manifest: args.manifest.clone(),
        manifest_ok,
        opened_volumes,
        volume_identities,
        salvageable,
        damaged,
        damaged_count,
        selected_only,
    })));
    status.exit_code()
}

/// Count the password that opened an archive in the password book (adding it when the
/// user typed it; name guesses stay out).
/// Send the verdict of a `--test` run. Exit codes: 0 intact, 2 damaged, 0 canceled.
fn report_test(hr: windows::core::HRESULT, outcome: TestOutcome, password: &ArchivePassword) -> i32 {
    if control().canceled() {
        control().send(&WorkerEvent::Canceled);
        return 0;
    }
    let pw = password.requested();
    let reason = if outcome.wrong_password {
        "wrong_password"
    } else if outcome.damaged_count > 0 && outcome.unsupported {
        "unsupported_method"
    } else if outcome.damaged_count > 0 || hr != S_OK {
        if pw {
            "password_or_data_error"
        } else {
            "data_error"
        }
    } else {
        ""
    };
    if reason.is_empty() {
        remember_password(password);
    }
    control().send(&WorkerEvent::Tested {
        files: outcome.files,
        bytes: outcome.bytes,
        damaged: outcome.damaged,
        damaged_count: outcome.damaged_count,
        error_reason: reason.to_string(),
    });
    if reason.is_empty() {
        0
    } else {
        2
    }
}

fn remember_password(password: &ArchivePassword) {
    if let Some(text) = password.current_text() {
        crate::passwords::record(&text, password.current_from_user());
    }
}

/// COM must be initialised on the thread that talks to 7z.dll objects.
struct ComApartment;

impl ComApartment {
    pub(super) fn init() -> Self {
        unsafe {
            windows_sys::Win32::System::Com::CoInitializeEx(std::ptr::null(), windows_sys::Win32::System::Com::COINIT_MULTITHREADED as u32);
        }
        ComApartment
    }
}

impl Drop for ComApartment {
    fn drop(&mut self) {
        unsafe { windows_sys::Win32::System::Com::CoUninitialize() };
    }
}
