use alloc::vec::Vec;
use core::str;

use crate::vfs::{DirEntry, FileEntry, FileKind, Vfs, VfsError};

const BLOCK_SIZE: usize = 512;

pub struct TarVfs {
    entries: Vec<FileEntry>,
}

fn trim_nul_and_space(bytes: &[u8]) -> &[u8] {
    let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
    let mut s = &bytes[..end];
    while let Some(&last) = s.last() {
        if last == b' ' {
            s = &s[..s.len() - 1];
        } else {
            break;
        }
    }
    s
}

fn parse_octal(bytes: &[u8]) -> Option<usize> {
    let mut s = trim_nul_and_space(bytes);
    while let Some(&first) = s.first() {
        if first == b' ' {
            s = &s[1..];
        } else {
            break;
        }
    }
    if s.is_empty() {
        return Some(0);
    }
    let mut val = 0usize;
    for &b in s {
        if !(b'0'..=b'7').contains(&b) {
            return None;
        }
        val = val.checked_mul(8)?.checked_add((b - b'0') as usize)?;
    }
    Some(val)
}

fn verify_checksum(header: &[u8]) -> bool {
    if header.len() < BLOCK_SIZE {
        return false;
    }
    let Some(expected) = parse_octal(&header[148..156]) else {
        return false;
    };
    let mut sum = 0usize;
    for (i, &b) in header[..BLOCK_SIZE].iter().enumerate() {
        if (148..156).contains(&i) {
            sum += b' ' as usize;
        } else {
            sum += b as usize;
        }
    }
    sum == expected
}

fn is_zero_block(block: &[u8]) -> bool {
    block.iter().all(|&b| b == 0)
}

fn has_ustar_magic(header: &[u8]) -> bool {
    header.len() >= BLOCK_SIZE && &header[257..262] == b"ustar"
}

pub fn normalize_path(path: &str) -> &str {
    let mut s = path;
    while let Some(rest) = s.strip_prefix('/') {
        s = rest;
    }
    while let Some(rest) = s.strip_prefix("./") {
        s = rest;
    }
    while let Some(rest) = s.strip_suffix('/') {
        s = rest;
    }
    s
}

pub fn is_tar_archive(data: &[u8]) -> bool {
    if data.len() < BLOCK_SIZE {
        return false;
    }
    let header = &data[..BLOCK_SIZE];
    has_ustar_magic(header) && verify_checksum(header)
}

impl TarVfs {
    pub fn parse(data: &'static [u8]) -> Result<Self, VfsError> {
        let mut entries = Vec::new();
        let mut offset = 0usize;

        while let Some(header_end) = offset.checked_add(BLOCK_SIZE) {
            if header_end > data.len() {
                break;
            }
            let header = &data[offset..header_end];
            if is_zero_block(header) {
                break;
            }
            if !has_ustar_magic(header) || !verify_checksum(header) {
                return Err(VfsError::BadFormat);
            }

            let raw_name = trim_nul_and_space(&header[0..100]);
            let name_str = str::from_utf8(raw_name).map_err(|_| VfsError::BadFormat)?;
            let name = normalize_path(name_str);

            let size = parse_octal(&header[124..136]).ok_or(VfsError::BadFormat)?;
            let typeflag = header[156];
            let kind = if typeflag == b'5' {
                FileKind::Directory
            } else {
                FileKind::File
            };

            let data_start = header_end;
            let data_end = data_start.checked_add(size).ok_or(VfsError::BadFormat)?;
            if data_end > data.len() {
                return Err(VfsError::BadFormat);
            }

            if !name.is_empty() && matches!(typeflag, 0 | b'0' | b'5') {
                entries.push(FileEntry {
                    name,
                    data: &data[data_start..data_end],
                    kind,
                });
            }

            let blocks = size.div_ceil(BLOCK_SIZE);
            offset = data_start
                .checked_add(blocks.checked_mul(BLOCK_SIZE).ok_or(VfsError::BadFormat)?)
                .ok_or(VfsError::BadFormat)?;
        }

        Ok(Self { entries })
    }

    pub fn entry_count(&self) -> usize {
        self.entries.len()
    }
}

impl Vfs for TarVfs {
    fn lookup(&self, path: &str) -> Option<FileEntry> {
        let target = normalize_path(path);
        self.entries.iter().copied().find(|e| e.name == target)
    }

    fn read_at(&self, entry: &FileEntry, offset: usize, out: &mut [u8]) -> usize {
        if entry.kind != FileKind::File || offset >= entry.data.len() {
            return 0;
        }
        let available = entry.data.len() - offset;
        let count = available.min(out.len());
        out[..count].copy_from_slice(&entry.data[offset..offset + count]);
        count
    }

    fn list_dir(&self, path: &str, out: &mut Vec<DirEntry>) {
        let dir = normalize_path(path);
        for entry in &self.entries {
            let rel = if dir.is_empty() {
                Some(entry.name)
            } else if let Some(rest) = entry.name.strip_prefix(dir) {
                rest.strip_prefix('/')
            } else {
                None
            };
            if let Some(child) = rel
                && !child.is_empty()
                && !child.contains('/')
            {
                out.push(DirEntry {
                    name: child,
                    size: entry.data.len(),
                    kind: entry.kind,
                });
            }
        }
    }
}
