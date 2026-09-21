use anyhow::{Context, Result};
use kvm_bindings::{kvm_segment, kvm_userspace_memory_region};
use kvm_ioctls::{Kvm, VcpuExit, VcpuFd, VmFd};
use vm_memory::{Bytes, GuestAddress, GuestMemoryBackend, GuestMemoryMmap};

use crate::guest;

const MEM_SIZE: usize = 4 << 20; // 4 MiB

pub struct Vm {
    _kvm: Kvm,
    _vm: VmFd,
    memory: GuestMemoryMmap,
    vcpu: VcpuFd,
}

impl Vm {
    pub fn new() -> Result<Self> {
        let kvm = Kvm::new().context("failed to open /dev/kvm")?;
        let vm = kvm.create_vm().context("failed to create VM")?;

        let memory = GuestMemoryMmap::from_ranges(&[(GuestAddress(0), MEM_SIZE)])
            .context("failed to allocate guest memory")?;
        let host_addr = memory
            .get_host_address(GuestAddress(0))
            .context("failed to get host address of guest memory")?;

        let region = kvm_userspace_memory_region {
            slot: 0,
            flags: 0,
            guest_phys_addr: 0,
            memory_size: MEM_SIZE as u64,
            userspace_addr: host_addr as u64,
        };
        // SAFETY: `memory` owns the backing allocation and outlives the VM,
        // and the region does not overlap any other slot.
        unsafe {
            vm.set_user_memory_region(region)
                .context("failed to register guest memory region")?;
        }

        let vcpu = vm.create_vcpu(0).context("failed to create vCPU")?;

        Ok(Vm { _kvm: kvm, _vm: vm, memory, vcpu })
    }

    pub fn boot(&mut self) -> Result<()> {
        self.memory
            .write_slice(&guest::code(), GuestAddress(guest::CODE_ADDR))
            .context("failed to load guest program")?;
        self.setup_registers()?;
        self.run()
    }

    /// Puts the vCPU into 16-bit real mode with CS.base = 0 and RIP at the
    /// start of the guest program.
    fn setup_registers(&self) -> Result<()> {
        let mut sregs = self.vcpu.get_sregs().context("failed to read sregs")?;

        let data = kvm_segment {
            base: 0,
            limit: 0xffff,
            selector: 0,
            type_: 0x3, // read/write data
            present: 1,
            dpl: 0,
            db: 0,
            s: 1,
            l: 0,
            g: 0,
            avl: 0,
            unusable: 0,
            padding: 0,
        };
        sregs.ds = data;
        sregs.es = data;
        sregs.fs = data;
        sregs.gs = data;
        sregs.ss = data;
        sregs.cs = kvm_segment { type_: 0xb, ..data }; // execute/read code
        sregs.cr0 &= !((1 << 31) | 1); // clear PG and PE

        self.vcpu.set_sregs(&sregs).context("failed to set sregs")?;

        let mut regs = self.vcpu.get_regs().context("failed to read regs")?;
        regs.rip = guest::CODE_ADDR;
        regs.rflags = 0x2;
        regs.rsp = 0x8000;
        self.vcpu.set_regs(&regs).context("failed to set regs")?;

        Ok(())
    }

    fn run(&mut self) -> Result<()> {
        loop {
            match self.vcpu.run().context("failed to run vCPU")? {
                VcpuExit::IoOut(port, data) if port == guest::SERIAL_PORT => {
                    use std::io::Write;
                    let mut stdout = std::io::stdout();
                    stdout.write_all(data).ok();
                    stdout.flush().ok();
                }
                VcpuExit::Hlt | VcpuExit::Shutdown => return Ok(()),
                exit => anyhow::bail!("unhandled vCPU exit: {exit:?}"),
            }
        }
    }
}
