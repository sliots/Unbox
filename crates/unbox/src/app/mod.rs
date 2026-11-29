//! The progress window: drives the worker process, shows prompts, and delivers the
//! result.

mod complete;
mod effects;
mod headless;
mod plan;
mod queue;
mod recycle;

pub use headless::{compress_cli, extract_cli};

use effects::{Taskbar, TaskbarState};
use plan::ExtractionPlan;
use queue::Job;
use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel};
use std::cell::RefCell;
use std::collections::VecDeque;
use std::ffi::OsString;
use std::io::{BufRead, BufReader, Write};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use unbox_core::ipc::*;
use unbox_core::manifest::Manifest;
use unbox_core::progress::{EtaEstimator, SpeedGraph, SpeedMeter};
use unbox_core::settings::UserSettings;
use unbox_core::text::{describe_failure, format_bytes, format_duration, format_speed};

slint::include_modules!();

const MIB: u64 = 1024 * 1024;
const GRAPH_W: f64 = 446.0;
/// How long a task runs before its window appears.
const SHOW_DELAY: Duration = Duration::from_millis(1000); // 480 − 2 × 1 px frame − 2 × 16 px margin
const GRAPH_H: f64 = 92.0;

// ---------------------------------------------------------------------------
// Worker process handle
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct WorkerHandle {
    generation: u64,
    child: Arc<Mutex<Child>>,
    stdin: Arc<Mutex<Option<ChildStdin>>>,
}

impl WorkerHandle {
    fn send(&self, command: &WorkerCommand) {
        if let Some(stdin) = self.stdin.lock().unwrap().as_mut() {
            let _ = writeln!(stdin, "{}", to_line(command));
            let _ = stdin.flush();
        }
    }

    fn close_stdin(&self) {
        self.stdin.lock().unwrap().take();
    }

    fn try_exit(&self) -> Option<i32> {
        self.child.lock().unwrap().try_wait().ok().flatten().map(|s| s.code().unwrap_or(-1))
    }

    fn wait_exit(&self, timeout: Duration) -> Option<i32> {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(code) = self.try_exit() {
                return Some(code);
            }
            if Instant::now() >= deadline {
                return None;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn kill(&self) {
        let _ = self.child.lock().unwrap().kill();
    }

    /// Wait for the worker to leave (killing it if needed) before cleaning staging, so
    /// no file is still open while it is removed.
    fn stop_and_cleanup(&self, plan: Option<&ExtractionPlan>, manifest: &str) {
        if self.wait_exit(Duration::from_secs(3)).is_none() {
            self.kill();
            if self.wait_exit(Duration::from_secs(2)).is_none() {
                return;
            }
        }
        if let Some(plan) = plan {
            plan.cleanup_staging();
        }
        remove_manifest(manifest);
    }
}

fn remove_manifest(path: &str) {
    if !path.is_empty() {
        let _ = std::fs::remove_file(path);
    }
}

// ---------------------------------------------------------------------------
// Messages posted to the UI thread
// ---------------------------------------------------------------------------

enum Msg {
    Event(u64, WorkerEvent),
    Exited(u64, i32),
    RetryPrepared(u64, Box<FinishedReport>, RetryPrep),
    Finalized(u64, FinalOutcome),
    SoundDone(bool),
    Stopped,
    /// A status line from the completion thread.
    Status(u64, String),
    /// Another Unbox handed over an archive.
    Queued(Job, Arc<queue::Offer>),
}

enum RetryPrep {
    Prompt { phase: Phase, limit: u64, written: u64, intermediate: u64, available: u64, minimum: u64 },
    Fail(Option<String>),
}

/// What a damaged archive still yielded: kept in staging until the user decides.
struct Salvage {
    report: Box<FinishedReport>,
    manifest: Manifest,
}

enum FinalOutcome {
    Failed { detail: String, keep_staging: bool, relocatable: bool, salvage: Option<Box<Salvage>> },
    Delivered { final_dir: String, notes: String, partial: bool, recycle: Option<recycle::RecycleResult>, spread: Vec<String> },
}

thread_local! {
    static CONTROLLER: RefCell<Option<Rc<RefCell<Controller>>>> = const { RefCell::new(None) };
}

fn post(msg: Msg) {
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(controller) = CONTROLLER.with(|c| c.borrow().clone()) {
            controller.borrow_mut().on_message(msg);
        }
    });
}

fn with_controller(f: impl FnOnce(&mut Controller)) {
    if let Some(controller) = CONTROLLER.with(|c| c.borrow().clone()) {
        f(&mut controller.borrow_mut());
    }
}

// ---------------------------------------------------------------------------
// Controller
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Default)]
struct Attempt {
    outer_limit: Option<u64>,
    inner_limit: Option<u64>,
}

enum PromptCtx {
    None,
    Password { inner: bool },
    InvalidNames,
    Encoding(Vec<u32>),
    RecycleNotice,
    Preview,
    Budget { phase: Phase, limit: u64, intermediate: u64, minimum: u64, report: Box<FinishedReport> },
}

