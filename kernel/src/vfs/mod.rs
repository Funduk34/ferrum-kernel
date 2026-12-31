pub mod tar;

use alloc::vec::Vec;

use crate::sync::SpinLock;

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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VfsError {
    BadFormat,
}

pub trait Vfs {
    fn lookup(&self, path: &str) -> Option<FileEntry>;
    fn read_at(&self, entry: &FileEntry, offset: usize, out: &mut [u8]) -> usize;
    fn list_dir(&self, path: &str, out: &mut Vec<DirEntry>);
}

static ROOT_FS: SpinLock<Option<tar::TarVfs>> = SpinLock::new(None);

pub fn mount_initrd(data: &'static [u8]) -> Result<usize, VfsError> {
    let fs = tar::TarVfs::parse(data)?;
    let count = fs.entry_count();
    *ROOT_FS.lock() = Some(fs);
    Ok(count)
}

pub fn lookup(path: &str) -> Option<FileEntry> {
    ROOT_FS.lock().as_ref()?.lookup(path)
}

pub fn read_at(entry: &FileEntry, offset: usize, out: &mut [u8]) -> usize {
    let guard = ROOT_FS.lock();
    match guard.as_ref() {
        Some(fs) => fs.read_at(entry, offset, out),
        None => 0,
    }
}

pub fn list_dir(path: &str, out: &mut Vec<DirEntry>) {
    if let Some(fs) = ROOT_FS.lock().as_ref() {
        fs.list_dir(path, out);
    }
}
