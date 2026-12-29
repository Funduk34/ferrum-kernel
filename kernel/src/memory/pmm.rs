use core::slice;

use limine::memory_map::{Entry, EntryType};

use crate::memory::{FrameAllocator, PAGE_SIZE, PhysAddr, PhysFrame};

pub struct BitmapFrameAllocator {
    bitmap: &'static mut [u8],
    total_frames: usize,
    usable_frames: usize,
    free_frames: usize,
    next_free: usize,
    bitmap_phys: PhysAddr,
    bitmap_start_frame: usize,
    bitmap_end_frame: usize,
}

impl BitmapFrameAllocator {
    pub fn init(entries: &[&Entry], hhdm_offset: u64) -> Option<Self> {
        let mut max_usable_end: u64 = 0;
        for entry in entries {
            if entry.entry_type != EntryType::USABLE {
                continue;
            }
            let end = entry.base.saturating_add(entry.length);
            let aligned_end = PhysAddr::new(end).align_down(PAGE_SIZE).as_u64();
            if aligned_end > max_usable_end {
                max_usable_end = aligned_end;
            }
        }

        if max_usable_end <= PAGE_SIZE {
            return None;
        }

        let total_frames = (max_usable_end / PAGE_SIZE) as usize;
        let bitmap_bytes = total_frames.div_ceil(8);
        let bitmap_pages = (bitmap_bytes as u64).div_ceil(PAGE_SIZE);
        let bitmap_alloc_bytes = bitmap_pages * PAGE_SIZE;

        let mut bitmap_phys_addr: Option<u64> = None;
        for entry in entries {
            if entry.entry_type != EntryType::USABLE {
                continue;
            }
            let raw_start = entry.base.max(PAGE_SIZE);
            let aligned_start = PhysAddr::new(raw_start).align_up(PAGE_SIZE).as_u64();
            let raw_end = entry.base.saturating_add(entry.length);
            let aligned_end = PhysAddr::new(raw_end).align_down(PAGE_SIZE).as_u64();
            if aligned_end > aligned_start && aligned_end - aligned_start >= bitmap_alloc_bytes {
                bitmap_phys_addr = Some(aligned_start);
                break;
            }
        }

        let bitmap_phys = bitmap_phys_addr?;
        let bitmap_virt = bitmap_phys.checked_add(hhdm_offset)? as *mut u8;
        let bitmap = unsafe { slice::from_raw_parts_mut(bitmap_virt, bitmap_bytes) };
        bitmap.fill(0xFF);

        let bitmap_start_frame = (bitmap_phys / PAGE_SIZE) as usize;
        let bitmap_end_frame = bitmap_start_frame + bitmap_pages as usize;

        let mut allocator = Self {
            bitmap,
            total_frames,
            usable_frames: 0,
            free_frames: 0,
            next_free: 1,
            bitmap_phys: PhysAddr::new(bitmap_phys),
            bitmap_start_frame,
            bitmap_end_frame,
        };

        for entry in entries {
            if entry.entry_type != EntryType::USABLE {
                continue;
            }
            let start = PhysAddr::new(entry.base).align_up(PAGE_SIZE).as_u64();
            let end = PhysAddr::new(entry.base.saturating_add(entry.length))
                .align_down(PAGE_SIZE)
                .as_u64();
            if end <= start {
                continue;
            }
            let start_frame = (start / PAGE_SIZE) as usize;
            let end_frame = ((end / PAGE_SIZE) as usize).min(allocator.total_frames);
            for frame_idx in start_frame..end_frame {
                allocator.set_used(frame_idx, false);
            }
        }

        allocator.set_used(0, true);
        for frame_idx in allocator.bitmap_start_frame..allocator.bitmap_end_frame.min(total_frames)
        {
            allocator.set_used(frame_idx, true);
        }

        let mut free_count = 0usize;
        for frame_idx in 0..allocator.total_frames {
            if !allocator.is_used(frame_idx) {
                free_count += 1;
            }
        }
        allocator.usable_frames = free_count;
        allocator.free_frames = free_count;

        Some(allocator)
    }

    pub fn usable_frames(&self) -> usize {
        self.usable_frames
    }

    pub fn free_frames(&self) -> usize {
        self.free_frames
    }

    pub fn used_frames(&self) -> usize {
        self.usable_frames.saturating_sub(self.free_frames)
    }

    pub fn usable_bytes(&self) -> u64 {
        (self.usable_frames as u64) * PAGE_SIZE
    }

    pub fn bitmap_phys(&self) -> PhysAddr {
        self.bitmap_phys
    }

    pub fn bitmap_bytes(&self) -> usize {
        self.bitmap.len()
    }

    fn is_used(&self, frame_idx: usize) -> bool {
        let byte = frame_idx / 8;
        let bit = frame_idx % 8;
        (self.bitmap[byte] & (1 << bit)) != 0
    }

    fn set_used(&mut self, frame_idx: usize, used: bool) {
        let byte = frame_idx / 8;
        let bit = frame_idx % 8;
        if used {
            self.bitmap[byte] |= 1 << bit;
        } else {
            self.bitmap[byte] &= !(1 << bit);
        }
    }

    fn find_free_in_range(&self, start: usize, end: usize) -> Option<usize> {
        let mut idx = start;
        while idx < end {
            if idx.is_multiple_of(8) && self.bitmap[idx / 8] == 0xFF {
                idx += 8;
                continue;
            }
            if !self.is_used(idx) {
                return Some(idx);
            }
            idx += 1;
        }
        None
    }
}

impl FrameAllocator for BitmapFrameAllocator {
    fn alloc_frame(&mut self) -> Option<PhysFrame> {
        if self.free_frames == 0 {
            return None;
        }

        let found = self
            .find_free_in_range(self.next_free, self.total_frames)
            .or_else(|| self.find_free_in_range(1, self.next_free))?;

        self.set_used(found, true);
        self.free_frames -= 1;
        self.next_free = found + 1;
        Some(PhysFrame::from_index(found))
    }

    fn dealloc_frame(&mut self, frame: PhysFrame) {
        let idx = frame.index();
        if idx == 0 || idx >= self.total_frames {
            return;
        }
        if idx >= self.bitmap_start_frame && idx < self.bitmap_end_frame {
            return;
        }
        if !self.is_used(idx) {
            return;
        }
        self.set_used(idx, false);
        self.free_frames += 1;
        if idx < self.next_free {
            self.next_free = idx;
        }
    }
}

