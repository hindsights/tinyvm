mod uart;
mod virtio;
mod vm;

use anyhow::{Result, bail};

fn main() -> Result<()> {
    let mut args = std::env::args().skip(1);
    let kernel = args.next().unwrap_or_else(|| "vmlinuz-virt".to_string());
    let rest: Vec<String> = args.collect();

    let (initrd, rootfs) = match rest.as_slice() {
        [flag, path] if flag == "--disk" => {
            (Some("disk-initramfs.cpio.gz"), Some(path.as_str()))
        }
        [initrd] => (Some(initrd.as_str()), None),
        [] => (Some("alpine-initramfs.cpio.gz"), None),
        _ => bail!("usage: tinyvm <kernel> [--disk <rootfs.img> | <initrd>]"),
    };

    vm::Vm::new()?.boot(&kernel, initrd, rootfs)
}
