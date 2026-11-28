//! In-memory patches for hot sites of the AMD-only instructions, so they stop faulting.
//!
//! Every write is one atomic store of an aligned 8- or 16-byte unit (`cmpxchg`) that checks the bytes it replaces,
//! so another thread executing the same code sees the old bytes or the new ones, never a mix. A site whose bytes
//! do not fit one unit, or differ from what is expected, is left alone and stays emulated.
//!
//! - `MONITORX` (`0F 01 FA`) becomes `nopl (%rax)` (`0F 1F 00`); `MWAITX` (`0F 01 FB`) becomes `pause; nop`
//!   (`F3 90 90`), the spurious wake-up the emulation gives.
//! - `CLZERO` is three bytes, too short for a jump to a trampoline, and the instruction after it may be a branch
//!   target or hold a thread that resumed there. It is replaced by `jmp short` to a code cave: an alignment
//!   padding NOP within reach, rewritten to start with a `jmp short` over itself (so falling through it behaves
//!   as before) followed by `jmp rel32` to a trampoline. The trampoline zeroes the line and jumps back to the
//!   instruction after the `CLZERO`, which is untouched. Registers and flags are kept.
//! - `INSERTQ` with an immediate field of whole 16-bit words, from another register, is six bytes or more: it is
//!   replaced by `jmp rel32` to a trampoline of `pextrw`/`pinsrw` (or `movsd` for a 64-bit field) that keeps flags
//!   and registers. `EXTRQ` and the register forms stay emulated.

use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use windows_sys::Win32::System::Diagnostics::Debug::FlushInstructionCache;
use windows_sys::Win32::System::Memory::{
    MEM_COMMIT, MEM_RESERVE, MEMORY_BASIC_INFORMATION, PAGE_EXECUTE_READWRITE, PAGE_GUARD,
    PAGE_NOACCESS, VirtualAlloc, VirtualProtect, VirtualQuery,
};
use windows_sys::Win32::System::Threading::GetCurrentProcess;

use super::{Emulated, Field};

/// How far a trampoline may lie from the code it serves, so a `jmp rel32` always reaches it.
const REACH: usize = 0x6000_0000;
const CHUNK: usize = 0x1_0000;

/// Intel's recommended long NOPs, which padding before an aligned loop is made of.
const LONG_NOPS: [&[u8]; 4] = [
    &[0x0F, 0x1F, 0x80, 0, 0, 0, 0],
    &[0x0F, 0x1F, 0x84, 0, 0, 0, 0, 0],
    &[0x66, 0x0F, 0x1F, 0x84, 0, 0, 0, 0, 0],
    &[0x66, 0x2E, 0x0F, 0x1F, 0x84, 0, 0, 0, 0, 0],
];

static WRITING: Mutex<()> = Mutex::new(());

struct Chunk {
    base: usize,
    used: usize,
}
static CHUNKS: Mutex<Vec<Chunk>> = Mutex::new(Vec::new());

/// Whether patching is on; `LEONIDA_CPU_PATCH=0` turns it off.
pub fn enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("LEONIDA_CPU_PATCH").map_or(true, |v| v != "0"))
}

fn readable(address: usize, length: usize) -> bool {
    let mut at = address;
    let end = address + length;
    while at < end {
        // SAFETY: `VirtualQuery` only reads the page tables for an address; any address may be asked about.
        let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
        let got = unsafe {
            VirtualQuery(
                at as *const _,
                &mut info,
                std::mem::size_of::<MEMORY_BASIC_INFORMATION>(),
            )
        };
        if got == 0
            || info.State != MEM_COMMIT
            || info.Protect & (PAGE_NOACCESS | PAGE_GUARD) != 0
            || info.Protect == 0
        {
            return false;
        }
        at = info.BaseAddress as usize + info.RegionSize;
    }
    true
}

fn read_code(address: usize, length: usize) -> Option<Vec<u8>> {
    if !readable(address, length) {
        return None;
    }
    // SAFETY: the range was just found committed and readable.
    Some(unsafe { std::slice::from_raw_parts(address as *const u8, length) }.to_vec())
}

