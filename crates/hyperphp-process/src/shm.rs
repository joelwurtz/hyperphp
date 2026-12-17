//! Memory shared by the master and the worker processes, and the table of request states in it.

use std::{
    io,
    os::fd::{AsRawFd, FromRawFd, OwnedFd},
    sync::atomic::{AtomicU64, Ordering},
};

/// A shared mapping of a file that only lives in memory, passed to the workers by descriptor.
pub struct Shm {
    ptr: *mut u8,
    len: usize,
    fd: OwnedFd,
}

// SAFETY: the users of the mapping synchronize through atomics in it.
unsafe impl Send for Shm {}
// SAFETY: as above.
unsafe impl Sync for Shm {}

impl Shm {
    /// A new mapping of `len` bytes, all zeros.
    pub fn create(len: usize) -> io::Result<Self> {
        let fd = anonymous_file()?;
        // SAFETY: a valid descriptor and size.
        if unsafe { libc::ftruncate(fd.as_raw_fd(), len as libc::off_t) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Self::map(fd)
    }

    /// Maps the file of another process.
    pub fn map(fd: OwnedFd) -> io::Result<Self> {
        // SAFETY: `stat` is plain data, filled by `fstat`.
        let mut stat = unsafe { std::mem::zeroed::<libc::stat>() };
        // SAFETY: a valid descriptor and a valid `stat`.
        if unsafe { libc::fstat(fd.as_raw_fd(), &raw mut stat) } < 0 {
            return Err(io::Error::last_os_error());
        }
        let len = stat.st_size as usize;

        // SAFETY: maps the whole file, shared: every process that maps it sees the same bytes.
        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                fd.as_raw_fd(),
                0,
            )
        };
        if ptr == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }

        Ok(Self {
            ptr: ptr.cast(),
            len,
            fd,
        })
    }

    pub fn fd(&self) -> &OwnedFd {
        &self.fd
    }

    pub fn len(&self) -> usize {
        self.len
    }

    /// The atomic at `offset`, aligned on 8 bytes.
    pub fn atomic(&self, offset: usize) -> Option<&AtomicU64> {
        if !offset.is_multiple_of(8) || offset + 8 > self.len {
            return None;
        }
        // SAFETY: in the mapping, which lives as long as `self`, and aligned: the mapping starts on
        // a page. Every process only accesses these bytes as atomics.
        Some(unsafe { &*self.ptr.add(offset).cast::<AtomicU64>() })
    }

    /// The bytes at `offset`.
    ///
    /// # Safety
    ///
    /// No other process or thread writes them meanwhile: an atomic of the mapping must give the
    /// caller these bytes.
    pub unsafe fn bytes(&self, offset: usize, len: usize) -> &[u8] {
        assert!(offset + len <= self.len);
        // SAFETY: in the mapping, and not written meanwhile (the caller).
        unsafe { std::slice::from_raw_parts(self.ptr.add(offset), len) }
    }

    /// Writes `data` at `offset`.
    ///
    /// # Safety
    ///
    /// No other process or thread accesses these bytes meanwhile: an atomic of the mapping must
    /// give the caller these bytes.
    pub unsafe fn write(&self, offset: usize, data: &[u8]) {
        assert!(offset + data.len() <= self.len);
        // SAFETY: in the mapping, and only accessed by the caller (the caller).
        unsafe { std::ptr::copy_nonoverlapping(data.as_ptr(), self.ptr.add(offset), data.len()) };
    }
}

impl Drop for Shm {
    fn drop(&mut self) {
        // SAFETY: the mapping of `map`, no reference to it outlives `self`.
        unsafe { libc::munmap(self.ptr.cast(), self.len) };
    }
}

