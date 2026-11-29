//! Background steps after the worker finished: check its report, verify and commit
//! the delivery, prepare a retry with a higher output limit.

use super::*;

// ---------------------------------------------------------------------------
// Background steps
// ---------------------------------------------------------------------------

pub(super) fn sources_match(
    plan: Option<&ExtractionPlan>,
    source: Option<&VolumeIdentity>,
    identities: &[VolumeIdentity],
    opened: &[String],
) -> bool {
    let Some(plan) = plan else { return false };
    let source_ok = source.is_some_and(|s| s.matches(&crate::win::capture_identity(&plan.source)));
    let volumes = ordered_volumes(identities, opened);
    source_ok && !volumes.is_empty() && volumes.iter().all(|v| v.valid && v.matches(&crate::win::capture_identity(&v.path)))
}

/// Volumes in the order the worker opened them, each with its captured identity (an
/// invalid placeholder when none was captured, which keeps that volume).
pub(super) fn ordered_volumes(identities: &[VolumeIdentity], opened: &[String]) -> Vec<VolumeIdentity> {
    let mut seen: Vec<String> = Vec::new();
    opened
        .iter()
        .filter(|p| {
            let key = unbox_core::fold(p);
            let fresh = !seen.contains(&key);
            seen.push(key);
            fresh
        })
        .map(|path| {
            identities
                .iter()
                .find(|i| unbox_core::eq_ignore_case(&i.path, path))
                .cloned()
                .unwrap_or_else(|| VolumeIdentity { path: path.clone(), ..Default::default() })
        })
        .collect()
}

pub(super) fn prepare_retry(
    worker: &WorkerHandle,
    plan: &ExtractionPlan,
    source: Option<&VolumeIdentity>,
    manifest: &str,
    report: &FinishedReport,
) -> RetryPrep {
    if worker.wait_exit(Duration::from_secs(15)) != Some(10) {
        return RetryPrep::Fail(None);
    }
    if !sources_match(Some(plan), source, &report.volume_identities, &report.opened_volumes) {
        return RetryPrep::Fail(None);
    }
    worker.close_stdin();
    plan.cleanup_staging();
    remove_manifest(manifest);
    if Path::new(&plan.staging).exists() || Path::new(manifest).exists() {
        return RetryPrep::Fail(None);
    }
    let Some(free) = crate::win::disk_free(Path::new(&plan.parent)) else {
        return RetryPrep::Fail(Some("无法查询目标目录的可用空间。请检查连接和目录访问权限后重新打开源包。".into()));
    };
    let available = free.saturating_sub(report.intermediate_bytes) / MIB;
    let minimum = report.limit_bytes / MIB + 1;
    if minimum > available {
        return RetryPrep::Fail(Some("目标目录的可用空间不足以提高解压上限。请释放空间后重新打开源包。".into()));
    }
    RetryPrep::Prompt {
        phase: report.phase,
        limit: report.limit_bytes,
        written: report.written_bytes,
        intermediate: report.intermediate_bytes,
        available,
        minimum,
    }
}

pub(super) struct FinalizeRequest {
    pub(super) worker: WorkerHandle,
    pub(super) report: Box<FinishedReport>,
    pub(super) budget_detail: Option<String>,
    pub(super) plan: ExtractionPlan,
    pub(super) manifest_path: String,
    pub(super) recycle: bool,
    /// Set when the user cancels while the result is being verified and committed: the
    /// result is still delivered, but the source is no longer recycled.
    pub(super) recycle_veto: Option<Arc<AtomicBool>>,
    pub(super) status: Option<Box<dyn Fn(String) + Send + Sync>>,
}