/// The bytes of a range, with 0xCC for any that are not readable.
fn read_code_lenient(address: usize, length: usize) -> Vec<u8> {
    (0..length)
        .map(|offset| {
            let at = address + offset;
            if readable(at, 1) {
                // SAFETY: the byte was just found readable.
                unsafe { (at as *const u8).read_volatile() }
            } else {
                0xCC
            }
        })
        .collect()
}

#[target_feature(enable = "cmpxchg16b")]
unsafe fn compare_exchange_16(address: usize, old: u128, new: u128) -> u128 {
    // SAFETY: the caller passes a writable, 16-byte aligned address.
    unsafe {
        core::arch::x86_64::cmpxchg16b(
            address as *mut u128,
            old,
            new,
            Ordering::SeqCst,
            Ordering::SeqCst,
        )
    }
}

/// Replaces `old` at `address` by `new` of the same length in one atomic store, if the bytes there are `old`.
/// The span must lie within one aligned 16-byte unit.
///
/// # Safety
/// `address` must be code in this process that is safe to change into `new` (see the module comment).
pub unsafe fn replace(address: usize, old: &[u8], new: &[u8]) -> bool {
    assert_eq!(old.len(), new.len());
    let length = old.len();
    let _held = WRITING.lock().unwrap_or_else(|e| e.into_inner());
    let wide = address / 16 == (address + length - 1) / 16;
    let narrow = address / 8 == (address + length - 1) / 8;
    if !wide || !(narrow || std::arch::is_x86_feature_detected!("cmpxchg16b")) {
        return false;
    }
    let unit = if narrow { 8 } else { 16 };
    let base = address & !(unit - 1);
    let offset = address - base;
    let mut previous = 0u32;
    // SAFETY: the protection is put back below; the unit lies inside one page.
    if unsafe {
        VirtualProtect(
            base as *const _,
            unit,
            PAGE_EXECUTE_READWRITE,
            &mut previous,
        )
    } == 0
    {
        return false;
    }
    let mut done = false;
    // SAFETY: the page is writable now; `base` is aligned to the unit.
    unsafe {
        if narrow {
            let cell = &*(base as *const AtomicU64);
            let mut current = cell.load(Ordering::SeqCst);
            for _ in 0..8 {
                let mut bytes = current.to_le_bytes();
                if bytes[offset..offset + length] != *old {
                    break;
                }
                bytes[offset..offset + length].copy_from_slice(new);
                match cell.compare_exchange(
                    current,
                    u64::from_le_bytes(bytes),
                    Ordering::SeqCst,
                    Ordering::SeqCst,
                ) {
                    Ok(_) => {
                        done = true;
                        break;
                    }
                    Err(seen) => current = seen,
                }
            }
        } else {
            let mut current = (base as *const u128).read_volatile();
            for _ in 0..8 {
                let mut bytes = current.to_le_bytes();
                if bytes[offset..offset + length] != *old {
                    break;
                }
                bytes[offset..offset + length].copy_from_slice(new);
                let seen = compare_exchange_16(base, current, u128::from_le_bytes(bytes));
                if seen == current {
                    done = true;
                    break;
                }
                current = seen;
            }
        }
        VirtualProtect(base as *const _, unit, previous, &mut previous);
        FlushInstructionCache(GetCurrentProcess(), base as *const _, unit);
    }
    done
}

/// Memory for `length` bytes of code within reach of `anchor`.
fn allocate_near(anchor: usize, length: usize) -> Option<usize> {
    let mut chunks = CHUNKS.lock().unwrap_or_else(|e| e.into_inner());
    for chunk in chunks.iter_mut() {
        let start = (chunk.used + 15) & !15;
        if start + length <= CHUNK && chunk.base.abs_diff(anchor) < REACH {
            chunk.used = start + length;
            return Some(chunk.base + start);
        }
    }
    let centre = anchor & !(CHUNK - 1);
    for step in 1..(REACH / CHUNK) {
        for candidate in [
            centre.checked_sub(step * CHUNK),
            centre.checked_add(step * CHUNK),
        ]
        .into_iter()
        .flatten()
        {
            if !(CHUNK..=0x7FFF_0000_0000).contains(&candidate) {
                continue;
            }
            // SAFETY: asks for fresh memory at a fixed address; it fails if anything lies there.
            let got = unsafe {
                VirtualAlloc(
                    candidate as *const _,
                    CHUNK,
                    MEM_COMMIT | MEM_RESERVE,
                    PAGE_EXECUTE_READWRITE,
                )
            };
            if got as usize == candidate {
                chunks.push(Chunk {
                    base: candidate,
                    used: length,
                });
                return Some(candidate);
            }
        }
    }
    None
}

