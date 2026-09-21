use std::collections::VecDeque;
use std::io::Write;

/// Minimal 16550 UART model, enough for a Linux serial console.
///
/// Emulates the registers the 8250 driver touches: the transmit/receive
/// buffers, the interrupt identification register (THRE and RX data), the
/// line status register and the loopback mode used during probing.
pub struct Uart {
    dll: u8,
    dlm: u8,
    ier: u8,
    fcr: u8,
    lcr: u8,
    mcr: u8,
    scr: u8,
    msr: u8,
    rx: VecDeque<u8>,
    rx_irq: bool,
    thre_pending: bool,
    irq: bool,
    out_hist: VecDeque<u8>,
    auto_cpr: bool,
}

impl Default for Uart {
    fn default() -> Self {
        Uart {
            dll: 0,
            dlm: 0,
            ier: 0,
            fcr: 0,
            lcr: 0,
            mcr: 0,
            scr: 0,
            msr: 0,
            rx: VecDeque::new(),
            rx_irq: false,
            thre_pending: false,
            irq: false,
            out_hist: VecDeque::new(),
            auto_cpr: false,
        }
    }
}

impl Uart {
    pub fn new() -> Self {
        Self::default()
    }

    /// When enabled, the UART answers cursor-position requests itself; use
    /// this when stdin is not a terminal (a real terminal answers them).
    pub fn set_auto_cpr(&mut self, enabled: bool) {
        self.auto_cpr = enabled;
    }

    /// Queues a received byte. Returns whether an interrupt should be raised.
    pub fn receive(&mut self, byte: u8) -> bool {
        self.rx.push_back(byte);
        if self.ier & 0x01 != 0 {
            self.rx_irq = true;
            true
        } else {
            false
        }
    }

    /// Returns whether an interrupt should be raised, clearing the flag.
    pub fn take_irq(&mut self) -> bool {
        std::mem::take(&mut self.irq)
    }

    fn dlab(&self) -> bool {
        self.lcr & 0x80 != 0
    }

    pub fn read(&mut self, offset: u8) -> u8 {
        match offset {
            0 => {
                if self.dlab() {
                    self.dll
                } else {
                    let byte = self.rx.pop_front().unwrap_or(0);
                    if self.rx.is_empty() {
                        self.rx_irq = false;
                    }
                    byte
                }
            }
            1 => {
                if self.dlab() {
                    self.dlm
                } else {
                    self.ier
                }
            }
            2 => {
                if self.rx_irq {
                    self.rx_irq = false;
                    0x04 // received data available
                } else if self.thre_pending {
                    self.thre_pending = false;
                    0x02 // transmitter holding register empty
                } else {
                    0x01 // no interrupt pending
                }
            }
            3 => self.lcr,
            4 => self.mcr,
            // LSR: transmitter holding and shift registers always empty.
            5 => 0x60 | if self.rx.is_empty() { 0x00 } else { 0x01 },
            6 => self.msr,
            7 => self.scr,
            _ => 0,
        }
    }

    pub fn write(&mut self, offset: u8, value: u8) {
        match offset {
            0 => {
                if self.dlab() {
                    self.dll = value;
                } else if self.mcr & 0x10 != 0 {
                    // Loopback: the byte comes straight back on receive.
                    self.rx.push_back(value);
                } else {
                    let mut out = std::io::stdout().lock();
                    let _ = out.write_all(&[value]);
                    let _ = out.flush();
                    self.track_output(value);
                }
                // The transmitter is always ready, so tell the driver.
                if self.ier & 0x02 != 0 {
                    self.thre_pending = true;
                    self.irq = true;
                }
            }
            1 => {
                if self.dlab() {
                    self.dlm = value;
                } else {
                    self.ier = value;
                    if value & 0x02 != 0 {
                        self.thre_pending = true;
                        self.irq = true;
                    }
                    if value & 0x01 != 0 && !self.rx.is_empty() {
                        self.rx_irq = true;
                        self.irq = true;
                    }
                }
            }
            2 => self.fcr = value,
            3 => self.lcr = value,
            4 => {
                self.mcr = value;
                if self.mcr & 0x10 != 0 {
                    // In loopback the modem control outputs feed the inputs.
                    self.msr = (value & 0x0f) << 4;
                }
            }
            7 => self.scr = value,
            _ => {}
        }
    }

    /// Answers the terminal's cursor-position request (ESC[6n) so that the
    /// guest shell's line editor does not stall waiting for a reply.
    fn track_output(&mut self, byte: u8) {
        if !self.auto_cpr {
            return;
        }
        self.out_hist.push_back(byte);
        if self.out_hist.len() > 4 {
            self.out_hist.pop_front();
        }
        if self.out_hist.iter().copied().eq([0x1b, b'[', b'6', b'n']) {
            for b in b"\x1b[1;1R" {
                self.rx.push_back(*b);
            }
            if self.ier & 0x01 != 0 {
                self.rx_irq = true;
                self.irq = true;
            }
        }
    }
}
