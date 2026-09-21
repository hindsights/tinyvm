//! The tiny guest program and its layout in guest physical memory.

/// Guest physical address where the program is loaded.
pub const CODE_ADDR: u64 = 0x1000;

/// COM1 serial port the guest writes its output to.
pub const SERIAL_PORT: u16 = 0x3F8;

const MESSAGE: &[u8] = b"Hello from tinyvm\n";

/// Builds the raw 16-bit real-mode machine code:
///
/// ```text
/// mov dx, SERIAL_PORT
/// mov al, byte   ; repeated for every byte of MESSAGE
/// out dx, al
/// hlt
/// ```
pub fn code() -> Vec<u8> {
    let mut code = Vec::new();

    // mov dx, imm16
    code.push(0xBA);
    code.extend_from_slice(&SERIAL_PORT.to_le_bytes());

    for &byte in MESSAGE {
        code.push(0xB0); // mov al, imm8
        code.push(byte);
        code.push(0xEE); // out dx, al
    }

    code.push(0xF4); // hlt
    code
}
