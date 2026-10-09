use std::fs::File;
use std::io::Read;

use vm_memory::{Bytes, GuestAddress, GuestMemoryMmap};

/// Guest physical address of the virtio-mmio transport.
pub const MMIO_BASE: u64 = 0xd000_0000;
pub const MMIO_SIZE: u64 = 0x200;
/// Global interrupt line used by the device (must match the command line).
pub const MMIO_GSI: u32 = 5;

const MAGIC: u32 = 0x7472_6976; // "virt"
const VERSION: u32 = 2;
const DEVICE_ID_BLK: u32 = 2;
const VENDOR_ID: u32 = 0x554d_4551;

const R_MAGIC: u64 = 0x000;
const R_VERSION: u64 = 0x004;
const R_DEVICE_ID: u64 = 0x008;
const R_VENDOR_ID: u64 = 0x00c;
const R_DEVICE_FEATURES: u64 = 0x010;
const R_DEVICE_FEATURES_SEL: u64 = 0x014;
const R_DRIVER_FEATURES: u64 = 0x020;
const R_DRIVER_FEATURES_SEL: u64 = 0x024;
const R_QUEUE_NUM_MAX: u64 = 0x034;
const R_QUEUE_NUM: u64 = 0x038;
const R_QUEUE_READY: u64 = 0x044;
const R_QUEUE_NOTIFY: u64 = 0x050;
const R_INTERRUPT_STATUS: u64 = 0x060;
const R_INTERRUPT_ACK: u64 = 0x064;
const R_STATUS: u64 = 0x070;
const R_QUEUE_DESC_LOW: u64 = 0x080;
const R_QUEUE_DESC_HIGH: u64 = 0x084;
const R_QUEUE_DRIVER_LOW: u64 = 0x090;
const R_QUEUE_DRIVER_HIGH: u64 = 0x094;
const R_QUEUE_DEVICE_LOW: u64 = 0x0a0;
const R_QUEUE_DEVICE_HIGH: u64 = 0x0a4;
const R_CONFIG_GENERATION: u64 = 0x0fc;
const R_CONFIG: u64 = 0x100;

const QUEUE_SIZE: u32 = 256;
const VIRTIO_F_VERSION_1: u64 = 1 << 32;

const VRING_DESC_F_NEXT: u16 = 1;

const VIRTIO_BLK_T_IN: u32 = 0; // read from disk
const VIRTIO_BLK_T_OUT: u32 = 1; // write to disk

const SECTOR_SIZE: u64 = 512;

struct Desc {
    addr: u64,
    len: u32,
    flags: u16,
    next: u16,
}

/// virtio-mmio block device backed by an in-memory copy of a host file.
pub struct VirtioBlk {
    /// The whole disk image; reads and writes operate on this memory only.
    data: Vec<u8>,
    capacity_sectors: u64,

    status: u32,
    device_features_sel: u32,
    driver_features_sel: u32,
    driver_features: u64,

    queue_num: u32,
    queue_ready: bool,
    desc_addr: u64,
    avail_addr: u64,
    used_addr: u64,
    last_avail_idx: u16,

    interrupt_status: u32,
}

impl VirtioBlk {
    /// Loads the entire image into memory, making the device read/write.
    pub fn from_file(mut file: File) -> std::io::Result<Self> {
        let mut data = Vec::new();
        file.read_to_end(&mut data)?;
        Ok(VirtioBlk {
            capacity_sectors: data.len() as u64 / SECTOR_SIZE,
            data,
            status: 0,
            device_features_sel: 0,
            driver_features_sel: 0,
            driver_features: 0,
            queue_num: 0,
            queue_ready: false,
            desc_addr: 0,
            avail_addr: 0,
            used_addr: 0,
            last_avail_idx: 0,
            interrupt_status: 0,
        })
    }

    /// Whether the device currently wants its interrupt line asserted.
    pub fn interrupt_pending(&self) -> bool {
        self.interrupt_status != 0
    }

