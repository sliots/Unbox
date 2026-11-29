//! Item plan: decoded names, filters and skip decisions.

use super::*;

#[derive(Default)]
pub(super) struct ItemPlan {
    pub(super) target_paths: Vec<String>,
    pub(super) to_extract: Vec<bool>,
    pub(super) illegal: Vec<u32>,
    pub(super) policy_filtered: u32,
    pub(super) declared_unicode: u32,
    pub(super) legacy_names: u32,
    pub(super) undecodable: u32,
    pub(super) all_sizes_known: bool,
    pub(super) declared_bytes: u64,
    pub(super) unsafe_items: u32,
}

pub(super) fn build_item_plan(archive: &IInArchive, count: u32, archive_path: &str, cp: u32, is_tar: bool, strict: bool) -> ItemPlan {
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
pub(super) fn is_unsafe_item(archive: &IInArchive, index: u32, path: &str) -> bool {
    let present = |id| item_property(archive, index, id).is_present();
    !is_safe_relative_syntax(path)
        || present(prop::SYM_LINK)
        || present(prop::NT_REPARSE)
        || present(prop::HARD_LINK)
        || present(prop::COPY_LINK)
        || present(prop::IS_ALT_STREAM)
}

/// TAR names often start with `./`; those segments name the root itself.
pub(super) fn strip_dot_segments(path: &str) -> String {
    path.split('\\').filter(|s| !s.is_empty() && *s != ".").collect::<Vec<_>>().join("\\")
}

/// The decision for one entry of a TAR read as a stream, made when the entry arrives
/// (same rules as `build_item_plan`; illegal names are renamed, as for inner archives).
pub(super) fn decide_streamed(archive: &IInArchive, index: u32) -> ItemDecision {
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

pub(super) fn encoding_options(preferred: u32, archive_path: &str) -> Vec<EncodingOption> {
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
