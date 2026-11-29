//! The end of a task: failures, the worker's report, and the delivered result.

use super::*;

impl Controller {
    // ----- errors -----

    pub(super) fn trigger_error(&mut self, title: &str, message: &str) {
        self.error_shown = true;
        let ui = self.ui();
        ui.set_state(TaskState::Failed);
        ui.set_indeterminate(false);
        ui.set_finished(true);
        ui.set_can_open_folder(false);
        ui.set_controls_enabled(false);
        self.set_status(title);
        ui.set_path_info(message.into());
        ui.set_can_copy_details(true);
        self.taskbar(TaskbarState::Error, 1.0);
        self.attention();
    }

    pub(super) fn fail_without_commit(&mut self, detail: &str, keep_staging: bool, relocatable: bool, salvage: Option<Box<Salvage>>) {
        let ui = self.ui();
        ui.set_salvage_label(match &salvage {
            Some(_) => "保留已解出的文件".into(),
            None => SharedString::default(),
        });
        self.salvage = salvage;
        ui.set_state(TaskState::Failed);
        ui.set_indeterminate(false);
        ui.set_finished(true);
        ui.set_can_open_folder(false);
        ui.set_status_text("解压未完成".into());
        ui.set_path_info(detail.into());
        let name = self.plan.as_ref().map(|p| p.source_name()).unwrap_or_default();
        ui.set_title_text(format!("解压失败 - {name}").into());
        ui.set_can_copy_details(true);
        ui.set_can_relocate(relocatable);
        if !keep_staging {
            if let Some(plan) = &self.plan {
                plan.cleanup_staging();
            }
        }
        self.taskbar(TaskbarState::Error, 1.0);
        self.attention();
    }

    // ----- completion -----

    pub(super) fn on_finished(&mut self, report: Box<FinishedReport>) {
        if self.finished_handled {
            return;
        }
        self.finished_handled = true;
        let ui = self.ui();
        ui.set_controls_enabled(false);
        ui.set_state(TaskState::Verifying);
        ui.set_status_text("正在校验和交付…".into());

        let is_budget_failure = report.status == FinishStatus::Failed
            && report.error_reason == "output_budget_exceeded"
            && report.manifest == self.manifest_path
            && !report.size_known
            && report.written_bytes <= report.limit_bytes;
        if !is_budget_failure {
            self.finalize(report, None);
            return;
        }
        let (Some(worker), Some(plan)) = (self.worker.clone(), self.plan.clone()) else {
            self.finalize(report, None);
            return;
        };
        let source = self.source_identity.clone();
        let manifest = self.manifest_path.clone();
        let generation = self.generation;
        std::thread::spawn(move || {
            let prep = prepare_retry(&worker, &plan, source.as_ref(), &manifest, &report);
            post(Msg::RetryPrepared(generation, report, prep));
        });
    }

    pub(super) fn free_mib(&self, intermediate: u64) -> Option<u64> {
        let plan = self.plan.as_ref()?;
        let free = crate::win::disk_free(Path::new(&plan.parent))?;
        Some(free.saturating_sub(intermediate) / MIB)
    }

    pub(super) fn sources_match(&self, identities: &[VolumeIdentity], opened: &[String]) -> bool {
        sources_match(self.plan.as_ref(), self.source_identity.as_ref(), identities, opened)
    }

    pub(super) fn on_retry_prepared(&mut self, report: Box<FinishedReport>, prep: RetryPrep) {
        match prep {
            RetryPrep::Fail(detail) => self.finalize(report, detail),
            RetryPrep::Prompt { phase, limit, written, intermediate, available, minimum } => {
                if self.close_requested {
                    self.finalize(report, None);
                    return;
                }
                let ui = self.ui();
                ui.set_prompt_detail(
                    format!(
                        "已解出 {:.1} MiB，上限为 {:.1} MiB。磁盘可用 {available} MiB。设置更大的上限后将从头解压。",
                        written as f64 / MIB as f64,
                        limit as f64 / MIB as f64
                    )
                    .into(),
                );
                let suggested = available.min(minimum.max(2 * (limit / MIB)));
                self.prompt = PromptCtx::Budget { phase, limit, intermediate, minimum, report };
                self.show_prompt(PromptKind::Budget, "解压超出本次上限", "重新解压");
                self.ui().set_prompt_input(suggested.to_string().into());
            }
        }
    }

    pub(super) fn retry(&mut self, phase: Phase, limit: u64) {
        if let Some(worker) = self.worker.take() {
            worker.close_stdin();
        }
        self._job = None;
        match phase {
            Phase::Inner => self.attempt.inner_limit = Some(limit),
            Phase::Outer => self.attempt.outer_limit = Some(limit),
        }
        self.plan = Some(self.plan_for());
        self.finished_handled = false;
        self.error_shown = false;
        self.size_known = false;
        self.phase = None;
        self.paused = false;
        self.total_bytes = 0;
        self.completed_bytes = 0;
        self.graph = SpeedGraph::default();
        self.eta.reset();
        self.started = Instant::now();
        self.meter.reset(0.0, 0);
        let ui = self.ui();
        ui.set_state(TaskState::Running);
        ui.set_controls_enabled(true);
        ui.set_progress(0.0);
        self.spawn_worker();
    }

