//! The first filesystem: a flat, in-memory namespace, and the handles that reach it.
//!
//! One root directory, entries with a name and a body, no nesting. A program reaches
//! an entry through a *handle*, which is an index into its own process's table: the
//! handle owns the offset, the entry owns the bytes, and that split is the whole
//! difference between "two programs reading the same file" and "two programs
//! fighting over one position in it".
//!
//! Requirements: `specs/ramfs.md` F1–F22, `specs/syscall-ofs.md` §7.3.

use alloc::vec::Vec;

use crate::console;

// --- Limits (specs/ramfs.md F20) -------------------------------------------

/// Entries the table holds, the root included. Sixteen, because a table that can be
/// filled by a test is a table whose limit is tested.
pub const MAX_INODES: usize = 16;
/// Longest name, in bytes, without the terminator.
pub const MAX_NAME: usize = 23;
/// A record in a directory listing: `u32 ino`, `u32 kind`, `u8 name[24]`.
pub const DIRENT_SIZE: usize = 32;
/// Longest body a file may have.
pub const MAX_FILE: usize = 64 * 1024;
/// Handles a process may hold at once.
pub const MAX_HANDLES: usize = 8;
/// The metadata `file_stat` reports: `u64 size`, `u32 kind`, `u32 flags`.
pub const STAT_SIZE: usize = 16;

// --- Kinds and flags -------------------------------------------------------

pub const KIND_FILE: u32 = 1;
pub const KIND_DIR: u32 = 2;

/// Written by nobody: the entry's bytes are a slice of the kernel image.
pub const FLAG_READ_ONLY: u32 = 1 << 0;
/// `proc_exec` accepts this entry (`specs/ramfs.md` F19).
pub const FLAG_EXEC: u32 = 1 << 1;

// --- Open flags (specs/syscall-ofs.md §7.3) --------------------------------

pub const O_RDONLY: u32 = 0;
pub const O_WRONLY: u32 = 1;
pub const O_RDWR: u32 = 2;
pub const O_ACC_MASK: u32 = 3;
pub const O_CREAT: u32 = 0x40;
pub const O_TRUNC: u32 = 0x200;
const O_KNOWN: u32 = O_ACC_MASK | O_CREAT | O_TRUNC;

// --- Errors ----------------------------------------------------------------
//
// The same numbers as `specs/syscall-ofs.md` §6. They live here as well because a
// filesystem that returned "I failed" and left the reason to the caller would be a
// filesystem whose failures cannot be tested.

pub const ENOENT: i64 = -2;
pub const EBADF: i64 = -3;
pub const EACCES: i64 = -6;
pub const ENOTDIR: i64 = -9;
pub const EISDIR: i64 = -10;
pub const EINVAL: i64 = -11;
pub const ENOSPC: i64 = -12;
pub const EPIPE: i64 = -19;

// --- Entries ---------------------------------------------------------------

/// Where an entry's bytes are.
enum Data {
    /// A slice of the kernel image: the seeded files. Costs no heap and cannot be
    /// written, which is why `FLAG_READ_ONLY` goes with it.
    Static(&'static [u8]),
    /// A `Vec` that grows with `file_write`.
    Owned(Vec<u8>),
}

struct Entry {
    name: [u8; MAX_NAME],
    name_len: usize,
    kind: u32,
    flags: u32,
    data: Data,
    /// False for a slot that has never been created.
    used: bool,
}

impl Entry {
    fn bytes(&self) -> &[u8] {
        match &self.data {
            Data::Static(bytes) => bytes,
            Data::Owned(bytes) => bytes.as_slice(),
        }
    }

    fn name(&self) -> &[u8] {
        &self.name[..self.name_len]
    }
}

/// What a handle points at (`specs/ramfs.md` F5, `specs/pipe.md` P5).
///
/// Two kinds of object and one table: a pipe end is a handle like a file's, not a
/// second namespace of numbers, so a program has 8 of them in total.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Object {
    /// The slot holds nothing.
    Free,
    /// A file, by index in the namespace.
    File(u8),
    /// The reading end of a pipe, by index in the pipe table.
    PipeRead(u8),
    /// The writing end of a pipe.
    PipeWrite(u8),
    /// A file on the mounted disk filesystem: its inode number, and the size the open
    /// found. The offset lives beside this in the handle, the same as for a ramfs entry
    /// (`specs/ramfs.md` F23).
    Disk { inode: u64, size: u64 },
}

