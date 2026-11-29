//! Compression: `unbox --worker --compress <zip|7z> --output <file> --list <file>`
//! [`--level 0|1|5|9`] [`--volume <bytes>`] [`--password-stdin` [`--encrypt-names`]]
//! [`--update`]. The listed files and folders are packed (folders recursively, links
//! skipped) into a temporary file next to the output, which is renamed into place once
//! complete. With `--update` the output is an existing archive: its entries are copied
//! over (same-named ones replaced) and the new archive takes its place.

use super::callbacks::{InFileStream, OpenCallback, Progress};
use super::control::control;
use super::sevenzip::*;
use super::ComApartment;
use std::ffi::{c_void, OsString};
use std::fs::File;
use std::io::{Seek, SeekFrom, Write};
use std::os::windows::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use unbox_core::ipc::{Phase, WorkerEvent};
use windows_core::{implement, Interface, HRESULT};

const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;

/// The list file written by the UI: what to pack, relative to `base`.
#[derive(serde::Serialize, serde::Deserialize)]
pub struct CompressList {
    pub items: Vec<PathBuf>,
}

struct Entry {
    /// Path inside the archive (`\` separated).
    name: String,
    full: PathBuf,
    is_dir: bool,
    size: u64,
    attributes: u32,
    created: u64,
    accessed: u64,
    modified: u64,
}

fn entry(full: &Path, name: String, meta: &std::fs::Metadata) -> Entry {
    Entry {
        name,
        full: full.to_path_buf(),
        is_dir: meta.is_dir(),
        size: if meta.is_dir() { 0 } else { meta.len() },
        attributes: meta.file_attributes(),
        created: meta.creation_time(),
        accessed: meta.last_access_time(),
        modified: meta.last_write_time(),
    }
}

/// Everything below the listed items; links and junctions are left out (never followed).
fn collect(items: &[PathBuf]) -> Result<Vec<Entry>, String> {
    let mut out = Vec::new();
    for item in items {
        let meta = std::fs::symlink_metadata(item).map_err(|e| format!("无法读取「{}」：{e}", item.display()))?;
        let name = item.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 || name.is_empty() {
            continue;
        }
        out.push(entry(item, name.clone(), &meta));
        if meta.is_dir() {
            let mut stack = vec![(item.clone(), name)];
            while let Some((dir, prefix)) = stack.pop() {
                let entries = std::fs::read_dir(&dir).map_err(|e| format!("无法读取文件夹「{}」：{e}", dir.display()))?;
                for child in entries {
                    let child = child.map_err(|e| format!("无法读取文件夹「{}」：{e}", dir.display()))?;
                    let Ok(meta) = std::fs::symlink_metadata(child.path()) else { continue };
                    if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
                        continue;
                    }
                    let name = format!("{prefix}\\{}", child.file_name().to_string_lossy());
                    if meta.is_dir() {
                        stack.push((child.path(), name.clone()));
                    }
                    out.push(entry(&child.path(), name, &meta));
                }
            }
        }
    }
    Ok(out)
}

/// The archive being written: one file, or volumes of `size` bytes each
/// (`<temp>.001`, `<temp>.002` …). 7-Zip seeks back to finish headers, so a write may
/// land in an earlier volume.
struct Volumes {
    temp: PathBuf,
    /// 0: a single file.
    size: u64,
    files: Vec<File>,
    pos: u64,
    len: u64,
}

fn volume_path(base: &Path, index: usize) -> PathBuf {
    let mut name = base.as_os_str().to_owned();
    name.push(format!(".{:03}", index + 1));
    PathBuf::from(name)
}

impl Volumes {
    fn path(&self, index: usize) -> PathBuf {
        if self.size == 0 {
            self.temp.clone()
        } else {
            volume_path(&self.temp, index)
        }
    }

    fn file(&mut self, index: usize) -> std::io::Result<&mut File> {
        while self.files.len() <= index {
            let path = self.path(self.files.len());
            self.files.push(std::fs::OpenOptions::new().read(true).write(true).create_new(true).open(path)?);
        }
        Ok(&mut self.files[index])
    }

    fn write(&mut self, mut data: &[u8]) -> std::io::Result<()> {
        while !data.is_empty() {
            let (index, offset, room) = match self.pos.checked_div(self.size) {
                None => (0, self.pos, data.len() as u64),
                Some(index) => (index as usize, self.pos % self.size, self.size - self.pos % self.size),
            };
            let n = room.min(data.len() as u64) as usize;
            let file = self.file(index)?;
            file.seek(SeekFrom::Start(offset))?;
            file.write_all(&data[..n])?;
            self.pos += n as u64;
            data = &data[n..];
        }
        self.len = self.len.max(self.pos);
        Ok(())
    }

