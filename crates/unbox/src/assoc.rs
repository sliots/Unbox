//! Per-user file associations (`unbox register | unregister | status`).
//!
//! Unbox registers itself as an *Open with* candidate (ProgIDs + Capabilities) for
//! every associated catalog format. It never overrides the user's choice: Windows
//! asks, or the user picks Unbox in Settings → Default apps.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use unbox_core::catalog::{associated, ArchiveFormat};
use unbox_core::settings::{Toggle, UserSettings, TOGGLES};
use winreg::enums::*;
use winreg::{RegKey, RegValue};

include!(concat!(env!("OUT_DIR"), "/icon_ids.rs"));

const APP_ID: &str = "Unbox";
const CAPABILITIES: &str = r"Software\Unbox\Capabilities";

fn icon_id(key: &str) -> u16 {
    FORMAT_ICON_IDS
        .iter()
        .find(|(k, _)| *k == key)
        .or_else(|| FORMAT_ICON_IDS.iter().find(|(k, _)| *k == "origin"))
        .map(|(_, id)| *id)
        .unwrap_or(1)
}

/// The executable path to register. A Scoop install lives in a versioned directory
/// next to a `current` junction; registering the junction keeps associations valid
/// across `scoop update`.
pub fn stable_exe() -> PathBuf {
    let exe = std::env::current_exe().unwrap_or_default();
    let exe = std::fs::canonicalize(&exe).map(|p| PathBuf::from(crate::win::fs_strip(&p))).unwrap_or(exe);
    if let (Some(version_dir), Some(name)) = (exe.parent(), exe.file_name()) {
        if let Some(app_dir) = version_dir.parent() {
            let is_scoop = app_dir.parent().and_then(|p| p.file_name()).is_some_and(|n| n.eq_ignore_ascii_case("apps"));
            let current = app_dir.join("current").join(name);
            if is_scoop && version_dir.file_name().is_some_and(|n| n != "current") && current.is_file() {
                return current;
            }
        }
    }
    exe
}

fn open_command(exe: &Path) -> String {
    format!("\"{}\" \"%1\"", exe.display())
}

/// The right-click menu: one "Unbox" entry per catalog extension (whichever app opens
/// it), whose sub-items live in shared keys under `Software\Classes`.
const MENU_VERB: &str = "Unbox";
/// Verbs of Unbox 2.0.9 – 2.0.12 (two top-level entries), removed on register.
const LEGACY_VERBS: [&str; 2] = ["Unbox.Extract", "Unbox.ExtractHere"];
const ARCHIVE_MENU: &str = "Unbox.Menu.Archive";
/// Every other file and folder: compression only.
const ANY_MENU: &str = "Unbox.Menu.Any";
/// Keys (below `Software\Classes`) carrying the menu for every file and every folder.
/// An archive gets the archive menu instead: the verb of its own extension comes first
/// and Explorer shows one verb per name.
const ANY_KEYS: [&str; 2] = [r"*\shell\Unbox", r"Directory\shell\Unbox"];
const SETTINGS_MENU: &str = "Unbox.Menu.Settings";

/// Sub-items: key (sorted by name in the menu), label, arguments before "%1", and
/// whether a separator goes above.
const ARCHIVE_ITEMS: &[(&str, &str, &str, bool)] = &[
    ("1extract", "解压", "", false),
    ("2here", "解压到当前文件夹", "--here", false),
    ("3preview", "选择要解压的文件…", "--preview", false),
    ("3test", "测试压缩包", "--test", false),
    ("4zip", "压缩为 ZIP", "--compress zip", true),
    ("5sevenzip", "压缩为 7Z", "--compress 7z", false),
    ("6pack", "压缩…", "--compress ask", false),
];

const ANY_ITEMS: &[(&str, &str, &str, bool)] = &[
    ("4zip", "压缩为 ZIP", "--compress zip", false),
    ("5sevenzip", "压缩为 7Z", "--compress 7z", false),
    ("6pack", "压缩…", "--compress ask", false),
];

fn write_cascade(key: &RegKey, exe: &Path, menu: &str) -> std::io::Result<()> {
    key.set_value("MUIVerb", &"Unbox")?;
    key.set_value("Icon", &format!("\"{}\",0", exe.display()))?;
    key.set_value("MultiSelectModel", &"Player")?;
    key.set_value("ExtendedSubCommandsKey", &menu)
}

