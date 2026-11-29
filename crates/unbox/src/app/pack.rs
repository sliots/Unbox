//! Compression tasks in the window.

use super::*;

impl Controller {
    pub(super) fn start_compress(&mut self) {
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
        if items.is_empty() {
            self.trigger_error("压缩失败", "要压缩的文件不存在。");
            return;
        }
        self.pack_items = items;
        match self.job.compress.clone().unwrap_or_default().as_str() {
            "ask" => self.show_pack_options(),
            format => self.run_pack(PackOptions { format: format.to_string(), ..Default::default() }),
        }
    }

    /// "压缩…": format, level, password, volumes, or an existing archive to add to.
    fn show_pack_options(&mut self) {
        self.pack_update = None;
        let ui = self.ui();
        // Start from what was picked last time (re-read: another window may have packed since).
        let last = UserSettings::load(&self.settings_path);
        ui.set_pack_format(if last.pack_format == "7z" { 1 } else { 0 });
        ui.set_pack_level(last.pack_level.min(3) as i32);
        ui.set_pack_volume(last.pack_volume.min(4) as i32);
        ui.set_pack_password(SharedString::default());
        ui.set_pack_password2(SharedString::default());
        ui.set_pack_encrypt_names(last.pack_encrypt_names);
        self.prompt = PromptCtx::Pack;
        self.show_prompt(PromptKind::Pack, &format!("压缩 {} 个项目", self.pack_items.len()), "开始压缩");
        self.pack_target_changed();
    }

    /// Show where the archive goes, after the format or the target changed.
    pub(super) fn pack_target_changed(&mut self) {
        let ui = self.ui();
        let text = match &self.pack_update {
            Some(existing) => format!("添加到：{}", existing.display()),
            None => {
                let format = if ui.get_pack_format() == 1 { "7z" } else { "zip" };
                format!("新建：{}", compress_name(&self.pack_items, format))
            }
        };
        ui.set_pack_target(text.into());
        ui.set_pack_updating(self.pack_update.is_some());
    }

    /// "添加到已有压缩包…": pick a ZIP or 7Z; its format decides the format.
    pub(super) fn pack_pick_existing(&mut self) {
        let start = self.pack_items.first().and_then(|p| p.parent()).map(Path::to_path_buf);
        let mut dialog = rfd::FileDialog::new().set_title("添加到已有压缩包").add_filter("ZIP / 7Z", &["zip", "7z"]);
        if let Some(dir) = start {
            dialog = dialog.set_directory(dir);
        }
        let Some(existing) = dialog.pick_file() else { return };
        let is_7z = existing.extension().is_some_and(|e| e.eq_ignore_ascii_case("7z"));
        self.ui().set_pack_format(if is_7z { 1 } else { 0 });
        self.pack_update = Some(existing);
        self.pack_target_changed();
    }

    pub(super) fn pack_new_archive(&mut self) {
        self.pack_update = None;
        self.pack_target_changed();
    }

    /// The options sheet was confirmed: `None` keeps it open (the error is shown).
    pub(super) fn pack_options_from_ui(&mut self) -> Option<PackOptions> {
        let ui = self.ui();
        let password = ui.get_pack_password().to_string();
        if password != ui.get_pack_password2().as_str() {
            ui.set_prompt_error("两次输入的密码不一致。".into());
            return None;
        }
        let format = if ui.get_pack_format() == 1 { "7z" } else { "zip" };
        let level = ui.get_pack_level().clamp(0, 3) as u32;
        let volume = ui.get_pack_volume().clamp(0, 4) as u32;
        let encrypt_names = ui.get_pack_encrypt_names();
        // Remember the choices for next time; adding to an archive dictates its
        // format, so that pick does not replace the remembered one.
        let new_archive = self.pack_update.is_none();
        self.update_settings(|s| {
            if new_archive {
                s.pack_format = format.into();
            }
            s.pack_level = level;
            s.pack_volume = volume;
            s.pack_encrypt_names = encrypt_names;
        });
        Some(PackOptions {
            format: format.into(),
            level: [0, 1, 5, 9][level as usize],
            volume: [0, 100 * MIB, 700 * MIB, 1024 * MIB, 4092 * MIB][volume as usize],
            encrypt_names: format == "7z" && !password.is_empty() && encrypt_names,
            password: (!password.is_empty()).then_some(password),
            update: self.pack_update.clone(),
        })
    }

    pub(super) fn run_pack(&mut self, options: PackOptions) {
        let items = self.pack_items.clone();
        let Some(parent) = items.first().and_then(|p| p.parent()).map(Path::to_path_buf) else {
            self.trigger_error("压缩失败", "要压缩的文件不存在。");
            return;
        };
        let output = options.update.clone().unwrap_or_else(|| parent.join(compress_name(&items, &options.format)));
        let mut plan = ExtractionPlan::create(&items[0], None, false);
        plan.final_dir = output.parent().unwrap_or(&parent).to_string_lossy().into_owned();
        self.plan = Some(plan);
        let name = output.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let prefix = self.queue_prefix();
        let text = if options.update.is_some() {
            format!("{prefix}正在把 {} 个项目添加到 {name}", items.len())
        } else {
            format!("{prefix}正在将 {} 个项目压缩为 {name}", items.len())
        };
        self.ui().set_path_info(text.into());
        self.set_status("正在压缩…");
        self.started = Instant::now();
        self.meter.reset(0.0, 0);
        self.generation += 1;
        match spawn_pack(&items, &options, &output, self.generation) {
            Ok(((worker, job, stdout, stderr), list, temp)) => {
                self.compress_files = Some((list, temp));
                self.attach_worker(worker, job, stdout, stderr);
            }
            Err(message) => self.trigger_error("压缩失败", &message),
        }
    }

