//! The password book window (`unbox --passwords`, "管理密码本…" in the right-click
//! settings menu): see, add and delete remembered passwords.

use super::*;
use unbox_core::passbook::{Entry, PasswordBook, GUESS_LIMIT};

/// The book as shown: sorted, and whether the passwords are visible.
pub(super) struct BookView {
    book: PasswordBook,
    shown: bool,
    /// "清空全部" was pressed once; the second press clears.
    clear_armed: bool,
}

fn now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

fn used_label(entry: &Entry, now: u64) -> String {
    if entry.uses == 0 {
        return "手动添加".into();
    }
    let days = now.saturating_sub(entry.last_used) / 86_400;
    let when = match days {
        0 => "今天".to_string(),
        1 => "昨天".to_string(),
        n => format!("{n} 天前"),
    };
    format!("成功 {} 次 · {when}", entry.uses)
}

impl Controller {
    pub(super) fn open_password_book(&mut self) {
        let mut book = crate::passwords::load();
        book.sort();
        self.book = Some(BookView { book, shown: false, clear_armed: false });
        self.prompt = PromptCtx::Passwords;
        self.show_prompt(PromptKind::Passwords, "密码本", "关闭");
        self.ui().set_prompt_dismiss("清空全部".into());
        self.refresh_book();
    }

    fn refresh_book(&self) {
        let Some(view) = &self.book else { return };
        let now = now();
        let rows: Vec<PasswordRow> = view
            .book
            .entries
            .iter()
            .map(|e| PasswordRow {
                text: if view.shown { e.password.clone().into() } else { "•".repeat(e.password.chars().count().clamp(4, 12)).into() },
                detail: used_label(e, now).into(),
            })
            .collect();
        let ui = self.ui();
        ui.set_password_rows(ModelRc::new(VecModel::from(rows)));
        let mut detail = format!(
            "{} 个密码。打开加密的压缩包时，按成功次数从多到少自动尝试前 {GUESS_LIMIT} 个；密码只为当前 Windows 用户加密保存在本机。",
            view.book.entries.len()
        );
        if !self.settings.remember_passwords {
            detail.push_str("自动记录已关闭（右键菜单 › Unbox 设置）。");
        }
        ui.set_prompt_detail(detail.into());
    }

    fn save_book(&mut self) {
        let saved = self.book.as_ref().is_some_and(|v| crate::passwords::save(&v.book));
        self.ui().set_prompt_error(if saved { SharedString::default() } else { "无法保存密码本。".into() });
        self.refresh_book();
    }

    pub(super) fn book_remove(&mut self, index: i32) {
        let Some(view) = self.book.as_mut() else { return };
        if index >= 0 && (index as usize) < view.book.entries.len() {
            view.book.entries.remove(index as usize);
            self.save_book();
        }
    }

    pub(super) fn book_add(&mut self) {
        let ui = self.ui();
        let password = ui.get_prompt_input().to_string();
        let Some(view) = self.book.as_mut() else { return };
        if password.is_empty() {
            ui.set_prompt_error("请输入要添加的密码。".into());
            return;
        }
        if view.book.contains(&password) {
            ui.set_prompt_error("这个密码已在密码本中。".into());
            return;
        }
        view.book.entries.push(Entry { password, uses: 0, last_used: now() });
        view.book.sort();
        view.book.entries.truncate(unbox_core::passbook::CAPACITY);
        ui.set_prompt_input(SharedString::default());
        self.save_book();
    }

    pub(super) fn book_reveal(&mut self, shown: bool) {
        if let Some(view) = self.book.as_mut() {
            view.shown = shown;
        }
        self.refresh_book();
    }

    /// "清空全部": the first press asks, the second clears.
    pub(super) fn book_clear(&mut self) {
        let ui = self.ui();
        let Some(view) = self.book.as_mut() else { return };
        if !view.clear_armed {
            view.clear_armed = true;
            ui.set_prompt_dismiss("确认清空".into());
            ui.set_prompt_error("再点一次「确认清空」将删除全部密码。".into());
            return;
        }
        view.clear_armed = false;
        ui.set_prompt_dismiss("清空全部".into());
        if crate::passwords::clear() {
            view.book = PasswordBook::default();
            ui.set_prompt_error(SharedString::default());
        } else {
            ui.set_prompt_error("无法清空密码本。".into());
        }
        self.refresh_book();
    }
}