struct Controller {
    ui: slint::Weak<AppWindow>,
    job: Job,
    /// Archives handed over by later Unbox processes, extracted after this one.
    queue: VecDeque<Job>,
    /// New archives are still taken on (false once the window is on its way out).
    accepting: bool,
    /// Tasks finished before the current one, for the "2 / 5" counter.
    done: u32,
    /// Increments per task; delayed actions check it to stay with their task.
    task: u64,
    plan: Option<ExtractionPlan>,
    worker: Option<WorkerHandle>,
    _job: Option<crate::win::job::Job>,
    generation: u64,
    manifest_path: String,
    settings: UserSettings,
    settings_path: PathBuf,
    attempt: Attempt,
    source_identity: Option<VolumeIdentity>,
    taskbar: Option<Taskbar>,
    hwnd: Option<windows_sys::Win32::Foundation::HWND>,
    /// The window has been shown. Quick, uneventful extractions finish without it.
    shown: bool,
    last_taskbar: (TaskbarState, f64),
    wants_attention: bool,

    paused: bool,
    completed: bool,
    finished_handled: bool,
    error_shown: bool,
    closing: bool,
    close_requested: bool,

    total_bytes: u64,
    completed_bytes: u64,
    total_items: u32,
    size_known: bool,
    phase: Option<(Phase, u32)>,
    /// Split volume being read and the volume count (0 when not split).
    volume: (u32, u32),
    /// "Extract here": what landed in the destination folder.
    spread: Vec<String>,
    started: Instant,
    meter: SpeedMeter,
    eta: EtaEstimator,
    graph: SpeedGraph,
    prompt: PromptCtx,
    /// A damaged archive's decoded part, waiting for "保留已解出的文件".
    salvage: Option<Box<Salvage>>,
    /// A compression task's list file and unfinished archive, removed when it ends.
    compress_files: Option<(PathBuf, PathBuf)>,
    /// The entries listed for picking, with the model shown.
    preview: Option<(unbox_core::preview::Preview, Rc<VecModel<PreviewRow>>)>,
}

impl Controller {
    fn ui(&self) -> AppWindow {
        self.ui.upgrade().expect("window alive")
    }

    fn now(&self) -> f64 {
        self.started.elapsed().as_secs_f64()
    }

    /// Change the settings on disk: re-read first, so a switch flipped from the
    /// right-click menu while this window was open is kept.
    fn update_settings(&mut self, change: impl FnOnce(&mut UserSettings)) {
        self.settings = UserSettings::load(&self.settings_path);
        change(&mut self.settings);
        self.settings.save(&self.settings_path);
        crate::assoc::refresh_settings_menu(&self.settings);
    }

    fn send(&self, command: WorkerCommand) {
        if let Some(worker) = &self.worker {
            worker.send(&command);
        }
    }

    fn set_status(&self, text: &str) {
        let ui = self.ui();
        ui.set_status_text(text.into());
        ui.set_title_text(text.into());
    }

    fn taskbar(&mut self, state: TaskbarState, value: f64) {
        self.last_taskbar = (state, value);
        if let Some(taskbar) = self.taskbar.as_mut() {
            taskbar.set(state, value);
        }
    }

    /// Show the window: once the task has run for a while, or when it needs the user
    /// (a prompt, a failure, a partial result). The native polish needs the HWND, which
    /// exists once the window is shown.
    fn reveal(&mut self) {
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

    fn attention(&mut self) {
        self.wants_attention = true;
        self.reveal();
        if let Some(hwnd) = self.hwnd {
            effects::demand_attention(hwnd);
        }
    }

    // ----- lifecycle -----

    /// Show the waiting archives (and refresh the "2/5" counter of the running task).
    fn refresh_queue(&self) {
        let names: Vec<SharedString> = self.queue.iter().map(job_label).collect();
        self.ui().set_queue_names(ModelRc::new(VecModel::from(names)));
        if !self.finished_handled && !self.error_shown && !self.completed {
            self.show_path_info(self.total_items);
        }
    }

    fn queue_remove(&mut self, index: i32) {
        if index >= 0 && self.queue.remove(index as usize).is_some() {
            self.refresh_queue();
        }
    }

    fn queue_first(&mut self, index: i32) {
        if index > 0 {
            if let Some(job) = self.queue.remove(index as usize) {
                self.queue.push_front(job);
                self.refresh_queue();
            }
        }
    }

    /// "（2/5）" while several archives are queued, else empty.
    fn queue_prefix(&self) -> String {
        let total = self.done + 1 + self.queue.len() as u32;
        if total > 1 {
            format!("{}/{total} · ", self.done + 1)
        } else {
            String::new()
        }
    }

    fn show_path_info(&self, items: u32) {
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
            self.ui().set_path_info(format!("{prefix}正在将 {items} 个项目从 {} 解压到 {target}", plan.source_name()).into());
        }
    }

    fn plan_for(&self) -> ExtractionPlan {
        ExtractionPlan::create(&self.job.archive, self.job.to.as_deref(), self.job.here)
    }