fn rel32(from_end: usize, to: usize) -> Option<[u8; 4]> {
    i32::try_from(to as i64 - from_end as i64)
        .ok()
        .map(i32::to_le_bytes)
}

/// Writes `body` followed by `jmp back` into fresh memory near `anchor`; its address.
unsafe fn emit(anchor: usize, body: &[u8], back: usize) -> Option<usize> {
    let length = body.len() + 5;
    let at = allocate_near(anchor, length)?;
    let mut code = body.to_vec();
    code.push(0xE9);
    code.extend_from_slice(&rel32(at + length, back)?);
    // SAFETY: `at` is our own writable memory of `length` bytes, not executed before this returns.
    unsafe {
        std::ptr::copy_nonoverlapping(code.as_ptr(), at as *mut u8, length);
        FlushInstructionCache(GetCurrentProcess(), at as *const _, length);
    }
    Some(at)
}

/// The bytes that stand in for a `MONITORX` or `MWAITX`.
pub fn wait_replacement(what: Emulated) -> Option<([u8; 3], [u8; 3])> {
    match what {
        Emulated::Monitorx => Some(([0x0F, 0x01, 0xFA], [0x0F, 0x1F, 0x00])),
        Emulated::Mwaitx => Some(([0x0F, 0x01, 0xFB], [0xF3, 0x90, 0x90])),
        _ => None,
    }
}

/// Patches the `MONITORX` or `MWAITX` at `address`.
///
/// # Safety
/// `address` must be the start of that instruction in this process's code.
pub unsafe fn patch_wait(address: usize, what: Emulated) -> Option<String> {
    let (old, new) = wait_replacement(what)?;
    // SAFETY: as the caller promises.
    unsafe { replace(address, &old, &new) }.then(|| match what {
        Emulated::Monitorx => "patched to a 3-byte nop".to_string(),
        _ => "patched to pause; nop".to_string(),
    })
}

/// The trampoline body for `CLZERO`: the 64-byte line of `rax` becomes zeros, `rax` and the flags are kept.
pub fn clzero_body() -> Vec<u8> {
    let mut code = vec![0x9C, 0x50, 0x48, 0x83, 0xE0, 0xC0];
    code.extend_from_slice(&[0x48, 0xC7, 0x00, 0, 0, 0, 0]);
    for offset in (8..64u8).step_by(8) {
        code.extend_from_slice(&[0x48, 0xC7, 0x40, offset, 0, 0, 0, 0]);
    }
    code.extend_from_slice(&[0x58, 0x9D]);
    code
}

/// Where in `window`, the bytes from `start - 129`, a padding NOP for a `jmp short` from `site` begins: its
/// distance from the site, its length.
fn find_cave(window: &[u8], site: usize) -> Option<(isize, usize)> {
    let origin = site - 129;
    let mut best: Option<(isize, usize)> = None;
    for distance in -128isize..=127 {
        let start = (site as isize + distance) as usize;
        let at = start - origin;
        for pattern in LONG_NOPS {
            let end = at + pattern.len();
            if end > window.len()
                || window[at..end] != *pattern
                || !(start + pattern.len()).is_multiple_of(16)
            {
                continue;
            }
            if matches!(window[at - 1], 0x66 | 0x2E | 0x3E) {
                continue;
            }
            if best.is_none_or(|(d, _)| distance.abs() < d.abs()) {
                best = Some((distance, pattern.len()));
            }
        }
    }
    best
}