/// One process's open handle: what it points at, how far into it, and what the
/// caller may do.
#[derive(Clone, Copy)]
pub struct OpenFile {
    object: Object,
    offset: u64,
    /// `O_RDONLY`, `O_WRONLY` or `O_RDWR`, kept because the file's own flags say
    /// what the *entry* allows and this says what the *caller* asked for.
    access: u32,
    /// `FD_CLOEXEC`: the handle is closed when the process replaces its image.
    cloexec: bool,
}

impl OpenFile {
    pub const EMPTY: Self = Self { object: Object::Free, offset: 0, access: 0, cloexec: false };

    pub fn is_open(&self) -> bool {
        self.object != Object::Free
    }

    /// The file this handle names, when it names a file.
    fn entry(&self) -> Option<u8> {
        match self.object {
            Object::File(index) => Some(index),
            _ => None,
        }
    }
}

// --- The namespace ---------------------------------------------------------

struct Ramfs {
    entries: Vec<Entry>,
}

static mut RAMFS: Option<Ramfs> = None;

/// SAFETY: single-threaded; `init` runs before anything can open a file.
fn ramfs() -> &'static mut Ramfs {
    // Through a raw pointer rather than `&mut RAMFS`: a reference to a `static mut`
    // is the thing the language is trying to stop, and this is the one place that
    // has to have one, because the namespace is behind it.
    let slot: *mut Option<Ramfs> = &raw mut RAMFS;
    // SAFETY: single-threaded, as above.
    match unsafe { (*slot).as_mut() } {
        Some(ramfs) => ramfs,
        None => crate::panic::panic_now("the filesystem was used before it was created"),
    }
}

impl Ramfs {
    fn find(&self, name: &[u8]) -> Option<usize> {
        // The root is the one entry whose name is not a name: it is the directory
        // every other entry is in (`specs/ramfs.md` F1).
        if name == b"/" {
            return Some(0);
        }
        self.entries
            .iter()
            .position(|entry| entry.used && entry.name() == name)
    }

    fn free_slot(&self) -> Option<usize> {
        self.entries.iter().position(|entry| !entry.used)
    }

    /// Adds an entry, or `None` when the table is full.
    ///
    /// A slot is either one that exists and is unused, or one past the end while the
    /// table is still short of `MAX_INODES`. Nothing can free an entry in this slice,
    /// so the second case is the only one that happens -- which is why the first CI
    /// run of this slice panicked on the third seeded file: the table was allocated
    /// with room for sixteen and only ever had a root pushed into it.
    fn create(&mut self, name: &[u8], kind: u32, flags: u32) -> Option<usize> {
        if name.is_empty() || name.len() > MAX_NAME {
            return None;
        }
        let slot = match self.free_slot() {
            Some(slot) => slot,
            None => {
                if self.entries.len() >= MAX_INODES {
                    return None;
                }
                self.entries.push(Entry {
                    name: [0u8; MAX_NAME],
                    name_len: 0,
                    kind: 0,
                    flags: 0,
                    data: Data::Owned(Vec::new()),
                    used: false,
                });
                self.entries.len() - 1
            }
        };
        let entry = &mut self.entries[slot];
        entry.name[..name.len()].copy_from_slice(name);
        entry.name_len = name.len();
        entry.kind = kind;
        entry.flags = flags;
        entry.data = Data::Owned(Vec::new());
        entry.used = true;
        Some(slot)
    }
}

// --- Turning a path into a name --------------------------------------------

/// Validates a path and returns the name it denotes, without allocating.
///
/// One leading `/` is allowed and means the same as no slash at all: there is one
/// directory, so a relative path can only be relative to it (`specs/ramfs.md` F2).
/// A path of exactly `/` is the root itself, which is the only name that comes back
/// with a slash in it -- the root is the one entry whose name is a directory, and a
/// program has to be able to open it to list it.
fn path_name(path: &[u8]) -> Result<&[u8], i64> {
    if path == b"/" {
        return Ok(path);
    }
    let name = match path.first() {
        Some(&b'/') => &path[1..],
        _ => path,
    };
    if name.is_empty() || name.contains(&b'/') {
        return Err(EINVAL);
    }
    name_only(name)
}

