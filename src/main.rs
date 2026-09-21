mod guest;
mod vm;

use anyhow::Result;

fn main() -> Result<()> {
    vm::Vm::new()?.boot()
}