    /// The list file and the unfinished archive of a compression task.
    pub(super) fn drop_compress_files(&mut self) {
        if let Some((list, temp)) = self.compress_files.take() {
            remove_pack_files(&list, &temp);
        }
    }

    pub(super) fn on_compressed(&mut self, path: String, files: u32, bytes: u64, volumes: u32, updated: bool) {
        if let Some((list, _)) = self.compress_files.take() {
            let _ = std::fs::remove_file(list);
        }
        self.finished_handled = true;
        let name = Path::new(&path).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let size = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
        let final_dir = Path::new(&path).parent().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default();
        let notes = compressed_note(&name, files, bytes, size, volumes, updated);
        self.on_finalized(FinalOutcome::Delivered { final_dir, notes, partial: false, recycle: None, spread: vec![path] });
    }
}

/// The new archive's name: the one item's name, or the folder's for several.
pub(super) fn compress_name(items: &[PathBuf], format: &str) -> String {
    let ext = if format == "7z" { "7z" } else { "zip" };
    let base = match items {
        [one] if one.is_dir() => one.file_name().map(|n| n.to_string_lossy().into_owned()),
        [one] => one.file_stem().map(|n| n.to_string_lossy().into_owned()),
        [first, ..] => first.parent().and_then(|p| p.file_name()).map(|n| n.to_string_lossy().into_owned()),
        [] => None,
    };
    format!("{}.{ext}", base.filter(|b| !b.is_empty()).unwrap_or_else(|| "压缩文件".into()))
}

/// How the result of a compression task is described.
pub(super) fn compressed_note(name: &str, files: u32, bytes: u64, size: u64, volumes: u32, updated: bool) -> String {
    if updated {
        format!("已把 {files} 个文件（{}）添加到 {name}（现为 {}）", format_bytes(bytes), format_bytes(size))
    } else if volumes > 1 {
        format!("已把 {files} 个文件（{}）压缩为 {volumes} 个分卷：{name} …", format_bytes(bytes))
    } else {
        format!("已把 {files} 个文件（{}）压缩为 {name}（{}）", format_bytes(bytes), format_bytes(size))
    }
}

/// What a compression task is asked to make.
#[derive(Clone, Debug)]
pub(super) struct PackOptions {
    pub format: String,
    /// 0 (store), 1, 5 or 9.
    pub level: u32,
    /// Volume size in bytes; 0 for one file.
    pub volume: u64,
    pub password: Option<String>,
    /// 7Z only: encrypt the file names too.
    pub encrypt_names: bool,
    /// Add to this existing archive instead of making a new one.
    pub update: Option<PathBuf>,
}

impl Default for PackOptions {
    fn default() -> Self {
        Self { format: "zip".into(), level: 5, volume: 0, password: None, encrypt_names: false, update: None }
    }
}

/// The list file and the unfinished archive (and its volumes).
pub(super) fn remove_pack_files(list: &Path, temp: &Path) {
    let _ = std::fs::remove_file(list);
    let _ = std::fs::remove_file(temp);
    for index in 1.. {
        let mut volume = temp.as_os_str().to_owned();
        volume.push(format!(".{index:03}"));
        if std::fs::remove_file(PathBuf::from(volume)).is_err() {
            break;
        }
    }
}

/// Write the list file, start the compression worker and hand it the password.
/// Returns the worker, the list file and the temporary archive.
pub(super) fn spawn_pack(
    items: &[PathBuf],
    options: &PackOptions,
    output: &Path,
    generation: u64,
) -> Result<(Spawned, PathBuf, PathBuf), String> {
    let parent = output.parent().ok_or("目标文件夹不存在。")?;
    let token = plan::random_token();
    let list = std::env::temp_dir().join(format!("unbox_compress_{token}.json"));
    let temp = parent.join(format!(".unbox_compress_{token}.tmp"));
    let written = serde_json::to_vec(&crate::worker::CompressList { items: items.to_vec() })
        .ok()
        .is_some_and(|data| std::fs::write(&list, data).is_ok());
    if !written {
        return Err("无法写入临时文件列表。".into());
    }
    let mut command: Vec<OsString> = vec!["--compress".into(), options.format.clone().into(), "--output".into(), output.into()];
    command.extend(["--list".into(), list.clone().into(), "--temp".into(), temp.clone().into()]);
    command.extend(["--level".into(), options.level.to_string().into()]);
    if options.volume > 0 {
        command.extend(["--volume".into(), options.volume.to_string().into()]);
    }
    if options.password.is_some() {
        command.push("--password-stdin".into());
    }
    if options.encrypt_names {
        command.push("--encrypt-names".into());
    }
    if options.update.is_some() {
        command.push("--update".into());
    }
    let spawned = spawn_process(&command, generation).map_err(|e| {
        let _ = std::fs::remove_file(&list);
        e.to_string()
    })?;
    if let Some(password) = &options.password {
        spawned.0.send(&WorkerCommand::Secret { password: password.clone() });
    }
    Ok((spawned, list, temp))
}