    pub fn read(&self, offset: u64, size: usize) -> u64 {
        let value = match offset {
            R_MAGIC => MAGIC as u64,
            R_VERSION => VERSION as u64,
            R_DEVICE_ID => DEVICE_ID_BLK as u64,
            R_VENDOR_ID => VENDOR_ID as u64,
            R_DEVICE_FEATURES => {
                if self.device_features_sel == 0 {
                    VIRTIO_F_VERSION_1 & 0xffff_ffff
                } else {
                    VIRTIO_F_VERSION_1 >> 32
                }
            }
            R_QUEUE_NUM_MAX => QUEUE_SIZE as u64,
            R_QUEUE_READY => self.queue_ready as u64,
            R_INTERRUPT_STATUS => self.interrupt_status as u64,
            R_STATUS => self.status as u64,
            R_CONFIG_GENERATION => 0,
            _ if (R_CONFIG..R_CONFIG + 0x100).contains(&offset) => {
                let cfg = self.capacity_sectors.to_le_bytes();
                let start = (offset - R_CONFIG) as usize;
                let mut v = 0u64;
                for i in 0..size {
                    let b = cfg.get(start + i).copied().unwrap_or(0);
                    v |= (b as u64) << (8 * i);
                }
                return v;
            }
            _ => 0,
        };
        // Truncate to the requested access width (already little-endian).
        if size >= 8 { value } else { value & ((1u64 << (8 * size)) - 1) }
    }

    pub fn write(&mut self, offset: u64, value: u64, mem: &GuestMemoryMmap) {
        match offset {
            R_DEVICE_FEATURES_SEL => self.device_features_sel = value as u32,
            R_DRIVER_FEATURES => {
                if self.driver_features_sel == 0 {
                    self.driver_features =
                        (self.driver_features & !0xffff_ffff) | (value & 0xffff_ffff);
                } else {
                    self.driver_features =
                        (self.driver_features & 0xffff_ffff) | (value << 32);
                }
            }
            R_DRIVER_FEATURES_SEL => self.driver_features_sel = value as u32,
            R_QUEUE_NUM => self.queue_num = value as u32,
            R_QUEUE_READY => {
                self.queue_ready = value & 1 != 0;
                if self.queue_ready {
                    self.last_avail_idx = 0;
                }
            }
            R_QUEUE_NOTIFY => self.process_queue(mem),
            R_INTERRUPT_ACK => self.interrupt_status &= !(value as u32),
            R_STATUS => {
                self.status = value as u32;
                if self.status == 0 {
                    self.reset();
                }
            }
            R_QUEUE_DESC_LOW => self.desc_addr = (self.desc_addr & !0xffff_ffff) | value,
            R_QUEUE_DESC_HIGH => {
                self.desc_addr = (self.desc_addr & 0xffff_ffff) | (value << 32)
            }
            R_QUEUE_DRIVER_LOW => {
                self.avail_addr = (self.avail_addr & !0xffff_ffff) | value
            }
            R_QUEUE_DRIVER_HIGH => {
                self.avail_addr = (self.avail_addr & 0xffff_ffff) | (value << 32)
            }
            R_QUEUE_DEVICE_LOW => {
                self.used_addr = (self.used_addr & !0xffff_ffff) | value
            }
            R_QUEUE_DEVICE_HIGH => {
                self.used_addr = (self.used_addr & 0xffff_ffff) | (value << 32)
            }
            _ => {}
        }
    }

    fn reset(&mut self) {
        self.queue_ready = false;
        self.queue_num = 0;
        self.last_avail_idx = 0;
        self.interrupt_status = 0;
    }

