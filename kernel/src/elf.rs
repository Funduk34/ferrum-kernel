use alloc::vec::Vec;
use core::ptr;

use crate::abi::USER_ADDR_LIMIT;
use crate::arch::x86_64::syscall;
use crate::memory::pmm::BitmapFrameAllocator;
use crate::memory::vmm::OffsetPageTable;
use crate::memory::{FrameAllocator, PAGE_SIZE, PageFlags, PageMapper, VirtAddr};

const ELF_MAGIC: [u8; 4] = [0x7F, b'E', b'L', b'F'];
const ELFCLASS64: u8 = 2;
const ELFDATA2LSB: u8 = 1;
const ET_EXEC: u16 = 2;
const EM_X86_64: u16 = 62;
const PT_LOAD: u32 = 1;
const PF_X: u32 = 1;
const PF_W: u32 = 2;

const ELF_HEADER_SIZE: usize = 64;
const PHDR_SIZE: usize = 56;

const ELF_STACK_GUARD: u64 = 0x0000_7000_0000_0000;
const ELF_STACK_PAGES: u64 = 64;
const ELF_STACK_BASE: u64 = ELF_STACK_GUARD + PAGE_SIZE;
const ELF_STACK_TOP: u64 = ELF_STACK_BASE + ELF_STACK_PAGES * PAGE_SIZE;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ElfError {
    TooSmall,
    BadMagic,
    UnsupportedClass,
    UnsupportedEndian,
    UnsupportedType,
    UnsupportedMachine,
    BadHeaderTable,
    InvalidEntry,
    InvalidSegment,
    WxViolation,
    SegmentOverlap,
    AddressSpaceFailed,
    MapFailed,
    OutOfMemory,
}

#[derive(Clone, Copy)]
struct ProgramHeader {
    p_type: u32,
    p_flags: u32,
    p_offset: u64,
    p_vaddr: u64,
    p_filesz: u64,
    p_memsz: u64,
}

fn read_u16_le(data: &[u8], offset: usize) -> Option<u16> {
    let bytes = data.get(offset..offset + 2)?;
    Some(u16::from_le_bytes([bytes[0], bytes[1]]))
}

