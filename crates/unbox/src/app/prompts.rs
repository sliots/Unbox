//! Questions the worker waits on, and the window's own prompts.

use super::*;

impl Controller {
    // ----- prompts -----

    pub(super) fn show_prompt(&mut self, kind: PromptKind, title: &str, submit: &str) {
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

    pub(super) fn hide_prompt(&mut self) {
        let ui = self.ui();
        ui.set_prompt(PromptKind::None);
        ui.set_prompt_input(SharedString::default());
        self.prompt = PromptCtx::None;
    }

    pub(super) fn ask_invalid_names(&mut self, items: Vec<InvalidItem>) {
        if let Some(action) = self.settings.remembered_invalid_action() {
            self.send(WorkerCommand::InvalidCharsResponse { action });
            return;
        }
        let lines: Vec<SharedString> = items.iter().map(|i| format!("• {}  →  {}", i.raw, i.sanitized).into()).collect();
        self.ui().set_invalid_names(ModelRc::new(VecModel::from(lines)));
        self.prompt = PromptCtx::InvalidNames;
        self.show_prompt(PromptKind::InvalidNames, "文件名包含非法字符", "确定应用");
    }

    pub(super) fn ask_encoding(&mut self, options: Vec<EncodingOption>) {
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

    pub(super) fn ask_selection(&mut self, items: Vec<ListItem>) {
        let preview = unbox_core::preview::Preview::new(items);
        let model = Rc::new(VecModel::from(preview.rows().into_iter().map(preview_row).collect::<Vec<_>>()));
        let ui = self.ui();
        ui.set_preview_rows(ModelRc::from(model.clone()));
        self.prompt = PromptCtx::Preview;
        self.show_prompt(PromptKind::Preview, "选择要解压的文件", "解压所选");
        ui.set_prompt_detail(preview.summary().into());
        self.preview = Some((preview, model));
    }

    pub(super) fn preview_changed(&mut self, change: impl FnOnce(&mut unbox_core::preview::Preview)) {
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

    pub(super) fn prompt_accepted(&mut self) {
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
            PromptCtx::Pack => {
                match self.pack_options_from_ui() {
                    Some(options) => {
                        self.hide_prompt();
                        self.run_pack(options);
                    }
                    None => self.prompt = PromptCtx::Pack,
                }
                return;
            }
            PromptCtx::Passwords => {
                self.hide_prompt();
                self.request_close();
                return;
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

    /// The title bar's close button while a prompt is shown. In the password book window it
    /// closes the window; it must never act as the dismiss button there ("清空全部").
    pub(super) fn prompt_title_closed(&mut self) {
        if matches!(self.prompt, PromptCtx::Passwords) {
            self.prompt = PromptCtx::None;
            self.hide_prompt();
            self.request_close();
        } else {
            self.prompt_dismissed();
        }
    }

    pub(super) fn prompt_dismissed(&mut self) {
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
            PromptCtx::Passwords => {
                self.prompt = PromptCtx::Passwords;
                self.book_clear();
            }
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
}

pub(super) fn preview_row(view: unbox_core::preview::RowView) -> PreviewRow {
    PreviewRow {
        name: view.name.into(),
        detail: view.detail.into(),
        depth: view.depth as i32,
        checked: view.checked,
        mixed: view.mixed,
        is_dir: view.is_dir,
    }
}
