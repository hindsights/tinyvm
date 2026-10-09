use std::fs;
use std::io::{Cursor, IsTerminal, Read};
use std::sync::{Arc, Mutex};
use std::thread;

use anyhow::{Context, Result};
use kvm_bindings::{
    KVM_MAX_CPUID_ENTRIES, kvm_dtable, kvm_regs, kvm_segment, kvm_userspace_memory_region,
};
use kvm_ioctls::{Kvm, VcpuExit, VcpuFd, VmFd};
use linux_loader::cmdline::Cmdline;
use linux_loader::configurator::linux::LinuxBootConfigurator;
use linux_loader::configurator::{BootConfigurator, BootParams};
use linux_loader::loader::bootparam::{boot_e820_entry, boot_params};
use linux_loader::loader::{BzImage, KernelLoader, load_cmdline};
use vm_memory::{Bytes, GuestAddress, GuestMemoryBackend, GuestMemoryMmap};

use crate::uart::Uart;
use crate::virtio::{MMIO_BASE, MMIO_GSI, MMIO_SIZE, VirtioBlk};

const RAM_SIZE: usize = 256 << 20; // 256 MiB

// Low-memory layout used while entering the kernel (all below 0xA0000).
const GDT_ADDR: u64 = 0x0000_0500;
const CMDLINE_ADDR: u64 = 0x0000_6000;
const BOOT_PARAMS_ADDR: u64 = 0x0000_7000;
const PML4_ADDR: u64 = 0x0000_9000;
const PDPT_ADDR: u64 = 0x0000_a000;
const PD_ADDR: u64 = 0x0000_b000;

// The relocatable bzImage asks to run from its preferred address.
const KERNEL_LOAD_ADDR: u64 = 0x0100_0000;
// The legacy 64-bit entry point is 0x200 bytes into the loaded image.
const KERNEL_ENTRY_OFFSET: u64 = 0x200;

const CMDLINE: &str = "console=ttyS0 earlycon=uart,io,0x3f8 panic=-1";

const SERIAL_BASE: u16 = 0x3F8;
const SERIAL_LEN: u16 = 8;
const SERIAL_IRQ: u32 = 4;

const E820_RAM: u32 = 1;
const E820_RESERVED: u32 = 2;

const CR0_PE: u64 = 1 << 0;
const CR0_PG: u64 = 1 << 31;
const CR4_PAE: u64 = 1 << 5;
const EFER_LME: u64 = 1 << 8;
const EFER_NXE: u64 = 1 << 11;

fn is_serial(port: u16) -> bool {
    (SERIAL_BASE..SERIAL_BASE + SERIAL_LEN).contains(&port)
}

fn is_virtio_mmio(addr: u64) -> bool {
    (MMIO_BASE..MMIO_BASE + MMIO_SIZE).contains(&addr)
}

pub struct Vm {
    _kvm: Kvm,
    vm: Arc<VmFd>,
    memory: GuestMemoryMmap,
    vcpu: VcpuFd,
    virtio: Option<VirtioBlk>,
    virtio_irq: bool,
}

impl Vm {
    pub fn new() -> Result<Self> {
        let kvm = Kvm::new().context("failed to open /dev/kvm")?;
        let vm = kvm.create_vm().context("failed to create VM")?;
        vm.create_irq_chip()
            .context("failed to create in-kernel irqchip")?;
        // KVM_CREATE_IRQCHIP does not always bring up a PIT with it; the guest
        // uses it as the periodic tick source on a legacy PC.
        let _ = vm.create_pit2(kvm_bindings::kvm_pit_config {
            flags: 0,
            pad: [0; 15],
        });

        let memory = GuestMemoryMmap::from_ranges(&[(GuestAddress(0), RAM_SIZE)])
            .context("failed to allocate guest memory")?;
        let host_addr = memory
            .get_host_address(GuestAddress(0))
            .context("failed to get host address of guest memory")?;

        let region = kvm_userspace_memory_region {
            slot: 0,
            flags: 0,
            guest_phys_addr: 0,
            memory_size: RAM_SIZE as u64,
            userspace_addr: host_addr as u64,
        };
        // SAFETY: `memory` owns the backing allocation and outlives the VM,
        // and the region does not overlap any other slot.
        unsafe {
            vm.set_user_memory_region(region)
                .context("failed to register guest memory region")?;
        }

        let vcpu = vm.create_vcpu(0).context("failed to create vCPU")?;
        let cpuid = kvm
            .get_supported_cpuid(KVM_MAX_CPUID_ENTRIES)
            .context("failed to get supported cpuid")?;
        vcpu.set_cpuid2(&cpuid).context("failed to set cpuid")?;

        Ok(Vm { _kvm: kvm, vm: Arc::new(vm), memory, vcpu, virtio: None, virtio_irq: false })
    }