fn name_only(name: &[u8]) -> Result<&[u8], i64> {
    if name.is_empty() || name == b"." || name == b".." || name.len() > MAX_NAME {
        return Err(EINVAL);
    }
    Ok(name)
}

// --- Boot ------------------------------------------------------------------

/// Creates the namespace and seeds it with the files the kernel carries.
///
/// Runs after the heap, because a writable seed file needs a `Vec`, and before any
/// process, because the first thing a process may do is `exec` one of these names.
pub fn init() {
    let mut entries = Vec::with_capacity(MAX_INODES);
    // The root. Its name is "/" so that a listing has something to call the
    // directory it is listing (`specs/ramfs.md` F1).
    entries.push(Entry {
        name: {
            let mut name = [0u8; MAX_NAME];
            name[0] = b'/';
            name
        },
        name_len: 1,
        kind: KIND_DIR,
        flags: 0,
        data: Data::Owned(Vec::new()),
        used: true,
    });
    // SAFETY: single-threaded bring-up, and nothing has opened a file yet.
    unsafe {
        RAMFS = Some(Ramfs { entries });
    }

    seed(
        b"motd",
        KIND_FILE,
        FLAG_READ_ONLY,
        Data::Static(b"OFS is a kernel, not a distribution.\n"),
    );
    // A seed file a program may write, so that "create a file" is not the only way
    // to have one to write to.
    seed(b"hello.txt", KIND_FILE, 0, Data::Owned(Vec::new()));

    // The images, by name, in the namespace they will be `exec`ed from. This is the
    // D12 bootstrap exemption in its last form: the bytes are the kernel's, the
    // naming is the filesystem's (`specs/ramfs.md` §2, `specs/exec.md` §3).
    for image in crate::user::IMAGES {
        seed(image.name.as_bytes(), KIND_FILE, FLAG_READ_ONLY | FLAG_EXEC, Data::Static(image.bytes));
    }

    let (entries, images) = stats();
    console::print("[ofs-kernel] fs: ");
    console::print_dec(entries);
    console::print(" entries, ");
    console::print_dec(images);
    console::println(" of them images");
}

fn seed(name: &[u8], kind: u32, flags: u32, data: Data) {
    let ramfs = ramfs();
    let Some(slot) = ramfs.create(name, kind, flags) else {
        crate::panic::panic_now("the seed set does not fit in the inode table");
    };
    ramfs.entries[slot].data = data;
}

/// Entries in the table, and how many of them are executable.
pub fn stats() -> (u64, u64) {
    let ramfs = ramfs();
    let mut entries = 0;
    let mut images = 0;
    for entry in &ramfs.entries {
        if !entry.used || entry.kind == KIND_DIR {
            continue;
        }
        entries += 1;
        if entry.flags & FLAG_EXEC != 0 {
            images += 1;
        }
    }
    (entries, images)
}

/// Inodes in use, and bytes held in writable bodies.
pub fn inode_stats() -> (u64, u64) {
    let ramfs = ramfs();
    let mut used = 0;
    let mut owned = 0;
    for entry in &ramfs.entries {
        if !entry.used {
            continue;
        }
        used += 1;
        if let Data::Owned(bytes) = &entry.data {
            owned += bytes.len() as u64;
        }
    }
    (used, owned)
}

/// Looks a path up for `proc_exec`: a file, and marked executable.
///
/// The bytes come back as `&'static` because an executable entry is never writable
/// (`specs/ramfs.md` F19), so the slice it returns cannot be changed under the
/// loader's feet. A writable entry is refused rather than copied: loading an image
/// that a program may rewrite after the load is a decision this slice does not make.
pub fn executable(path: &[u8]) -> Result<&'static [u8], i64> {
    let name = path_name(path)?;
    let ramfs = ramfs();
    let Some(index) = ramfs.find(name) else {
        // The root has no bytes and is not a file, but "not found" would be a lie:
        // it exists and is a directory.
        return if name == b"/" { Err(EISDIR) } else { Err(ENOENT) };
    };
    let entry = &ramfs.entries[index];
    if entry.kind != KIND_FILE {
        return Err(EISDIR);
    }
    if entry.flags & FLAG_EXEC == 0 || entry.flags & FLAG_READ_ONLY == 0 {
        return Err(EACCES);
    }
    match &entry.data {
        Data::Static(bytes) => Ok(bytes),
        // Unreachable while an executable entry is also read-only, which is checked
        // above. Answering with an error rather than an unwrap keeps that a rule
        // instead of an assumption.
        Data::Owned(_) => Err(EACCES),
    }
}

