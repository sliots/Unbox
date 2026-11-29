//! The progress window: drives the worker process, shows prompts, and delivers the
//! result.

mod book;
mod complete;
mod controller;
mod delivery;
mod effects;
mod finish;
mod headless;
mod pack;
mod plan;
mod process;
mod progress;
mod prompts;
mod queue;
mod recycle;

pub use headless::{compress_cli, extract_cli};

use delivery::*;
use effects::{Taskbar, TaskbarState};
use pack::{compress_name, compressed_note, remove_pack_files, spawn_pack, PackOptions};
use plan::ExtractionPlan;
use process::*;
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
use std::sync::atomic::AtomicBool;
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
    Password {
        inner: bool,
    },
    InvalidNames,
    Encoding(Vec<u32>),
    RecycleNotice,
    Preview,
    /// The compression options sheet.
    Pack,
    /// The password book window.
    Passwords,
    Budget {
        phase: Phase,
        limit: u64,
        intermediate: u64,
        minimum: u64,
        report: Box<FinishedReport>,
    },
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
    /// Raised by a close request while the result is being committed: keep the source.
    recycle_veto: Arc<AtomicBool>,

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
    /// What a compression task packs, and the existing archive it adds to.
    pack_items: Vec<PathBuf>,
    pack_update: Option<PathBuf>,
    /// The password book window's state.
    book: Option<book::BookView>,
    /// The entries listed for picking, with the model shown.
    preview: Option<(unbox_core::preview::Preview, Rc<VecModel<PreviewRow>>)>,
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
        (None, false) if job.test => format!("测试 {name}").into(),
        (None, false) if job.preview => format!("{name}（先选择文件）").into(),
        (None, false) => name.into(),
    }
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
    let mut job = Job {
        archive: PathBuf::new(),
        here: false,
        to: None,
        preview: shift,
        compress: None,
        test: false,
        passwords: false,
        with: Vec::new(),
    };
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        match arg.to_str() {
            Some("--here") => job.here = true,
            Some("--preview") => job.preview = true,
            Some("--test") => job.test = true,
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
    if args.iter().any(|a| a == "--passwords") {
        // The password book: its own window, never queued behind archives.
        let job = Job {
            archive: PathBuf::new(),
            here: false,
            to: None,
            preview: false,
            compress: None,
            test: false,
            passwords: true,
            with: Vec::new(),
        };
        return run_window(job, false);
    }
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
        recycle_veto: Arc::default(),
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
        pack_items: Vec::new(),
        pack_update: None,
        book: None,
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
    ui.on_pack_pick_existing(|| with_controller(|c| c.pack_pick_existing()));
    ui.on_pack_new_archive(|| with_controller(|c| c.pack_new_archive()));
    ui.on_pack_format_changed(|| with_controller(|c| c.pack_target_changed()));
    ui.on_password_remove(|index| with_controller(|c| c.book_remove(index)));
    ui.on_password_add(|| with_controller(|c| c.book_add()));
    ui.on_passwords_reveal(|shown| with_controller(|c| c.book_reveal(shown)));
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
    ui.on_prompt_title_closed(|| with_controller(|c| c.prompt_title_closed()));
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
