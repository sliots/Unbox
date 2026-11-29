//! Persisted user preferences. The JSON layout is compatible with the settings file
//! written by Unbox 1.x (`%LOCALAPPDATA%\UnzipProxy\settings.json`).

use crate::ipc::InvalidCharsAction;
use serde::{Deserialize, Serialize};
use std::path::Path;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "PascalCase", default)]
pub struct UserSettings {
    pub recycle_on_success: bool,
    /// `ask`, `batch_rename` or `skip`.
    pub invalid_chars_action: String,
    pub remember_invalid_chars_action: bool,
    pub is_details_expanded: bool,
    /// 0 means automatic (system ANSI code page).
    pub archive_code_page: u32,
    pub remember_archive_code_page: bool,
    /// Play the chime when an extraction finishes (off unless turned on).
    pub play_sound: bool,
    /// Keep passwords that worked in the password book and try them first.
    pub remember_passwords: bool,
    /// Unpack an archive found alone inside an archive (up to 4 layers).
    pub unpack_nested: bool,
    /// Open the destination folder once an extraction is delivered.
    pub open_folder_after: bool,
    /// Last choices in the "压缩…" sheet (never the password): `zip` or `7z`,
    /// the level and volume rows as picked, and whether 7z names were encrypted.
    pub pack_format: String,
    pub pack_level: u32,
    pub pack_volume: u32,
    pub pack_encrypt_names: bool,
}

/// A switch the context menu (and `unbox settings`) can flip.
pub struct Toggle {
    /// JSON key, also the name used on the command line.
    pub key: &'static str,
    pub label: &'static str,
    pub get: fn(&UserSettings) -> bool,
    pub set: fn(&mut UserSettings, bool),
}

pub const TOGGLES: &[Toggle] = &[
    Toggle { key: "PlaySound", label: "完成时播放提示音", get: |s| s.play_sound, set: |s, v| s.play_sound = v },
    Toggle {
        key: "RecycleOnSuccess",
        label: "解压成功后把压缩包移入回收站",
        get: |s| s.recycle_on_success,
        set: |s, v| s.recycle_on_success = v,
    },
    Toggle {
        key: "OpenFolderAfter", label: "解压完成后打开文件夹", get: |s| s.open_folder_after, set: |s, v| s.open_folder_after = v
    },
    Toggle { key: "UnpackNested", label: "自动解开套娃压缩包", get: |s| s.unpack_nested, set: |s, v| s.unpack_nested = v },
    Toggle {
        key: "RememberPasswords", label: "记住成功使用的密码", get: |s| s.remember_passwords, set: |s, v| s.remember_passwords = v
    },
];

pub fn toggle(key: &str) -> Option<&'static Toggle> {
    TOGGLES.iter().find(|t| t.key.eq_ignore_ascii_case(key))
}

impl Default for UserSettings {
    fn default() -> Self {
        Self {
            recycle_on_success: false,
            invalid_chars_action: "ask".into(),
            remember_invalid_chars_action: false,
            is_details_expanded: false,
            archive_code_page: 0,
            remember_archive_code_page: false,
            play_sound: false,
            remember_passwords: true,
            unpack_nested: true,
            open_folder_after: false,
            pack_format: "zip".into(),
            pack_level: 2,
            pack_volume: 0,
            pack_encrypt_names: false,
        }
    }
}

impl UserSettings {
    pub fn load(path: &Path) -> Self {
        std::fs::read_to_string(path).ok().and_then(|text| serde_json::from_str(&text).ok()).unwrap_or_default()
    }

    /// Best effort: a failed write never affects extraction.
    pub fn save(&self, path: &Path) {
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Ok(text) = serde_json::to_string_pretty(self) {
            let temp = path.with_extension("json.tmp");
            if std::fs::write(&temp, text).is_ok() && std::fs::rename(&temp, path).is_err() {
                let _ = std::fs::remove_file(&temp);
            }
        }
    }

    /// The remembered answer to the illegal-name prompt, if any.
    pub fn remembered_invalid_action(&self) -> Option<InvalidCharsAction> {
        if !self.remember_invalid_chars_action {
            return None;
        }
        match self.invalid_chars_action.as_str() {
            "batch_rename" => Some(InvalidCharsAction::BatchRename),
            "skip" => Some(InvalidCharsAction::Skip),
            _ => None,
        }
    }

    pub fn remember_invalid_action(&mut self, action: InvalidCharsAction) {
        self.invalid_chars_action = match action {
            InvalidCharsAction::BatchRename => "batch_rename",
            InvalidCharsAction::Skip => "skip",
        }
        .into();
        self.remember_invalid_chars_action = true;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_legacy_file() {
        let legacy = r#"{ "RecycleOnSuccess": true, "InvalidCharsAction": "skip", "RememberInvalidCharsAction": true, "IsDetailsExpanded": true, "ArchiveCodePage": 936, "RememberArchiveCodePage": false }"#;
        let s: UserSettings = serde_json::from_str(legacy).unwrap();
        assert!(s.recycle_on_success && s.is_details_expanded);
        assert!(!s.play_sound, "the chime is off unless turned on");
        assert_eq!(s.remembered_invalid_action(), Some(InvalidCharsAction::Skip));
        assert!(s.remember_passwords && s.unpack_nested && !s.open_folder_after, "new switches keep their defaults");
        let partial: UserSettings = serde_json::from_str("{}").unwrap();
        assert_eq!(partial, UserSettings::default());
        assert_eq!((partial.pack_format.as_str(), partial.pack_level), ("zip", 2), "standard ZIP until something else was picked");
    }

    #[test]
    fn toggles_flip_their_field() {
        let mut s = UserSettings::default();
        for t in TOGGLES {
            let before = (t.get)(&s);
            (t.set)(&mut s, !before);
            assert_eq!((t.get)(&s), !before, "{}", t.key);
            let json = serde_json::to_string(&s).unwrap();
            assert!(json.contains(t.key), "{} is the JSON key", t.key);
        }
        assert!(toggle("playsound").is_some());
    }
}