/// The settings sub-menu entry shown at the bottom of each menu.
const SETTINGS_ITEM: &str = "9settings";
const ECF_SEPARATORBEFORE: u32 = 0x20;

fn verb_command(exe: &Path, args: &str) -> String {
    if args.is_empty() {
        open_command(exe)
    } else {
        format!("\"{}\" {args} \"%1\"", exe.display())
    }
}

fn menu_key(suffix: &str, verb: &str) -> String {
    format!(r"SystemFileAssociations\{suffix}\shell\{verb}")
}

fn write_items(classes: &RegKey, menu: &str, exe: &Path, items: &[(&str, &str, &str, bool)]) -> std::io::Result<()> {
    let _ = classes.delete_subkey_all(menu);
    let icon = format!("\"{}\",0", exe.display());
    for (key, label, args, separator) in items {
        let (item, _) = classes.create_subkey(format!(r"{menu}\shell\{key}"))?;
        item.set_value("MUIVerb", label)?;
        item.set_value("Icon", &icon)?;
        // Any number of selected archives: each is queued in one window.
        item.set_value("MultiSelectModel", &"Player")?;
        if *separator {
            item.set_value("CommandFlags", &ECF_SEPARATORBEFORE)?;
        }
        let (cmd, _) = item.create_subkey("command")?;
        cmd.set_value("", &verb_command(exe, args))?;
    }
    let (settings, _) = classes.create_subkey(format!(r"{menu}\shell\{SETTINGS_ITEM}"))?;
    settings.set_value("MUIVerb", &"Unbox 设置")?;
    settings.set_value("Icon", &icon)?;
    settings.set_value("CommandFlags", &ECF_SEPARATORBEFORE)?;
    settings.set_value("ExtendedSubCommandsKey", &SETTINGS_MENU)?;
    Ok(())
}

fn toggle_label(toggle: &Toggle, settings: &UserSettings) -> String {
    format!("{}：{}", toggle.label, if (toggle.get)(settings) { "开" } else { "关" })
}

/// The settings sub-menu: one switch per setting, labelled with its current state, and
/// clearing the password book.
fn write_settings_menu(classes: &RegKey, exe: &Path, settings: &UserSettings) -> std::io::Result<()> {
    let _ = classes.delete_subkey_all(SETTINGS_MENU);
    for (i, toggle) in TOGGLES.iter().enumerate() {
        let (item, _) = classes.create_subkey(format!(r"{SETTINGS_MENU}\shell\{}{}", i + 1, toggle.key))?;
        item.set_value("MUIVerb", &toggle_label(toggle, settings))?;
        let (cmd, _) = item.create_subkey("command")?;
        cmd.set_value("", &format!("\"{}\" settings toggle {}", exe.display(), toggle.key))?;
    }
    let (book, _) = classes.create_subkey(format!(r"{SETTINGS_MENU}\shell\9Passwords"))?;
    book.set_value("MUIVerb", &"管理密码本…")?;
    book.set_value("CommandFlags", &ECF_SEPARATORBEFORE)?;
    let (cmd, _) = book.create_subkey("command")?;
    cmd.set_value("", &format!("\"{}\" --passwords", exe.display()))?;
    Ok(())
}

/// Bring the settings labels in line with `settings` (after a change made in the window
/// or from the menu). Nothing happens when the menu is not registered.
pub fn refresh_settings_menu(settings: &UserSettings) {
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let Ok(classes) = hkcu.open_subkey_with_flags(r"Software\Classes", KEY_ALL_ACCESS) else { return };
    let Ok(menu) = classes.open_subkey(format!(r"{SETTINGS_MENU}\shell")) else { return };
    for (i, toggle) in TOGGLES.iter().enumerate() {
        if let Ok(item) = menu.open_subkey_with_flags(format!("{}{}", i + 1, toggle.key), KEY_SET_VALUE) {
            let _ = item.set_value("MUIVerb", &toggle_label(toggle, settings));
        }
    }
}

fn prog_id(format: &ArchiveFormat) -> String {
    format!("{APP_ID}{}", format.suffix)
}