    pub fn boot(
        &mut self,
        kernel_path: &str,
        initrd_path: Option<&str>,
        rootfs_path: Option<&str>,
    ) -> Result<()> {
        let cmdline = match rootfs_path {
            Some(_) => format!(
                "{CMDLINE} virtio_mmio.device=0x{MMIO_SIZE:x}@0x{MMIO_BASE:x}:{MMIO_GSI} \
                 root=/dev/vda rw rdinit=/init"
            ),
            None => format!("{CMDLINE} rdinit=/init"),
        };

        let (params, entry) = self.load_kernel(kernel_path, initrd_path, &cmdline)?;

        if let Some(path) = rootfs_path {
            let file = fs::File::open(path)
                .with_context(|| format!("failed to open rootfs {path}"))?;
            self.virtio =
                Some(VirtioBlk::from_file(file).context("failed to create virtio-blk device")?);
        }

        self.write_boot_params(&params)?;
        self.setup_long_mode(entry)?;
        self.run()
    }

    /// Loads the bzImage and optional initrd, and builds the zero page to hand
    /// to the kernel. Returns the boot params and the 64-bit entry point.
    fn load_kernel(
        &self,
        kernel_path: &str,
        initrd_path: Option<&str>,
        cmdline_str: &str,
    ) -> Result<(boot_params, u64)> {
        let kernel = fs::read(kernel_path)
            .with_context(|| format!("failed to read kernel {kernel_path}"))?;
        let mut image = Cursor::new(kernel);
        let loaded = BzImage::load(
            &self.memory,
            Some(GuestAddress(KERNEL_LOAD_ADDR)),
            &mut image,
            Some(GuestAddress(0x10_0000)),
        )
        .context("failed to load bzImage")?;

        let mut params = boot_params::default();
        params.hdr = loaded.setup_header.context("kernel has no setup header")?;
        params.hdr.code32_start = KERNEL_LOAD_ADDR as u32;
        params.hdr.type_of_loader = 0xFF;
        params.hdr.cmd_line_ptr = CMDLINE_ADDR as u32;
        params.alt_mem_k = (RAM_SIZE >> 10) as u32;

        if let Some(initrd_path) = initrd_path {
            let initrd = fs::read(initrd_path)
                .with_context(|| format!("failed to read initrd {initrd_path}"))?;
            let initrd_addr = (RAM_SIZE as u64 - 0x1000 - initrd.len() as u64) & !0xfff;
            self.memory
                .write_slice(&initrd, GuestAddress(initrd_addr))
                .context("failed to load initrd")?;
            params.hdr.ramdisk_image = initrd_addr as u32;
            params.hdr.ramdisk_size = initrd.len() as u32;
        }

        params.e820_table[0] = boot_e820_entry { addr: 0, size: 0x9fc00, r#type: E820_RAM };
        params.e820_table[1] =
            boot_e820_entry { addr: 0x9fc00, size: 0x400, r#type: E820_RESERVED };
        params.e820_table[2] =
            boot_e820_entry { addr: 0xf0000, size: 0x10000, r#type: E820_RESERVED };
        params.e820_table[3] = boot_e820_entry {
            addr: 0x100000,
            size: RAM_SIZE as u64 - 0x100000,
            r#type: E820_RAM,
        };
        params.e820_entries = 4;

        let mut cmdline = Cmdline::new(2048)?;
        cmdline.insert_str(cmdline_str)?;
        load_cmdline(&self.memory, GuestAddress(CMDLINE_ADDR), &cmdline)
            .context("failed to write kernel command line")?;

        Ok((params, KERNEL_LOAD_ADDR + KERNEL_ENTRY_OFFSET))
    }

    fn write_boot_params(&self, params: &boot_params) -> Result<()> {
        let boot_params = BootParams::new(params, GuestAddress(BOOT_PARAMS_ADDR));
        LinuxBootConfigurator::write_bootparams::<GuestMemoryMmap>(&boot_params, &self.memory)
            .context("failed to write boot parameters")
    }

    /// Puts the vCPU into 64-bit long mode with an identity-mapped page table
    /// covering RAM, a flat GDT and RSI pointing at the zero page.
    fn setup_long_mode(&self, entry: u64) -> Result<()> {
        self.write_page_tables()?;
        self.write_gdt()?;

        let mut sregs = self.vcpu.get_sregs().context("failed to read sregs")?;
        sregs.cr3 = PML4_ADDR;
        sregs.cr0 |= CR0_PE | CR0_PG;
        sregs.cr4 |= CR4_PAE;
        sregs.efer |= EFER_LME | EFER_NXE | (1 << 10); // LME|NXE|LMA
        sregs.gdt = kvm_dtable { base: GDT_ADDR, limit: 4 * 8 - 1, padding: [0; 3] };

        let code = kvm_segment {
            base: 0,
            limit: 0xffff_ffff,
            selector: 0x10,
            type_: 0xb, // execute/read code
            present: 1,
            dpl: 0,
            db: 0,
            s: 1,
            l: 1,
            g: 1,
            avl: 0,
            unusable: 0,
            padding: 0,
        };
        let data = kvm_segment {
            type_: 0x3, // read/write data
            selector: 0x18,
            db: 1,
            l: 0,
            ..code
        };
        sregs.cs = code;
        sregs.ds = data;
        sregs.es = data;
        sregs.fs = data;
        sregs.gs = data;
        sregs.ss = data;
        self.vcpu.set_sregs(&sregs).context("failed to set sregs")?;

        let mut regs = kvm_regs::default();
        regs.rip = entry;
        regs.rsi = BOOT_PARAMS_ADDR;
        regs.rsp = 0x4000;
        regs.rflags = 0x2;
        self.vcpu.set_regs(&regs).context("failed to set regs")?;

        Ok(())
    }

    /// 4-level identity map of RAM using 2 MiB pages.
    fn write_page_tables(&self) -> Result<()> {
        let pte = |addr: u64, flags: u64| addr | flags;
        self.memory.write_obj(pte(PDPT_ADDR, 0x3), GuestAddress(PML4_ADDR))?;
        self.memory.write_obj(pte(PD_ADDR, 0x3), GuestAddress(PDPT_ADDR))?;
        let pages_2m = RAM_SIZE as u64 / 0x20_0000;
        for i in 0..pages_2m {
            self.memory.write_obj(pte(i * 0x20_0000, 0x83), GuestAddress(PD_ADDR + i * 8))?;
        }
        Ok(())
    }

    fn write_gdt(&self) -> Result<()> {
        let entries: [u64; 4] = [
            0,
            0,
            0x00af_9a00_0000_ffff, // 0x10: 64-bit code, flat
            0x00cf_9200_0000_ffff, // 0x18: data, flat
        ];
        for (i, entry) in entries.iter().enumerate() {
            self.memory.write_obj(*entry, GuestAddress(GDT_ADDR + i as u64 * 8))?;
        }
        Ok(())
    }

    fn run(&mut self) -> Result<()> {
        let uart = {
            let mut uart = Uart::new();
            uart.set_auto_cpr(!std::io::stdin().is_terminal());
            Arc::new(Mutex::new(uart))
        };
        let _raw = RawMode::enable();

        // Forward host stdin into the guest UART. Incoming bytes are queued in
        // the UART and IRQ4 is pulsed to wake the (possibly halted) vCPU.
        {
            let uart = Arc::clone(&uart);
            let vm = Arc::clone(&self.vm);
            thread::spawn(move || {
                let mut stdin = std::io::stdin().lock();
                let mut byte = [0u8; 1];
                while let Ok(1) = stdin.read(&mut byte) {
                    let raise = uart.lock().unwrap().receive(byte[0]);
                    if raise {
                        let _ = vm.set_irq_line(SERIAL_IRQ, true);
                        let _ = vm.set_irq_line(SERIAL_IRQ, false);
                    }
                }
            });
        }

        println!("tinyvm: booting, serial console follows");
        loop {
            match self.vcpu.run().context("failed to run vCPU")? {
                VcpuExit::IoOut(port, data) if is_serial(port) => {
                    let offset = (port - SERIAL_BASE) as u8;
                    let raise = {
                        let mut uart = uart.lock().unwrap();
                        for byte in data {
                            uart.write(offset, *byte);
                        }
                        uart.take_irq()
                    };
                    if raise {
                        pulse_serial_irq(&self.vm);
                    }
                }
                VcpuExit::IoIn(port, data) if is_serial(port) => {
                    let offset = (port - SERIAL_BASE) as u8;
                    let mut uart = uart.lock().unwrap();
                    for byte in data.iter_mut() {
                        *byte = uart.read(offset);
                    }
                }
                // Unimplemented I/O ports: writes are dropped, reads report
                // "no device" so the kernel's probes move on.
                // The keyboard controller reset (and PCI reset) asks us to
                // reboot the guest; there is nothing to reboot, so stop.
                VcpuExit::IoOut(0x64, data) if data.contains(&0xfe) => {
                    println!("\ntinyvm: guest requested reset");
                    return Ok(());
                }
                VcpuExit::IoOut(0xcf9, data) if data.last().is_some_and(|b| b & 0x04 != 0) => {
                    println!("\ntinyvm: guest requested reset");
                    return Ok(());
                }
                VcpuExit::IoOut(_, _) => {}
                VcpuExit::IoIn(_, data) => data.fill(0xff),
                VcpuExit::MmioRead(addr, data) if is_virtio_mmio(addr) => {
                    if let Some(virtio) = self.virtio.as_mut() {
                        let value = virtio.read(addr - MMIO_BASE, data.len());
                        for (i, byte) in data.iter_mut().enumerate() {
                            *byte = (value >> (8 * i)) as u8;
                        }
                    } else {
                        data.fill(0xff);
                    }
                }
                VcpuExit::MmioWrite(addr, data) if is_virtio_mmio(addr) => {
                    if let Some(virtio) = self.virtio.as_mut() {
                        let mut value = 0u64;
                        for (i, byte) in data.iter().enumerate() {
                            value |= (*byte as u64) << (8 * i);
                        }
                        virtio.write(addr - MMIO_BASE, value, &self.memory);
                    }
                    // Virtio uses a level-triggered interrupt: assert while the
                    // device has an unacknowledged interrupt, deassert on ACK.
                    let level =
                        self.virtio.as_ref().is_some_and(|v| v.interrupt_pending());
                    if level != self.virtio_irq {
                        let _ = self.vm.set_irq_line(MMIO_GSI, level);
                        self.virtio_irq = level;
                    }
                }
                VcpuExit::MmioRead(_, data) => data.fill(0xff),
                VcpuExit::MmioWrite(_, _) => {}
                // The guest idles with HLT; just re-enter and let it wait.
                VcpuExit::Hlt => continue,
                VcpuExit::Shutdown => {
                    println!("\ntinyvm: guest shut down");
                    return Ok(());
                }
                VcpuExit::Intr => continue,
                exit => anyhow::bail!("unhandled vCPU exit: {exit:?}"),
            }
        }
    }
}

fn pulse_serial_irq(vm: &VmFd) {
    let _ = vm.set_irq_line(SERIAL_IRQ, true);
    let _ = vm.set_irq_line(SERIAL_IRQ, false);
}

/// Puts the host terminal in raw mode so keystrokes reach the guest
/// unbuffered and unechoed; restores the previous settings on drop.
struct RawMode {
    saved: Option<libc::termios>,
}

impl RawMode {
    fn enable() -> Self {
        if !std::io::stdin().is_terminal() {
            return RawMode { saved: None };
        }
        // SAFETY: `termios` is a plain C struct filled in by `tcgetattr`.
        unsafe {
            let mut saved: libc::termios = std::mem::zeroed();
            if libc::tcgetattr(libc::STDIN_FILENO, &mut saved) != 0 {
                return RawMode { saved: None };
            }
            let mut raw = saved;
            libc::cfmakeraw(&mut raw);
            libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &raw);
            RawMode { saved: Some(saved) }
        }
    }
}

impl Drop for RawMode {
    fn drop(&mut self) {
        if let Some(saved) = self.saved {
            // SAFETY: `saved` came from `tcgetattr` on the same descriptor.
            unsafe {
                libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &saved);
            }
        }
    }
}