/// Patches the `CLZERO` at `address`.
///
/// # Safety
/// `address` must be the start of that instruction in this process's code.
pub unsafe fn patch_clzero(address: usize) -> Option<String> {
    let window = read_code_lenient(address - 129, 129 + 128 + 10);
    let (distance, length) = find_cave(&window, address)?;
    let cave = (address as isize + distance) as usize;
    let skip = u8::try_from(length - 2).ok()?;
    // SAFETY: the trampoline is our own; it ends in a jump to the instruction after the `CLZERO`.
    let trampoline = unsafe { emit(address, &clzero_body(), address + 3)? };
    let mut new_cave = vec![0xEB, skip, 0xE9];
    new_cave.extend_from_slice(&rel32(cave + 7, trampoline)?);
    new_cave.resize(length, 0xCC);
    let old_cave = LONG_NOPS.iter().find(|p| p.len() == length)?;
    // SAFETY: the cave is padding that is only fallen through, and now skips itself.
    if !unsafe { replace(cave, old_cave, &new_cave) } {
        return None;
    }
    let jump = [0xEB, distance as i8 as u8, 0x90];
    // SAFETY: as the caller promises.
    unsafe { replace(address, &[0x0F, 0x01, 0xFC], &jump) }.then(|| {
        format!("patched to a jump through a cave at {cave:#x} to a trampoline at {trampoline:#x}")
    })
}

fn pextrw(source: usize, word: u8) -> Vec<u8> {
    let mut code = vec![0x66];
    if source >= 8 {
        code.push(0x41);
    }
    code.extend_from_slice(&[0x0F, 0xC5, 0xC0 | (source & 7) as u8, word]);
    code
}

fn pinsrw(dest: usize, word: u8) -> Vec<u8> {
    let mut code = vec![0x66];
    if dest >= 8 {
        code.push(0x44);
    }
    code.extend_from_slice(&[0x0F, 0xC4, 0xC0 | ((dest & 7) as u8) << 3, word]);
    code
}

fn movsd(dest: usize, source: usize) -> Vec<u8> {
    let mut code = vec![0xF2];
    let rex = 0x40 | if dest >= 8 { 4 } else { 0 } | if source >= 8 { 1 } else { 0 };
    if rex != 0x40 {
        code.push(rex);
    }
    code.extend_from_slice(&[
        0x0F,
        0x10,
        0xC0 | ((dest & 7) as u8) << 3 | (source & 7) as u8,
    ]);
    code
}

/// The trampoline body for an `INSERTQ` with an immediate field, when SSE2 can do it exactly: the field is whole
/// 16-bit words inside the low 64 bits and the two registers differ. `rax` and the flags are kept.
pub fn insertq_body(field: &Field) -> Option<Vec<u8>> {
    let (length, index) = field.field.filter(|_| field.insert)?;
    let length = if length == 0 { 64 } else { length };
    if length % 16 != 0 || index % 16 != 0 || length + index > 64 || field.dest == field.source {
        return None;
    }
    if length == 64 {
        return Some(movsd(field.dest, field.source));
    }
    let mut code = vec![0x50];
    for word in 0..(length / 16) as u8 {
        code.extend(pextrw(field.source, word));
        code.extend(pinsrw(field.dest, (index / 16) as u8 + word));
    }
    code.push(0x58);
    Some(code)
}

