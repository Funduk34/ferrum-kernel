use crate::arch::x86_64::paging::{invlpg, read_cr3, write_cr3};
use crate::memory::{
    FrameAllocator, MapError, PAGE_SIZE, PageFlags, PageMapper, PhysAddr, PhysFrame, VirtAddr,
};

const ENTRY_COUNT: usize = 512;
const ADDR_MASK: u64 = 0x000F_FFFF_FFFF_F000;
const HUGE_PAGE_BIT: u64 = 1 << 7;
const PAGE_1G_MASK: u64 = 0x000F_FFFF_C000_0000;
const PAGE_1G_OFFSET_MASK: u64 = 0x3FFF_FFFF;
const PAGE_2M_MASK: u64 = 0x000F_FFFF_FFE0_0000;
const PAGE_2M_OFFSET_MASK: u64 = 0x1F_FFFF;

pub struct OffsetPageTable {
    pml4_phys: PhysAddr,
    hhdm_offset: u64,
}

impl OffsetPageTable {
    pub unsafe fn active(hhdm_offset: u64) -> Self {
        let pml4_phys = PhysAddr::new(read_cr3() & ADDR_MASK);
        Self {
            pml4_phys,
            hhdm_offset,
        }
    }

    pub fn pml4_address(&self) -> PhysAddr {
        self.pml4_phys
    }

    pub fn set_write_combining(&mut self, start: u64, len: usize) -> usize {
        if len == 0 {
            return 0;
        }
        let Some(end) = start.checked_add(len as u64) else {
            return 0;
        };
        let mut addr = start & !(PAGE_SIZE - 1);
        let end_aligned = end.checked_add(PAGE_SIZE - 1).map(|v| v & !(PAGE_SIZE - 1)).unwrap_or(end);
        let mut updated_pages = 0usize;

        while addr < end_aligned {
            let virt = VirtAddr::new(addr);
            let p4e = self.read_entry(self.pml4_phys, virt.p4_index());
            if (p4e & PageFlags::PRESENT.bits()) == 0 {
                addr = addr.saturating_add(PAGE_SIZE);
                continue;
            }
            let p3_phys = PhysAddr::new(p4e & ADDR_MASK);
            let p3e = self.read_entry(p3_phys, virt.p3_index());
            if (p3e & PageFlags::PRESENT.bits()) == 0 {
                addr = addr.saturating_add(PAGE_SIZE);
                continue;
            }
            if (p3e & HUGE_PAGE_BIT) != 0 {
                let updated = (p3e & !((1 << 3) | (1 << 4))) | (1 << 12);
                self.write_entry(p3_phys, virt.p3_index(), updated);
                invlpg(addr);
                updated_pages += 1;
                let step = 1024 * 1024 * 1024;
                addr = (addr & !(step - 1)).saturating_add(step);
                continue;
            }
            let p2_phys = PhysAddr::new(p3e & ADDR_MASK);
            let p2e = self.read_entry(p2_phys, virt.p2_index());
            if (p2e & PageFlags::PRESENT.bits()) == 0 {
                addr = addr.saturating_add(PAGE_SIZE);
                continue;
            }
            if (p2e & HUGE_PAGE_BIT) != 0 {
                let updated = (p2e & !((1 << 3) | (1 << 4))) | (1 << 12);
                self.write_entry(p2_phys, virt.p2_index(), updated);
                invlpg(addr);
                updated_pages += 1;
                let step = 2 * 1024 * 1024;
                addr = (addr & !(step - 1)).saturating_add(step);
                continue;
            }
            let p1_phys = PhysAddr::new(p2e & ADDR_MASK);
            let p1e = self.read_entry(p1_phys, virt.p1_index());
            if (p1e & PageFlags::PRESENT.bits()) != 0 {
                let updated = (p1e & !((1 << 3) | (1 << 4))) | (1 << 7);
                self.write_entry(p1_phys, virt.p1_index(), updated);
                invlpg(addr);
                updated_pages += 1;
            }
            addr = addr.saturating_add(PAGE_SIZE);
        }

        updated_pages
    }

    fn table_ptr(&self, phys: PhysAddr) -> *mut u64 {
        (phys.as_u64() + self.hhdm_offset) as *mut u64
    }

    fn read_entry(&self, table: PhysAddr, index: usize) -> u64 {
        unsafe { self.table_ptr(table).add(index).read() }
    }

    fn write_entry(&self, table: PhysAddr, index: usize, value: u64) {
        unsafe {
            self.table_ptr(table).add(index).write(value);
        }
    }

    fn zero_table(&self, table: PhysAddr) {
        unsafe {
            core::ptr::write_bytes(self.table_ptr(table), 0, ENTRY_COUNT);
        }
    }

