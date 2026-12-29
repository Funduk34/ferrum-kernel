pub mod serial;

pub trait SerialDevice {
    fn init(&mut self);
    fn write_byte(&mut self, byte: u8);
}

