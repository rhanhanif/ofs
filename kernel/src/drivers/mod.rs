//! Device drivers: the hardware the kernel itself talks to.
//!
//! One module per device family. A driver here owns a device completely: it finds
//! it, negotiates with it, and exposes the smallest interface the layer above needs
//! (`specs/block.md`).

pub mod pci;
pub mod virtio_blk;
