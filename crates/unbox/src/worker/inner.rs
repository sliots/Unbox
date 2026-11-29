//! Inner expansion: compound TAR (streamed in one pass) and split payloads.

use super::*;

#[derive(PartialEq, Eq)]
pub(super) enum InnerKind {
    /// Not an archive, or the user left it as it is.
    NotApplicable,
    Success,
    Failed,
    Canceled,
}

pub(super) struct InnerResult {
    pub(super) kind: InnerKind,
    pub(super) delivery_root: String,
    pub(super) reason: String,
    pub(super) items: Vec<DeliveredItem>,
    pub(super) limit: u64,
    pub(super) written: u64,
    pub(super) size_known: bool,
    pub(super) total_items: u32,
    pub(super) policy_filtered: u32,
    pub(super) unsafe_items: u32,
    pub(super) missing: u32,
    pub(super) completed: u64,
    /// The password that opened this archive, if it needed one.
    pub(super) password: Option<Arc<ArchivePassword>>,
    /// Failed on damaged data, with what was decoded kept in `delivery_root`.
    pub(super) salvage: bool,
    pub(super) damaged: Vec<String>,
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
pub(super) fn expand_inner(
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
pub(super) struct Movable<T>(T);
unsafe impl<T> Send for Movable<T> {}

pub(super) enum Consumed {
    NotTar,
    Failed,
    Done { hr: windows::core::HRESULT, outcome: ExtractOutcome, damaged_archive: bool },
}

/// Read the TAR arriving through `pipe` and extract it below `root`.
pub(super) fn consume_tar(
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
pub(super) fn stream_compound_tar(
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