pub fn register(exe: &Path) -> std::io::Result<usize> {
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let (classes, _) = hkcu.create_subkey(r"Software\Classes")?;
    let (caps, _) = hkcu.create_subkey(CAPABILITIES)?;
    let (assoc, _) = caps.create_subkey("FileAssociations")?;
    let command = open_command(exe);
    let exe_text = exe.display().to_string();

    // Windows may remember an "Open with" choice by executable name.
    let (app_cmd, _) = classes.create_subkey(r"Applications\unbox.exe\shell\open\command")?;
    app_cmd.set_value("", &command)?;
    let (app_key, _) = classes.create_subkey(r"Applications\unbox.exe")?;
    app_key.set_value("FriendlyAppName", &"Unbox")?;

    caps.set_value("ApplicationName", &"Unbox")?;
    caps.set_value("ApplicationDescription", &"双击即解压")?;
    caps.set_value("ApplicationIcon", &format!("\"{exe_text}\",0"))?;
    let (registered, _) = hkcu.create_subkey(r"Software\RegisteredApplications")?;
    registered.set_value(APP_ID, &CAPABILITIES)?;

    let mut count = 0;
    for format in associated() {
        let id = prog_id(format);
        let (prog, _) = classes.create_subkey(&id)?;
        prog.set_value("", &format.display_name)?;
        prog.set_value("FriendlyTypeName", &format.display_name)?;
        let (icon, _) = prog.create_subkey("DefaultIcon")?;
        icon.set_value("", &format!("\"{exe_text}\",-{}", icon_id(&format.icon_key)))?;
        let (open, _) = prog.create_subkey(r"shell\open")?;
        open.set_value("FriendlyAppName", &"Unbox")?;
        let (cmd, _) = prog.create_subkey(r"shell\open\command")?;
        cmd.set_value("", &command)?;

        let (open_with, _) = classes.create_subkey(format!(r"{}\OpenWithProgids", format.suffix))?;
        open_with.set_raw_value(&id, &RegValue { vtype: REG_NONE, bytes: Vec::new().into() })?;
        assoc.set_value(&format.suffix, &id)?;

        for verb in LEGACY_VERBS {
            let _ = classes.delete_subkey_all(menu_key(&format.suffix, verb));
        }
        let (key, _) = classes.create_subkey(menu_key(&format.suffix, MENU_VERB))?;
        write_cascade(&key, exe, ARCHIVE_MENU)?;
        count += 1;
    }
    write_items(&classes, ARCHIVE_MENU, exe, ARCHIVE_ITEMS)?;
    write_items(&classes, ANY_MENU, exe, ANY_ITEMS)?;
    for path in ANY_KEYS {
        let (key, _) = classes.create_subkey(path)?;
        write_cascade(&key, exe, ANY_MENU)?;
    }
    write_settings_menu(&classes, exe, &UserSettings::load(&crate::app::settings_path()))?;
    notify_shell();
    Ok(count)
}

fn command_is_ours(command: &str) -> bool {
    let lower = command.to_ascii_lowercase();
    ["\\unbox.exe\" \"%1\"", "\\unbox.exe\" --here \"%1\"", "\\unzipproxy.exe\" \"%1\""].iter().any(|s| lower.ends_with(s))
        && lower.starts_with('"')
}