// --- Open, close -----------------------------------------------------------

/// `/disk/` and what follows it, or `None` when the path is not under the disk filesystem.
///
/// The prefix is a name and not a mount table, which is what one disk filesystem needs
/// (`specs/ramfs.md` F23). An empty tail is the disk filesystem's root, which is a
/// directory, so it is spelled `/disk/`.
fn disk_path(path: &[u8]) -> Option<&[u8]> {
    let prefix = b"/disk/";
    if path.len() >= prefix.len() && &path[..prefix.len()] == prefix {
        Some(&path[prefix.len()..])
    } else {
        None
    }
}

pub fn open(handles: &mut [OpenFile], path: &[u8], flags: u32, mode: u32) -> Result<u64, i64> {
    open_as(handles, path, flags, mode, crate::storage::app_caps().as_deref())
}

/// `open` with the caller's capabilities named, which is what a syscall does through
/// `storage::app_caps` and what a test does by hand: the decision is the same function either
/// way, and the difference is only who knows whose capability list it is.
pub fn open_as(
    handles: &mut [OpenFile],
    path: &[u8],
    flags: u32,
    _mode: u32,
    caps: Option<&str>,
) -> Result<u64, i64> {
    if flags & !O_KNOWN != 0 {
        return Err(EINVAL);
    }
    let access = flags & O_ACC_MASK;
    if access > O_RDWR {
        return Err(EINVAL);
    }

    // The disk filesystem's prefix is resolved by the disk filesystem (`specs/ramfs.md`
    // F23), and it has to be checked here: `/disk/hello.txt` is not a name this namespace
    // can hold, because a name here is one component with no slashes, so the name rules
    // below would refuse it with `EINVAL` before the prefix was ever looked at.
    if let Some(rest) = disk_path(path) {
        let Some(slot) = handles.iter().position(|handle| !handle.is_open()) else {
            return Err(ENOSPC);
        };
        if access == O_WRONLY {
            return Err(EACCES);
        }
        // Enforcement, before the filesystem is asked anything (`specs/sandbox.md` §4). The
        // path is resolved to what it names and matched component by component, and a caller
        // that is not an installed application has no capability to consult -- which is a
        // refusal and not a permission.
        let mut resolved = [0u8; 96];
        resolved[0] = b'/';
        let length = rest.len().min(resolved.len() - 1);
        resolved[1..1 + length].copy_from_slice(&rest[..length]);
        let path = core::str::from_utf8(&resolved[..1 + length]).unwrap_or("/");
        let caps = caps;
        let class = crate::storage::enforce::class_for_open(access != O_RDONLY);
        if let Err(refusal) = crate::storage::enforce::check(caps, class, path) {
            return Err(refusal.errno());
        }
        return match crate::storage::disk_open(rest) {
            Ok((inode, size)) => {
                handles[slot] = OpenFile {
                    object: Object::Disk { inode, size },
                    offset: 0,
                    access,
                    cloexec: false,
                };
                Ok((slot + 1) as u64)
            }
            Err(error) => Err(error),
        };
    }
    let name = path_name(path)?;

    // The handle slot first: `O_CREAT` makes an entry, and an entry made for a call
    // that then fails is an entry nobody asked for (`specs/ramfs.md` F21). The slot
    // is also what distinguishes "the table is full" from "the name is taken".
    let Some(slot) = handles.iter().position(|handle| !handle.is_open()) else {
        return Err(ENOSPC);
    };

    let ramfs = ramfs();
    let index = match ramfs.find(name) {
        Some(index) => {
            let entry = &ramfs.entries[index];
            // Truncating or writing an entry whose bytes are the kernel image would
            // change the image for every process, so it is refused before the handle
            // exists (`specs/ramfs.md` F13).
            if entry.flags & FLAG_READ_ONLY != 0 && (access != O_RDONLY || flags & O_TRUNC != 0) {
                return Err(EACCES);
            }
            if entry.kind == KIND_DIR && (access != O_RDONLY || flags & O_TRUNC != 0) {
                return Err(EISDIR);
            }
            if flags & O_TRUNC != 0 {
                match &mut ramfs.entries[index].data {
                    Data::Owned(bytes) => {
                        bytes.clear();
                    }
                    Data::Static(_) => return Err(EACCES),
                }
            }
            index
        }
        None => {
            // `O_CREAT` is the only way an entry comes into existence from ring 3.
            if flags & O_CREAT == 0 {
                return Err(ENOENT);
            }
            if access == O_RDONLY {
                // Creating a file one may not write is a call whose only possible
                // outcome is a file nothing can fill.
                return Err(EACCES);
            }
            let Some(index) = ramfs.create(name, KIND_FILE, 0) else {
                return Err(ENOSPC);
            };
            index
        }
    };

    handles[slot] = OpenFile {
        object: Object::File(index as u8),
        offset: 0,
        access,
        cloexec: false,
    };
    // Handle 0 is never valid, so the first slot is handle 1 (`specs/ramfs.md` F5).
    Ok(slot as u64 + 1)
}