    fn set_size(&mut self, size: u64) -> std::io::Result<()> {
        self.len = size;
        if self.size == 0 {
            return self.file(0)?.set_len(size);
        }
        let needed = size.div_ceil(self.size).max(1) as usize;
        while self.files.len() > needed {
            self.files.pop();
            let _ = std::fs::remove_file(self.path(self.files.len()));
        }
        for index in 0..needed {
            let length = (size - (index as u64 * self.size).min(size)).min(self.size);
            self.file(index)?.set_len(length)?;
        }
        Ok(())
    }

    fn paths(&self) -> Vec<PathBuf> {
        (0..self.files.len().max(1)).map(|i| self.path(i)).collect()
    }
}

#[implement(IOutStream)]
struct OutFile {
    volumes: Arc<Mutex<Volumes>>,
}

fn io_hr(e: std::io::Error) -> HRESULT {
    e.raw_os_error().map(|c| hr_from_win32(c as u32)).unwrap_or(E_FAIL)
}

impl ISequentialOutStream_Impl for OutFile_Impl {
    unsafe fn Write(&self, data: *const c_void, size: u32, processed: *mut u32) -> HRESULT {
        if !processed.is_null() {
            *processed = 0;
        }
        if !control().check() {
            return E_ABORT;
        }
        let buffer: &[u8] = if size == 0 { &[] } else { std::slice::from_raw_parts(data as *const u8, size as usize) };
        match self.volumes.lock().unwrap().write(buffer) {
            Ok(()) => {
                if !processed.is_null() {
                    *processed = size;
                }
                S_OK
            }
            Err(e) => io_hr(e),
        }
    }
}

impl IOutStream_Impl for OutFile_Impl {
    unsafe fn Seek(&self, offset: i64, origin: u32, new_position: *mut u64) -> HRESULT {
        let mut volumes = self.volumes.lock().unwrap();
        let base = match origin {
            0 => 0,
            1 => volumes.pos as i64,
            2 => volumes.len as i64,
            _ => return E_INVALIDARG,
        };
        let Some(target) = base.checked_add(offset).filter(|t| *t >= 0) else { return hr_from_win32(131) };
        volumes.pos = target as u64;
        if !new_position.is_null() {
            *new_position = target as u64;
        }
        S_OK
    }

    unsafe fn SetSize(&self, size: u64) -> HRESULT {
        match self.volumes.lock().unwrap().set_size(size) {
            Ok(()) => S_OK,
            Err(e) => io_hr(e),
        }
    }
}

#[implement(IArchiveUpdateCallback, ICryptoGetTextPassword2)]
struct UpdateCallback {
    /// Entries of the existing archive that are kept (`--update`), copied as they are.
    kept: Vec<u32>,
    entries: Arc<Vec<Entry>>,
    password: Option<String>,
    progress: Progress,
    total: std::sync::atomic::AtomicU64,
    current: AtomicU32,
    /// The file that could not be read, when the task failed on one.
    unreadable: Arc<Mutex<Option<String>>>,
}

impl IArchiveUpdateCallback_Impl for UpdateCallback_Impl {
    unsafe fn SetTotal(&self, total: u64) -> HRESULT {
        self.total.store(total, Ordering::Relaxed);
        S_OK
    }

    unsafe fn SetCompleted(&self, complete: *const u64) -> HRESULT {
        if !control().check() {
            return E_ABORT;
        }
        if !complete.is_null() {
            let index = self.current.load(Ordering::Relaxed) as usize;
            let name = self.entries.get(index).map(|e| e.name.as_str()).unwrap_or_default();
            self.progress.report(name, *complete, self.total.load(Ordering::Relaxed));
        }
        S_OK
    }

    unsafe fn GetUpdateItemInfo(&self, index: u32, new_data: *mut i32, new_props: *mut i32, index_in_archive: *mut u32) -> HRESULT {
        let old = self.kept.get(index as usize).copied();
        if !new_data.is_null() {
            *new_data = old.is_none() as i32;
        }
        if !new_props.is_null() {
            *new_props = old.is_none() as i32;
        }
        if !index_in_archive.is_null() {
            *index_in_archive = old.unwrap_or(u32::MAX);
        }
        S_OK
    }