    pub(super) fn finalize(&mut self, report: Box<FinishedReport>, budget_detail: Option<String>) {
        let Some(worker) = self.worker.clone() else {
            self.fail_without_commit("工作进程已不可用，已保留源包。", true, false, None);
            self.completed = true;
            return;
        };
        let request = FinalizeRequest {
            worker,
            report,
            budget_detail,
            plan: self.plan.clone().expect("plan"),
            manifest_path: self.manifest_path.clone(),
            recycle: self.ui().get_recycle_checked(),
            recycle_veto: Some(self.recycle_veto.clone()),
            status: None,
        };
        let generation = self.generation;
        let request = FinalizeRequest { status: Some(Box::new(move |text| post(Msg::Status(generation, text)))), ..request };
        std::thread::spawn(move || {
            let outcome = finalize(request);
            post(Msg::Finalized(generation, outcome));
        });
    }

    pub(super) fn on_finalized(&mut self, outcome: FinalOutcome) {
        remove_manifest(&self.manifest_path);
        self.completed = true;
        let ui = self.ui();
        match outcome {
            FinalOutcome::Failed { detail, keep_staging, relocatable, salvage } => {
                self.fail_without_commit(&detail, keep_staging, relocatable, salvage)
            }
            FinalOutcome::Delivered { final_dir, notes, partial, recycle, spread } => {
                if let Some(plan) = self.plan.as_mut() {
                    plan.final_dir = final_dir;
                }
                self.spread = spread;
                ui.set_finished(true);
                ui.set_can_open_folder(true);
                ui.set_indeterminate(false);
                ui.set_progress(1.0);
                ui.set_detail_eta("完成".into());
                ui.set_detail_remaining("0 (0 B)".into());
                self.graph.push(1.0, self.meter.current, self.meter.displayed);
                ui.set_graph_area(self.graph.area_path(GRAPH_W, GRAPH_H).into());
                ui.set_graph_progress(1.0);
                self.taskbar(TaskbarState::None, 1.0);

                let recycle_problem = recycle.as_ref().is_some_and(|r| !r.success);
                if partial {
                    ui.set_state(TaskState::Warning);
                    self.set_status("部分完成");
                    ui.set_path_info(format!("{notes}；源压缩包已保留。").into());
                    ui.set_can_copy_details(true);
                    self.reveal();
                } else if let Some(r) = recycle.as_ref().filter(|_| recycle_problem) {
                    ui.set_state(TaskState::Warning);
                    let all_unavailable = !r.items.is_empty() && r.items.iter().all(|i| i.bin_unavailable);
                    ui.set_status_text(if all_unavailable { recycle::BIN_DISABLED } else { "解压完成（源文件回收未完成）" }.into());
                    ui.set_title_text("已完成 100%".into());
                    let failures: Vec<String> = r
                        .items
                        .iter()
                        .filter(|i| !i.recycled)
                        .map(|i| format!("{}：{}", Path::new(&i.path).file_name().unwrap_or_default().to_string_lossy(), i.detail))
                        .collect();
                    let tail =
                        if failures.is_empty() { String::new() } else { format!("（回收未确认：{}）", failures.join("；")) };
                    ui.set_path_info(format!("解压已完成并已逐项校验。{}。{tail}", r.message).into());
                    ui.set_can_copy_details(true);
                    self.reveal();
                    if self.settings.play_sound {
                        std::thread::spawn(|| {
                            effects::play_finished_sound();
                            post(Msg::SoundDone(false));
                        });
                    }
                } else {
                    ui.set_state(TaskState::Done);
                    self.set_status("已完成 100%");
                    let mut text = notes;
                    if let Some(r) = recycle.filter(|r| r.success) {
                        text.push('；');
                        text.push_str(&r.message);
                    }
                    ui.set_path_info(text.into());
                    if self.settings.open_folder_after {
                        self.show_result();
                    }
                    if !self.queue.is_empty() {
                        // More archives are waiting: go straight on to the next one.
                        self.task_done();
                        return;
                    }
                    // Last one: take no more archives (a latecomer opens its own window).
                    self.accepting = false;
                    if self.shown && self.settings.play_sound {
                        // Done: the window goes away at once; the chime plays out after it.
                        let _ = ui.hide();
                        std::thread::spawn(|| {
                            effects::play_finished_sound();
                            post(Msg::SoundDone(true));
                        });
                    } else {
                        // Silent by default: nothing left to show or play.
                        let _ = slint::quit_event_loop();
                    }
                }
            }
        }
        if self.close_requested {
            if self.salvage.take().is_some() {
                // Closed before the user could choose: the decoded part is not kept.
                if let Some(plan) = &self.plan {
                    plan.cleanup_staging();
                }
            }
            self.task_done();
        }
    }
}

impl Controller {
    /// The verdict of a test run ("测试压缩包").
    pub(super) fn on_tested(&mut self, files: u32, bytes: u64, damaged: Vec<String>, damaged_count: u32, reason: &str) {
        self.finished_handled = true;
        self.completed = true;
        let source = self.plan.as_ref().map(|p| p.source_name()).unwrap_or_default();
        if !reason.is_empty() {
            let title = unbox_core::text::describe_test_failure(reason).0;
            let detail = unbox_core::text::test_failure_detail(reason, &damaged, damaged_count);
            self.trigger_error(title, &format!("{source}：{detail}"));
            return;
        }
        let ui = self.ui();
        ui.set_finished(true);
        ui.set_indeterminate(false);
        ui.set_progress(1.0);
        ui.set_detail_eta("完成".into());
        ui.set_state(TaskState::Done);
        self.taskbar(TaskbarState::None, 1.0);
        self.set_status("压缩包完好");
        ui.set_path_info(format!("{source}：{files} 个文件（{}）全部校验通过。", format_bytes(bytes)).into());
        if !self.queue.is_empty() {
            self.task_done();
            return;
        }
        self.attention();
    }
}
