//! Whether game memory is present in the host's address space before Leonida reads or writes it itself.
//!
//! A placed resource names an address the title reserved; its pages are mapped only once the title maps them, and a
//! boot showed the title making a view of a Bink frame texture whose memory was not mapped yet: the texel read
//! faulted inside the view call (rva 0x3a16b40, the frame texture readiness check), the title caught it, and the
//! movie never became ready.

#[cfg(windows)]
use windows_sys::Win32::System::Memory::{
    MEM_COMMIT, MEMORY_BASIC_INFORMATION, PAGE_EXECUTE_READWRITE, PAGE_EXECUTE_WRITECOPY,
    PAGE_GUARD, PAGE_NOACCESS, PAGE_READWRITE, PAGE_WRITECOPY, VirtualQuery,
};

/// What `VirtualQuery` said of one region: where it ends, and whether it is readable and writable.
#[cfg(windows)]
#[derive(Clone, Copy)]
struct Region {
    end: u64,
    readable: bool,
    writable: bool,
}

#[cfg(windows)]
thread_local! {
    /// While a submission is prepared (`cache_regions`), the regions already asked about on this thread, by base:
    /// asking Windows again for every texture read and hash was a quarter of the submitting thread's time.
    static REGIONS: std::cell::RefCell<Option<std::collections::BTreeMap<u64, Region>>> =
        const { std::cell::RefCell::new(None) };
}

/// Until `forget_regions`, this thread remembers what Windows says of each region it asks about. The title may
/// change its mappings meanwhile, as it may between any check and the read that follows it; keep the span short.
#[cfg(windows)]
pub fn cache_regions() {
    REGIONS.with(|r| *r.borrow_mut() = Some(std::collections::BTreeMap::new()));
}

#[cfg(windows)]
pub fn forget_regions() {
    REGIONS.with(|r| *r.borrow_mut() = None);
}

/// Remembers regions on this thread while it lives (`cache_regions`), whichever way the scope ends.
pub struct RegionCache(());

impl RegionCache {
    pub fn begin() -> RegionCache {
        cache_regions();
        RegionCache(())
    }
}

impl Drop for RegionCache {
    fn drop(&mut self) {
        forget_regions();
    }
}

#[cfg(windows)]
fn region_at(at: u64) -> Option<Region> {
    let cached = REGIONS.with(|r| {
        r.borrow().as_ref().and_then(|map| {
            map.range(..=at)
                .next_back()
                .filter(|(_, region)| region.end > at)
                .map(|(_, region)| *region)
        })
    });
    if cached.is_some() {
        return cached;
    }
    let writable =
        PAGE_READWRITE | PAGE_WRITECOPY | PAGE_EXECUTE_READWRITE | PAGE_EXECUTE_WRITECOPY;
    // SAFETY: an all-zero structure is a valid value for VirtualQuery to overwrite.
    let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: VirtualQuery only inspects the address space.
    let got = unsafe {
        VirtualQuery(
            at as usize as *const _,
            &mut info,
            std::mem::size_of_val(&info),
        )
    };
    if got == 0 {
        return None;
    }
    let base = info.BaseAddress as u64;
    let end = base + info.RegionSize as u64;
    if end <= at {
        return None;
    }
    let readable = info.State == MEM_COMMIT
        && info.Protect & (PAGE_NOACCESS | PAGE_GUARD) == 0
        && info.Protect != 0;
    let region = Region {
        end,
        readable,
        writable: readable && info.Protect & writable != 0,
    };
    REGIONS.with(|r| {
        if let Some(map) = r.borrow_mut().as_mut() {
            map.insert(base, region);
        }
    });
    Some(region)
}

/// Whether every byte of `address..address + len` is committed and readable, and writable when `write` is set.
#[cfg(windows)]
pub fn backed(address: u64, len: u64, write: bool) -> bool {
    let Some(end) = address.checked_add(len) else {
        return false;
    };
    if address == 0 || len == 0 {
        return false;
    }
    let mut at = address;
    while at < end {
        let Some(region) = region_at(at) else {
            return false;
        };
        if !region.readable || (write && !region.writable) {
            return false;
        }
        at = region.end;
    }
    true
}

#[cfg(not(windows))]
pub fn cache_regions() {}

#[cfg(not(windows))]
pub fn forget_regions() {}

#[cfg(not(windows))]
pub fn backed(address: u64, len: u64, _write: bool) -> bool {
    address != 0 && len != 0
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn heap_memory_is_backed_and_a_reserved_range_is_not() {
        let block = vec![0u8; 3 * 4096];
        assert!(backed(block.as_ptr() as u64, block.len() as u64, true));
        assert!(!backed(0, 16, false));
        // SAFETY: reserves address space without committing it, released below.
        let reserved = unsafe {
            windows_sys::Win32::System::Memory::VirtualAlloc(
                std::ptr::null(),
                1 << 16,
                windows_sys::Win32::System::Memory::MEM_RESERVE,
                PAGE_READWRITE,
            )
        };
        assert!(!reserved.is_null());
        assert!(!backed(reserved as u64, 4096, false));
        // SAFETY: the reservation made above.
        unsafe {
            windows_sys::Win32::System::Memory::VirtualFree(
                reserved,
                0,
                windows_sys::Win32::System::Memory::MEM_RELEASE,
            )
        };
    }

    #[test]
    fn a_cached_answer_lasts_until_the_cache_goes() {
        use windows_sys::Win32::System::Memory::{MEM_COMMIT, MEM_DECOMMIT, MEM_RELEASE, MEM_RESERVE, VirtualAlloc, VirtualFree};
        // SAFETY: a fresh committed allocation, released below.
        let block = unsafe { VirtualAlloc(std::ptr::null(), 1 << 16, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE) };
        assert!(!block.is_null());
        let at = block as u64;
        {
            let _cache = RegionCache::begin();
            assert!(backed(at, 1 << 16, true));
            // SAFETY: the allocation made above; nothing reads it after this.
            unsafe { VirtualFree(block, 1 << 16, MEM_DECOMMIT) };
            assert!(backed(at, 1 << 16, true), "the cached answer");
        }
        assert!(!backed(at, 1 << 16, false), "asked again once the cache is gone");
        // SAFETY: the reservation made above.
        unsafe { VirtualFree(block, 0, MEM_RELEASE) };
    }
}
