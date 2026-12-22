//! A file interface over the read path: an open file, and the offset it keeps.
//!
//! The read path answers a question about a path. A program asks about a file it opened,
//! twice, and expects the second answer to start where the first ended. That is the whole
//! difference here, and it is the one `specs/ofsfs.md` §10 names when it says a window
//! exists and an interface above it does not.
//!
//! Nothing is cached. Every call goes through the reader, so every call verifies what it
//! touches: a handle is a number and an offset, not a licence to skip checks.

use crate::console;
use crate::storage::ofsfs::read::{Inode, Reader, Refusal};
use crate::storage::ofsfs::Superblock;
use crate::storage::BlockDevice;

/// An open file: which inode, how far into it the next read starts, and how big it is.
#[derive(Copy, Clone)]
pub struct File {
    pub inode: u64,
    pub offset: u64,
    pub size: u64,
}

/// A mounted filesystem, asked the way a program asks it.
pub struct Vfs<'a> {
    reader: Reader<'a>,
}

/// What the boot asks: open, read, read again, and read at the end.
///
/// The second read is the whole point — it starts where the first stopped, without the
/// caller passing an offset — and the last one says what end of file looks like from a
/// handle: zero bytes and no refusal.
pub fn boot_test(device: &mut dyn BlockDevice, superblock: &Superblock) -> bool {
    let mut vfs = Vfs::new(device, *superblock);
    let mut file = match vfs.open("/hello.txt") {
        Ok(file) => file,
        Err(refusal) => {
            refusal.say("/hello.txt");
            return false;
        }
    };
    console::print("[ofs-kernel] ofsfs: opened /hello.txt, ");
    console::print_dec(file.size);
    console::println(" bytes, offset 0");
    let mut buffer = [0u8; 8];
    // Three reads to reach the end: 8 + 8 + 2. The third is the short one, and a read
    // that insisted on filling its buffer would have refused it.
    let mut seen = 0u64;
    for _ in 0..3 {
        let Ok(count) = vfs.read("/hello.txt", &mut file, &mut buffer) else {
            return false;
        };
        seen += count as u64;
    }
    let Ok(end) = vfs.read("/hello.txt", &mut file, &mut buffer) else {
        return false;
    };
    console::print("[ofs-kernel] ofsfs: three reads took ");
    console::print_dec(seen);
    console::print(" bytes and the offset is ");
    console::print_dec(file.offset);
    console::print(", a read at the end returned ");
    console::print_dec(end as u64);
    console::println(" and did not refuse");
    seen == 18 && end == 0
}

impl<'a> Vfs<'a> {
    pub fn new(device: &'a mut dyn BlockDevice, superblock: Superblock) -> Vfs<'a> {
        Vfs {
            reader: Reader::new(device, superblock),
        }
    }

    /// Opens a path: resolve it once and keep the inode and size that resolve found.
    ///
    /// A directory is refused by the same rule the read path uses, because an open that
    /// returned a handle to something without bytes would fail later and worse.
    pub fn open(&mut self, path: &str) -> Result<File, Refusal> {
        let inode: Inode = self.reader.resolve(path)?;
        if !inode.is_regular() {
            return Err(Refusal::NotRegular {
                inode: inode.number,
                kind: inode.kind(),
            });
        }
        Ok(File {
            inode: inode.number,
            offset: 0,
            size: inode.size,
        })
    }

    /// Reads from the handle's offset into `into`, and moves the offset by what it read.
    ///
    /// The careful part is the difference between the end of the file and the end of the
    /// caller's buffer. A read that always filled the buffer would invent bytes past the
    /// end; a read that refused a short one would make every caller loop for no reason.
    pub fn read(&mut self, path: &str, file: &mut File, into: &mut [u8]) -> Result<usize, Refusal> {
        if file.offset >= file.size {
            return Ok(0);
        }
        let wanted = (file.size - file.offset).min(into.len() as u64);
        if wanted == 0 {
            return Ok(0);
        }
        // The handle carries the inode number, and the reader resolves it on every call:
        // a window needs the extent tree's root, and this layer does not keep one, because
        // a stale root is a read of somebody else's blocks after a commit.
        let inode = self.reader.resolve(path)?;
        if inode.number != file.inode {
            return Err(Refusal::NotRegular {
                inode: inode.number,
                kind: inode.kind(),
            });
        }
        let bytes = self.reader.read_window(path, &inode, file.offset, wanted)?;
        let count = bytes.len().min(into.len());
        into[..count].copy_from_slice(&bytes[..count]);
        file.offset += count as u64;
        Ok(count)
    }
}
