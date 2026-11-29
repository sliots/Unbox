//! The controller's lifecycle: starting tasks, the worker's events, the queue and closing.

use super::*;

impl Controller {
    pub(super) fn ui(&self) -> AppWindow {
        self.ui.upgrade().expect("window alive")
    }

    pub(super) fn now(&self) -> f64 {
        self.started.elapsed().as_secs_f64()
    }

    /// Change the settings on disk: re-read first, so a switch flipped from the
    /// right-click menu while this window was open is kept.
    pub(super) fn update_settings(&mut self, change: impl FnOnce(&mut UserSettings)) {
        self.settings = UserSettings::load(&self.settings_path);
        change(&mut self.settings);
        self.settings.save(&self.settings_path);
        crate::assoc::refresh_settings_menu(&self.settings);
    }

    pub(super) fn send(&self, command: WorkerCommand) {
        if let Some(worker) = &self.worker {
            worker.send(&command);
        }
    }

    pub(super) fn set_status(&self, text: &str) {
        let ui = self.ui();
        ui.set_status_text(text.into());
        ui.set_title_text(text.into());
    }

    pub(super) fn taskbar(&mut self, state: TaskbarState, value: f64) {
        self.last_taskbar = (state, value);
        if let Some(taskbar) = self.taskbar.as_mut() {
            taskbar.set(state, value);
        }
    }

    /// Show the window: once the task has run for a while, or when it needs the user
    /// (a prompt, a failure, a partial result). The native polish needs the HWND, which
    /// exists once the window is shown.
    pub(super) fn reveal(&mut self) {
        if self.shown {
            return;
        }
        self.shown = true;
        let ui = self.ui();
        if let Err(e) = ui.show() {
            eprintln!("无法显示窗口：{e}");
            return;
        }
        slint::Timer::single_shot(Duration::from_millis(0), || {
            with_controller(|c| {
                let ui = c.ui();
                if let Some(hwnd) = effects::hwnd_of(ui.window()) {
                    effects::polish_window(hwnd);
                    c.hwnd = Some(hwnd);
                    let mut taskbar = Taskbar::new(hwnd);
                    taskbar.set(c.last_taskbar.0, c.last_taskbar.1);
                    c.taskbar = Some(taskbar);
                    if c.wants_attention {
                        effects::demand_attention(hwnd);
                    }
                }
                ui.set_appeared(true);
            });
        });
    }

    pub(super) fn attention(&mut self) {
        self.wants_attention = true;
        self.reveal();
        if let Some(hwnd) = self.hwnd {
            effects::demand_attention(hwnd);
        }
    }

    // ----- lifecycle -----

    /// Show the waiting archives (and refresh the "2/5" counter of the running task).
    pub(super) fn refresh_queue(&self) {
        let names: Vec<SharedString> = self.queue.iter().map(job_label).collect();
        self.ui().set_queue_names(ModelRc::new(VecModel::from(names)));
        if !self.finished_handled && !self.error_shown && !self.completed {
            self.show_path_info(self.total_items);
        }
    }

    pub(super) fn queue_remove(&mut self, index: i32) {
        if index >= 0 && self.queue.remove(index as usize).is_some() {
            self.refresh_queue();
        }
    }

    pub(super) fn queue_first(&mut self, index: i32) {
        if index > 0 {
            if let Some(job) = self.queue.remove(index as usize) {
                self.queue.push_front(job);
                self.refresh_queue();
            }
        }
    }

    /// "（2/5）" while several archives are queued, else empty.
    pub(super) fn queue_prefix(&self) -> String {
        let total = self.done + 1 + self.queue.len() as u32;
        if total > 1 {
            format!("{}/{total} · ", self.done + 1)
        } else {
            String::new()
        }
    }

