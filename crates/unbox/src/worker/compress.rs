//! Compression: `unbox --worker --compress <zip|7z> --output <file> --list <file>`.
//! The listed files and folders are packed (folders recursively, links skipped) into a
//! temporary file next to the output, which is renamed into place once complete.

use super::callbacks::{InFileStream, Progress};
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

#[implement(IOutStream)]
struct OutFile {
    file: Mutex<File>,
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
        match self.file.lock().unwrap().write_all(buffer) {
            Ok(()) => {
                if !processed.is_null() {
                    *processed = size;
                }
                S_OK
            }
            Err(e) => e.raw_os_error().map(|c| hr_from_win32(c as u32)).unwrap_or(E_FAIL),
        }
    }
}

impl IOutStream_Impl for OutFile_Impl {
    unsafe fn Seek(&self, offset: i64, origin: u32, new_position: *mut u64) -> HRESULT {
        let target = match origin {
            0 if offset >= 0 => SeekFrom::Start(offset as u64),
            0 => return hr_from_win32(131),
            1 => SeekFrom::Current(offset),
            2 => SeekFrom::End(offset),
            _ => return E_INVALIDARG,
        };
        match self.file.lock().unwrap().seek(target) {
            Ok(position) => {
                if !new_position.is_null() {
                    *new_position = position;
                }
                S_OK
            }
            Err(e) => e.raw_os_error().map(|c| hr_from_win32(c as u32)).unwrap_or(E_FAIL),
        }
    }

    unsafe fn SetSize(&self, size: u64) -> HRESULT {
        match self.file.lock().unwrap().set_len(size) {
            Ok(()) => S_OK,
            Err(e) => e.raw_os_error().map(|c| hr_from_win32(c as u32)).unwrap_or(E_FAIL),
        }
    }
}

#[implement(IArchiveUpdateCallback)]
struct UpdateCallback {
    entries: Arc<Vec<Entry>>,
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

    unsafe fn GetUpdateItemInfo(&self, _index: u32, new_data: *mut i32, new_props: *mut i32, index_in_archive: *mut u32) -> HRESULT {
        if !new_data.is_null() {
            *new_data = 1;
        }
        if !new_props.is_null() {
            *new_props = 1;
        }
        if !index_in_archive.is_null() {
            *index_in_archive = u32::MAX;
        }
        S_OK
    }

    unsafe fn GetProperty(&self, index: u32, prop_id: u32, value: *mut PropVariant) -> HRESULT {
        if value.is_null() {
            return E_POINTER;
        }
        std::ptr::write(value, PropVariant::default());
        let Some(entry) = self.entries.get(index as usize) else { return E_INVALIDARG };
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
        let Some(entry) = self.entries.get(index as usize) else { return E_INVALIDARG };
        self.current.store(index, Ordering::Relaxed);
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

#[derive(Default)]
struct Args {
    format: String,
    output: String,
    list: String,
    temp: String,
    dll: String,
}

fn fail(message: impl Into<String>) -> i32 {
    control().send(&WorkerEvent::Error { message: message.into(), error_reason: None });
    1
}

/// Rename the finished temporary file to `wanted`, or to `wanted (2)` … when taken.
fn commit(temp: &Path, wanted: &Path) -> Option<PathBuf> {
    let parent = wanted.parent()?;
    let name = wanted.file_name()?.to_string_lossy().into_owned();
    for _ in 0..5 {
        let target = unbox_core::naming::unique_target_file(parent, &name, |p| p.exists());
        if std::fs::rename(temp, &target).is_ok() {
            return Some(target);
        }
    }
    None
}

pub fn run(raw: &[OsString]) -> i32 {
    let mut args = Args::default();
    let mut iter = raw.iter().map(|a| a.to_string_lossy().into_owned());
    let mut managed = false;
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--compress" => args.format = iter.next().unwrap_or_default(),
            "--output" => args.output = iter.next().unwrap_or_default(),
            "--list" => args.list = iter.next().unwrap_or_default(),
            "--temp" => args.temp = iter.next().unwrap_or_default(),
            "--dll" => args.dll = iter.next().unwrap_or_default(),
            "--managed" => managed = true,
            _ => {}
        }
    }
    if managed && !super::control::wait_for_start() {
        return 1;
    }
    control().listen(managed);
    let _com = ComApartment::init();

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
    let Some(writer) = lib.by_name(handler).and_then(|f| lib.create_writer(&f.class_id)) else {
        return fail(format!("7z.dll 不支持写入 {handler}"));
    };
    if let Ok(props) = writer.cast::<IArchiveSetProperties>() {
        let threads = std::thread::available_parallelism().map(|n| n.get() as u32).unwrap_or(1);
        for (name, number) in [("x", 5), ("mt", threads)] {
            let name = crate::win::wide(name);
            let names = [name.as_ptr()];
            let mut value = PropVariant::default();
            value.set_u32(number);
            unsafe {
                let _ = props.SetProperties(names.as_ptr(), &value, 1);
            }
        }
    }

    let output = PathBuf::from(&args.output);
    let Some(parent) = output.parent().filter(|p| p.is_dir()) else { return fail("目标文件夹不存在") };
    let temp =
        if args.temp.is_empty() { parent.join(format!(".unbox_compress_{}.tmp", std::process::id())) } else { PathBuf::from(&args.temp) };
    let file = match std::fs::OpenOptions::new().read(true).write(true).create_new(true).open(&temp) {
        Ok(file) => file,
        Err(e) => return fail(format!("无法在「{}」创建压缩文件：{e}", parent.display())),
    };
    let out: IOutStream = OutFile { file: Mutex::new(file) }.into();
    let unreadable = Arc::new(Mutex::new(None));
    let callback: IArchiveUpdateCallback = UpdateCallback {
        entries: entries.clone(),
        progress: Progress::new(Phase::Outer, true),
        total: std::sync::atomic::AtomicU64::new(bytes),
        current: AtomicU32::new(0),
        unreadable: unreadable.clone(),
    }
    .into();
    let hr = unsafe { writer.UpdateItems(out.as_raw(), entries.len() as u32, callback.as_raw()) };
    drop(callback);
    drop(writer);
    drop(out);

    if control().canceled() {
        let _ = std::fs::remove_file(&temp);
        control().send(&WorkerEvent::Canceled);
        return 0;
    }
    if hr != S_OK {
        let _ = std::fs::remove_file(&temp);
        let detail = match unreadable.lock().unwrap().take() {
            Some(path) => format!("无法读取「{path}」（可能正被其他程序占用）。"),
            None if hr == hr_from_win32(112) => "目标磁盘空间不足。".to_string(),
            None => format!("压缩出错（0x{:08X}）。", hr.0 as u32),
        };
        return fail(format!("{detail}已删除未完成的压缩文件。"));
    }
    match commit(&temp, &output) {
        Some(path) => {
            control().send(&WorkerEvent::Compressed { path: path.to_string_lossy().into_owned(), files, bytes });
            0
        }
        None => {
            let _ = std::fs::remove_file(&temp);
            fail("无法把压缩文件改成目标名称。")
        }
    }
}
