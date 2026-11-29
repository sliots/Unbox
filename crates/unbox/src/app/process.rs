//! The worker process: spawning it inside a kill-on-close job and talking to it.

use super::*;

// ---------------------------------------------------------------------------
// Worker process handle
// ---------------------------------------------------------------------------

#[derive(Clone)]
pub(super) struct WorkerHandle {
    pub(super) generation: u64,
    pub(super) child: Arc<Mutex<Child>>,
    pub(super) stdin: Arc<Mutex<Option<ChildStdin>>>,
}

impl WorkerHandle {
    pub(super) fn send(&self, command: &WorkerCommand) {
        if let Some(stdin) = self.stdin.lock().unwrap().as_mut() {
            let _ = writeln!(stdin, "{}", to_line(command));
            let _ = stdin.flush();
        }
    }

    pub(super) fn close_stdin(&self) {
        self.stdin.lock().unwrap().take();
    }

    pub(super) fn try_exit(&self) -> Option<i32> {
        self.child.lock().unwrap().try_wait().ok().flatten().map(|s| s.code().unwrap_or(-1))
    }

    pub(super) fn wait_exit(&self, timeout: Duration) -> Option<i32> {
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

    pub(super) fn kill(&self) {
        let _ = self.child.lock().unwrap().kill();
    }

    /// Wait for the worker to leave (killing it if needed) before cleaning staging, so
    /// no file is still open while it is removed.
    pub(super) fn stop_and_cleanup(&self, plan: Option<&ExtractionPlan>, manifest: &str) {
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

pub(super) fn remove_manifest(path: &str) {
    if !path.is_empty() {
        let _ = std::fs::remove_file(path);
    }
}

pub(super) type Spawned = (WorkerHandle, crate::win::job::Job, std::process::ChildStdout, std::process::ChildStderr);

/// Start `unbox --worker --managed <args>` inside a kill-on-close job and send `start`.
pub(super) fn spawn_process(args: &[OsString], generation: u64) -> std::io::Result<Spawned> {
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

/// Start the extraction worker for `plan`.
pub(super) fn spawn_worker_process(
    plan: &ExtractionPlan,
    manifest: &str,
    code_page: u32,
    attempt: Attempt,
    generation: u64,
    flags: &[&str],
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
    args.extend(flags.iter().map(OsString::from));
    spawn_process(&args, generation)
}

pub(super) fn new_manifest_path(plan: &ExtractionPlan) -> String {
    Path::new(&plan.parent).join(format!(".unbox_manifest_{}.json", plan::random_token())).to_string_lossy().into_owned()
}
