pub mod font;
pub mod framebuffer;
pub mod input;
pub mod keyboard;
pub mod mouse;
pub mod rtc;
pub mod serial;

pub trait SerialDevice {
    fn init(&mut self);
    fn write_byte(&mut self, byte: u8);
}

pub trait DisplayConsole {
    fn clear(&mut self);
    fn put_char(&mut self, ch: char);
}

pub trait InputDevice {
    fn poll_char(&mut self) -> Option<char>;
}