#[cfg(target_os = "linux")]
fn anonymous_file() -> io::Result<OwnedFd> {
    // SAFETY: a new anonymous file, owned below.
    let fd = unsafe { libc::memfd_create(c"hyperphp".as_ptr(), libc::MFD_CLOEXEC) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `memfd_create` returned this descriptor, open.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

#[cfg(not(target_os = "linux"))]
fn anonymous_file() -> io::Result<OwnedFd> {
    use std::sync::atomic::AtomicU32;

    static NEXT: AtomicU32 = AtomicU32::new(0);
    let name = std::ffi::CString::new(format!(
        "/hyperphp-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ))
    .map_err(io::Error::other)?;

    // SAFETY: a valid name. `shm_open` sets close-on-exec.
    let fd = unsafe { libc::shm_open(name.as_ptr(), libc::O_RDWR | libc::O_CREAT | libc::O_EXCL, 0o600) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `shm_open` returned this descriptor, open.
    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
    // The descriptors keep the memory: the name is no longer needed.
    // SAFETY: a valid name.
    unsafe { libc::shm_unlink(name.as_ptr()) };
    Ok(fd)
}

// A slot of the table: `[generation: 32][worker: 24][flags: 8]`. A request is queued by the
// master, then either claimed by one worker or withdrawn by the master, never both: both change the
// slot with a compare and swap from `QUEUED`.
pub const FREE: u64 = 0;
pub const QUEUED: u64 = 1;
pub const CLAIMED: u64 = 2;
pub const STATE: u64 = 0b11;
/// The client of a claimed request went away.
pub const CANCEL: u64 = 0b100;

pub fn word(generation: u32, state: u64, worker: u32) -> u64 {
    (u64::from(generation) << 32) | (u64::from(worker & 0xff_ffff) << 8) | state
}

pub fn generation_of(word: u64) -> u32 {
    (word >> 32) as u32
}

pub fn worker_of(word: u64) -> u32 {
    ((word >> 8) & 0xff_ffff) as u32
}

/// The table of request states, shared by the master and the workers.
pub struct Slots(Shm);

impl Slots {
    pub fn create(len: usize) -> io::Result<Self> {
        Shm::create(len * 8).map(Self)
    }

    pub fn map(fd: OwnedFd) -> io::Result<Self> {
        Shm::map(fd).map(Self)
    }

    pub fn fd(&self) -> &OwnedFd {
        self.0.fd()
    }

    pub fn get(&self, index: usize) -> Option<&AtomicU64> {
        self.0.atomic(index * 8)
    }

    /// `(queued, claimed)`: the requests waiting for a worker, and the ones a worker runs.
    pub fn states(&self) -> (usize, usize) {
        let (mut queued, mut claimed) = (0, 0);
        for state in (0..self.0.len() / 8).filter_map(|index| self.get(index)) {
            match state.load(Ordering::Relaxed) & STATE {
                QUEUED => queued += 1,
                CLAIMED => claimed += 1,
                _ => {}
            }
        }
        (queued, claimed)
    }

    /// Claims a queued request for `worker`: fails if the master withdrew it.
    pub fn claim(&self, slot: usize, generation: u32, worker: u32) -> bool {
        self.get(slot).is_some_and(|state| {
            state
                .compare_exchange(
                    word(generation, QUEUED, 0),
                    word(generation, CLAIMED, worker),
                    Ordering::AcqRel,
                    Ordering::Acquire,
                )
                .is_ok()
        })
    }

    /// Whether the client of a claimed request went away.
    pub fn is_cancelled(&self, slot: usize, generation: u32) -> bool {
        self.get(slot).is_some_and(|state| {
            let current = state.load(Ordering::Acquire);
            generation_of(current) == generation && current & CANCEL != 0
        })
    }

    /// Marks a claimed request as given up by its client.
    pub fn cancel(&self, slot: usize, generation: u32) {
        let Some(state) = self.get(slot) else { return };
        let mut current = state.load(Ordering::Acquire);
        while generation_of(current) == generation && current & STATE == CLAIMED && current & CANCEL == 0 {
            match state.compare_exchange_weak(current, current | CANCEL, Ordering::AcqRel, Ordering::Acquire) {
                Ok(_) => return,
                Err(actual) => current = actual,
            }
        }
    }
}

pub fn set_nonblocking(fd: &OwnedFd) -> io::Result<()> {
    // SAFETY: a valid descriptor.
    let flags = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_GETFL) };
    // SAFETY: as above.
    if flags < 0 || unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}