/// Wait for the worker's exit code, check the finish report against it, then deliver.
pub(super) fn finalize(request: FinalizeRequest) -> FinalOutcome {
    let FinalizeRequest { worker, report, budget_detail, plan, manifest_path, recycle, recycle_veto, status } = request;
    let exit = worker.wait_exit(Duration::from_secs(15));
    if exit.is_none() {
        worker.send(&WorkerCommand::Cancel);
        worker.stop_and_cleanup(Some(&plan), &manifest_path);
    }
    let code = exit.unwrap_or(-1);
    let status_text = match report.status {
        FinishStatus::Ok => "ok",
        FinishStatus::Partial => "partial",
        FinishStatus::Failed => "failed",
    };
    let exit_matches = report.status != FinishStatus::Failed && exit == Some(report.status.exit_code());
    if exit.is_none() || !exit_matches || !report.manifest_ok || !report.error_reason.is_empty() {
        let detail = match budget_detail {
            Some(detail) => format!("{detail} 源压缩包已保留。"),
            None => describe_failure(&report.error_reason, code, status_text),
        };
        let relocatable = report.error_reason == "insufficient_disk_space";
        // A damaged archive whose decoded part was kept: the user may still take it.
        let salvage = (exit == Some(report.status.exit_code())
            && report.status == FinishStatus::Failed
            && report.salvageable > 0
            && report.manifest_ok
            && unbox_core::eq_ignore_case(&report.manifest, &manifest_path))
        .then(|| std::fs::read_to_string(&manifest_path).ok().and_then(|t| Manifest::parse(&t).ok()))
        .flatten()
        .filter(|m| m.delivery_root == report.delivery_root)
        .map(|manifest| Box::new(Salvage { report: report.clone(), manifest }));
        let detail = match &salvage {
            Some(s) => format!(
                "{}。已解出的 {} 个文件可以保留（其中 {} 个数据有误），源压缩包已保留。",
                detail.trim_end_matches("，已放弃交付，源压缩包已保留。").trim_end_matches("，源压缩包已保留。"),
                s.report.salvageable,
                s.report.damaged_count
            ),
            None => detail,
        };
        return FinalOutcome::Failed { detail, keep_staging: exit.is_none() || salvage.is_some(), relocatable, salvage };
    }
    if !unbox_core::eq_ignore_case(&report.manifest, &manifest_path) {
        return FinalOutcome::Failed {
            detail: "工作进程返回的交付清单路径与本次任务不符，已保留源包。".into(),
            keep_staging: true,
            relocatable: false,
            salvage: None,
        };
    }

    let partial = report.status == FinishStatus::Partial || report.skipped_items > 0 || report.unsafe_items > 0 || report.missing_items > 0;
    let manifest = match std::fs::read_to_string(&manifest_path).map_err(|e| e.to_string()).and_then(|t| Manifest::parse(&t)) {
        Ok(m) if m.delivery_root == report.delivery_root => m,
        Ok(_) => {
            return FinalOutcome::Failed {
                detail: "完成处理异常，已保留源包和可用的暂存内容：交付清单与完成消息的交付根不一致".into(),
                keep_staging: true,
                relocatable: false,
                salvage: None,
            }
        }
        Err(e) => {
            return FinalOutcome::Failed {
                detail: format!("完成处理异常，已保留源包和可用的暂存内容：{e}"),
                keep_staging: true,
                relocatable: false,
                salvage: None,
            }
        }
    };
    // Only some entries were picked: the rest still lives only in the archive.
    deliver(plan, &report, manifest, recycle && !partial && !report.selected_only, recycle_veto, partial, status)
}

/// Keep what a damaged archive yielded: delivered like a partial result, never recycled.
pub(super) fn deliver_salvage(plan: ExtractionPlan, salvage: Salvage, status: Option<Box<dyn Fn(String) + Send + Sync>>) -> FinalOutcome {
    let Salvage { report, manifest } = salvage;
    let outcome = deliver(plan, &report, manifest, false, None, true, status);
    match outcome {
        FinalOutcome::Delivered { final_dir, notes, recycle, spread, .. } => {
            let mut notes = format!("压缩包已损坏，已保留能解出的部分：{notes}");
            if report.damaged_count > 0 {
                let more = if report.damaged_count as usize > report.damaged.len() { " 等" } else { "" };
                notes.push_str(&format!(
                    "；{} 个文件数据有误（{}{more}），可能无法正常打开",
                    report.damaged_count,
                    report.damaged.join("、")
                ));
            }
            FinalOutcome::Delivered { final_dir, notes, partial: true, recycle, spread }
        }
        failed => failed,
    }
}

/// Verify, commit and describe a delivery whose manifest was accepted.
pub(super) fn deliver(
    plan: ExtractionPlan,
    report: &FinishedReport,
    manifest: Manifest,
    recycle: bool,
    recycle_veto: Option<Arc<AtomicBool>>,
    partial: bool,
    status: Option<Box<dyn Fn(String) + Send + Sync>>,
) -> FinalOutcome {
    let result = complete::complete(complete::CompletionRequest {
        plan,
        delivery_root: report.delivery_root.clone(),
        manifest,
        recycle,
        recycle_veto,
        volumes: ordered_volumes(&report.volume_identities, &report.opened_volumes),
        status,
    });
    if !result.delivered {
        let mut detail = result.failure;
        if !result.kept_staging.is_empty() {
            detail.push_str(&format!("\n暂存目录已保留以便恢复：{}", result.kept_staging));
        }
        return FinalOutcome::Failed { keep_staging: !result.kept_staging.is_empty(), detail, relocatable: false, salvage: None };
    }

    let mut notes = result.summary;
    if report.policy_filtered_items > 0 {
        notes.push_str(&format!("；已按产品规则过滤 {} 个 macOS 元数据项", report.policy_filtered_items));
    }
    if report.skipped_items > 0 {
        notes.push_str(&format!("；{} 项被跳过", report.skipped_items));
    }
    if report.unsafe_items > 0 {
        notes.push_str(&format!("；{} 项因路径不安全被拒绝", report.unsafe_items));
    }
    if report.missing_items > 0 {
        notes.push_str(&format!("；{} 项未交付（计划条目缺失）", report.missing_items));
    }
    if report.empty_archive {
        notes = "归档为空，已创建空目标目录".into();
    }
    if result.zone_marked > 0 {
        notes.push_str(&format!("；已为 {} 个文件保留下载来源标记", result.zone_marked));
    }
    FinalOutcome::Delivered { final_dir: result.final_dir, notes, partial, recycle: result.recycle, spread: result.spread }
}