    fn start(&mut self) {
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

    fn start_compress(&mut self) {
        // Items selected together arrive as separate jobs: fold them into this one.
        let mut rest = VecDeque::new();
        while let Some(job) = self.queue.pop_front() {
            if self.job.packs_with(&job) {
                self.job.with.push(job.archive);
            } else {
                rest.push_back(job);
            }
        }
        self.queue = rest;
        self.refresh_queue();
        let mut items: Vec<PathBuf> = std::iter::once(self.job.archive.clone()).chain(self.job.with.iter().cloned()).collect();
        items.sort();
        items.dedup();
        items.retain(|p| plan::exists(p));
        let format = self.job.compress.clone().unwrap_or_else(|| "zip".into());
        let Some(parent) = items.first().and_then(|p| p.parent()).map(Path::to_path_buf) else {
            self.trigger_error("压缩失败", "要压缩的文件不存在。");
            return;
        };
        let output = parent.join(compress_name(&items, &format));
        let mut plan = ExtractionPlan::create(&items[0], None, false);
        plan.final_dir = parent.to_string_lossy().into_owned();
        self.plan = Some(plan);
        let name = output.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let prefix = self.queue_prefix();
        self.ui().set_path_info(format!("{prefix}正在将 {} 个项目压缩为 {name}", items.len()).into());
        self.set_status("正在压缩…");
        self.started = Instant::now();
        self.meter.reset(0.0, 0);

        let token = plan::random_token();
        let list = std::env::temp_dir().join(format!("unbox_compress_{token}.json"));
        let temp = parent.join(format!(".unbox_compress_{token}.tmp"));
        let written =
            serde_json::to_vec(&crate::worker::CompressList { items }).ok().is_some_and(|data| std::fs::write(&list, data).is_ok());
        if !written {
            self.trigger_error("压缩失败", "无法写入临时文件列表。");
            return;
        }
        self.compress_files = Some((list.clone(), temp.clone()));
        self.generation += 1;
        let mut command = vec![OsString::from("--compress"), format.into(), "--output".into(), output.into_os_string()];
        command.extend(["--list".into(), list.into_os_string(), "--temp".into(), temp.into_os_string()]);
        match spawn_process(&command, self.generation) {
            Ok((worker, job, stdout, stderr)) => self.attach_worker(worker, job, stdout, stderr),
            Err(e) => {
                self.drop_compress_files();
                self.trigger_error("压缩失败", &e.to_string());
            }
        }
    }

    /// The list file and the unfinished archive of a compression task.
    fn drop_compress_files(&mut self) {
        if let Some((list, temp)) = self.compress_files.take() {
            let _ = std::fs::remove_file(list);
            let _ = std::fs::remove_file(temp);
        }
    }

    fn on_compressed(&mut self, path: String, files: u32, bytes: u64) {
        if let Some((list, _)) = self.compress_files.take() {
            let _ = std::fs::remove_file(list);
        }
        self.finished_handled = true;
        let name = Path::new(&path).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let size = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
        let final_dir = Path::new(&path).parent().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default();
        let notes = format!("已把 {files} 个文件（{}）压缩为 {name}（{}）", format_bytes(bytes), format_bytes(size));
        self.on_finalized(FinalOutcome::Delivered { final_dir, notes, partial: false, recycle: None, spread: vec![path] });
    }

    fn spawn_worker(&mut self) {
        let plan = self.plan.clone().expect("plan");
        if let Err(e) = std::fs::create_dir_all(&plan.staging) {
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
            self.job.preview,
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
    fn attach_worker(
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

    fn on_message(&mut self, msg: Msg) {
        match msg {
            Msg::Event(generation, event) => {
                if generation != self.generation || self.closing || self.finished_handled || self.error_shown || self.completed {
                    return;
                }
                self.on_event(event);
            }
            Msg::Exited(generation, code) => {
                if generation == self.generation && !self.finished_handled && !self.error_shown && !self.completed && !self.closing {
                    let title = if self.job.compress.is_some() { "压缩中断" } else { "解压中断" };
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

    fn on_event(&mut self, event: WorkerEvent) {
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
            WorkerEvent::Compressed { path, files, bytes } => self.on_compressed(path, files, bytes),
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
                self.trigger_error(if compressing { "压缩失败" } else { "解压失败" }, &message);
                self.ui().set_can_relocate(relocatable && !compressing);
            }
            WorkerEvent::PausedAck | WorkerEvent::ResumedAck => {}
        }
    }

    // ----- progress -----

    fn update_progress(&mut self, current_file: Option<&str>) {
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

    fn tick(&mut self) {
        if self.completed || self.paused || self.error_shown || self.closing || self.finished_handled || self.worker.is_none() {
            return;
        }
        self.update_progress(None);
    }

    // ----- user actions -----

    fn pause_resume(&mut self) {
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

    fn toggle_details(&mut self) {
        let ui = self.ui();
        let expanded = !ui.get_expanded();
        ui.set_expanded(expanded);
        self.update_settings(|s| s.is_details_expanded = expanded);
    }

    fn recycle_toggled(&mut self, checked: bool) {
        if checked {
            // Explain once per opt-in what recycling covers.
            self.ui().set_recycle_checked(false);
            self.prompt = PromptCtx::RecycleNotice;
            self.show_prompt(PromptKind::RecycleNotice, "移入回收站", "我知道了");
        } else {
            self.update_settings(|s| s.recycle_on_success = false);
        }
    }

    fn open_folder(&mut self) {
        self.show_result();
        self.request_close();
    }

    /// Show what was delivered in Explorer.
    fn show_result(&self) {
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
    fn copy_details(&mut self) {
        let ui = self.ui();
        let source = self.plan.as_ref().map(|p| p.source.clone()).unwrap_or_else(|| self.job.archive.display().to_string());
        let text = format!("Unbox {}\n压缩包：{source}\n{}\n{}", env!("CARGO_PKG_VERSION"), ui.get_status_text(), ui.get_path_info());
        if crate::win::copy_to_clipboard(&text) {
            self.set_status("已复制详情");
        }
    }

    /// Not enough space here: extract the same archive into a folder the user picks.
    fn relocate(&mut self) {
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

    // ----- prompts -----

    fn show_prompt(&mut self, kind: PromptKind, title: &str, submit: &str) {
        let ui = self.ui();
        ui.set_prompt_title(title.into());
        ui.set_prompt_submit(submit.into());
        ui.set_prompt_choice(0);
        ui.set_prompt_remember(false);
        ui.set_prompt_input(SharedString::default());
        ui.set_prompt_error(SharedString::default());
        ui.set_prompt_dismiss("取消".into());
        ui.set_prompt(kind);
        self.reveal();
        if let Some(hwnd) = self.hwnd {
            unsafe {
                windows_sys::Win32::UI::WindowsAndMessaging::SetForegroundWindow(hwnd);
            }
        }
    }

    fn hide_prompt(&mut self) {
        let ui = self.ui();
        ui.set_prompt(PromptKind::None);
        ui.set_prompt_input(SharedString::default());
        self.prompt = PromptCtx::None;
    }

    fn ask_invalid_names(&mut self, items: Vec<InvalidItem>) {
        if let Some(action) = self.settings.remembered_invalid_action() {
            self.send(WorkerCommand::InvalidCharsResponse { action });
            return;
        }
        let lines: Vec<SharedString> = items.iter().map(|i| format!("• {}  →  {}", i.raw, i.sanitized).into()).collect();
        self.ui().set_invalid_names(ModelRc::new(VecModel::from(lines)));
        self.prompt = PromptCtx::InvalidNames;
        self.show_prompt(PromptKind::InvalidNames, "文件名包含非法字符", "确定应用");
    }

    fn ask_encoding(&mut self, options: Vec<EncodingOption>) {
        if options.is_empty() {
            self.send(WorkerCommand::EncodingResponse { cp: 0 });
            return;
        }
        if self.settings.remember_archive_code_page && self.settings.archive_code_page != 0 {
            self.send(WorkerCommand::EncodingResponse { cp: self.settings.archive_code_page });
            return;
        }
        let choices: Vec<EncodingChoice> = options
            .iter()
            .map(|o| EncodingChoice {
                label: o.label.clone().into(),
                samples: if o.samples.is_empty() {
                    SharedString::default()
                } else {
                    format!("示例：{}", o.samples.join("  /  ")).into()
                },
            })
            .collect();
        self.ui().set_encodings(ModelRc::new(VecModel::from(choices)));
        self.prompt = PromptCtx::Encoding(options.iter().map(|o| o.cp).collect());
        self.show_prompt(PromptKind::Encoding, "选择文件名编码", "应用并继续");
    }

    fn ask_selection(&mut self, items: Vec<ListItem>) {
        let preview = unbox_core::preview::Preview::new(items);
        let model = Rc::new(VecModel::from(preview.rows().into_iter().map(preview_row).collect::<Vec<_>>()));
        let ui = self.ui();
        ui.set_preview_rows(ModelRc::from(model.clone()));
        self.prompt = PromptCtx::Preview;
        self.show_prompt(PromptKind::Preview, "选择要解压的文件", "解压所选");
        ui.set_prompt_detail(preview.summary().into());
        self.preview = Some((preview, model));
    }

    fn preview_changed(&mut self, change: impl FnOnce(&mut unbox_core::preview::Preview)) {
        let ui = self.ui();
        let Some((preview, model)) = self.preview.as_mut() else { return };
        change(preview);
        for (i, row) in preview.rows().into_iter().map(preview_row).enumerate() {
            if model.row_data(i).as_ref() != Some(&row) {
                model.set_row_data(i, row);
            }
        }
        ui.set_prompt_detail(preview.summary().into());
        ui.set_prompt_error(SharedString::default());
    }

    fn prompt_accepted(&mut self) {
        let ui = self.ui();
        match std::mem::replace(&mut self.prompt, PromptCtx::None) {
            PromptCtx::None => {}
            PromptCtx::Password { .. } => {
                let password = ui.get_prompt_input().to_string();
                self.send(WorkerCommand::PasswordResponse { password });
                self.set_status("正在验证密码…");
            }
            PromptCtx::InvalidNames => {
                let action = if ui.get_prompt_choice() == 0 { InvalidCharsAction::BatchRename } else { InvalidCharsAction::Skip };
                if ui.get_prompt_remember() {
                    self.update_settings(|s| s.remember_invalid_action(action));
                }
                self.send(WorkerCommand::InvalidCharsResponse { action });
            }
            PromptCtx::Encoding(cps) => {
                let cp = cps.get(ui.get_prompt_choice().max(0) as usize).copied().unwrap_or(0);
                if ui.get_prompt_remember() && cp != 0 {
                    self.update_settings(|s| {
                        s.archive_code_page = cp;
                        s.remember_archive_code_page = true;
                    });
                }
                self.send(WorkerCommand::EncodingResponse { cp });
            }
            PromptCtx::Preview => {
                let indices = self.preview.as_ref().map(|(p, _)| p.selection()).unwrap_or_default();
                if indices.is_empty() {
                    ui.set_prompt_error("请至少选择一个文件。".into());
                    self.prompt = PromptCtx::Preview;
                    return;
                }
                self.preview = None;
                self.send(WorkerCommand::Selection { indices });
                self.set_status("正在解压所选文件…");
            }
            PromptCtx::RecycleNotice => {
                ui.set_recycle_checked(true);
                self.update_settings(|s| s.recycle_on_success = true);
            }
            PromptCtx::Budget { phase, limit, intermediate, minimum, report } => {
                let input = ui.get_prompt_input().trim().to_string();
                let Some(available) = self.free_mib(intermediate) else {
                    ui.set_prompt_error("无法查询目标目录的可用空间。请检查连接和目录访问权限后重新打开源包。".into());
                    self.prompt = PromptCtx::Budget { phase, limit, intermediate, minimum, report };
                    return;
                };
                if minimum > available {
                    ui.set_prompt_error("目标目录的可用空间不足以提高解压上限。请释放空间后重新打开源包。".into());
                    self.prompt = PromptCtx::Budget { phase, limit, intermediate, minimum, report };
                    return;
                }
                match input.parse::<u64>() {
                    Ok(entered) if input.bytes().all(|b| b.is_ascii_digit()) && entered >= minimum && entered <= available => {
                        self.hide_prompt();
                        if self.close_requested || !self.sources_match(&report.volume_identities, &report.opened_volumes) {
                            self.finalize(report, None);
                        } else {
                            self.retry(phase, entered * MIB);
                        }
                    }
                    _ => {
                        ui.set_prompt_error(format!("请输入 {minimum} 到 {available} MiB 之间的整数。").into());
                        self.prompt = PromptCtx::Budget { phase, limit, intermediate, minimum, report };
                    }
                }
                return;
            }
        }
        self.hide_prompt();
    }

    fn prompt_dismissed(&mut self) {
        match std::mem::replace(&mut self.prompt, PromptCtx::None) {
            PromptCtx::RecycleNotice => {
                self.ui().set_recycle_checked(false);
                self.update_settings(|s| s.recycle_on_success = false);
                self.hide_prompt();
            }
            PromptCtx::Budget { report, .. } => {
                self.hide_prompt();
                self.finalize(report, None);
            }
            PromptCtx::None => self.hide_prompt(),
            PromptCtx::Password { inner: true } => {
                // Keep the inner archive as it is; the outer content is still delivered.
                self.hide_prompt();
                self.send(WorkerCommand::PasswordSkip);
                self.set_status("已保留内层压缩包，正在完成…");
            }
            _ => {
                // Dismissing a question the worker is waiting on cancels the task.
                self.hide_prompt();
                self.request_close();
            }
        }
    }

    // ----- errors -----

    fn trigger_error(&mut self, title: &str, message: &str) {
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

    fn fail_without_commit(&mut self, detail: &str, keep_staging: bool, relocatable: bool, salvage: Option<Box<Salvage>>) {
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

    fn on_finished(&mut self, report: Box<FinishedReport>) {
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

    fn free_mib(&self, intermediate: u64) -> Option<u64> {
        let plan = self.plan.as_ref()?;
        let free = crate::win::disk_free(Path::new(&plan.parent))?;
        Some(free.saturating_sub(intermediate) / MIB)
    }

    fn sources_match(&self, identities: &[VolumeIdentity], opened: &[String]) -> bool {
        sources_match(self.plan.as_ref(), self.source_identity.as_ref(), identities, opened)
    }

    fn on_retry_prepared(&mut self, report: Box<FinishedReport>, prep: RetryPrep) {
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

    fn retry(&mut self, phase: Phase, limit: u64) {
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

    fn finalize(&mut self, report: Box<FinishedReport>, budget_detail: Option<String>) {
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
            status: None,
        };
        let generation = self.generation;
        let request = FinalizeRequest { status: Some(Box::new(move |text| post(Msg::Status(generation, text)))), ..request };
        std::thread::spawn(move || {
            let outcome = finalize(request);
            post(Msg::Finalized(generation, outcome));
        });
    }

    fn on_finalized(&mut self, outcome: FinalOutcome) {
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
            self.task_done();
        }
    }

    // ----- closing -----

    /// The current task is over (delivered, failed and closed, or canceled): go on with
    /// the next queued archive, or leave.
    fn task_done(&mut self) {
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
    fn quit_all(&mut self) {
        self.queue.clear();
        self.refresh_queue();
        self.request_close();
    }

    /// Reset the window and the per-task state, then start `job`.
    fn begin(&mut self, job: Job) {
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
    fn keep_salvage(&mut self) {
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

    fn request_close(&mut self) {
        if self.salvage.take().is_some() {
            // Declined: the decoded part goes with the staging directory.
            if let Some(plan) = &self.plan {
                plan.cleanup_staging();
            }
        }
        if self.finished_handled && !self.completed {
            self.close_requested = true;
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

type Spawned = (WorkerHandle, crate::win::job::Job, std::process::ChildStdout, std::process::ChildStderr);

/// Start `unbox --worker --managed <args>` inside a kill-on-close job and send `start`.
fn spawn_process(args: &[OsString], generation: u64) -> std::io::Result<Spawned> {
    let exe = std::env::current_exe()?;
    let mut command = Command::new(exe);
    command.arg("--worker").arg("--managed").args(args);
    command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    let job = crate::win::job::Job::new()?;
    let mut child = command.spawn()?;
    if let Err(e) = job.assign(&child) {
        let _ = child.kill();
        return Err(e);
    }
    let stdin = child.stdin.take();
    let stdout = child.stdout.take().expect("piped stdout");
    let stderr = child.stderr.take().expect("piped stderr");
    let worker = WorkerHandle { generation, child: Arc::new(Mutex::new(child)), stdin: Arc::new(Mutex::new(stdin)) };
    worker.send(&WorkerCommand::Start);
    Ok((worker, job, stdout, stderr))
}

/// The new archive's name: the one item's name, or the folder's for several.
fn compress_name(items: &[PathBuf], format: &str) -> String {
    let ext = if format == "7z" { "7z" } else { "zip" };
    let base = match items {
        [one] if one.is_dir() => one.file_name().map(|n| n.to_string_lossy().into_owned()),
        [one] => one.file_stem().map(|n| n.to_string_lossy().into_owned()),
        [first, ..] => first.parent().and_then(|p| p.file_name()).map(|n| n.to_string_lossy().into_owned()),
        [] => None,
    };
    format!("{}.{ext}", base.filter(|b| !b.is_empty()).unwrap_or_else(|| "压缩文件".into()))
}

/// Start the extraction worker for `plan`.
fn spawn_worker_process(
    plan: &ExtractionPlan,
    manifest: &str,
    code_page: u32,
    attempt: Attempt,
    generation: u64,
    preview: bool,
) -> std::io::Result<Spawned> {
    let mut args: Vec<OsString> = vec!["--archive".into(), (&plan.source).into(), "--staging".into(), (&plan.staging).into()];
    args.extend(["--manifest".into(), manifest.into()]);
    if code_page != 0 {
        args.extend(["--cp".into(), code_page.to_string().into()]);
    }
    if let Some(limit) = attempt.outer_limit {
        args.extend(["--max-output-bytes".into(), limit.to_string().into()]);
    }
    if let Some(limit) = attempt.inner_limit {
        args.extend(["--max-inner-output-bytes".into(), limit.to_string().into()]);
    }
    if preview {
        args.push("--preview".into());
    }
    spawn_process(&args, generation)
}

fn preview_row(view: unbox_core::preview::RowView) -> PreviewRow {
    PreviewRow {
        name: view.name.into(),
        detail: view.detail.into(),
        depth: view.depth as i32,
        checked: view.checked,
        mixed: view.mixed,
        is_dir: view.is_dir,
    }
}

/// How a waiting job is listed: the archive's file name, and where it goes when that
/// is not the usual folder.
fn job_label(job: &Job) -> SharedString {
    let name = job.archive.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    if let Some(format) = &job.compress {
        return format!(
            "压缩 {name}{} 为 {}",
            if job.with.is_empty() { String::new() } else { format!(" 等 {} 项", job.with.len() + 1) },
            format.to_uppercase()
        )
        .into();
    }
    match (&job.to, job.here) {
        (Some(to), _) => format!("{name} → {}", to.display()).into(),
        (None, true) => format!("{name}（解压到当前文件夹）").into(),
        (None, false) if job.preview => format!("{name}（先选择文件）").into(),
        (None, false) => name.into(),
    }
}

fn new_manifest_path(plan: &ExtractionPlan) -> String {
    Path::new(&plan.parent).join(format!(".unbox_manifest_{}.json", plan::random_token())).to_string_lossy().into_owned()
}

// ---------------------------------------------------------------------------
// Background steps
// ---------------------------------------------------------------------------

fn sources_match(plan: Option<&ExtractionPlan>, source: Option<&VolumeIdentity>, identities: &[VolumeIdentity], opened: &[String]) -> bool {
    let Some(plan) = plan else { return false };
    let source_ok = source.is_some_and(|s| s.matches(&crate::win::capture_identity(&plan.source)));
    let volumes = ordered_volumes(identities, opened);
    source_ok && !volumes.is_empty() && volumes.iter().all(|v| v.valid && v.matches(&crate::win::capture_identity(&v.path)))
}

/// Volumes in the order the worker opened them, each with its captured identity (an
/// invalid placeholder when none was captured, which keeps that volume).
fn ordered_volumes(identities: &[VolumeIdentity], opened: &[String]) -> Vec<VolumeIdentity> {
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

fn prepare_retry(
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

struct FinalizeRequest {
    worker: WorkerHandle,
    report: Box<FinishedReport>,
    budget_detail: Option<String>,
    plan: ExtractionPlan,
    manifest_path: String,
    recycle: bool,
    status: Option<Box<dyn Fn(String) + Send + Sync>>,
}

/// Wait for the worker's exit code, check the finish report against it, then deliver.
fn finalize(request: FinalizeRequest) -> FinalOutcome {
    let FinalizeRequest { worker, report, budget_detail, plan, manifest_path, recycle, status } = request;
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
    deliver(plan, &report, manifest, recycle && !partial && !report.selected_only, partial, status)
}

/// Keep what a damaged archive yielded: delivered like a partial result, never recycled.
fn deliver_salvage(plan: ExtractionPlan, salvage: Salvage, status: Option<Box<dyn Fn(String) + Send + Sync>>) -> FinalOutcome {
    let Salvage { report, manifest } = salvage;
    let outcome = deliver(plan, &report, manifest, false, true, status);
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
fn deliver(
    plan: ExtractionPlan,
    report: &FinishedReport,
    manifest: Manifest,
    recycle: bool,
    partial: bool,
    status: Option<Box<dyn Fn(String) + Send + Sync>>,
) -> FinalOutcome {
    let result = complete::complete(complete::CompletionRequest {
        plan,
        delivery_root: report.delivery_root.clone(),
        manifest,
        recycle,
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

// ---------------------------------------------------------------------------
// Entry point
// ---------------------------------------------------------------------------

pub(crate) fn settings_path() -> PathBuf {
    let base = std::env::var_os("LOCALAPPDATA").map(PathBuf::from).unwrap_or_else(std::env::temp_dir);
    base.join("UnzipProxy").join("settings.json")
}

fn pick_archive() -> Option<PathBuf> {
    let mut dialog = rfd::FileDialog::new().set_title("选择要解压的压缩包");
    for (label, extensions) in unbox_core::catalog::picker_filters() {
        dialog = dialog.add_filter(label, &extensions);
    }
    dialog.add_filter("所有文件", &["*"]).pick_file()
}

/// `unbox [--here] [--preview] [--to <folder>] [archive]`.
fn parse_job(args: &[std::ffi::OsString]) -> Option<Job> {
    // Holding Shift while opening an archive lists its entries first.
    let shift = unsafe { windows_sys::Win32::UI::Input::KeyboardAndMouse::GetKeyState(0x10) } < 0; // VK_SHIFT
    let mut job = Job { archive: PathBuf::new(), here: false, to: None, preview: shift, compress: None, with: Vec::new() };
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        match arg.to_str() {
            Some("--here") => job.here = true,
            Some("--preview") => job.preview = true,
            Some("--compress") => job.compress = iter.next().map(|f| f.to_string_lossy().to_lowercase()),
            Some("--to") => job.to = iter.next().map(PathBuf::from),
            _ if job.archive.as_os_str().is_empty() => job.archive = PathBuf::from(arg),
            _ => {}
        }
    }
    if job.archive.as_os_str().is_empty() {
        if job.compress.is_some() {
            return None;
        }
        job.archive = pick_archive()?;
    }
    Some(job)
}

pub fn run(args: &[std::ffi::OsString]) -> i32 {
    let Some(job) = parse_job(args) else { return 0 };
    // Another Unbox is already at work: queue the archive in its window.
    let mut owner = false;
    for _ in 0..3 {
        match queue::hand_off(&job) {
            queue::HandOff::Accepted => return 0,
            queue::HandOff::Declined => break,
            queue::HandOff::NoOwner => {
                if queue::serve(|job, offer| post(Msg::Queued(job, offer))) {
                    owner = true;
                    break;
                }
                // Another Unbox became the owner a moment ago: hand over to it.
            }
        }
    }
    run_window(job, owner)
}

fn run_window(job: Job, accepting: bool) -> i32 {
    // The UI thread is a single-threaded apartment (taskbar progress, Shell dialogs).
    unsafe {
        let _ = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_APARTMENTTHREADED);
    }
    let settings_path = settings_path();
    let settings = UserSettings::load(&settings_path);

    // Skia's CPU rasterizer: crisp DirectWrite text and anti-aliased shapes without
    // depending on a GPU driver (VMs, Remote Desktop). The window has no native frame;
    // winit keeps the DWM drop shadow for it.
    let backend = slint::BackendSelector::new()
        .backend_name("winit".into())
        .renderer_name("skia-software".into())
        .with_winit_window_attributes_hook(|attributes| {
            use slint::winit_030::winit::platform::windows::WindowAttributesExtWindows;
            attributes.with_undecorated_shadow(true)
        })
        .select();
    if let Err(e) = backend {
        eprintln!("无法初始化界面：{e}");
        return 1;
    }

    let ui = match AppWindow::new() {
        Ok(ui) => ui,
        Err(e) => {
            eprintln!("无法创建窗口：{e}");
            return 1;
        }
    };
    ui.set_expanded(settings.is_details_expanded);
    ui.set_compressing(job.compress.is_some());
    ui.set_recycle_checked(settings.recycle_on_success);
    ui.set_rounded(effects::is_windows_11());

    let controller = Rc::new(RefCell::new(Controller {
        ui: ui.as_weak(),
        job,
        queue: VecDeque::new(),
        accepting,
        done: 0,
        task: 0,
        plan: None,
        worker: None,
        _job: None,
        generation: 0,
        manifest_path: String::new(),
        settings,
        settings_path,
        attempt: Attempt::default(),
        source_identity: None,
        taskbar: None,
        hwnd: None,
        paused: false,
        completed: false,
        finished_handled: false,
        error_shown: false,
        closing: false,
        close_requested: false,
        total_bytes: 0,
        completed_bytes: 0,
        total_items: 1,
        size_known: false,
        phase: None,
        volume: (0, 0),
        spread: Vec::new(),
        started: Instant::now(),
        meter: SpeedMeter::default(),
        eta: EtaEstimator::default(),
        graph: SpeedGraph::default(),
        prompt: PromptCtx::None,
        salvage: None,
        preview: None,
        compress_files: None,
        shown: false,
        last_taskbar: (TaskbarState::None, 0.0),
        wants_attention: false,
    }));
    CONTROLLER.with(|c| *c.borrow_mut() = Some(controller.clone()));

    ui.on_pause_clicked(|| with_controller(|c| c.pause_resume()));
    ui.on_cancel_clicked(|| with_controller(|c| c.request_close()));
    ui.on_close_clicked(|| with_controller(|c| c.request_close()));
    ui.on_quit_clicked(|| with_controller(|c| c.quit_all()));
    ui.on_copy_details(|| with_controller(|c| c.copy_details()));
    ui.on_relocate(|| with_controller(|c| c.relocate()));
    ui.on_salvage(|| with_controller(|c| c.keep_salvage()));
    ui.on_queue_remove(|index| with_controller(|c| c.queue_remove(index)));
    ui.on_preview_toggle(|row| with_controller(|c| c.preview_changed(|p| p.toggle(row.max(0) as usize))));
    ui.on_preview_all(|value| with_controller(|c| c.preview_changed(|p| p.set_all(value))));
    ui.on_queue_first(|index| with_controller(|c| c.queue_first(index)));
    ui.on_minimize_clicked(|| {
        with_controller(|c| {
            if let Some(hwnd) = c.hwnd {
                effects::minimize(hwnd);
            }
        })
    });
    ui.on_toggle_details(|| with_controller(|c| c.toggle_details()));
    ui.on_recycle_toggled(|checked| with_controller(|c| c.recycle_toggled(checked)));
    ui.on_open_folder(|| with_controller(|c| c.open_folder()));
    ui.on_prompt_accepted(|| with_controller(|c| c.prompt_accepted()));
    ui.on_prompt_dismissed(|| with_controller(|c| c.prompt_dismissed()));
    ui.window().on_close_requested(|| {
        with_controller(|c| c.quit_all());
        slint::CloseRequestResponse::KeepWindowShown
    });

    // Slint applies the animated min/max height as window constraints; this keeps the
    // native window in step even if a platform ignores constraint-driven resizes.
    let sizer = slint::Timer::default();
    let weak = ui.as_weak();
    sizer.start(slint::TimerMode::Repeated, Duration::from_millis(16), move || {
        if let Some(ui) = weak.upgrade() {
            let window = ui.window();
            let wanted = ui.get_shown_height();
            let current = window.size().to_logical(window.scale_factor()).height;
            if (current - wanted).abs() > 0.5 {
                window.set_size(slint::LogicalSize::new(480.0, wanted));
            }
        }
    });

    let ticker = slint::Timer::default();
    ticker.start(slint::TimerMode::Repeated, Duration::from_millis(100), || with_controller(|c| c.tick()));

    // Like Explorer's copy dialog, the window only appears when the task takes a while
    // (or needs the user); a small archive is extracted without any window at all.
    slint::Timer::single_shot(Duration::from_millis(0), || with_controller(|c| c.start()));
    slint::Timer::single_shot(SHOW_DELAY, || {
        with_controller(|c| {
            if c.task == 0 && !c.completed {
                c.reveal();
            }
        })
    });

    let _ = slint::run_event_loop_until_quit();
    // Leaving the process closes the job object, which ends a stray worker.
    CONTROLLER.with(|c| c.borrow_mut().take());
    0
}