/// True when `handle` names an open slot — what `fcntl`'s two questions ask.
pub fn valid(handles: &[OpenFile], handle: u64) -> bool {
    slot_of(handles, handle).is_ok()
}

/// `fcntl` `F_GETFD`: 1 when the handle is close-on-exec, 0 when it is not.
pub fn cloexec(handles: &[OpenFile], handle: u64) -> Result<bool, i64> {
    Ok(handles[slot_of(handles, handle)?].cloexec)
}

/// `fcntl` `F_SETFD`: records `FD_CLOEXEC` (bit 0), which `exec` then honours.
pub fn set_cloexec(handles: &mut [OpenFile], handle: u64, on: bool) -> Result<(), i64> {
    let slot = slot_of(handles, handle)?;
    handles[slot].cloexec = on;
    Ok(())
}

/// Closes every handle marked close-on-exec, which is what `exec` does before the new image
/// starts with the handles that did not ask to close.
pub fn close_cloexec(handles: &mut [OpenFile]) {
    for index in 0..handles.len() {
        if handles[index].is_open() && handles[index].cloexec {
            let _ = close(handles, index as u64 + 1);
        }
    }
}

/// Counts one more handle on a pipe end: a duplicate and a copy both hold the pipe open, and
/// the last close is what turns the other end's block into end-of-file (`specs/pipe.md` P11).
fn hold_pipe(object: Object) {
    match object {
        Object::PipeRead(id) => crate::pipe::add_reader(id),
        Object::PipeWrite(id) => crate::pipe::add_writer(id),
        _ => {}
    }
}

/// `dup(old)`: the lowest free slot, pointing at the same object.
///
/// The offset is copied with the handle: in this kernel a handle owns its position, so two
/// duplicates start at the same byte and then move independently. Linux's "same file
/// description" sharing is a named deviation (`specs/linux-abi.md` §3.5) until offsets move out
/// of the handle.
pub fn dup(handles: &mut [OpenFile], old: u64) -> Result<u64, i64> {
    let source = slot_of(handles, old)?;
    let Some(slot) = handles.iter().position(|handle| !handle.is_open()) else {
        return Err(ENOSPC);
    };
    handles[slot] = handles[source];
    hold_pipe(handles[slot].object);
    Ok(slot as u64 + 1)
}