/// Patches the `INSERTQ` at `address`, which decoded as `field`.
///
/// # Safety
/// `address` must be the start of that instruction in this process's code.
pub unsafe fn patch_insertq(address: usize, field: &Field) -> Option<String> {
    let body = insertq_body(field)?;
    let old = read_code(address, field.bytes as usize)?;
    // SAFETY: the trampoline is our own; it ends in a jump to the instruction after the `INSERTQ`.
    let trampoline = unsafe { emit(address, &body, address + old.len())? };
    let mut new = vec![0xE9];
    new.extend_from_slice(&rel32(address + 5, trampoline)?);
    new.resize(old.len(), 0xCC);
    // SAFETY: as the caller promises.
    unsafe { replace(address, &old, &new) }
        .then(|| format!("patched to a jump to a trampoline at {trampoline:#x}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cpu_compat::{PATCH_AFTER, hits_at, install};

    /// Whether this processor runs the instruction itself, so that nothing faults to be patched.
    fn native(leaf: u32, register: fn(core::arch::x86_64::CpuidResult) -> u32, bit: u32) -> bool {
        let result = core::arch::x86_64::__cpuid(leaf);
        register(result) >> bit & 1 == 1
    }
    fn native_mwaitx() -> bool {
        native(0x8000_0001, |r| r.ecx, 29)
    }
    fn native_sse4a() -> bool {
        native(0x8000_0001, |r| r.ecx, 6)
    }
    fn native_clzero() -> bool {
        native(0x8000_0008, |r| r.ebx, 0)
    }

    const NOP10: [u8; 10] = [0x66, 0x2E, 0x0F, 0x1F, 0x84, 0, 0, 0, 0, 0];

    fn code_at(offset: usize, code: &[u8]) -> usize {
        // SAFETY: fresh memory of our own, written before it is run.
        unsafe {
            let base = VirtualAlloc(
                std::ptr::null(),
                CHUNK,
                MEM_COMMIT | MEM_RESERVE,
                PAGE_EXECUTE_READWRITE,
            ) as usize;
            assert_ne!(base, 0);
            std::ptr::copy_nonoverlapping(code.as_ptr(), (base + offset) as *mut u8, code.len());
            base
        }
    }

    fn bytes_at(address: usize, length: usize) -> Vec<u8> {
        read_code(address, length).unwrap()
    }

    /// `fn(n) -> n` that runs `monitorx` at offset 13 and `mwaitx` at offset 23 of its body, n times.
    fn wait_loop() -> Vec<u8> {
        vec![
            0x49, 0x89, 0xC8, 0x45, 0x31, 0xC9, 0x48, 0x89, 0xE0, 0x31, 0xC9, 0x31, 0xD2, 0x0F,
            0x01, 0xFA, 0xB9, 0x02, 0, 0, 0, 0x31, 0xC0, 0x0F, 0x01, 0xFB, 0x49, 0x83, 0xC1, 0x01,
            0x4D, 0x39, 0xC1, 0x72, 0xE3, 0x4C, 0x89, 0xC8, 0xC3,
        ]
    }

    /// Where the body starts, so that its `monitorx` straddles an 8-byte unit as it does in the title.
    const WAIT_START: usize = 26;

    fn run_wait(base: usize, times: u64) -> u64 {
        // SAFETY: `wait_loop` is a complete function with this signature.
        let function: extern "win64" fn(u64) -> u64 =
            unsafe { std::mem::transmute(base + WAIT_START) };
        function(times)
    }

    #[test]
    fn a_wait_loop_patched_in_place_runs_without_faulting() {
        let base = code_at(WAIT_START, &wait_loop());
        let (monitor, wait) = (base + WAIT_START + 13, base + WAIT_START + 23);
        assert_eq!(monitor % 16, 7, "the monitorx straddles two 8-byte units");
        // SAFETY: both are the instructions the loop was built with.
        unsafe {
            assert!(patch_wait(monitor, Emulated::Monitorx).is_some());
            assert!(patch_wait(wait, Emulated::Mwaitx).is_some());
            assert!(
                patch_wait(wait, Emulated::Mwaitx).is_none(),
                "the bytes are not those of a mwaitx any more"
            );
        }
        assert_eq!(bytes_at(monitor, 3), [0x0F, 0x1F, 0x00]);
        assert_eq!(bytes_at(wait, 3), [0xF3, 0x90, 0x90]);
        assert_eq!(run_wait(base, 100_000), 100_000);
        assert_eq!((hits_at(monitor as u64), hits_at(wait as u64)), (0, 0));
    }

    #[test]
    fn a_wait_loop_patches_itself_after_a_few_faults_and_then_stops_faulting() {
        install();
        let base = code_at(WAIT_START, &wait_loop());
        let (monitor, wait) = (base + WAIT_START + 13, base + WAIT_START + 23);
        assert_eq!(run_wait(base, 50_000), 50_000);
        if native_mwaitx() || !enabled() {
            return;
        }
        assert_eq!(hits_at(monitor as u64), PATCH_AFTER);
        assert_eq!(hits_at(wait as u64), PATCH_AFTER);
        assert_eq!(bytes_at(monitor, 3), [0x0F, 0x1F, 0x00]);
        assert_eq!(bytes_at(wait, 3), [0xF3, 0x90, 0x90]);
        assert_eq!(run_wait(base, 200_000), 200_000);
        assert_eq!(
            hits_at(wait as u64),
            PATCH_AFTER,
            "no exception after the patch"
        );
    }

    /// `fn(buffer, lines)`: clears `lines` lines in a loop at offset 16, then returns; a padding NOP follows the
    /// loop, as before the next aligned loop in the title.
    fn clzero_loop() -> Vec<u8> {
        let mut code = vec![
            0x48, 0x89, 0xC8, 0x48, 0xC1, 0xE2, 0x06, 0x48, 0x01, 0xCA, 0x66, 0x0F, 0x1F, 0x44, 0,
            0,
        ];
        code.extend_from_slice(&[
            0x0F, 0x01, 0xFC, 0x48, 0x83, 0xC0, 0x40, 0x48, 0x39, 0xD0, 0x72, 0xF4,
        ]);
        code.extend_from_slice(&[0x48, 0x89, 0xD0, 0x48, 0x81, 0xC2, 0x80, 0x03, 0, 0]);
        code.extend_from_slice(&NOP10);
        code.push(0xC3);
        code
    }

    #[repr(align(64))]
    struct Lines([u8; 512]);

    fn run_clzero(base: usize, lines: u64) -> Lines {
        let mut buffer = Lines([0xAB; 512]);
        // SAFETY: `clzero_loop` is a complete function with this signature.
        let function: extern "win64" fn(*mut u8, u64) = unsafe { std::mem::transmute(base) };
        function(buffer.0.as_mut_ptr(), lines);
        buffer
    }

    fn check_cleared(buffer: &Lines, lines: usize) {
        assert!(buffer.0[..lines * 64].iter().all(|&b| b == 0));
        assert!(buffer.0[lines * 64..].iter().all(|&b| b == 0xAB));
    }

    #[test]
    fn a_clzero_loop_patched_through_a_cave_clears_the_same_lines() {
        let base = code_at(0, &clzero_loop());
        let site = base + 16;
        // SAFETY: the instruction the loop was built with.
        let text = unsafe { patch_clzero(site) }.expect("a cave is near");
        assert!(text.contains("cave"));
        assert_eq!(bytes_at(site, 3)[0], 0xEB);
        assert_eq!(
            bytes_at(site + 3, 4),
            [0x48, 0x83, 0xC0, 0x40],
            "what follows is untouched"
        );
        assert_eq!(
            bytes_at(base + 38, 2),
            [0xEB, 0x08],
            "falling through the pad skips it"
        );
        for lines in [1, 3, 7] {
            check_cleared(&run_clzero(base, lines), lines as usize);
        }
        assert_eq!(hits_at(site as u64), 0);
    }

    #[test]
    fn a_clzero_loop_patches_itself_after_a_few_faults() {
        install();
        let base = code_at(0, &clzero_loop());
        let site = base + 16;
        for _ in 0..30 {
            check_cleared(&run_clzero(base, 3), 3);
        }
        if native_clzero() || !enabled() {
            return;
        }
        assert_eq!(hits_at(site as u64), PATCH_AFTER);
        assert_eq!(bytes_at(site, 3)[0], 0xEB);
        check_cleared(&run_clzero(base, 6), 6);
        assert_eq!(hits_at(site as u64), PATCH_AFTER);
    }

    #[test]
    fn the_clzero_trampoline_keeps_rax_and_the_flags() {
        // fn(results, line): rax = line, stc, the trampoline body, then rax and the flags into results.
        let mut code = vec![0x48, 0x89, 0xD0, 0xF9];
        code.extend(clzero_body());
        code.extend_from_slice(&[
            0x48, 0x89, 0x01, 0x9C, 0x41, 0x5A, 0x4C, 0x89, 0x51, 0x08, 0xC3,
        ]);
        let base = code_at(0, &code);
        let mut line = Lines([0xAB; 512]);
        let mut results = [0u64; 2];
        // SAFETY: a complete function with this signature.
        let function: extern "win64" fn(*mut u64, *mut u8) = unsafe { std::mem::transmute(base) };
        let target = line.0.as_mut_ptr().wrapping_add(70);
        function(results.as_mut_ptr(), target);
        assert!(line.0[..64].iter().all(|&b| b == 0xAB));
        assert!(line.0[64..128].iter().all(|&b| b == 0));
        assert!(line.0[128..].iter().all(|&b| b == 0xAB));
        assert_eq!(results[0], target as u64);
        assert_eq!(results[1] & 1, 1, "the carry flag survived");
    }

    fn insertq_function(length: u8, index: u8) -> Vec<u8> {
        let mut code = vec![
            0x66, 0x48, 0x0F, 0x6E, 0xC1, 0x66, 0x48, 0x0F, 0x6E, 0xCA, 0x66, 0x49, 0x0F, 0x6E,
            0xD0, 0x66, 0x0F, 0x6C, 0xC2, 0x48, 0xB8, 0xEF, 0xCD, 0xAB, 0x89, 0x67, 0x45, 0x23,
            0x01, 0xF9,
        ];
        code.extend_from_slice(&[0xF2, 0x0F, 0x78, 0xC1, length, index]);
        code.extend_from_slice(&[
            0x41, 0x0F, 0x11, 0x01, 0x49, 0x89, 0x41, 0x10, 0x9C, 0x41, 0x5A, 0x4D, 0x89, 0x51,
            0x18, 0xC3,
        ]);
        code
    }

    /// The result's four words: the two halves of xmm0, rax and the flags.
    fn run_insertq(base: usize, low: u64, source: u64, high: u64) -> [u64; 4] {
        let mut out = [0u64; 4];
        // SAFETY: a complete function with this signature.
        let function: extern "win64" fn(u64, u64, u64, *mut u64) =
            unsafe { std::mem::transmute(base) };
        function(low, source, high, out.as_mut_ptr());
        out
    }

    #[test]
    fn a_patched_insertq_gives_what_the_instruction_gives() {
        let (low, source, high) = (
            0x1122_3344_5566_7788u64,
            0xFFEE_DDCC_BBAA_9900u64,
            0xA5A5_5A5A_0F0F_F0F0u64,
        );
        for (length, index) in [
            (16u8, 16u8),
            (16, 0),
            (16, 48),
            (32, 0),
            (32, 16),
            (48, 0),
            (0, 0),
            (32, 32),
        ] {
            let base = code_at(2, &insertq_function(length, index)) + 2;
            let site = base + 30;
            let bytes: [u8; 7] = bytes_at(site, 7).try_into().unwrap();
            let field = Field::decode(bytes).unwrap();
            // SAFETY: the instruction the function was built with.
            let text = unsafe { patch_insertq(site, &field) };
            assert!(text.is_some(), "length {length} index {index}");
            assert_eq!(bytes_at(site, 1), [0xE9]);
            let out = run_insertq(base, low, source, high);
            assert_eq!(
                out[0],
                field.apply(low, source, 0),
                "length {length} index {index}"
            );
            assert_eq!(out[1], high, "the upper half is kept");
            assert_eq!(out[2], 0x0123_4567_89AB_CDEF, "rax is kept");
            assert_eq!(out[3] & 1, 1, "the carry flag is kept");
            assert_eq!(hits_at(site as u64), 0);
        }
    }

    #[test]
    fn an_insertq_loop_patches_itself_after_a_few_faults() {
        install();
        let base = code_at(2, &insertq_function(16, 16)) + 2;
        let site = base + 30;
        let expected =
            crate::cpu_compat::insert(0x1122_3344_5566_7788, 0xFFEE_DDCC_BBAA_9900, 16, 16);
        for _ in 0..20 {
            let out = run_insertq(base, 0x1122_3344_5566_7788, 0xFFEE_DDCC_BBAA_9900, 7);
            assert_eq!(
                (out[0], out[1], out[2]),
                (expected, 7, 0x0123_4567_89AB_CDEF)
            );
        }
        if native_sse4a() || !enabled() {
            return;
        }
        assert_eq!(hits_at(site as u64), PATCH_AFTER);
        assert_eq!(bytes_at(site, 1), [0xE9]);
    }

    #[test]
    fn threads_running_a_site_while_it_is_patched_all_get_the_right_answers() {
        install();
        let wait = code_at(WAIT_START, &wait_loop());
        let clear = code_at(0, &clzero_loop());
        let insert = code_at(2, &insertq_function(16, 16)) + 2;
        let gate = std::sync::Barrier::new(8);
        std::thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| {
                    gate.wait();
                    for _ in 0..200 {
                        assert_eq!(run_wait(wait, 20), 20);
                        check_cleared(&run_clzero(clear, 3), 3);
                        let out = run_insertq(insert, 0x1122_3344_5566_7788, 0xBBAA, 9);
                        assert_eq!((out[0], out[1]), (0x1122_3344_BBAA_7788, 9));
                    }
                });
            }
        });
        if !native_mwaitx() && enabled() {
            let site = (wait + WAIT_START + 23) as u64;
            let settled = hits_at(site);
            assert!(settled >= PATCH_AFTER);
            assert_eq!(run_wait(wait, 1000), 1000);
            assert_eq!(hits_at(site), settled, "no exception once patched");
        }
        if !native_clzero() && enabled() {
            assert_eq!(bytes_at(clear + 16, 3)[0], 0xEB);
        }
        if !native_sse4a() && enabled() {
            assert_eq!(bytes_at(insert + 30, 1), [0xE9]);
        }
    }

    #[test]
    fn an_insertq_that_cannot_be_done_exactly_in_sse2_is_left_emulated() {
        let field = |length, index, dest, source| Field {
            insert: true,
            dest,
            source,
            field: Some((length, index)),
            bytes: 6,
        };
        assert!(
            insertq_body(&field(8, 8, 0, 1)).is_none(),
            "not whole words"
        );
        assert!(insertq_body(&field(16, 24, 0, 1)).is_none());
        assert!(
            insertq_body(&field(32, 48, 0, 1)).is_none(),
            "beyond bit 64"
        );
        assert!(
            insertq_body(&field(16, 16, 3, 3)).is_none(),
            "same register"
        );
        let register_form = Field {
            field: None,
            ..field(16, 16, 0, 1)
        };
        assert!(insertq_body(&register_form).is_none());
        let extrq = Field {
            insert: false,
            ..field(16, 16, 0, 0)
        };
        assert!(insertq_body(&extrq).is_none());
    }

    #[test]
    fn insertq_uses_rex_for_the_high_registers() {
        let field = Field {
            insert: true,
            dest: 9,
            source: 10,
            field: Some((16, 16)),
            bytes: 7,
        };
        assert_eq!(
            insertq_body(&field).unwrap(),
            [
                0x50, 0x66, 0x41, 0x0F, 0xC5, 0xC2, 0x00, 0x66, 0x44, 0x0F, 0xC4, 0xC8, 0x01, 0x58
            ]
        );
        let whole = Field {
            field: Some((0, 0)),
            ..field
        };
        assert_eq!(
            insertq_body(&whole).unwrap(),
            [0xF2, 0x45, 0x0F, 0x10, 0xCA]
        );
    }

    #[test]
    fn a_pad_is_only_taken_when_it_ends_on_a_16_byte_boundary_and_is_a_whole_nop() {
        let site = 0x1000usize;
        let origin = site - 129;
        let mut window = vec![0xCCu8; 129 + 128 + 10];
        let put = |window: &mut Vec<u8>, at: usize, pattern: &[u8]| {
            window[at - origin..at - origin + pattern.len()].copy_from_slice(pattern)
        };
        put(&mut window, 0x1010 - 10, &NOP10);
        assert_eq!(find_cave(&window, site), Some((6, 10)));
        window.fill(0xCC);
        put(&mut window, 0x1011 - 10, &NOP10);
        assert_eq!(find_cave(&window, site), None, "ends off the boundary");
        window.fill(0xCC);
        put(&mut window, 0x1010 - 11, &[0x66]);
        put(&mut window, 0x1010 - 10, &NOP10);
        assert_eq!(find_cave(&window, site), None, "the tail of a longer NOP");
    }
}
