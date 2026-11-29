//! Progress display and the buttons pressed while a task runs.

use super::*;

impl Controller {
    // ----- progress -----

    pub(super) fn update_progress(&mut self, current_file: Option<&str>) {
        let ui = self.ui();
        if let Some(file) = current_file {
            ui.set_detail_name(file.into());
        }
        let determinate = self.size_known && self.total_bytes > 0;
        ui.set_indeterminate(!determinate);
        let progress = if determinate { (self.completed_bytes as f64 / self.total_bytes as f64).clamp(0.0, 1.0) } else { 0.0 };
        ui.set_progress(progress as f32);
        let mut status = if determinate {
            format!("已完成 {:.0}%", progress * 100.0)
        } else {
            format!("已解出 {}", format_bytes(self.completed_bytes))
        };
        if let Some((_, layer @ 1..)) = self.phase {
            status.push_str(&format!(" · 第 {} 层", layer + 1));
        } else if self.volume.1 > 1 {
            status.push_str(&format!(" · 分卷 {}/{}", self.volume.0.max(1), self.volume.1));
        }
        if self.paused {
            status = format!("已暂停 · {status}");
        }
        self.set_status(&status);
        let taskbar_state = if self.paused {
            TaskbarState::Paused
        } else if determinate {
            TaskbarState::Normal
        } else {
            TaskbarState::Indeterminate
        };
        self.taskbar(taskbar_state, progress);

        let now = self.now();
        self.meter.sample(now, self.completed_bytes, self.paused);
        self.graph.push(progress, self.meter.current, self.meter.displayed);
        ui.set_graph_area(self.graph.area_path(GRAPH_W, GRAPH_H).into());
        ui.set_graph_progress(self.graph.progress as f32);
        ui.set_graph_reference_y(self.graph.reference_y(GRAPH_H) as f32);
        ui.set_graph_label(if self.paused {
            "已暂停".into()
        } else {
            format!("速度: {}", format_speed(self.graph.shown_speed())).into()
        });

        if !determinate {
            ui.set_detail_remaining(format!("已解出 {}", format_bytes(self.completed_bytes)).into());
            ui.set_detail_eta("—".into());
            return;
        }
        let remaining = self.total_bytes.saturating_sub(self.completed_bytes);
        let mut items = ((1.0 - progress) * self.total_items as f64).ceil().max(0.0) as u64;
        if remaining > 0 && items == 0 {
            items = 1;
        }
        ui.set_detail_remaining(format!("{items} ({})", format_bytes(remaining)).into());
        let eta = if progress >= 1.0 || remaining == 0 {
            "完成".to_string()
        } else if self.meter.current > 0.1 {
            let seconds = self.eta.update(self.now(), remaining as f64 / MIB as f64 / self.meter.current);
            format!("大约 {}", format_duration(seconds))
        } else if progress > 0.01 {
            "大约 几秒钟".to_string()
        } else {
            "正在计算…".to_string()
        };
        ui.set_detail_eta(eta.into());
    }

    pub(super) fn tick(&mut self) {
        if self.completed || self.paused || self.error_shown || self.closing || self.finished_handled || self.worker.is_none() {
            return;
        }
        self.update_progress(None);
    }

    // ----- user actions -----

    pub(super) fn pause_resume(&mut self) {
        if self.finished_handled || self.completed || self.error_shown {
            return;
        }
        self.paused = !self.paused;
        self.ui().set_state(if self.paused { TaskState::Paused } else { TaskState::Running });
        if self.paused {
            self.update_progress(None);
            self.send(WorkerCommand::Pause);
        } else {
            let now = self.now();
            self.meter.rebase(now, self.completed_bytes);
            self.eta.rebase(now);
            self.update_progress(None);
            self.send(WorkerCommand::Resume);
        }
    }

    pub(super) fn toggle_details(&mut self) {
        let ui = self.ui();
        let expanded = !ui.get_expanded();
        ui.set_expanded(expanded);
        self.update_settings(|s| s.is_details_expanded = expanded);
    }

    pub(super) fn recycle_toggled(&mut self, checked: bool) {
        if checked {
            // Explain once per opt-in what recycling covers.
            self.ui().set_recycle_checked(false);
            self.prompt = PromptCtx::RecycleNotice;
            self.show_prompt(PromptKind::RecycleNotice, "移入回收站", "我知道了");
        } else {
            self.update_settings(|s| s.recycle_on_success = false);
        }
    }

    pub(super) fn open_folder(&mut self) {
        self.show_result();
        self.request_close();
    }

    /// Show what was delivered in Explorer.
    pub(super) fn show_result(&self) {
        if let Some(plan) = &self.plan {
            if let [only] = self.spread.as_slice() {
                // "Extract here" with one entry: show it selected in its folder.
                let mut select = std::ffi::OsString::from("/select,\"");
                select.push(only);
                select.push("\"");
                let _ = Command::new("explorer.exe").raw_arg(select).spawn();
            } else if Path::new(&plan.final_dir).is_dir() {
                let _ = Command::new("explorer.exe").arg(&plan.final_dir).spawn();
            }
        }
    }

    /// Error details on the clipboard, to paste into a message or an issue.
    pub(super) fn copy_details(&mut self) {
        let ui = self.ui();
        let source = self.plan.as_ref().map(|p| p.source.clone()).unwrap_or_else(|| self.job.archive.display().to_string());
        let text = format!("Unbox {}\n压缩包：{source}\n{}\n{}", env!("CARGO_PKG_VERSION"), ui.get_status_text(), ui.get_path_info());
        if crate::win::copy_to_clipboard(&text) {
            self.set_status("已复制详情");
        }
    }

    /// Not enough space here: extract the same archive into a folder the user picks.
    pub(super) fn relocate(&mut self) {
        let start = self.plan.as_ref().map(|p| PathBuf::from(&p.parent));
        let mut dialog = rfd::FileDialog::new().set_title("选择解压位置");
        if let Some(dir) = start {
            dialog = dialog.set_directory(dir);
        }
        let Some(dir) = dialog.pick_folder() else { return };
        let job = Job { to: Some(dir), ..self.job.clone() };
        self.queue.push_front(job);
        self.done = self.done.saturating_sub(1); // The same archive again, not a new one.
        self.request_close();
    }
}