pub fn unregister() -> Vec<String> {
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let mut failures = Vec::new();
    let Ok(classes) = hkcu.open_subkey_with_flags(r"Software\Classes", KEY_ALL_ACCESS) else { return failures };
    let registered = hkcu.open_subkey_with_flags(r"Software\RegisteredApplications", KEY_ALL_ACCESS).ok();
    let mut known: Vec<String> = associated().map(|f| f.suffix.clone()).collect();

    for id in [APP_ID, "UnzipProxy"] {
        let cap_path = format!(r"Software\{id}\Capabilities");
        let cap = hkcu.open_subkey_with_flags(&cap_path, KEY_ALL_ACCESS).ok();
        let assoc = cap.as_ref().and_then(|c| c.open_subkey_with_flags("FileAssociations", KEY_ALL_ACCESS).ok());
        if let Some(assoc) = &assoc {
            known.extend(assoc.enum_values().filter_map(|v| v.ok()).map(|(name, _)| name));
        }
        known.sort();
        known.dedup();
        for ext in &known {
            if !ext.starts_with('.') || ext.len() < 2 || !ext[1..].bytes().all(|b| b.is_ascii_alphanumeric()) {
                continue;
            }
            let pid = format!("{id}{ext}");
            let owned_mapping = assoc.as_ref().and_then(|a| a.get_value::<String, _>(ext).ok()).as_deref() == Some(pid.as_str());
            let owned_prog = classes
                .open_subkey(format!(r"{pid}\shell\open\command"))
                .and_then(|k| k.get_value::<String, _>(""))
                .is_ok_and(|c| command_is_ours(&c));
            if let Ok(open_with) = classes.open_subkey_with_flags(format!(r"{ext}\OpenWithProgids"), KEY_ALL_ACCESS) {
                if open_with.get_raw_value(&pid).is_ok() {
                    if let Err(e) = open_with.delete_value(&pid) {
                        failures.push(format!("{pid} - {e}"));
                    }
                }
            }
            if owned_mapping || owned_prog {
                if let Err(e) = classes.delete_subkey_all(&pid) {
                    if e.kind() != std::io::ErrorKind::NotFound {
                        failures.push(format!("{pid} - {e}"));
                    }
                }
            }
            if owned_mapping {
                let _ = assoc.as_ref().unwrap().delete_value(ext);
            }
            for verb in LEGACY_VERBS {
                let key = menu_key(ext, verb);
                let ours = classes
                    .open_subkey(format!(r"{key}\command"))
                    .and_then(|k| k.get_value::<String, _>(""))
                    .is_ok_and(|c| command_is_ours(&c));
                if ours {
                    if let Err(e) = classes.delete_subkey_all(&key) {
                        failures.push(format!("{key} - {e}"));
                    }
                }
            }
            let key = menu_key(ext, MENU_VERB);
            let ours = classes
                .open_subkey(&key)
                .and_then(|k| k.get_value::<String, _>("ExtendedSubCommandsKey"))
                .is_ok_and(|v| v.starts_with("Unbox.Menu."));
            if ours {
                if let Err(e) = classes.delete_subkey_all(&key) {
                    failures.push(format!("{key} - {e}"));
                }
            }
        }
        if let Some(registered) = &registered {
            if registered.get_value::<String, _>(id).ok().as_deref() == Some(cap_path.as_str()) {
                let _ = registered.delete_value(id);
            }
        }
        if cap.is_some() {
            let _ = hkcu.delete_subkey_all(format!(r"Software\{id}"));
        }
    }
    for path in ANY_KEYS {
        let ours = classes
            .open_subkey(path)
            .and_then(|k| k.get_value::<String, _>("ExtendedSubCommandsKey"))
            .is_ok_and(|v| v.starts_with("Unbox.Menu."));
        if ours {
            if let Err(e) = classes.delete_subkey_all(path) {
                failures.push(format!("{path} - {e}"));
            }
        }
    }
    for menu in [ARCHIVE_MENU, ANY_MENU, SETTINGS_MENU] {
        if let Err(e) = classes.delete_subkey_all(menu) {
            if e.kind() != std::io::ErrorKind::NotFound {
                failures.push(format!("{menu} - {e}"));
            }
        }
    }
    for exe in ["unbox.exe", "Unbox.exe", "UnzipProxy.exe"] {
        let path = format!(r"Applications\{exe}");
        let ours = classes
            .open_subkey(format!(r"{path}\shell\open\command"))
            .and_then(|k| k.get_value::<String, _>(""))
            .is_ok_and(|c| command_is_ours(&c));
        if ours {
            let _ = classes.delete_subkey_all(&path);
        }
    }
    notify_shell();
    failures
}

