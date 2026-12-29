use core::fmt;
use core::hint::spin_loop;

use crate::arch::x86_64::port::{inb, outb};
use crate::drivers::SerialDevice;

pub const COM1_PORT: u16 = 0x3F8;

const INTERRUPT_ENABLE_OFFSET: u16 = 1;
const FIFO_CONTROL_OFFSET: u16 = 2;
const LINE_CONTROL_OFFSET: u16 = 3;
const MODEM_CONTROL_OFFSET: u16 = 4;
const LINE_STATUS_OFFSET: u16 = 5;
const TRANSMIT_EMPTY_BIT: u8 = 0x20;
const MAX_WAIT_SPINS: u32 = 100_000;

pub struct Uart16550 {
    base_port: u16,
    initialized: bool,
}

impl Uart16550 {
    pub const fn new(base_port: u16) -> Self {
        Self {
            base_port,
            initialized: false,
        }
    }

    fn is_transmit_empty(&self) -> bool {
        unsafe { inb(self.base_port + LINE_STATUS_OFFSET) & TRANSMIT_EMPTY_BIT != 0 }
    }

    fn wait_transmit_empty(&self) -> bool {
        for _ in 0..MAX_WAIT_SPINS {
            if self.is_transmit_empty() {
                return true;
            }
            spin_loop();
        }
        false
    }
}

impl SerialDevice for Uart16550 {
    fn init(&mut self) {
        unsafe {
            outb(self.base_port + INTERRUPT_ENABLE_OFFSET, 0x00);
            outb(self.base_port + LINE_CONTROL_OFFSET, 0x80);
            outb(self.base_port, 0x01);
            outb(self.base_port + INTERRUPT_ENABLE_OFFSET, 0x00);
            outb(self.base_port + LINE_CONTROL_OFFSET, 0x03);
            outb(self.base_port + FIFO_CONTROL_OFFSET, 0xC7);
            outb(self.base_port + MODEM_CONTROL_OFFSET, 0x0B);
        }
        self.initialized = true;
    }

    fn write_byte(&mut self, byte: u8) {
        if !self.initialized {
            self.init();
        }
        if byte == b'\n' {
            if !self.wait_transmit_empty() {
                return;
            }
            unsafe {
                outb(self.base_port, b'\r');
            }
        }
        if !self.wait_transmit_empty() {
            return;
        }
        unsafe {
            outb(self.base_port, byte);
        }
    }
}

impl fmt::Write for Uart16550 {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        for byte in s.bytes() {
            self.write_byte(byte);
        }
        Ok(())
    }
}