    /// Consumes all newly available descriptors and completes them.
    fn process_queue(&mut self, mem: &GuestMemoryMmap) {
        if !self.queue_ready || self.queue_num == 0 {
            return;
        }
        let qn = self.queue_num as u16;
        let avail_idx = read_u16(mem, self.avail_addr + 2);
        let mut processed = false;

        while self.last_avail_idx != avail_idx {
            let slot = (self.last_avail_idx % qn) as u64;
            let head = read_u16(mem, self.avail_addr + 4 + slot * 2);
            let written = self.handle_request(mem, head);

            let used_idx = read_u16(mem, self.used_addr + 2);
            let uslot = (used_idx % qn) as u64;
            write_u32(mem, self.used_addr + 4 + uslot * 8, head as u32);
            write_u32(mem, self.used_addr + 4 + uslot * 8 + 4, written);
            write_u16(mem, self.used_addr + 2, used_idx.wrapping_add(1));

            self.last_avail_idx = self.last_avail_idx.wrapping_add(1);
            processed = true;
        }

        if processed {
            self.interrupt_status |= 1;
        }
    }

    /// Handles one block request; returns the number of used bytes.
    fn handle_request(&mut self, mem: &GuestMemoryMmap, head: u16) -> u32 {
        let hdr_desc = self.read_desc(mem, head);
        let mut out = [0u8; 16];
        if mem.read_slice(&mut out, GuestAddress(hdr_desc.addr)).is_err() {
            return 0;
        }
        let req_type = u32::from_le_bytes(out[0..4].try_into().unwrap());
        let sector = u64::from_le_bytes(out[8..16].try_into().unwrap());
        let mut disk_off = sector * SECTOR_SIZE;
        let mut used = 0u32;
        let mut status = 0u8;
        let mut idx = hdr_desc.next;

        loop {
            let d = self.read_desc(mem, idx);
            if d.flags & VRING_DESC_F_NEXT == 0 {
                // Final descriptor is the status byte.
                if mem.write_slice(&[status], GuestAddress(d.addr)).is_ok() {
                    used += 1;
                }
                break;
            }

            let len = d.len as usize;
            match req_type {
                VIRTIO_BLK_T_IN => {
                    let start = disk_off as usize;
                    let end = start.saturating_add(len).min(self.data.len());
                    if start < end {
                        let chunk = &self.data[start..end];
                        if mem.write_slice(chunk, GuestAddress(d.addr)).is_ok() {
                            used += chunk.len() as u32;
                        }
                    }
                }
                VIRTIO_BLK_T_OUT => {
                    let start = disk_off as usize;
                    let end = start.saturating_add(len);
                    if end <= self.data.len() {
                        let mut buf = vec![0u8; len];
                        if mem.read_slice(&mut buf, GuestAddress(d.addr)).is_ok() {
                            self.data[start..end].copy_from_slice(&buf);
                        }
                    } else {
                        status = 1; // IOERR
                    }
                    used += len as u32;
                }
                _ => {
                    status = 2; // UNSUPP
                }
            }
            disk_off += len as u64;
            idx = d.next;
        }
        used
    }

    fn read_desc(&self, mem: &GuestMemoryMmap, index: u16) -> Desc {
        let base = self.desc_addr + index as u64 * 16;
        Desc {
            addr: read_u64(mem, base),
            len: read_u32(mem, base + 8),
            flags: read_u16(mem, base + 12),
            next: read_u16(mem, base + 14),
        }
    }
}

fn read_u16(mem: &GuestMemoryMmap, addr: u64) -> u16 {
    mem.read_obj(GuestAddress(addr)).unwrap_or(0)
}

fn read_u32(mem: &GuestMemoryMmap, addr: u64) -> u32 {
    mem.read_obj(GuestAddress(addr)).unwrap_or(0)
}

fn read_u64(mem: &GuestMemoryMmap, addr: u64) -> u64 {
    mem.read_obj(GuestAddress(addr)).unwrap_or(0)
}

fn write_u16(mem: &GuestMemoryMmap, addr: u64, value: u16) {
    let _ = mem.write_obj(value, GuestAddress(addr));
}

fn write_u32(mem: &GuestMemoryMmap, addr: u64, value: u32) {
    let _ = mem.write_obj(value, GuestAddress(addr));
}