    pub(super) fn show_path_info(&self, items: u32) {
        if self.job.compress.is_some() {
            return;
        }
        if let Some(plan) = &self.plan {
            let target = if plan.here {
                Path::new(&plan.parent).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| plan.parent.clone())
            } else {
                plan.target_name.clone()
            };
            let prefix = self.queue_prefix();
            let text = if self.job.test {
                format!("{prefix}正在测试 {}（不写入任何文件）", plan.source_name())
            } else {
                format!("{prefix}正在将 {items} 个项目从 {} 解压到 {target}", plan.source_name())
            };
            self.ui().set_path_info(text.into());
        }
    }

    pub(super) fn plan_for(&self) -> ExtractionPlan {
        ExtractionPlan::create(&self.job.archive, self.job.to.as_deref(), self.job.here)
    }

    pub(super) fn start(&mut self) {
        if self.job.passwords {
            self.open_password_book();
            return;
        }
        if self.job.compress.is_some() {
            // Explorer starts one Unbox per selected item: give the others a moment to
            // hand theirs over, then pack them all into one archive.
            let task = self.task;
            self.set_status("正在准备压缩…");
            slint::Timer::single_shot(Duration::from_millis(700), move || {
                with_controller(|c| {
                    if c.task == task && !c.closing {
                        c.start_compress();
                    }
                })
            });
            return;
        }
        if !self.job.archive.is_file() {
            let path = self.job.archive.display().to_string();
            self.trigger_error("文件不存在", &path);
            return;
        }
        self.job.archive = plan::first_volume(&self.job.archive);
        let plan = self.plan_for();
        self.source_identity = Some(crate::win::capture_identity(&plan.source));
        self.plan = Some(plan);
        self.show_path_info(1);
        self.set_status("正在打开压缩包…");
        self.started = Instant::now();
        self.meter.reset(0.0, 0);
        self.spawn_worker();
    }

    pub(super) fn spawn_worker(&mut self) {
        let plan = self.plan.clone().expect("plan");
        // A test writes nothing: no staging directory.
        if let Err(e) = if self.job.test { Ok(()) } else { std::fs::create_dir_all(&plan.staging) } {
            if e.kind() == std::io::ErrorKind::PermissionDenied {
                self.trigger_error(
                    "无法写入解压目录",
                    &format!("Windows 拒绝在「{}」创建暂存目录。解压尚未开始，源压缩包已保留。", plan.parent),
                );
            } else {
                self.trigger_error("解压启动出错", &e.to_string());
            }
            return;
        }
        self.manifest_path = new_manifest_path(&plan);

        self.generation += 1;
        let result = spawn_worker_process(
            &plan,
            &self.manifest_path,
            self.settings.archive_code_page,
            self.attempt,
            self.generation,
            &[(self.job.preview, "--preview"), (self.job.test, "--test")]
                .into_iter()
                .filter_map(|(on, flag)| on.then_some(flag))
                .collect::<Vec<_>>(),
        );

        match result {
            Ok((worker, job, stdout, stderr)) => self.attach_worker(worker, job, stdout, stderr),
            Err(e) => {
                plan.cleanup_staging();
                remove_manifest(&self.manifest_path);
                self.trigger_error("解压启动出错", &e.to_string());
            }
        }
    }

    /// Read the worker's events on a thread and keep its handles.
    pub(super) fn attach_worker(
        &mut self,
        worker: WorkerHandle,
        job: crate::win::job::Job,
        stdout: std::process::ChildStdout,
        stderr: std::process::ChildStderr,
    ) {
        let reader_worker = worker.clone();
        std::thread::spawn(move || {
            let generation = reader_worker.generation;
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                if let Ok(event) = serde_json::from_str::<WorkerEvent>(line.trim()) {
                    post(Msg::Event(generation, event));
                }
            }
            let code = reader_worker.wait_exit(Duration::from_secs(3600 * 24)).unwrap_or(-1);
            post(Msg::Exited(generation, code));
        });
        std::thread::spawn(move || {
            let _ = std::io::copy(&mut BufReader::new(stderr), &mut std::io::sink());
        });
        self.worker = Some(worker);
        self._job = Some(job);
    }

    pub(super) fn on_message(&mut self, msg: Msg) {
        match msg {
            Msg::Event(generation, event) => {
                if generation != self.generation || self.closing || self.finished_handled || self.error_shown || self.completed {
                    return;
                }
                self.on_event(event);
            }
            Msg::Exited(generation, code) => {
                if generation == self.generation && !self.finished_handled && !self.error_shown && !self.completed && !self.closing {
                    let title = if self.job.compress.is_some() {
                        "压缩中断"
                    } else if self.job.test {
                        "测试中断"
                    } else {
                        "解压中断"
                    };
                    self.drop_compress_files();
                    self.trigger_error(title, &format!("工作进程异常退出（退出代码 {code}）"));
                }
            }
            Msg::RetryPrepared(generation, report, prep) => {
                if generation == self.generation {
                    self.on_retry_prepared(report, prep);
                }
            }
            Msg::Finalized(generation, outcome) => {
                if generation == self.generation {
                    self.on_finalized(outcome);
                }
            }
            Msg::SoundDone(auto_close) => {
                if auto_close && !self.close_requested {
                    let _ = slint::quit_event_loop();
                }
            }
            Msg::Stopped => {
                self.drop_compress_files();
                self.task_done();
            }
            Msg::Status(generation, text) => {
                if generation == self.generation && !self.completed {
                    self.set_status(&text);
                }
            }
            Msg::Queued(job, offer) => offer.answer(|| {
                if !self.accepting {
                    return false;
                }
                self.queue.push_back(job);
                self.refresh_queue();
                true
            }),
        }
    }

    pub(super) fn on_event(&mut self, event: WorkerEvent) {
        match event {
            WorkerEvent::Progress { phase, current_file, completed_bytes, total_bytes, size_known, layer, volume, volumes } => {
                // Each layer restarts its byte count.
                if self.phase != Some((phase, layer)) {
                    self.phase = Some((phase, layer));
                    self.meter.reset(self.now(), 0);
                    self.eta.reset();
                }
                self.volume = (volume, volumes);
                self.completed_bytes = completed_bytes;
                self.total_bytes = total_bytes;
                self.size_known = size_known;
                self.update_progress(Some(&current_file));
            }
            WorkerEvent::Init { total_items, total_bytes, size_known, .. } => {
                self.total_items = total_items;
                self.total_bytes = total_bytes;
                self.size_known = size_known;
                if self.job.compress.is_none() {
                    self.show_path_info(total_items);
                }
                self.update_progress(None);
            }
            WorkerEvent::InvalidCharsFound { items } => self.ask_invalid_names(items),
            WorkerEvent::EncodingOptions { options } => self.ask_encoding(options),
            WorkerEvent::Listing { items } => self.ask_selection(items),
            WorkerEvent::PasswordRequest { retry, failures, maybe_damaged, inner } => {
                self.prompt = PromptCtx::Password { inner };
                let ui = self.ui();
                if inner {
                    self.show_prompt(PromptKind::Password, "内层压缩包需要密码", "确定");
                    ui.set_prompt_detail("解出的文件也是压缩包，并且受密码保护。输入密码继续解开，或保留它不解：".into());
                    ui.set_prompt_dismiss("保留，不解这一层".into());
                } else {
                    self.show_prompt(PromptKind::Password, "输入密码", "确定");
                    ui.set_prompt_detail("此压缩包受密码保护，请输入解压密码：".into());
                }
                if maybe_damaged {
                    ui.set_prompt_error(format!("已错 {failures} 次：可能是密码不对，也可能是压缩包已损坏。").into());
                } else if retry {
                    ui.set_prompt_error("密码错误，请重新输入。".into());
                }
            }
            WorkerEvent::PasswordProbing { tried, total } => {
                self.ui().set_indeterminate(true);
                self.set_status(&format!("正在尝试密码 {tried}/{total}"));
            }
            WorkerEvent::Finished(report) => self.on_finished(report),
            WorkerEvent::Compressed { path, files, bytes, volumes, updated } => self.on_compressed(path, files, bytes, volumes, updated),
            WorkerEvent::Tested { files, bytes, damaged, damaged_count, error_reason } => {
                self.on_tested(files, bytes, damaged, damaged_count, &error_reason)
            }
            WorkerEvent::Canceled => self.request_close(),
            WorkerEvent::Error { message, error_reason } => {
                let relocatable = error_reason.as_deref() == Some("insufficient_disk_space");
                let message = match error_reason {
                    // The worker states how much space is needed and free.
                    Some(reason) if relocatable => format!("{message}{}", describe_failure(&reason, -1, "failed")),
                    Some(reason) => describe_failure(&reason, -1, "failed"),
                    None => message,
                };
                let compressing = self.job.compress.is_some();
                if compressing {
                    self.drop_compress_files();
                }
                let title = if compressing {
                    "压缩失败"
                } else if self.job.test {
                    "测试失败"
                } else {
                    "解压失败"
                };
                self.trigger_error(title, &message);
                self.ui().set_can_relocate(relocatable && !compressing && !self.job.test);
            }
            WorkerEvent::PausedAck | WorkerEvent::ResumedAck => {}
        }
    }

    // ----- closing -----

    /// The current task is over (delivered, failed and closed, or canceled): go on with
    /// the next queued archive, or leave.
    pub(super) fn task_done(&mut self) {
        self.done += 1;
        let next = self.queue.pop_front();
        self.refresh_queue();
        match next {
            Some(job) => self.begin(job),
            None => {
                self.accepting = false;
                let _ = slint::quit_event_loop();
            }
        }
    }

    /// Close button in the title bar (or Alt+F4): stop this task and drop the queue.
    pub(super) fn quit_all(&mut self) {
        self.queue.clear();
        self.refresh_queue();
        self.request_close();
    }

    /// Reset the window and the per-task state, then start `job`.
    pub(super) fn begin(&mut self, job: Job) {
        if let Some(worker) = self.worker.take() {
            worker.close_stdin();
        }
        self._job = None;
        self.job = job;
        self.task += 1;
        self.settings = UserSettings::load(&self.settings_path);
        self.plan = None;
        self.manifest_path.clear();
        self.attempt = Attempt::default();
        self.source_identity = None;
        self.paused = false;
        self.completed = false;
        self.finished_handled = false;
        self.error_shown = false;
        self.closing = false;
        self.close_requested = false;
        self.recycle_veto = Arc::default();
        self.total_bytes = 0;
        self.completed_bytes = 0;
        self.total_items = 1;
        self.size_known = false;
        self.phase = None;
        self.volume = (0, 0);
        self.spread.clear();
        self.meter = SpeedMeter::default();
        self.eta.reset();
        self.graph = SpeedGraph::default();
        self.prompt = PromptCtx::None;
        self.salvage = None;
        self.preview = None;
        self.pack_items.clear();
        self.pack_update = None;
        self.book = None;
        self.drop_compress_files();
        self.wants_attention = false;
        let ui = self.ui();
        ui.set_salvage_label(SharedString::default());
        ui.set_prompt(PromptKind::None);
        ui.set_state(TaskState::Running);
        ui.set_finished(false);
        ui.set_can_open_folder(false);
        ui.set_can_copy_details(false);
        ui.set_can_relocate(false);
        ui.set_compressing(self.job.compress.is_some());
        ui.set_controls_enabled(true);
        ui.set_indeterminate(true);
        ui.set_progress(0.0);
        ui.set_graph_area(SharedString::default());
        ui.set_graph_progress(0.0);
        ui.set_graph_label(SharedString::default());
        ui.set_detail_name("准备中...".into());
        ui.set_detail_eta("正在计算...".into());
        ui.set_detail_remaining("正在计算...".into());
        self.taskbar(TaskbarState::Indeterminate, 0.0);
        self.start();
        if !self.shown {
            let task = self.task;
            slint::Timer::single_shot(SHOW_DELAY, move || {
                with_controller(|c| {
                    if c.task == task && !c.completed {
                        c.reveal();
                    }
                })
            });
        }
    }

    /// Take what the damaged archive yielded (the user chose to).
    pub(super) fn keep_salvage(&mut self) {
        let (Some(salvage), Some(plan)) = (self.salvage.take(), self.plan.clone()) else { return };
        self.completed = false;
        let ui = self.ui();
        ui.set_salvage_label(SharedString::default());
        ui.set_finished(false);
        ui.set_can_copy_details(false);
        ui.set_state(TaskState::Verifying);
        self.set_status("正在保留已解出的文件…");
        let generation = self.generation;
        std::thread::spawn(move || {
            let status: Box<dyn Fn(String) + Send + Sync> = Box::new(move |text| post(Msg::Status(generation, text)));
            let outcome = deliver_salvage(plan, *salvage, Some(status));
            post(Msg::Finalized(generation, outcome));
        });
    }

    pub(super) fn request_close(&mut self) {
        if self.salvage.take().is_some() {
            // Declined: the decoded part goes with the staging directory.
            if let Some(plan) = &self.plan {
                plan.cleanup_staging();
            }
        }
        if self.finished_handled && !self.completed {
            self.close_requested = true;
            self.recycle_veto.store(true, std::sync::atomic::Ordering::SeqCst);
            return;
        }
        if !self.completed {
            if let Some(worker) = self.worker.clone() {
                if self.closing {
                    return;
                }
                self.closing = true;
                self.ui().set_controls_enabled(false);
                worker.send(&WorkerCommand::Cancel);
                let plan = self.plan.clone();
                let manifest = self.manifest_path.clone();
                self.ui().set_status_text("正在取消…".into());
                std::thread::spawn(move || {
                    worker.stop_and_cleanup(plan.as_ref(), &manifest);
                    post(Msg::Stopped);
                });
                return;
            }
            if let Some(plan) = &self.plan {
                plan.cleanup_staging();
            }
            remove_manifest(&self.manifest_path);
        }
        self.task_done();
    }
}
