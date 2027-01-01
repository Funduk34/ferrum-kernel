pub mod tar;

use alloc::string::String;
use alloc::vec::Vec;

use crate::sync::SpinLock;

pub const MAX_RAMFS_FILES: usize = 64;
pub const MAX_RAMFS_FILE_SIZE: usize = 128 * 1024;
pub const MAX_RAMFS_TOTAL_BYTES: usize = 512 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileKind {
    File = 0,
    Directory = 1,
}

#[derive(Clone, Copy, Debug)]
pub struct FileEntry {
    pub name: &'static str,
    pub data: &'static [u8],
    pub kind: FileKind,
}

#[derive(Clone, Copy, Debug)]
pub struct DirEntry {
    pub name: &'static str,
    pub size: usize,
    pub kind: FileKind,
}

#[derive(Clone, Debug)]
pub struct DirItem {
    pub name: String,
    pub size: usize,
    pub kind: FileKind,
}

#[derive(Clone, Copy, Debug)]
pub enum FileHandle {
    Initrd(FileEntry),
    Ram(u64),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VfsError {
    BadFormat,
    InvalidPath,
    NotFound,
    NoSpace,
    TooLarge,
}

pub trait Vfs {
    fn lookup(&self, path: &str) -> Option<FileEntry>;
    fn read_at(&self, entry: &FileEntry, offset: usize, out: &mut [u8]) -> usize;
    fn list_dir(&self, path: &str, out: &mut Vec<DirEntry>);
}

struct RamFile {
    id: u64,
    path: String,
    data: Vec<u8>,
}

struct OverlayState {
    initrd: Option<tar::TarVfs>,
    ram_files: Vec<RamFile>,
    tombstones: Vec<String>,
    total_ram_bytes: usize,
    next_id: u64,
}

impl OverlayState {
    const fn new() -> Self {
        Self {
            initrd: None,
            ram_files: Vec::new(),
            tombstones: Vec::new(),
            total_ram_bytes: 0,
            next_id: 1,
        }
    }

    fn is_tombstoned(&self, norm: &str) -> bool {
        self.tombstones.iter().any(|t| t == norm)
    }

    fn clear_tombstone(&mut self, norm: &str) {
        self.tombstones.retain(|t| t != norm);
    }

    fn add_tombstone(&mut self, norm: &str) {
        if !self.is_tombstoned(norm) {
            self.tombstones.push(String::from(norm));
        }
    }

    fn find_ram_index(&self, norm: &str) -> Option<usize> {
        self.ram_files.iter().position(|f| f.path == norm)
    }