    unsafe fn GetProperty(&self, index: u32, prop_id: u32, value: *mut PropVariant) -> HRESULT {
        if value.is_null() {
            return E_POINTER;
        }
        std::ptr::write(value, PropVariant::default());
        let Some(index) = (index as usize).checked_sub(self.kept.len()) else { return S_OK };
        let Some(entry) = self.entries.get(index) else { return E_INVALIDARG };
        let value = &mut *value;
        match prop_id {
            prop::PATH => value.set_string(&entry.name),
            prop::IS_DIR => value.set_bool(entry.is_dir),
            prop::SIZE => value.set_u64(entry.size),
            prop::ATTRIB => value.set_u32(entry.attributes),
            prop::CTIME => value.set_filetime(entry.created),
            prop::ATIME => value.set_filetime(entry.accessed),
            prop::MTIME => value.set_filetime(entry.modified),
            prop::IS_ANTI => value.set_bool(false),
            _ => {}
        }
        S_OK
    }

    unsafe fn GetStream(&self, index: u32, stream: *mut *mut c_void) -> HRESULT {
        if stream.is_null() {
            return E_POINTER;
        }
        *stream = std::ptr::null_mut();
        if !control().check() {
            return E_ABORT;
        }
        let Some(new) = (index as usize).checked_sub(self.kept.len()) else { return S_OK };
        let Some(entry) = self.entries.get(new) else { return E_INVALIDARG };
        self.current.store(new as u32, Ordering::Relaxed);
        if entry.is_dir {
            return S_OK;
        }
        let path = entry.full.to_string_lossy();
        match InFileStream::open(&path, true) {
            Some(input) => {
                *stream = input.into_raw();
                S_OK
            }
            None => {
                *self.unreadable.lock().unwrap() = Some(path.into_owned());
                hr_from_win32(crate::win::last_error())
            }
        }
    }

    unsafe fn SetOperationResult(&self, _result: i32) -> HRESULT {
        S_OK
    }
}

impl ICryptoGetTextPassword2_Impl for UpdateCallback_Impl {
    unsafe fn CryptoGetTextPassword2(&self, defined: *mut i32, password: *mut *mut u16) -> HRESULT {
        if defined.is_null() || password.is_null() {
            return E_POINTER;
        }
        *password = std::ptr::null_mut();
        *defined = self.password.is_some() as i32;
        if let Some(text) = &self.password {
            let wide: Vec<u16> = text.encode_utf16().collect();
            *password = alloc_bstr(&wide);
            if (*password).is_null() {
                return E_OUTOFMEMORY;
            }
        }
        S_OK
    }
}

#[derive(Default)]
struct Args {
    format: String,
    output: String,
    list: String,
    temp: String,
    dll: String,
    /// 0 (store), 1, 5 or 9.
    level: u32,
    /// Volume size in bytes; 0 for one file.
    volume: u64,
    password: bool,
    encrypt_names: bool,
    /// Add to the existing archive at `output`.
    update: bool,
}

fn fail(message: impl Into<String>) -> i32 {
    control().send(&WorkerEvent::Error { message: message.into(), error_reason: None });
    1
}

/// Rename the finished temporary file(s) to `wanted`, or to `wanted (2)` … when taken.
/// Volumes become `wanted.001`, `wanted.002` …
fn commit(temps: &[PathBuf], wanted: &Path, volumes: bool) -> Option<PathBuf> {
    let parent = wanted.parent()?;
    let name = wanted.file_name()?.to_string_lossy().into_owned();
    let taken = |p: &Path| if volumes { (0..temps.len()).any(|i| volume_path(p, i).exists()) } else { p.exists() };
    for _ in 0..5 {
        let target = unbox_core::naming::unique_target_file(parent, &name, taken);
        let finals: Vec<PathBuf> = if volumes { (0..temps.len()).map(|i| volume_path(&target, i)).collect() } else { vec![target] };
        let mut moved = 0;
        while moved < temps.len() && std::fs::rename(&temps[moved], &finals[moved]).is_ok() {
            moved += 1;
        }
        if moved == temps.len() {
            return finals.into_iter().next();
        }
        // Put back what was moved and try the next name.
        for i in 0..moved {
            let _ = std::fs::rename(&finals[i], &temps[i]);
        }
    }
    None
}

