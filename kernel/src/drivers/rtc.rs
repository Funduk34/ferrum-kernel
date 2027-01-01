use core::hint::spin_loop;

use crate::abi::WallClock;
use crate::arch;
use crate::arch::x86_64::port::{inb, outb};

const CMOS_ADDR: u16 = 0x70;
const CMOS_DATA: u16 = 0x71;
const CMOS_NMI_DISABLE: u8 = 0x80;

const REG_SECONDS: u8 = 0x00;
const REG_MINUTES: u8 = 0x02;
const REG_HOURS: u8 = 0x04;
const REG_WEEKDAY: u8 = 0x06;
const REG_DAY: u8 = 0x07;
const REG_MONTH: u8 = 0x08;
const REG_YEAR: u8 = 0x09;
const REG_STATUS_A: u8 = 0x0A;
const REG_STATUS_B: u8 = 0x0B;
const REG_CENTURY: u8 = 0x32;

const STATUS_A_UIP: u8 = 0x80;
const STATUS_B_BINARY: u8 = 0x04;
const STATUS_B_24H: u8 = 0x02;

const MAX_WAIT_ITERS: usize = 100_000;
const MAX_SAMPLE_TRIES: usize = 16;

fn cmos_read(reg: u8) -> u8 {
    unsafe {
        outb(CMOS_ADDR, CMOS_NMI_DISABLE | (reg & 0x7F));
        inb(CMOS_DATA)
    }
}

fn wait_update_clear() {
    for _ in 0..MAX_WAIT_ITERS {
        if (cmos_read(REG_STATUS_A) & STATUS_A_UIP) == 0 {
            return;
        }
        spin_loop();
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct RawRtc {
    second: u8,
    minute: u8,
    hour: u8,
    weekday: u8,
    day: u8,
    month: u8,
    year: u8,
    century: u8,
    status_b: u8,
}

fn sample_raw() -> RawRtc {
    wait_update_clear();
    RawRtc {
        second: cmos_read(REG_SECONDS),
        minute: cmos_read(REG_MINUTES),
        hour: cmos_read(REG_HOURS),
        weekday: cmos_read(REG_WEEKDAY),
        day: cmos_read(REG_DAY),
        month: cmos_read(REG_MONTH),
        year: cmos_read(REG_YEAR),
        century: cmos_read(REG_CENTURY),
        status_b: cmos_read(REG_STATUS_B),
    }
}

fn bcd_to_bin(val: u8) -> u8 {
    (val & 0x0F) + ((val >> 4) * 10)
}

pub fn read_wallclock() -> WallClock {
    let was_enabled = arch::interrupts_enabled();
    arch::disable_interrupts();

    let mut last = sample_raw();
    for _ in 0..MAX_SAMPLE_TRIES {
        let next = sample_raw();
        if next == last {
            break;
        }
        last = next;
    }

    arch::restore_interrupts(was_enabled);

    let is_binary = (last.status_b & STATUS_B_BINARY) != 0;
    let is_24h = (last.status_b & STATUS_B_24H) != 0;
    let pm_flag = (last.hour & 0x80) != 0;

    let mut second = last.second;
    let mut minute = last.minute;
    let mut hour = last.hour & 0x7F;
    let mut weekday = last.weekday;
    let mut day = last.day;
    let mut month = last.month;
    let mut year = last.year;
    let mut century = last.century;

    if !is_binary {
        second = bcd_to_bin(second);
        minute = bcd_to_bin(minute);
        hour = bcd_to_bin(hour);
        weekday = bcd_to_bin(weekday);
        day = bcd_to_bin(day);
        month = bcd_to_bin(month);
        year = bcd_to_bin(year);
        century = bcd_to_bin(century);
    }

    if !is_24h {
        if pm_flag && hour < 12 {
            hour = hour.saturating_add(12);
        } else if !pm_flag && hour == 12 {
            hour = 0;
        }
    }

    let full_century = if (19..=99).contains(&century) {
        century as u16
    } else {
        20
    };
    let full_year = full_century * 100 + (year as u16);

    WallClock {
        year: full_year,
        month,
        day,
        hour,
        minute,
        second,
        weekday,
    }
}