    fn find_ram_by_id(&self, id: u64) -> Option<usize> {
        self.ram_files.iter().position(|f| f.id == id)
    }
}

static OVERLAY: SpinLock<OverlayState> = SpinLock::new(OverlayState::new());

fn sanitize_path(raw: &str) -> Option<&str> {
    if raw.bytes().any(|b| b == 0) {
        return None;
    }
    let norm = tar::normalize_path(raw);
    if norm.is_empty() {
        return None;
    }
    for part in norm.split('/') {
        if part.is_empty() || part == "." || part == ".." {
            return None;
        }
    }
    Some(norm)
}

pub fn mount_initrd(data: &'static [u8]) -> Result<usize, VfsError> {
    let fs = tar::TarVfs::parse(data)?;
    let count = fs.entry_count();
    let mut state = OVERLAY.lock();
    state.initrd = Some(fs);
    Ok(count)
}

pub fn lookup(path: &str) -> Option<FileEntry> {
    let norm = sanitize_path(path)?;
    let state = OVERLAY.lock();
    if state.is_tombstoned(norm) {
        return None;
    }
    state.initrd.as_ref()?.lookup(norm)
}

pub fn open_path(path: &str) -> Option<FileHandle> {
    let norm = sanitize_path(path)?;
    let state = OVERLAY.lock();
    if let Some(idx) = state.find_ram_index(norm) {
        return Some(FileHandle::Ram(state.ram_files[idx].id));
    }
    if state.is_tombstoned(norm) {
        return None;
    }
    let entry = state.initrd.as_ref()?.lookup(norm)?;
    if entry.kind != FileKind::File {
        return None;
    }
    Some(FileHandle::Initrd(entry))
}

pub fn create_file(path: &str) -> Result<FileHandle, VfsError> {
    let norm = sanitize_path(path).ok_or(VfsError::InvalidPath)?;
    let mut state = OVERLAY.lock();
    state.clear_tombstone(norm);
    if let Some(idx) = state.find_ram_index(norm) {
        let old_len = state.ram_files[idx].data.len();
        state.ram_files[idx].data.clear();
        state.total_ram_bytes = state.total_ram_bytes.saturating_sub(old_len);
        return Ok(FileHandle::Ram(state.ram_files[idx].id));
    }
    if state.ram_files.len() >= MAX_RAMFS_FILES {
        return Err(VfsError::NoSpace);
    }
    let id = state.next_id;
    state.next_id += 1;
    state.ram_files.push(RamFile {
        id,
        path: String::from(norm),
        data: Vec::new(),
    });
    Ok(FileHandle::Ram(id))
}

pub fn unlink_path(path: &str) -> Result<(), VfsError> {
    let norm = sanitize_path(path).ok_or(VfsError::InvalidPath)?;
    let mut state = OVERLAY.lock();
    let removed_ram = if let Some(idx) = state.find_ram_index(norm) {
        let removed = state.ram_files.remove(idx);
        state.total_ram_bytes = state.total_ram_bytes.saturating_sub(removed.data.len());
        true
    } else {
        false
    };
    let in_initrd = state
        .initrd
        .as_ref()
        .and_then(|fs| fs.lookup(norm))
        .is_some();
    if in_initrd {
        state.add_tombstone(norm);
        return Ok(());
    }
    if removed_ram {
        Ok(())
    } else {
        Err(VfsError::NotFound)
    }
}

pub fn read_handle(handle: FileHandle, offset: usize, out: &mut [u8]) -> usize {
    let state = OVERLAY.lock();
    match handle {
        FileHandle::Initrd(entry) => match state.initrd.as_ref() {
            Some(fs) => fs.read_at(&entry, offset, out),
            None => 0,
        },
        FileHandle::Ram(id) => {
            let Some(idx) = state.find_ram_by_id(id) else {
                return 0;
            };
            let data = &state.ram_files[idx].data;
            if offset >= data.len() {
                return 0;
            }
            let count = (data.len() - offset).min(out.len());
            out[..count].copy_from_slice(&data[offset..offset + count]);
            count
        }
    }
}

pub fn write_handle(handle: FileHandle, offset: usize, src: &[u8]) -> Result<(FileHandle, usize), VfsError> {
    if src.is_empty() {
        return Ok((handle, 0));
    }
    let mut state = OVERLAY.lock();
    let end = offset.checked_add(src.len()).ok_or(VfsError::TooLarge)?;
    if end > MAX_RAMFS_FILE_SIZE {
        return Err(VfsError::TooLarge);
    }

    let (ram_idx, final_handle) = match handle {
        FileHandle::Ram(id) => {
            let idx = state.find_ram_by_id(id).ok_or(VfsError::NotFound)?;
            (idx, FileHandle::Ram(id))
        }
        FileHandle::Initrd(entry) => {
            if let Some(existing) = state.find_ram_index(entry.name) {
                let id = state.ram_files[existing].id;
                (existing, FileHandle::Ram(id))
            } else {
                if state.ram_files.len() >= MAX_RAMFS_FILES {
                    return Err(VfsError::NoSpace);
                }
                if entry.data.len() > MAX_RAMFS_FILE_SIZE {
                    return Err(VfsError::TooLarge);
                }
                let final_size = end.max(entry.data.len());
                let new_total = state
                    .total_ram_bytes
                    .checked_add(final_size)
                    .ok_or(VfsError::NoSpace)?;
                if new_total > MAX_RAMFS_TOTAL_BYTES {
                    return Err(VfsError::NoSpace);
                }
                let id = state.next_id;
                state.next_id += 1;
                let mut data = Vec::with_capacity(final_size);
                data.extend_from_slice(entry.data);
                state.total_ram_bytes = state
                    .total_ram_bytes
                    .checked_add(entry.data.len())
                    .ok_or(VfsError::NoSpace)?;
                state.clear_tombstone(entry.name);
                state.ram_files.push(RamFile {
                    id,
                    path: String::from(entry.name),
                    data,
                });
                (state.ram_files.len() - 1, FileHandle::Ram(id))
            }
        }
    };

    let old_len = state.ram_files[ram_idx].data.len();
    let grow = end.saturating_sub(old_len);
    if grow > 0 {
        let new_total = state
            .total_ram_bytes
            .checked_add(grow)
            .ok_or(VfsError::NoSpace)?;
        if new_total > MAX_RAMFS_TOTAL_BYTES {
            return Err(VfsError::NoSpace);
        }
        state.ram_files[ram_idx].data.resize(end, 0);
        state.total_ram_bytes = new_total;
    }
    state.ram_files[ram_idx].data[offset..end].copy_from_slice(src);
    Ok((final_handle, src.len()))
}

pub fn list_dir(path: &str, out: &mut Vec<DirItem>) {
    let dir = tar::normalize_path(path);
    if dir.bytes().any(|b| b == 0) {
        return;
    }
    if !dir.is_empty() {
        for part in dir.split('/') {
            if part.is_empty() || part == "." || part == ".." {
                return;
            }
        }
    }

    let state = OVERLAY.lock();

    for file in &state.ram_files {
        let rel = if dir.is_empty() {
            Some(file.path.as_str())
        } else if let Some(rest) = file.path.strip_prefix(dir) {
            rest.strip_prefix('/')
        } else {
            None
        };
        if let Some(child) = rel
            && !child.is_empty()
        {
            if let Some(pos) = child.find('/') {
                let sub = &child[..pos];
                if !out.iter().any(|i| i.name == sub) {
                    out.push(DirItem {
                        name: String::from(sub),
                        size: 0,
                        kind: FileKind::Directory,
                    });
                }
            } else if !out.iter().any(|i| i.name == child) {
                out.push(DirItem {
                    name: String::from(child),
                    size: file.data.len(),
                    kind: FileKind::File,
                });
            }
        }
    }

    if let Some(fs) = state.initrd.as_ref() {
        let mut initrd_entries = Vec::new();
        fs.list_dir(dir, &mut initrd_entries);
        for item in initrd_entries {
            let full = if dir.is_empty() {
                String::from(item.name)
            } else {
                let mut s = String::with_capacity(dir.len() + 1 + item.name.len());
                s.push_str(dir);
                s.push('/');
                s.push_str(item.name);
                s
            };
            if state.is_tombstoned(&full) {
                continue;
            }
            if out.iter().any(|i| i.name == item.name) {
                continue;
            }
            out.push(DirItem {
                name: String::from(item.name),
                size: item.size,
                kind: item.kind,
            });
        }
    }
}

pub fn ramfs_bytes_used() -> usize {
    OVERLAY.lock().total_ram_bytes
}