    pub fn create_user_address_space(
        &self,
        allocator: &mut impl FrameAllocator,
    ) -> Result<Self, MapError> {
        let new_frame = allocator
            .alloc_frame()
            .ok_or(MapError::FrameAllocationFailed)?;
        let new_phys = new_frame.start_address();
        self.zero_table(new_phys);

        let src = self.table_ptr(self.pml4_phys);
        let dst = self.table_ptr(new_phys);
        unsafe {
            core::ptr::copy_nonoverlapping(src.add(256), dst.add(256), ENTRY_COUNT - 256);
        }

        Ok(Self {
            pml4_phys: new_phys,
            hhdm_offset: self.hhdm_offset,
        })
    }

    pub unsafe fn switch_to(&self) {
        unsafe {
            write_cr3(self.pml4_phys.as_u64());
        }
    }

    pub unsafe fn destroy_user_address_space(self, allocator: &mut impl FrameAllocator) {
        assert_ne!(
            self.pml4_phys.as_u64(),
            read_cr3() & ADDR_MASK,
            "cannot destroy active page table"
        );
        for i in 0..256 {
            let p4e = self.read_entry(self.pml4_phys, i);
            if (p4e & PageFlags::PRESENT.bits()) == 0 {
                continue;
            }
            let p3_phys = PhysAddr::new(p4e & ADDR_MASK);
            for j in 0..ENTRY_COUNT {
                let p3e = self.read_entry(p3_phys, j);
                if (p3e & PageFlags::PRESENT.bits()) == 0 || (p3e & HUGE_PAGE_BIT) != 0 {
                    continue;
                }
                let p2_phys = PhysAddr::new(p3e & ADDR_MASK);
                for k in 0..ENTRY_COUNT {
                    let p2e = self.read_entry(p2_phys, k);
                    if (p2e & PageFlags::PRESENT.bits()) == 0 || (p2e & HUGE_PAGE_BIT) != 0 {
                        continue;
                    }
                    let p1_phys = PhysAddr::new(p2e & ADDR_MASK);
                    if let Some(frame) = PhysFrame::from_start_address(p1_phys) {
                        allocator.dealloc_frame(frame);
                    }
                }
                if let Some(frame) = PhysFrame::from_start_address(p2_phys) {
                    allocator.dealloc_frame(frame);
                }
            }
            if let Some(frame) = PhysFrame::from_start_address(p3_phys) {
                allocator.dealloc_frame(frame);
            }
        }
        if let Some(frame) = PhysFrame::from_start_address(self.pml4_phys) {
            allocator.dealloc_frame(frame);
        }
    }

    pub fn is_user_range_readable(&self, start: u64, len: usize) -> bool {
        let required = PageFlags::PRESENT.bits() | PageFlags::USER.bits();
        self.is_user_range_with_flags(start, len, required)
    }

    pub fn is_user_range_writable(&self, start: u64, len: usize) -> bool {
        let required = PageFlags::PRESENT.bits() | PageFlags::USER.bits() | PageFlags::WRITABLE.bits();
        self.is_user_range_with_flags(start, len, required)
    }

    fn is_user_range_with_flags(&self, start: u64, len: usize, required: u64) -> bool {
        if len == 0 {
            return true;
        }
        let Some(end) = start.checked_add(len as u64) else {
            return false;
        };
        if end == 0 {
            return false;
        }
        let first_page = start & !(PAGE_SIZE - 1);
        let last_page = (end - 1) & !(PAGE_SIZE - 1);
        let mut page = first_page;
        loop {
            if !self.is_page_with_flags(VirtAddr::new(page), required) {
                return false;
            }
            if page == last_page {
                break;
            }
            page = match page.checked_add(PAGE_SIZE) {
                Some(next) => next,
                None => return false,
            };
        }
        true
    }

    fn is_page_with_flags(&self, virt: VirtAddr, required: u64) -> bool {
        let p4e = self.read_entry(self.pml4_phys, virt.p4_index());
        if (p4e & required) != required {
            return false;
        }

        let p3_phys = PhysAddr::new(p4e & ADDR_MASK);
        let p3e = self.read_entry(p3_phys, virt.p3_index());
        if (p3e & required) != required {
            return false;
        }
        if (p3e & HUGE_PAGE_BIT) != 0 {
            return true;
        }

        let p2_phys = PhysAddr::new(p3e & ADDR_MASK);
        let p2e = self.read_entry(p2_phys, virt.p2_index());
        if (p2e & required) != required {
            return false;
        }
        if (p2e & HUGE_PAGE_BIT) != 0 {
            return true;
        }

        let p1_phys = PhysAddr::new(p2e & ADDR_MASK);
        let p1e = self.read_entry(p1_phys, virt.p1_index());
        (p1e & required) == required
    }