pub fn status(exe: &Path) -> String {
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let caps = hkcu.open_subkey(format!(r"{CAPABILITIES}\FileAssociations")).ok();
    let registered = hkcu.open_subkey(r"Software\RegisteredApplications").and_then(|k| k.get_value::<String, _>(APP_ID)).ok();
    if caps.is_none() && registered.is_none() {
        return "未登记".into();
    }
    let command = open_command(exe);
    let total = associated().count();
    let ok = associated().all(|format| {
        let id = prog_id(format);
        caps.as_ref().and_then(|c| c.get_value::<String, _>(&format.suffix).ok()).as_deref() == Some(id.as_str())
            && hkcu
                .open_subkey(format!(r"Software\Classes\{id}\shell\open\command"))
                .and_then(|k| k.get_value::<String, _>(""))
                .is_ok_and(|c| c == command)
            && hkcu.open_subkey(format!(r"Software\Classes\{}\OpenWithProgids", format.suffix)).is_ok_and(|k| k.get_raw_value(&id).is_ok())
            && hkcu
                .open_subkey(format!(r"Software\Classes\{}", menu_key(&format.suffix, MENU_VERB)))
                .and_then(|k| k.get_value::<String, _>("ExtendedSubCommandsKey"))
                .is_ok_and(|v| v == ARCHIVE_MENU)
    });
    let menu_ok = ARCHIVE_ITEMS.iter().all(|(key, _, args, _)| {
        hkcu.open_subkey(format!(r"Software\Classes\{ARCHIVE_MENU}\shell\{key}\command"))
            .and_then(|k| k.get_value::<String, _>(""))
            .is_ok_and(|c| c == verb_command(exe, args))
    });
    let any_ok = ANY_KEYS.iter().all(|path| {
        hkcu.open_subkey(format!(r"Software\Classes\{path}"))
            .and_then(|k| k.get_value::<String, _>("ExtendedSubCommandsKey"))
            .is_ok_and(|v| v == ANY_MENU)
    });
    let ok = ok && menu_ok && any_ok;
    if ok && registered.as_deref() == Some(CAPABILITIES) {
        format!("完整登记（{total} 项，含右键菜单）")
    } else {
        "部分登记或指向旧目录，请运行 unbox register 修复".into()
    }
}

fn notify_shell() {
    use windows_sys::Win32::UI::Shell::{SHChangeNotify, SHCNE_ASSOCCHANGED, SHCNF_IDLIST};
    unsafe { SHChangeNotify(SHCNE_ASSOCCHANGED as i32, SHCNF_IDLIST, std::ptr::null(), std::ptr::null()) };
}

pub fn open_default_apps_settings() {
    let _ = std::process::Command::new("explorer.exe").arg(format!("ms-settings:defaultapps?registeredAppUser={APP_ID}")).spawn();
}

const HELP: &str = "Unbox — 双击即解压

用法:
  unbox [--here] [--preview] [--to <文件夹>] [压缩包]
                           打开进度窗口并解压（无参数时弹出文件选择框）；
                           --here 直接解压到当前文件夹，--to 解压到指定文件夹；
                           --preview（或按住 Shift 打开）先列出内容，只解压勾选的文件；
                           同时打开多个压缩包时在同一个窗口里依次解压
  unbox --compress zip|7z|ask <文件或文件夹>
                           在窗口中压缩（右键“压缩为 ZIP / 7Z”）；同时选中的多项压成一个包；
                           ask（右键“压缩…”）先选格式、级别、密码、分卷，或添加到已有压缩包
  unbox --test <压缩包>     在窗口中测试压缩包（右键“测试压缩包”），不写入任何文件
  unbox --passwords        打开密码本窗口（右键“Unbox 设置 › 管理密码本…”）
  unbox register [--no-settings]
                           为当前用户登记文件关联，并打开“默认应用”设置
  unbox unregister         移除当前用户的 Unbox 文件关联
  unbox status             查看关联状态
  unbox compress [--format zip|7z] [--level 0|1|5|9] [--password <密码>] [--encrypt-names]
                 [--volume <MB>] [--update <已有压缩包>] [--output <文件>] <文件或文件夹>...
                           无窗口压缩，成功时输出压缩包路径
  unbox test <压缩包> [--password <密码>]
                           无窗口测试，退出码 0 完好 / 2 损坏或密码错误 / 1 无法测试
  unbox extract <压缩包> [--password <密码>] [--skip-invalid] [--cp <代码页>] [--recycle] [--here] [--to <文件夹>]
                           [--salvage] [--only <文字>]
                           无窗口解压，成功时输出目标目录（退出码 0 成功 / 2 部分完成 / 1 失败）
  unbox settings [toggle|on|off <名称>]
                           查看或切换设置（右键菜单“Unbox 设置”里也能切换）：
                           PlaySound / RecycleOnSuccess / OpenFolderAfter / UnpackNested / RememberPasswords
  unbox passwords [clear | remove <密码>]
                           查看密码本（按成功次数排序）、清空或删除一条
  unbox --version          显示版本";