/// `dup2(old, new)`: point `new`'s slot at what `old` holds, closing whatever was there.
///
/// The handle is an index and the table is the process's own, so a duplicate is a second index to
/// the same object. `new == old` is the one no-op Linux allows, answered with `new` itself.
pub fn dup2(handles: &mut [OpenFile], old: u64, new: u64) -> Result<u64, i64> {
    if new == 0 || new > handles.len() as u64 {
        return Err(EBADF);
    }
    if old == new {
        let _ = slot_of(handles, old)?;
        return Ok(new);
    }
    let source = slot_of(handles, old)?;
    let target = (new - 1) as usize;
    if handles[target].is_open() {
        // Closing first, exactly as Linux does, so dup2 onto a busy slot is atomic in this
        // single-threaded kernel: there is no moment where the old object is gone and the new
        // one not yet placed.
        let object = handles[target].object;
        handles[target] = OpenFile::EMPTY;
        match object {
            Object::PipeRead(id) => {
                let _ = crate::pipe::close(id, true);
            }
            Object::PipeWrite(id) => {
                let _ = crate::pipe::close(id, false);
            }
            _ => {}
        }
    }
    handles[target] = handles[source];
    hold_pipe(handles[target].object);
    Ok(new)
}

/// `file_close(handle)`.
pub fn close(handles: &mut [OpenFile], handle: u64) -> Result<u64, i64> {
    let slot = slot_of(handles, handle)?;
    let object = handles[slot].object;
    handles[slot] = OpenFile::EMPTY;
    // A pipe end is a count somewhere else, and the last one to close is an event:
    // it is what turns a reader's block into end-of-file (`specs/pipe.md` P9).
    match object {
        Object::PipeRead(id) => crate::pipe::close(id, true),
        Object::PipeWrite(id) => crate::pipe::close(id, false),
        _ => {}
    }
    Ok(0)
}

/// `pipe(pair)`: makes a pipe and two handles for its ends (`specs/pipe.md` P4).
///
/// Both slots are found before the pipe is made, so a call that cannot give the
/// caller two handles leaves neither a pipe nor a half-filled table behind.
pub fn pipe_pair(handles: &mut [OpenFile]) -> Result<(u64, u64), i64> {
    let mut slots = [0usize; 2];
    let mut found = 0;
    for (index, handle) in handles.iter().enumerate() {
        if !handle.is_open() {
            slots[found] = index;
            found += 1;
            if found == 2 {
                break;
            }
        }
    }
    if found < 2 {
        return Err(ENOSPC);
    }
    let Some(id) = crate::pipe::create() else {
        return Err(ENOSPC);
    };
    handles[slots[0]] = OpenFile {
        object: Object::PipeRead(id),
        offset: 0,
        access: O_RDONLY,
        cloexec: false,
    };
    handles[slots[1]] = OpenFile {
        object: Object::PipeWrite(id),
        offset: 0,
        access: O_WRONLY,
        cloexec: false,
    };
    // Handles are slots plus one, and 0 is never a handle (`specs/ramfs.md` F5).
    Ok((slots[0] as u64 + 1, slots[1] as u64 + 1))
}

/// Counts a copied handle table, which is what `fork` does to both ends of a pipe.
///
/// A pipe stays open while some handle somewhere points at it, so a copy is one
/// more holder of that end (`specs/pipe.md` P11).
pub fn inherit_handles(handles: &[OpenFile]) {
    for handle in handles {
        match handle.object {
            Object::PipeRead(id) => crate::pipe::add_reader(id),
            Object::PipeWrite(id) => crate::pipe::add_writer(id),
            _ => {}
        }
    }
}

/// Closes every handle a process holds, for a process that is ending.
///
/// A child that dies without closing its write end must not leave a reader waiting
/// forever, so ending closes as surely as `file_close` does
/// (`specs/pipe.md` P12).
pub fn close_all(handles: &mut [OpenFile]) {
    for handle in handles.iter_mut() {
        let object = handle.object;
        *handle = OpenFile::EMPTY;
        match object {
            Object::PipeRead(id) => crate::pipe::close(id, true),
            Object::PipeWrite(id) => crate::pipe::close(id, false),
            _ => {}
        }
    }
}

fn slot_of(handles: &[OpenFile], handle: u64) -> Result<usize, i64> {
    if handle == 0 || handle as usize > handles.len() {
        return Err(EBADF);
    }
    let slot = handle as usize - 1;
    if !handles[slot].is_open() {
        return Err(EBADF);
    }
    Ok(slot)
}

// --- Read, write, seek -----------------------------------------------------

