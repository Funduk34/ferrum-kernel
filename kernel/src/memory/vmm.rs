use crate::arch::x86_64::paging::{invlpg, read_cr3};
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

#[repr(C, align(4096))]
struct PageTable([u64; ENTRY_COUNT]);

impl PageTable {
    fn zero(&mut self) {
        self.0.fill(0);
    }
}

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

    pub fn is_user_range_readable(&self, start: u64, len: usize) -> bool {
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
            if !self.is_user_page_present(VirtAddr::new(page)) {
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

    fn is_user_page_present(&self, virt: VirtAddr) -> bool {
        let required = PageFlags::PRESENT.bits() | PageFlags::USER.bits();

        let p4 = self.table_ref(self.pml4_phys);
        let p4e = p4.0[virt.p4_index()];
        if (p4e & required) != required {
            return false;
        }

        let p3 = self.table_ref(PhysAddr::new(p4e & ADDR_MASK));
        let p3e = p3.0[virt.p3_index()];
        if (p3e & required) != required {
            return false;
        }
        if (p3e & HUGE_PAGE_BIT) != 0 {
            return true;
        }

        let p2 = self.table_ref(PhysAddr::new(p3e & ADDR_MASK));
        let p2e = p2.0[virt.p2_index()];
        if (p2e & required) != required {
            return false;
        }
        if (p2e & HUGE_PAGE_BIT) != 0 {
            return true;
        }

        let p1 = self.table_ref(PhysAddr::new(p2e & ADDR_MASK));
        let p1e = p1.0[virt.p1_index()];
        (p1e & required) == required
    }

    fn table_ref(&self, phys: PhysAddr) -> &PageTable {
        unsafe { &*((phys.as_u64() + self.hhdm_offset) as *const PageTable) }
    }

    fn table_mut(&self, phys: PhysAddr) -> &mut PageTable {
        unsafe { &mut *((phys.as_u64() + self.hhdm_offset) as *mut PageTable) }
    }

    fn ensure_next_table(
        &self,
        entry: &mut u64,
        flags: PageFlags,
        allocator: &mut impl FrameAllocator,
    ) -> Result<PhysAddr, MapError> {
        if (*entry & PageFlags::PRESENT.bits()) != 0 {
            if (*entry & HUGE_PAGE_BIT) != 0 {
                return Err(MapError::HugePageEncountered);
            }
            if flags.contains(PageFlags::WRITABLE) {
                *entry |= PageFlags::WRITABLE.bits();
            }
            if flags.contains(PageFlags::USER) {
                *entry |= PageFlags::USER.bits();
            }
            return Ok(PhysAddr::new(*entry & ADDR_MASK));
        }

        let frame = allocator
            .alloc_frame()
            .ok_or(MapError::FrameAllocationFailed)?;
        let phys = frame.start_address();
        self.table_mut(phys).zero();

        let mut new_flags = PageFlags::PRESENT.bits() | PageFlags::WRITABLE.bits();
        if flags.contains(PageFlags::USER) {
            new_flags |= PageFlags::USER.bits();
        }
        *entry = phys.as_u64() | new_flags;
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

        let p4 = self.table_mut(self.pml4_phys);
        let p3_phys = self.ensure_next_table(&mut p4.0[virt.p4_index()], flags, allocator)?;
        let p3 = self.table_mut(p3_phys);
        let p2_phys = self.ensure_next_table(&mut p3.0[virt.p3_index()], flags, allocator)?;
        let p2 = self.table_mut(p2_phys);
        let p1_phys = self.ensure_next_table(&mut p2.0[virt.p2_index()], flags, allocator)?;
        let p1 = self.table_mut(p1_phys);

        let slot = &mut p1.0[virt.p1_index()];
        if (*slot & PageFlags::PRESENT.bits()) != 0 {
            return Err(MapError::AlreadyMapped);
        }

        *slot = frame.start_address().as_u64() | flags.bits() | PageFlags::PRESENT.bits();
        invlpg(virt.as_u64());
        Ok(())
    }

    fn unmap_page(&mut self, virt: VirtAddr) -> Result<PhysFrame, MapError> {
        if !virt.is_aligned(PAGE_SIZE) {
            return Err(MapError::NotAligned);
        }

        let p4 = self.table_ref(self.pml4_phys);
        let p3_phys = self
            .next_table_if_present(p4.0[virt.p4_index()])?
            .ok_or(MapError::NotMapped)?;
        let p3 = self.table_ref(p3_phys);
        let p2_phys = self
            .next_table_if_present(p3.0[virt.p3_index()])?
            .ok_or(MapError::NotMapped)?;
        let p2 = self.table_ref(p2_phys);
        let p1_phys = self
            .next_table_if_present(p2.0[virt.p2_index()])?
            .ok_or(MapError::NotMapped)?;
        let p1 = self.table_mut(p1_phys);

        let slot = &mut p1.0[virt.p1_index()];
        if (*slot & PageFlags::PRESENT.bits()) == 0 {
            return Err(MapError::NotMapped);
        }

        let frame = PhysFrame::from_start_address(PhysAddr::new(*slot & ADDR_MASK))
            .ok_or(MapError::NotAligned)?;
        *slot = 0;
        invlpg(virt.as_u64());
        Ok(frame)
    }

    fn translate(&self, virt: VirtAddr) -> Option<PhysAddr> {
        let p4 = self.table_ref(self.pml4_phys);
        let p4e = p4.0[virt.p4_index()];
        if (p4e & PageFlags::PRESENT.bits()) == 0 {
            return None;
        }

        let p3 = self.table_ref(PhysAddr::new(p4e & ADDR_MASK));
        let p3e = p3.0[virt.p3_index()];
        if (p3e & PageFlags::PRESENT.bits()) == 0 {
            return None;
        }
        if (p3e & HUGE_PAGE_BIT) != 0 {
            return Some(PhysAddr::new(
                (p3e & PAGE_1G_MASK) + (virt.as_u64() & PAGE_1G_OFFSET_MASK),
            ));
        }

        let p2 = self.table_ref(PhysAddr::new(p3e & ADDR_MASK));
        let p2e = p2.0[virt.p2_index()];
        if (p2e & PageFlags::PRESENT.bits()) == 0 {
            return None;
        }
        if (p2e & HUGE_PAGE_BIT) != 0 {
            return Some(PhysAddr::new(
                (p2e & PAGE_2M_MASK) + (virt.as_u64() & PAGE_2M_OFFSET_MASK),
            ));
        }

        let p1 = self.table_ref(PhysAddr::new(p2e & ADDR_MASK));
        let p1e = p1.0[virt.p1_index()];
        if (p1e & PageFlags::PRESENT.bits()) == 0 {
            return None;
        }

        Some(PhysAddr::new((p1e & ADDR_MASK) + virt.page_offset()))
    }
}