/// `unbox settings …`: print the switches, or flip one and relabel the menu.
fn settings_cli(args: &[OsString]) -> i32 {
    let path = crate::app::settings_path();
    let mut settings = UserSettings::load(&path);
    let words: Vec<String> = args.iter().map(|a| a.to_string_lossy().into_owned()).collect();
    match words.iter().map(String::as_str).collect::<Vec<_>>().as_slice() {
        [] => {
            for toggle in TOGGLES {
                println!("{:<18} {}  {}", toggle.key, if (toggle.get)(&settings) { "开" } else { "关" }, toggle.label);
            }
            0
        }
        [action @ ("toggle" | "on" | "off"), name] => {
            let Some(toggle) = unbox_core::settings::toggle(name) else {
                eprintln!("未知设置：{name}");
                return 1;
            };
            let value = match *action {
                "on" => true,
                "off" => false,
                _ => !(toggle.get)(&settings),
            };
            (toggle.set)(&mut settings, value);
            settings.save(&path);
            refresh_settings_menu(&settings);
            println!("{}：{}", toggle.label, if value { "开" } else { "关" });
            0
        }
        _ => {
            eprintln!("用法：unbox settings [toggle|on|off <名称>]");
            1
        }
    }
}

/// `unbox passwords …`: list, clear or remove remembered passwords.
fn passwords_cli(args: &[OsString]) -> i32 {
    let words: Vec<String> = args.iter().map(|a| a.to_string_lossy().into_owned()).collect();
    match words.iter().map(String::as_str).collect::<Vec<_>>().as_slice() {
        [] => {
            let Some(mut book) = crate::passwords::load() else {
                eprintln!("无法读取密码本（文件可能已损坏，或不属于当前 Windows 用户）。");
                return 1;
            };
            book.sort();
            if book.entries.is_empty() {
                println!("密码本是空的。");
            }
            for entry in &book.entries {
                println!("{:>4} 次  {}", entry.uses, entry.password);
            }
            0
        }
        ["clear"] => {
            if crate::passwords::clear() {
                println!("已清空密码本。");
                0
            } else {
                eprintln!("无法清空密码本。");
                1
            }
        }
        ["remove", password] => {
            let mut removed = false;
            match crate::passwords::update(|book| {
                removed = book.remove(password);
                removed
            }) {
                Some(_) if removed => {
                    println!("已删除。");
                    0
                }
                Some(_) => {
                    eprintln!("密码本里没有这一条。");
                    1
                }
                None => {
                    eprintln!("无法读取或保存密码本。");
                    1
                }
            }
        }
        _ => {
            eprintln!("用法：unbox passwords [clear | remove <密码>]");
            1
        }
    }
}

pub fn cli(command: &str, args: &[OsString]) -> i32 {
    let exe = stable_exe();
    match command {
        "register" => match register(&exe) {
            Ok(count) => {
                println!("[OK] 已为当前用户登记 {count} 个文件关联和右键菜单 → {}", exe.display());
                if !args.iter().any(|a| a == "--no-settings") {
                    println!("请在“默认应用”中把需要双击解压的扩展名设为由 Unbox 打开。");
                    open_default_apps_settings();
                }
                0
            }
            Err(e) => {
                eprintln!("登记失败：{e}");
                1
            }
        },
        "unregister" => {
            let failures = unregister();
            if failures.is_empty() {
                println!("[OK] 已移除当前用户的 Unbox 文件关联。");
                0
            } else {
                for failure in failures {
                    eprintln!("{failure}");
                }
                1
            }
        }
        "status" => {
            println!("[关联状态] {}", status(&exe));
            0
        }
        "settings" => settings_cli(args),
        "passwords" => passwords_cli(args),
        "--version" | "-V" => {
            println!("unbox {}", env!("CARGO_PKG_VERSION"));
            0
        }
        _ => {
            println!("{HELP}");
            0
        }
    }
}