/// `file_read(handle, buf, n)`. Written into `dst`, which the caller has already
/// checked belongs to the program asking.
pub fn read(handles: &mut [OpenFile], handle: u64, dst: &mut [u8]) -> Result<u64, i64> {
    let slot = slot_of(handles, handle)?;
    let open = &mut handles[slot];
    // The wrong end of a pipe is a wrong question about a real handle, so it is
    // `EBADF` and not an empty read (`specs/pipe.md` P7).
    match open.object {
        Object::PipeRead(id) => return crate::pipe::read(id, dst).map(|count| count as u64),
        Object::PipeWrite(_) => return Err(EBADF),
        _ => {}
    }
    // A handle on the disk filesystem reads a window from its own offset, through the
    // same reader every other read in this kernel goes through (`specs/ramfs.md` F23).
    if let Object::Disk { inode, .. } = open.object {
        let offset = open.offset;
        let handle = crate::storage::disk_read(inode, offset, dst);
        return match handle {
            Ok(count) => {
                open.offset += count;
                Ok(count)
            }
            Err(error) => Err(error),
        };
    }
    let entry = {
        let index = open.entry().ok_or(EBADF)? as usize;
        &ramfs().entries[index]
    };
    if entry.kind != KIND_FILE {
        return Err(EISDIR);
    }
    // A handle opened write-only cannot read, and saying so is `EBADF` rather than
    // an empty read: the caller asked the wrong question of the wrong handle.
    if open.access == O_WRONLY {
        return Err(EBADF);
    }
    let bytes = entry.bytes();
    let offset = open.offset as usize;
    if offset >= bytes.len() {
        return Ok(0);
    }
    let count = core::cmp::min(dst.len(), bytes.len() - offset);
    dst[..count].copy_from_slice(&bytes[offset..offset + count]);
    open.offset += count as u64;
    Ok(count as u64)
}

/// `file_write(handle, buf, n)`.
pub fn write(handles: &mut [OpenFile], handle: u64, src: &[u8]) -> Result<u64, i64> {
    let slot = slot_of(handles, handle)?;
    let open = &mut handles[slot];
    match open.object {
        Object::PipeWrite(id) => return crate::pipe::write(id, src).map(|count| count as u64),
        Object::PipeRead(_) => return Err(EBADF),
        _ => {}
    }
    // A write to a disk handle is refused by name rather than falling through: this slice
    // can create a file in an OFSFS tree, but it has no path from a handle to that call,
    // and an `EBADF` here would send the caller looking for the wrong bug.
    if let Object::Disk { .. } = open.object {
        return Err(EACCES);
    }
    let index = open.entry().ok_or(EBADF)? as usize;
    let access = open.access;
    let offset = open.offset;

    let ramfs = ramfs();
    let entry = &mut ramfs.entries[index];
    if entry.kind != KIND_FILE {
        return Err(EISDIR);
    }
    if access == O_RDONLY {
        return Err(EBADF);
    }
    if entry.flags & FLAG_READ_ONLY != 0 {
        return Err(EACCES);
    }
    // Checked before the first byte moves, so a refusal leaves the body alone
    // (`specs/ramfs.md` F14, F21).
    let Some(end) = (offset as usize).checked_add(src.len()) else {
        return Err(ENOSPC);
    };
    if end > MAX_FILE {
        return Err(ENOSPC);
    }
    let Data::Owned(body) = &mut entry.data else {
        return Err(EACCES);
    };
    // An offset past the end extends the file, and the gap is zeroes rather than
    // whatever the allocator had there (`specs/ramfs.md` F12).
    if offset as usize > body.len() {
        body.resize(offset as usize, 0);
    }
    // A write replaces bytes at its window and leaves the rest of the file alone; only a
    // write that reaches past the old end grows it (`specs/ramfs.md` F12).
    if end > body.len() {
        body.resize(end, 0);
    }
    body[offset as usize..end].copy_from_slice(src);
    handles[slot].offset = end as u64;
    Ok(src.len() as u64)
}