fn read_u32_le(data: &[u8], offset: usize) -> Option<u32> {
    let bytes = data.get(offset..offset + 4)?;
    Some(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
}

fn read_u64_le(data: &[u8], offset: usize) -> Option<u64> {
    let bytes = data.get(offset..offset + 8)?;
    Some(u64::from_le_bytes([
        bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
    ]))
}

fn parse_phdr(data: &[u8], offset: usize) -> Option<ProgramHeader> {
    Some(ProgramHeader {
        p_type: read_u32_le(data, offset)?,
        p_flags: read_u32_le(data, offset + 4)?,
        p_offset: read_u64_le(data, offset + 8)?,
        p_vaddr: read_u64_le(data, offset + 16)?,
        p_filesz: read_u64_le(data, offset + 32)?,
        p_memsz: read_u64_le(data, offset + 40)?,
    })
}

fn cleanup_user_space(
    mut user_vmm: OffsetPageTable,
    mapped_pages: &[VirtAddr],
    pmm: &mut impl FrameAllocator,
) {
    for &virt in mapped_pages {
        if let Ok(frame) = user_vmm.unmap_page(virt) {
            pmm.dealloc_frame(frame);
        }
    }
    unsafe {
        user_vmm.destroy_user_address_space(pmm);
    }
}

pub fn run_elf(
    data: &[u8],
    kernel_vmm: &OffsetPageTable,
    pmm: &mut BitmapFrameAllocator,
    hhdm_offset: u64,
) -> Result<u64, ElfError> {
    if data.len() < ELF_HEADER_SIZE {
        return Err(ElfError::TooSmall);
    }
    if data[0..4] != ELF_MAGIC {
        return Err(ElfError::BadMagic);
    }
    if data[4] != ELFCLASS64 {
        return Err(ElfError::UnsupportedClass);
    }
    if data[5] != ELFDATA2LSB {
        return Err(ElfError::UnsupportedEndian);
    }

    let e_type = read_u16_le(data, 16).ok_or(ElfError::TooSmall)?;
    if e_type != ET_EXEC {
        return Err(ElfError::UnsupportedType);
    }
    let e_machine = read_u16_le(data, 18).ok_or(ElfError::TooSmall)?;
    if e_machine != EM_X86_64 {
        return Err(ElfError::UnsupportedMachine);
    }
    let e_entry = read_u64_le(data, 24).ok_or(ElfError::TooSmall)?;
    if e_entry == 0 || e_entry >= USER_ADDR_LIMIT {
        return Err(ElfError::InvalidEntry);
    }
    let e_phoff = read_u64_le(data, 32).ok_or(ElfError::TooSmall)? as usize;
    let e_ehsize = read_u16_le(data, 52).ok_or(ElfError::TooSmall)? as usize;
    let e_phentsize = read_u16_le(data, 54).ok_or(ElfError::TooSmall)? as usize;
    let e_phnum = read_u16_le(data, 56).ok_or(ElfError::TooSmall)? as usize;

    if e_ehsize < ELF_HEADER_SIZE || e_phentsize < PHDR_SIZE || e_phnum == 0 {
        return Err(ElfError::BadHeaderTable);
    }
    let ph_table_size = e_phnum
        .checked_mul(e_phentsize)
        .ok_or(ElfError::BadHeaderTable)?;
    let ph_table_end = e_phoff
        .checked_add(ph_table_size)
        .ok_or(ElfError::BadHeaderTable)?;
    if ph_table_end > data.len() {
        return Err(ElfError::BadHeaderTable);
    }

    let mut load_segments = Vec::new();
    let mut entry_valid = false;

    for i in 0..e_phnum {
        let ph = parse_phdr(data, e_phoff + i * e_phentsize).ok_or(ElfError::BadHeaderTable)?;
        if ph.p_type != PT_LOAD {
            continue;
        }
        if ph.p_memsz == 0 || ph.p_filesz > ph.p_memsz {
            return Err(ElfError::InvalidSegment);
        }
        if (ph.p_flags & PF_W) != 0 && (ph.p_flags & PF_X) != 0 {
            return Err(ElfError::WxViolation);
        }
        let file_end = ph
            .p_offset
            .checked_add(ph.p_filesz)
            .ok_or(ElfError::InvalidSegment)?;
        if file_end > data.len() as u64 {
            return Err(ElfError::InvalidSegment);
        }
        let seg_end = ph
            .p_vaddr
            .checked_add(ph.p_memsz)
            .ok_or(ElfError::InvalidSegment)?;
        if ph.p_vaddr < PAGE_SIZE || seg_end > USER_ADDR_LIMIT {
            return Err(ElfError::InvalidSegment);
        }
        if ph.p_vaddr < ELF_STACK_TOP && seg_end > ELF_STACK_GUARD {
            return Err(ElfError::SegmentOverlap);
        }
        if (ph.p_flags & PF_X) != 0 && e_entry >= ph.p_vaddr && e_entry < seg_end {
            entry_valid = true;
        }
        load_segments.push(ph);
    }

    if load_segments.is_empty() || !entry_valid {
        return Err(ElfError::InvalidEntry);
    }

    let mut user_vmm = kernel_vmm
        .create_user_address_space(pmm)
        .map_err(|_| ElfError::AddressSpaceFailed)?;
    let mut mapped_pages = Vec::new();

    for ph in load_segments {
        let seg_start = ph.p_vaddr & !(PAGE_SIZE - 1);
        let seg_end = ph
            .p_vaddr
            .checked_add(ph.p_memsz)
            .and_then(|v| v.checked_add(PAGE_SIZE - 1))
            .ok_or(ElfError::InvalidSegment)?
            & !(PAGE_SIZE - 1);
        let mut flags = PageFlags::PRESENT | PageFlags::USER;
        if (ph.p_flags & PF_W) != 0 {
            flags = flags | PageFlags::WRITABLE;
        }
        if (ph.p_flags & PF_X) == 0 {
            flags = flags | PageFlags::NO_EXECUTE;
        }

        let file_start = ph.p_vaddr;
        let file_end = ph.p_vaddr + ph.p_filesz;

        let mut page_addr = seg_start;
        while page_addr < seg_end {
            let Some(frame) = pmm.alloc_frame() else {
                cleanup_user_space(user_vmm, &mapped_pages, pmm);
                return Err(ElfError::OutOfMemory);
            };
            let dst_base = (frame.start_address().as_u64() + hhdm_offset) as *mut u8;
            unsafe {
                ptr::write_bytes(dst_base, 0, PAGE_SIZE as usize);
            }

            let page_end = page_addr + PAGE_SIZE;
            let copy_start = page_addr.max(file_start);
            let copy_end = page_end.min(file_end);
            if copy_end > copy_start {
                let dst_offset = (copy_start - page_addr) as usize;
                let src_offset = (ph.p_offset + (copy_start - file_start)) as usize;
                let copy_len = (copy_end - copy_start) as usize;
                unsafe {
                    ptr::copy_nonoverlapping(
                        data.as_ptr().add(src_offset),
                        dst_base.add(dst_offset),
                        copy_len,
                    );
                }
            }

            let virt = VirtAddr::new(page_addr);
            if let Err(err) = user_vmm.map_page(virt, frame, flags, pmm) {
                pmm.dealloc_frame(frame);
                cleanup_user_space(user_vmm, &mapped_pages, pmm);
                return Err(match err {
                    crate::memory::MapError::AlreadyMapped => ElfError::SegmentOverlap,
                    _ => ElfError::MapFailed,
                });
            }
            mapped_pages.push(virt);
            page_addr += PAGE_SIZE;
        }
    }

    let stack_flags =
        PageFlags::PRESENT | PageFlags::WRITABLE | PageFlags::USER | PageFlags::NO_EXECUTE;
    for i in 0..ELF_STACK_PAGES {
        let Some(frame) = pmm.alloc_frame() else {
            cleanup_user_space(user_vmm, &mapped_pages, pmm);
            return Err(ElfError::OutOfMemory);
        };
        let dst_base = (frame.start_address().as_u64() + hhdm_offset) as *mut u8;
        unsafe {
            ptr::write_bytes(dst_base, 0, PAGE_SIZE as usize);
        }
        let virt = VirtAddr::new(ELF_STACK_BASE + i * PAGE_SIZE);
        if user_vmm.map_page(virt, frame, stack_flags, pmm).is_err() {
            pmm.dealloc_frame(frame);
            cleanup_user_space(user_vmm, &mapped_pages, pmm);
            return Err(ElfError::MapFailed);
        }
        mapped_pages.push(virt);
    }

    unsafe {
        user_vmm.switch_to();
    }
    syscall::begin_user_mmap(pmm);
    let exit_code = unsafe { syscall::run_user(e_entry, ELF_STACK_TOP) };
    syscall::end_user_mmap(&mut user_vmm);
    unsafe {
        kernel_vmm.switch_to();
    }

    cleanup_user_space(user_vmm, &mapped_pages, pmm);
    Ok(exit_code)
}