/// Open the existing archive for `--update`: the reader (which also writes the new
/// version), its entry count, and the stream it reads.
fn open_existing(lib: &SevenZip, handler: &str, path: &Path) -> Result<(IInArchive, u32, IInStream, IArchiveOpenCallback), String> {
    let display = path.display();
    let stream = InFileStream::open(&path.to_string_lossy(), true).ok_or_else(|| format!("无法打开「{display}」。"))?;
    let reader = lib.by_name(handler).and_then(|f| lib.create_reader(&f.class_id)).ok_or("7z.dll 不支持读取这个格式。")?;
    let (callback, _) = OpenCallback::create(&path.to_string_lossy(), None);
    let max_check = 1u64 << 20;
    let mut count = 0u32;
    let opened = unsafe { reader.Open(stream.as_raw(), &max_check, callback.as_raw()) } == S_OK
        && unsafe { reader.GetNumberOfItems(&mut count) }.is_ok();
    if !opened {
        return Err(format!("无法读取「{display}」：它可能已损坏、不是 {} 格式，或文件名已加密。", handler.to_uppercase()));
    }
    Ok((reader, count, stream, callback))
}

pub fn run(raw: &[OsString]) -> i32 {
    let mut args = Args { level: 5, ..Default::default() };
    let mut iter = raw.iter().map(|a| a.to_string_lossy().into_owned());
    let mut managed = false;
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--compress" => args.format = iter.next().unwrap_or_default(),
            "--output" => args.output = iter.next().unwrap_or_default(),
            "--list" => args.list = iter.next().unwrap_or_default(),
            "--temp" => args.temp = iter.next().unwrap_or_default(),
            "--dll" => args.dll = iter.next().unwrap_or_default(),
            "--level" => args.level = iter.next().and_then(|v| v.parse().ok()).unwrap_or(5).min(9),
            "--volume" => args.volume = iter.next().and_then(|v| v.parse().ok()).unwrap_or(0),
            "--password-stdin" => args.password = true,
            "--encrypt-names" => args.encrypt_names = true,
            "--update" => args.update = true,
            "--managed" => managed = true,
            _ => {}
        }
    }
    if managed && !super::control::wait_for_start() {
        return 1;
    }
    control().listen(managed);
    let _com = ComApartment::init();
    let password = if args.password {
        match control().take_secret(std::time::Duration::from_secs(30)) {
            Some(password) if !password.is_empty() => Some(password),
            _ => return fail("没有收到压缩密码"),
        }
    } else {
        None
    };

    let list: CompressList = match std::fs::read(&args.list).ok().and_then(|t| serde_json::from_slice(&t).ok()) {
        Some(list) => list,
        None => return fail("无法读取要压缩的文件列表"),
    };
    let entries = match collect(&list.items) {
        Ok(entries) if !entries.is_empty() => Arc::new(entries),
        Ok(_) => return fail("没有可以压缩的文件"),
        Err(message) => return fail(message),
    };
    let files = entries.iter().filter(|e| !e.is_dir).count() as u32;
    let bytes: u64 = entries.iter().map(|e| e.size).sum();
    control().send(&WorkerEvent::Init {
        total_items: entries.len() as u32,
        total_bytes: bytes,
        size_known: true,
        policy_filtered_items: 0,
        code_page: 0,
        budget_bytes: 0,
    });

    let dll = if args.dll.is_empty() {
        std::env::current_exe().ok().and_then(|p| p.parent().map(|d| d.join("7z.dll"))).unwrap_or_default().to_string_lossy().into_owned()
    } else {
        args.dll.clone()
    };
    let Some(lib) = SevenZip::load(&dll) else { return fail(format!("无法加载 7z.dll：{dll}")) };
    let handler = if args.format.eq_ignore_ascii_case("7z") { "7z" } else { "zip" };
    let output = PathBuf::from(&args.output);

    // `--update`: the existing archive's reader writes the new version; its entries are
    // kept unless a new entry has the same name.
    let mut existing = None;
    let mut kept = Vec::new();
    let writer = if args.update {
        let (reader, count, stream, callback) = match open_existing(&lib, handler, &output) {
            Ok(opened) => opened,
            Err(message) => return fail(message),
        };
        let replaced: std::collections::HashSet<String> = entries.iter().map(|e| unbox_core::fold(&e.name)).collect();
        for index in 0..count {
            let path = item_property(&reader, index, prop::PATH).as_string().unwrap_or_default();
            if !replaced.contains(&unbox_core::fold(&path.replace('/', "\\"))) {
                kept.push(index);
            }
        }
        let Ok(writer) = reader.cast::<IOutArchive>() else { return fail(format!("7z.dll 不支持修改 {handler} 压缩包")) };
        existing = Some((reader, stream, callback));
        writer
    } else {
        match lib.by_name(handler).and_then(|f| lib.create_writer(&f.class_id)) {
            Some(writer) => writer,
            None => return fail(format!("7z.dll 不支持写入 {handler}")),
        }
    };
    if let Ok(props) = writer.cast::<IArchiveSetProperties>() {
        // One call: a handler resets its options at the start of every call.
        let threads = std::thread::available_parallelism().map(|n| n.get() as u32).unwrap_or(1);
        let mut settings: Vec<(&str, PropVariant)> = Vec::new();
        let number = |name: &'static str, n: u32| {
            let mut value = PropVariant::default();
            value.set_u32(n);
            (name, value)
        };
        settings.push(number("x", args.level));
        settings.push(number("mt", threads));
        if password.is_some() {
            let mut value = PropVariant::default();
            if handler == "zip" {
                value.set_string("AES256");
                settings.push(("em", value));
            } else {
                value.set_bool(args.encrypt_names);
                settings.push(("he", value));
            }
        }
        let names: Vec<Vec<u16>> = settings.iter().map(|(n, _)| crate::win::wide(n)).collect();
        let name_ptrs: Vec<*const u16> = names.iter().map(|n| n.as_ptr()).collect();
        let values: Vec<PropVariant> = settings.into_iter().map(|(_, v)| v).collect();
        let hr = unsafe { props.SetProperties(name_ptrs.as_ptr(), values.as_ptr(), values.len() as u32) };
        if hr != S_OK {
            return fail(format!("压缩选项无效（0x{:08X}）。", hr.0 as u32));
        }
    }

    let Some(parent) = output.parent().filter(|p| p.is_dir()) else { return fail("目标文件夹不存在") };
    let temp =
        if args.temp.is_empty() { parent.join(format!(".unbox_compress_{}.tmp", std::process::id())) } else { PathBuf::from(&args.temp) };
    let volume = if args.update { 0 } else { args.volume };
    let volumes = Arc::new(Mutex::new(Volumes { temp: temp.clone(), size: volume, files: Vec::new(), pos: 0, len: 0 }));
    if let Err(e) = volumes.lock().unwrap().file(0) {
        return fail(format!("无法在「{}」创建压缩文件：{e}", parent.display()));
    }
    let out: IOutStream = OutFile { volumes: volumes.clone() }.into();
    let unreadable = Arc::new(Mutex::new(None));
    let total_items = (kept.len() + entries.len()) as u32;
    let callback: IArchiveUpdateCallback = UpdateCallback {
        kept,
        entries: entries.clone(),
        password,
        progress: Progress::new(Phase::Outer, true),
        total: std::sync::atomic::AtomicU64::new(bytes),
        current: AtomicU32::new(0),
        unreadable: unreadable.clone(),
    }
    .into();
    let hr = unsafe { writer.UpdateItems(out.as_raw(), total_items, callback.as_raw()) };
    drop(callback);
    drop(writer);
    drop(out);
    if let Some((reader, stream, callback)) = existing.take() {
        unsafe {
            let _ = reader.Close();
        }
        drop((reader, stream, callback));
    }
    let temps = {
        let mut volumes = volumes.lock().unwrap();
        let paths = volumes.paths();
        volumes.files.clear(); // Close every volume before it is renamed.
        paths
    };
    let discard = || {
        for path in &temps {
            let _ = std::fs::remove_file(path);
        }
    };

    if control().canceled() {
        discard();
        control().send(&WorkerEvent::Canceled);
        return 0;
    }
    if hr != S_OK {
        discard();
        let detail = match unreadable.lock().unwrap().take() {
            Some(path) => format!("无法读取「{path}」（可能正被其他程序占用）。"),
            None if hr == hr_from_win32(112) => "目标磁盘空间不足。".to_string(),
            None => format!("压缩出错（0x{:08X}）。", hr.0 as u32),
        };
        return fail(format!("{detail}已删除未完成的压缩文件。"));
    }
    let committed = if args.update {
        // Replaces the old archive in one step (MoveFileEx with REPLACE_EXISTING).
        std::fs::rename(&temp, &output).is_ok().then(|| output.clone())
    } else {
        commit(&temps, &output, volume != 0)
    };
    match committed {
        Some(path) => {
            control().send(&WorkerEvent::Compressed {
                path: path.to_string_lossy().into_owned(),
                files,
                bytes,
                volumes: if volume != 0 { temps.len() as u32 } else { 0 },
                updated: args.update,
            });
            0
        }
        None => {
            discard();
            fail(if args.update {
                "无法用新版本替换原压缩包（可能正被其他程序占用）。"
            } else {
                "无法把压缩文件改成目标名称。"
            })
        }
    }
}