/// `file_seek(handle, offset, whence)`.
pub fn seek(handles: &mut [OpenFile], handle: u64, offset: i64, whence: u32) -> Result<u64, i64> {
    let slot = slot_of(handles, handle)?;
    // A pipe has no size and no position, and a number invented for either would be
    // a number a program could believe (`specs/pipe.md` P10).
    match handles[slot].object {
        Object::PipeRead(_) | Object::PipeWrite(_) => return Err(EINVAL),
        _ => {}
    }
    let current = handles[slot].offset as i64;
    let size = match handles[slot].object {
        Object::Disk { size, .. } => size as i64,
        _ => {
            let index = handles[slot].entry().ok_or(EBADF)? as usize;
            ramfs().entries[index].bytes().len() as i64
        }
    };
    let base = match whence {
        0 => 0,
        1 => current,
        2 => size,
        _ => return Err(EINVAL),
    };
    let Some(target) = base.checked_add(offset) else {
        return Err(EINVAL);
    };
    if target < 0 {
        return Err(EINVAL);
    }
    handles[slot].offset = target as u64;
    Ok(target as u64)
}

// --- Metadata --------------------------------------------------------------

/// `file_stat(handle, buf)`: 16 bytes as `specs/syscall-ofs.md` §7.3 defines them.
pub fn stat(handles: &[OpenFile], handle: u64) -> Result<[u8; STAT_SIZE], i64> {
    let slot = slot_of(handles, handle)?;
    match handles[slot].object {
        Object::PipeRead(_) | Object::PipeWrite(_) => return Err(EINVAL),
        _ => {}
    }
    let mut out = [0u8; STAT_SIZE];
    if let Object::Disk { size, .. } = handles[slot].object {
        // A file on the disk: its size is the inode's, its kind is a file, and it carries
        // no read-only or executable flag, because this slice's OFSFS has no mode bits it
        // would report there (`specs/ramfs.md` F16 is about the entry, and this is one).
        out[0..8].copy_from_slice(&size.to_le_bytes());
        out[8..12].copy_from_slice(&KIND_FILE.to_le_bytes());
        return Ok(out);
    }
    let index = handles[slot].entry().ok_or(EBADF)? as usize;
    let entry = &ramfs().entries[index];
    out[0..8].copy_from_slice(&(entry.bytes().len() as u64).to_le_bytes());
    out[8..12].copy_from_slice(&entry.kind.to_le_bytes());
    out[12..16].copy_from_slice(&entry.flags.to_le_bytes());
    Ok(out)
}

/// `file_readdir(handle, buf, n)`: whole 32-byte records from the root.
///
/// The handle's offset is the number of the record to return next, so a listing is
/// a sequence of calls that each say "the next few", and 0 means the end
/// (`specs/ramfs.md` F17).
pub fn readdir(handles: &mut [OpenFile], handle: u64, dst: &mut [u8]) -> Result<u64, i64> {
    let slot = slot_of(handles, handle)?;
    let ramfs = ramfs();
    match handles[slot].object {
        Object::PipeRead(_) | Object::PipeWrite(_) => return Err(ENOTDIR),
        _ => {}
    }
    let index = handles[slot].entry().ok_or(EBADF)? as usize;
    if ramfs.entries[index].kind != KIND_DIR {
        return Err(ENOTDIR);
    }
    if dst.len() < DIRENT_SIZE {
        return Err(EINVAL);
    }
    let records = dst.len() / DIRENT_SIZE;
    let mut written = 0;
    let mut cursor = handles[slot].offset as usize;
    // Each call starts at the record the handle names, counts the entries that are
    // not the directory itself, and stops when the caller's buffer is full.
    let mut seen = 0;
    for (position, entry) in ramfs.entries.iter().enumerate() {
        if !entry.used || position == 0 {
            continue;
        }
        if seen < cursor {
            seen += 1;
            continue;
        }
        if written / DIRENT_SIZE == records {
            break;
        }
        let at = written;
        dst[at..at + 4].copy_from_slice(&(position as u32).to_le_bytes());
        dst[at + 4..at + 8].copy_from_slice(&entry.kind.to_le_bytes());
        let name = &mut dst[at + 8..at + DIRENT_SIZE];
        name.fill(0);
        name[..entry.name_len].copy_from_slice(entry.name());
        written += DIRENT_SIZE;
        seen += 1;
        cursor += 1;
    }
    handles[slot].offset = cursor as u64;
    Ok(written as u64)
}