    fn ensure_next_table(
        &self,
        table: PhysAddr,
        index: usize,
        flags: PageFlags,
        allocator: &mut impl FrameAllocator,
    ) -> Result<PhysAddr, MapError> {
        let entry = self.read_entry(table, index);
        if (entry & PageFlags::PRESENT.bits()) != 0 {
            if (entry & HUGE_PAGE_BIT) != 0 {
                return Err(MapError::HugePageEncountered);
            }
            let mut updated = entry;
            if flags.contains(PageFlags::WRITABLE) {
                updated |= PageFlags::WRITABLE.bits();
            }
            if flags.contains(PageFlags::USER) {
                updated |= PageFlags::USER.bits();
            }
            if updated != entry {
                self.write_entry(table, index, updated);
            }
            return Ok(PhysAddr::new(entry & ADDR_MASK));
        }

        let frame = allocator
            .alloc_frame()
            .ok_or(MapError::FrameAllocationFailed)?;
        let phys = frame.start_address();
        self.zero_table(phys);

        let mut new_flags = PageFlags::PRESENT.bits() | PageFlags::WRITABLE.bits();
        if flags.contains(PageFlags::USER) {
            new_flags |= PageFlags::USER.bits();
        }
        self.write_entry(table, index, phys.as_u64() | new_flags);
        Ok(phys)
    }

    fn next_table_if_present(&self, entry: u64) -> Result<Option<PhysAddr>, MapError> {
        if (entry & PageFlags::PRESENT.bits()) == 0 {
            return Ok(None);
        }
        if (entry & HUGE_PAGE_BIT) != 0 {
            return Err(MapError::HugePageEncountered);
        }
        Ok(Some(PhysAddr::new(entry & ADDR_MASK)))
    }
}

impl PageMapper for OffsetPageTable {
    fn map_page(
        &mut self,
        virt: VirtAddr,
        frame: PhysFrame,
        flags: PageFlags,
        allocator: &mut impl FrameAllocator,
    ) -> Result<(), MapError> {
        if !virt.is_aligned(PAGE_SIZE) {
            return Err(MapError::NotAligned);
        }

        let p3_phys = self.ensure_next_table(self.pml4_phys, virt.p4_index(), flags, allocator)?;
        let p2_phys = self.ensure_next_table(p3_phys, virt.p3_index(), flags, allocator)?;
        let p1_phys = self.ensure_next_table(p2_phys, virt.p2_index(), flags, allocator)?;

        let slot = self.read_entry(p1_phys, virt.p1_index());
        if (slot & PageFlags::PRESENT.bits()) != 0 {
            return Err(MapError::AlreadyMapped);
        }

        self.write_entry(
            p1_phys,
            virt.p1_index(),
            frame.start_address().as_u64() | flags.bits() | PageFlags::PRESENT.bits(),
        );
        invlpg(virt.as_u64());
        Ok(())
    }

    fn unmap_page(&mut self, virt: VirtAddr) -> Result<PhysFrame, MapError> {
        if !virt.is_aligned(PAGE_SIZE) {
            return Err(MapError::NotAligned);
        }

        let p3_phys = self
            .next_table_if_present(self.read_entry(self.pml4_phys, virt.p4_index()))?
            .ok_or(MapError::NotMapped)?;
        let p2_phys = self
            .next_table_if_present(self.read_entry(p3_phys, virt.p3_index()))?
            .ok_or(MapError::NotMapped)?;
        let p1_phys = self
            .next_table_if_present(self.read_entry(p2_phys, virt.p2_index()))?
            .ok_or(MapError::NotMapped)?;

        let slot = self.read_entry(p1_phys, virt.p1_index());
        if (slot & PageFlags::PRESENT.bits()) == 0 {
            return Err(MapError::NotMapped);
        }

        let frame = PhysFrame::from_start_address(PhysAddr::new(slot & ADDR_MASK))
            .ok_or(MapError::NotAligned)?;
        self.write_entry(p1_phys, virt.p1_index(), 0);
        invlpg(virt.as_u64());
        Ok(frame)
    }

    fn translate(&self, virt: VirtAddr) -> Option<PhysAddr> {
        let p4e = self.read_entry(self.pml4_phys, virt.p4_index());
        if (p4e & PageFlags::PRESENT.bits()) == 0 {
            return None;
        }

        let p3_phys = PhysAddr::new(p4e & ADDR_MASK);
        let p3e = self.read_entry(p3_phys, virt.p3_index());
        if (p3e & PageFlags::PRESENT.bits()) == 0 {
            return None;
        }
        if (p3e & HUGE_PAGE_BIT) != 0 {
            return Some(PhysAddr::new(
                (p3e & PAGE_1G_MASK) + (virt.as_u64() & PAGE_1G_OFFSET_MASK),
            ));
        }

        let p2_phys = PhysAddr::new(p3e & ADDR_MASK);
        let p2e = self.read_entry(p2_phys, virt.p2_index());
        if (p2e & PageFlags::PRESENT.bits()) == 0 {
            return None;
        }
        if (p2e & HUGE_PAGE_BIT) != 0 {
            return Some(PhysAddr::new(
                (p2e & PAGE_2M_MASK) + (virt.as_u64() & PAGE_2M_OFFSET_MASK),
            ));
        }

        let p1_phys = PhysAddr::new(p2e & ADDR_MASK);
        let p1e = self.read_entry(p1_phys, virt.p1_index());
        if (p1e & PageFlags::PRESENT.bits()) == 0 {
            return None;
        }

        Some(PhysAddr::new((p1e & ADDR_MASK) + virt.page_offset()))
    }
}
