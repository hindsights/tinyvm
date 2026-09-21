mod uart;
mod vm;

use anyhow::Result;

fn main() -> Result<()> {
    let mut args = std::env::args().skip(1);
    let kernel = args.next().unwrap_or_else(|| "vmlinuz-virt".to_string());
    let initrd = args
        .next()
        .unwrap_or_else(|| "busybox-initramfs.cpio.gz".to_string());
    vm::Vm::new()?.boot(&kernel, &initrd)
}
