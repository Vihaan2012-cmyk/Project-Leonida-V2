//! Instructions of the console's AMD Zen 2 CPU that a PC processor may lack, emulated when they fault.
//!
//! The first boot on an Intel CPU stopped on `CLZERO` (`0F 01 FC`) at rva 0x4e8aa70, in a loop that clears memory
//! a cache line at a time (`clzero; add rax,40h; cmp rax,r10; jb`). The other AMD-only instructions of the same
//! group are handled the same way should the title use them:
//!
//! - `CLZERO`: the 64-byte line holding the address in `rax` becomes zeros.
//! - `MONITORX` (`0F 01 FA`): arms nothing; `MWAITX` (`0F 01 FB`) then returns at once, as a spurious wake-up may.
//! - `RDPRU` (`0F 01 FD`): `ecx` 0 asks for MPERF and 1 for APERF; both are answered with the time stamp counter,
//!   which grows at a fixed rate as MPERF does. Any other `ecx` reads 0, as the instruction does for an
//!   unsupported register.
//!
//! The SSE4a field instructions, which Intel processors lack, fault the same way: a boot stopped on
//! `INSERTQ xmm0, xmm1, 16, 16` (`F2 0F 78 C1 10 10`) at rva 0x2e7ff1 once the start screen was passed. Both forms of
//! each work on the low 64 bits of an XMM register; the upper 64 bits, which the instructions leave undefined,
//! are kept:
//!
//! - `EXTRQ` (`66 0F 78 /0 ib ib`, `66 0F 79 /r`): the field `length` bits long at bit `index` moves to bit 0, the
//!   rest becomes zeros. The register form takes `length` from bits 5:0 of the second register and `index` from
//!   bits 13:8.
//! - `INSERTQ` (`F2 0F 78 /r ib ib`, `F2 0F 79 /r`): the low `length` bits of the second register replace the field
//!   at bit `index` of the first. The register form takes `length` from bits 69:64 and `index` from bits 77:72.
//!
//! A `length` of 0 means 64. A REX prefix between the mandatory prefix and `0F` selects `xmm8`-`xmm15`.
//!
//! Each emulated instruction costs an exception; the first one at each address is noted with its count so far.
//! A site that keeps faulting is patched in memory after `PATCH_AFTER` hits (see [`patch`]); `LEONIDA_CPU_PATCH=0`
//! keeps everything emulated.

use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use windows_sys::Win32::System::Diagnostics::Debug::{
    AddVectoredExceptionHandler, EXCEPTION_CONTINUE_SEARCH, EXCEPTION_POINTERS,
};

use crate::trace::{image_offset, note};

pub mod patch;

const ILLEGAL_INSTRUCTION: i32 = 0xC000_001Du32 as i32;
const EXCEPTION_CONTINUE_EXECUTION: i32 = -1;
const LINE: u64 = 64;
/// How many times a site is emulated before it is patched.
const PATCH_AFTER: u32 = 4;

/// What the faulting bytes are, if they are an instruction this module emulates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Emulated {
    Clzero,
    Monitorx,
    Mwaitx,
    Rdpru,
    Extrq,
    Insertq,
}

impl Emulated {
    pub fn decode(bytes: [u8; 3]) -> Option<Emulated> {
        match bytes {
            [0x0F, 0x01, 0xFC] => Some(Emulated::Clzero),
            [0x0F, 0x01, 0xFA] => Some(Emulated::Monitorx),
            [0x0F, 0x01, 0xFB] => Some(Emulated::Mwaitx),
            [0x0F, 0x01, 0xFD] => Some(Emulated::Rdpru),
            _ => None,
        }
    }

    pub const LENGTH: u64 = 3;
}

/// An SSE4a field instruction: `EXTRQ` or `INSERTQ`, with its registers, its field for the immediate forms, and
/// its length in bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Field {
    pub insert: bool,
    pub dest: usize,
    pub source: usize,
    /// `(length, index)` of an immediate form; a register form reads them from `source`.
    pub field: Option<(u32, u32)>,
    pub bytes: u64,
}

impl Field {
    pub fn decode(bytes: [u8; 7]) -> Option<Field> {
        let insert = match bytes[0] {
            0x66 => false,
            0xF2 => true,
            _ => return None,
        };
        let (rex, at) = if bytes[1] & 0xF0 == 0x40 {
            (bytes[1], 2)
        } else {
            (0, 1)
        };
        if bytes[at] != 0x0F {
            return None;
        }
        let immediate = match bytes[at + 1] {
            0x78 => true,
            0x79 => false,
            _ => return None,
        };
        let modrm = bytes[at + 2];
        if modrm >> 6 != 3 {
            return None;
        }
        let reg_field = (modrm >> 3) & 7;
        if !insert && immediate && reg_field != 0 {
            return None;
        }
        let reg = usize::from(reg_field) | if rex & 4 != 0 { 8 } else { 0 };
        let rm = usize::from(modrm & 7) | if rex & 1 != 0 { 8 } else { 0 };
        let (dest, source) = if !insert && immediate {
            (rm, rm)
        } else {
            (reg, rm)
        };
        let field = immediate.then(|| {
            (
                u32::from(bytes[at + 3] & 0x3F),
                u32::from(bytes[at + 4] & 0x3F),
            )
        });
        Some(Field {
            insert,
            dest,
            source,
            field,
            bytes: at as u64 + 3 + if immediate { 2 } else { 0 },
        })
    }

    /// The new low 64 bits of the destination, given the destination's low half and the source's two halves.
    pub fn apply(&self, dest: u64, source_low: u64, source_high: u64) -> u64 {
        match (self.insert, self.field) {
            (false, Some((length, index))) => extract(dest, length, index),
            (false, None) => extract(
                dest,
                (source_low & 0x3F) as u32,
                ((source_low >> 8) & 0x3F) as u32,
            ),
            (true, Some((length, index))) => insert(dest, source_low, length, index),
            (true, None) => insert(
                dest,
                source_low,
                (source_high & 0x3F) as u32,
                ((source_high >> 8) & 0x3F) as u32,
            ),
        }
    }
}

/// The mask of a field `length` bits long; 0 means 64.
fn field_mask(length: u32) -> u64 {
    if length == 0 || length >= 64 {
        u64::MAX
    } else {
        (1u64 << length) - 1
    }
}

/// `EXTRQ`: the field `length` bits long at bit `index` of `value`, at bit 0.
pub fn extract(value: u64, length: u32, index: u32) -> u64 {
    (value >> index) & field_mask(length)
}

/// `INSERTQ`: `dest` with the field `length` bits long at bit `index` replaced by the low bits of `source`.
pub fn insert(dest: u64, source: u64, length: u32, index: u32) -> u64 {
    let mask = field_mask(length);
    (dest & !(mask << index)) | ((source & mask) << index)
}

/// The start of the cache line `CLZERO` clears for the address in `rax`.
pub fn line_start(rax: u64) -> u64 {
    rax & !(LINE - 1)
}

/// `RDPRU`'s answer as `(edx, eax)` for register `ecx`, given the time stamp counter.
pub fn rdpru(ecx: u32, tsc: u64) -> (u32, u32) {
    match ecx {
        0 | 1 => ((tsc >> 32) as u32, tsc as u32),
        _ => (0, 0),
    }
}

static INSTALLED: AtomicBool = AtomicBool::new(false);
static EMULATED: AtomicU64 = AtomicU64::new(0);

/// One address that faulted: what is there, how often it faulted, and whether it has been patched.
struct Site {
    what: Emulated,
    hits: u32,
    patched: bool,
}
static SITES: Mutex<Option<HashMap<u64, Site>>> = Mutex::new(None);

/// What a fault at an address did to the site's record.
struct Visit {
    first: bool,
    patch_now: bool,
}

fn visit(rip: u64, what: Emulated) -> Visit {
    let mut sites = SITES.lock().unwrap_or_else(|e| e.into_inner());
    let site = sites
        .get_or_insert_with(HashMap::new)
        .entry(rip)
        .or_insert(Site {
            what,
            hits: 0,
            patched: false,
        });
    site.what = what;
    site.hits += 1;
    let patch_now = site.hits == PATCH_AFTER && !site.patched;
    // Marked before the bytes change: a thread whose fault is already on its way finds the new bytes and must
    // run them, and a failed patch leaves the old bytes, which decode as before.
    site.patched |= patch_now;
    Visit {
        first: site.hits == 1,
        patch_now,
    }
}

/// Whether the site at `rip` has been patched: a thread that faulted on the old bytes may find the new ones.
fn is_patched(rip: u64) -> bool {
    let sites = SITES.lock().unwrap_or_else(|e| e.into_inner());
    sites
        .as_ref()
        .and_then(|sites| sites.get(&rip))
        .is_some_and(|site| site.patched)
}

/// How many times the instruction at `address` has faulted.
pub fn hits_at(address: u64) -> u32 {
    let sites = SITES.lock().unwrap_or_else(|e| e.into_inner());
    sites
        .as_ref()
        .and_then(|sites| sites.get(&address))
        .map_or(0, |site| site.hits)
}

/// Patches the site, once, if it has been hit often enough, and notes it.
fn patch_site(rip: u64, what: Emulated, field: Option<&Field>) {
    if !patch::enabled() {
        return;
    }
    // SAFETY: `rip` is the start of the instruction that just faulted, which is `what`.
    let done = unsafe {
        match (what, field) {
            (Emulated::Clzero, _) => patch::patch_clzero(rip as usize),
            (Emulated::Monitorx | Emulated::Mwaitx, _) => patch::patch_wait(rip as usize, what),
            (Emulated::Insertq, Some(field)) => patch::patch_insertq(rip as usize, field),
            _ => None,
        }
    };
    match done {
        Some(text) => {
            note(format!(
                "{what:?} at {} {text}; it no longer faults",
                image_offset(rip as usize)
            ));
        }
        None => note(format!(
            "{what:?} at {} stays emulated: it cannot be patched exactly",
            image_offset(rip as usize)
        )),
    }
}

unsafe extern "system" fn handler(info: *mut EXCEPTION_POINTERS) -> i32 {
    // SAFETY: Windows passes valid exception and context records to a vectored handler.
    let (record, context) = unsafe { (&*(*info).ExceptionRecord, &mut *(*info).ContextRecord) };
    if record.ExceptionCode != ILLEGAL_INSTRUCTION {
        return EXCEPTION_CONTINUE_SEARCH;
    }
    let rip = context.Rip;
    // SAFETY: the faulting instruction's bytes were just fetched by the CPU, so they are readable.
    let bytes = unsafe { std::ptr::read_unaligned(rip as *const [u8; 3]) };
    let Some(what) = Emulated::decode(bytes) else {
        // SAFETY: as above; an SSE4a field instruction is at most seven bytes long.
        let longer = unsafe { std::ptr::read_unaligned(rip as *const [u8; 7]) };
        let Some(field) = Field::decode(longer) else {
            // A site patched while this thread was on its way here holds the new code now: run that.
            return if is_patched(rip) {
                EXCEPTION_CONTINUE_EXECUTION
            } else {
                EXCEPTION_CONTINUE_SEARCH
            };
        };
        // SAFETY: the context of a fault on x86-64 carries the XMM registers in its legacy save area.
        let xmm = unsafe { &mut context.Anonymous.FltSave.XmmRegisters };
        let (source_low, source_high) = (xmm[field.source].Low, xmm[field.source].High as u64);
        xmm[field.dest].Low = field.apply(xmm[field.dest].Low, source_low, source_high);
        context.Rip = rip + field.bytes;
        let count = EMULATED.fetch_add(1, Ordering::Relaxed) + 1;
        let what = if field.insert {
            Emulated::Insertq
        } else {
            Emulated::Extrq
        };
        let visit = visit(rip, what);
        if visit.first {
            note(format!(
                "{what:?} at {} is emulated (this CPU lacks it); {count} emulated so far",
                image_offset(rip as usize)
            ));
        }
        if visit.patch_now {
            patch_site(rip, what, Some(&field));
        }
        return EXCEPTION_CONTINUE_EXECUTION;
    };
    match what {
        Emulated::Clzero => {
            let start = line_start(context.Rax);
            // SAFETY: the title asked the CPU to clear this line, so it is its writable memory.
            unsafe { std::ptr::write_bytes(start as *mut u8, 0, LINE as usize) };
        }
        Emulated::Monitorx | Emulated::Mwaitx => std::hint::spin_loop(),
        Emulated::Extrq | Emulated::Insertq => return EXCEPTION_CONTINUE_SEARCH,
        Emulated::Rdpru => {
            // SAFETY: `rdtsc` is available on every x86-64 processor.
            let tsc = unsafe { core::arch::x86_64::_rdtsc() };
            let (edx, eax) = rdpru(context.Rcx as u32, tsc);
            context.Rdx = u64::from(edx);
            context.Rax = u64::from(eax);
        }
    }
    context.Rip = rip + Emulated::LENGTH;
    let count = EMULATED.fetch_add(1, Ordering::Relaxed) + 1;
    let visit = visit(rip, what);
    if visit.first {
        note(format!(
            "{what:?} at {} is emulated (this CPU lacks it); {count} emulated so far",
            image_offset(rip as usize)
        ));
    }
    if visit.patch_now {
        patch_site(rip, what, None);
    }
    EXCEPTION_CONTINUE_EXECUTION
}

/// Installs the emulation ahead of every other handler. Safe to call more than once.
pub fn install() {
    if INSTALLED.swap(true, Ordering::AcqRel) {
        return;
    }
    // SAFETY: registers a handler that only touches the faulting thread's context and the line it names.
    unsafe {
        AddVectoredExceptionHandler(1, Some(handler));
    }
}

/// How many instructions have been emulated.
pub fn emulated() -> u64 {
    EMULATED.load(Ordering::Relaxed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_amd_only_instructions_are_recognised_by_their_bytes() {
        assert_eq!(Emulated::decode([0x0F, 0x01, 0xFC]), Some(Emulated::Clzero));
        assert_eq!(
            Emulated::decode([0x0F, 0x01, 0xFA]),
            Some(Emulated::Monitorx)
        );
        assert_eq!(Emulated::decode([0x0F, 0x01, 0xFB]), Some(Emulated::Mwaitx));
        assert_eq!(Emulated::decode([0x0F, 0x01, 0xFD]), Some(Emulated::Rdpru));
        assert_eq!(
            Emulated::decode([0x0F, 0x01, 0xF9]),
            None,
            "rdtscp is not ours"
        );
    }

    #[test]
    fn clzero_clears_the_whole_line_holding_the_address() {
        assert_eq!(line_start(0x1000), 0x1000);
        assert_eq!(line_start(0x103f), 0x1000);
        assert_eq!(line_start(0x1040), 0x1040);
    }

    #[test]
    fn rdpru_answers_mperf_and_aperf_from_the_counter_and_zero_otherwise() {
        assert_eq!(rdpru(0, 0x1_2345_6789), (0x1, 0x2345_6789));
        assert_eq!(rdpru(1, 0x1_2345_6789), (0x1, 0x2345_6789));
        assert_eq!(rdpru(2, 0x1_2345_6789), (0, 0));
    }

    #[test]
    fn sse4a_field_instructions_are_decoded_with_their_registers_and_lengths() {
        let pad = |b: &[u8]| {
            let mut out = [0x90u8; 7];
            out[..b.len()].copy_from_slice(b);
            out
        };
        assert_eq!(
            Field::decode(pad(&[0xF2, 0x0F, 0x78, 0xC1, 0x10, 0x10])),
            Some(Field {
                insert: true,
                dest: 0,
                source: 1,
                field: Some((16, 16)),
                bytes: 6
            })
        );
        assert_eq!(
            Field::decode(pad(&[0xF2, 0x45, 0x0F, 0x79, 0xC1])),
            Some(Field {
                insert: true,
                dest: 8,
                source: 9,
                field: None,
                bytes: 5
            })
        );
        assert_eq!(
            Field::decode(pad(&[0x66, 0x0F, 0x78, 0xC2, 0x08, 0x04])),
            Some(Field {
                insert: false,
                dest: 2,
                source: 2,
                field: Some((8, 4)),
                bytes: 6
            })
        );
        assert_eq!(
            Field::decode(pad(&[0x66, 0x0F, 0x78, 0xCA, 0x08, 0x04])),
            None,
            "the immediate form of EXTRQ has 0 in its reg field"
        );
        assert_eq!(
            Field::decode(pad(&[0x66, 0x0F, 0x58, 0xC1])),
            None,
            "addpd is not ours"
        );
    }

    #[test]
    fn extract_and_insert_move_a_field_and_zero_length_means_64() {
        assert_eq!(extract(0x1234_5678, 8, 8), 0x56);
        assert_eq!(extract(0xFFFF_0000_0000_0001, 0, 0), 0xFFFF_0000_0000_0001);
        assert_eq!(insert(0xAAAA_AAAA, 0x1234, 16, 16), 0x1234_AAAA);
        assert_eq!(insert(0x1111, 0xFFFF_FFFF, 4, 60), 0xF000_0000_0000_1111);
        assert_eq!(insert(5, 9, 0, 0), 9);
    }

    /// Real SSE4a instructions run through the handler on a CPU that lacks them (on AMD they simply run).
    #[test]
    fn insertq_and_extrq_in_running_code_give_what_the_hardware_gives() {
        install();
        let inserted: u64;
        let extracted: u64;
        // SAFETY: the instructions only touch xmm0, xmm1 and xmm2, which the blocks declare they clobber.
        unsafe {
            core::arch::asm!(
                "movq xmm0, {a}",
                "movq xmm1, {b}",
                ".byte 0xf2, 0x0f, 0x78, 0xc1, 0x10, 0x10",
                "movq {r}, xmm0",
                a = in(reg) 0x1111_2222_3333_4444u64,
                b = in(reg) 0xABCDu64,
                r = out(reg) inserted,
                out("xmm0") _,
                out("xmm1") _,
            );
            core::arch::asm!(
                "movq xmm2, {a}",
                ".byte 0x66, 0x0f, 0x78, 0xc2, 0x08, 0x04",
                "movq {r}, xmm2",
                a = in(reg) 0x0000_0000_0000_0ab0u64,
                r = out(reg) extracted,
                out("xmm2") _,
            );
        }
        assert_eq!(inserted, 0x1111_2222_ABCD_4444);
        assert_eq!(extracted, 0xAB);
    }

    /// A real `CLZERO` run through the handler on a CPU that lacks it (on AMD it simply runs).
    #[test]
    fn a_clzero_in_running_code_clears_its_line() {
        install();
        #[repr(align(64))]
        struct Line([u8; 128]);
        let mut buffer = Line([0xAB; 128]);
        let target = buffer.0.as_mut_ptr().wrapping_add(70);
        // SAFETY: `clzero` clears the 64-byte line holding `rax`, which lies inside `buffer`.
        unsafe { core::arch::asm!(".byte 0x0f, 0x01, 0xfc", in("rax") target) };
        assert!(buffer.0[..64].iter().all(|&b| b == 0xAB));
        assert!(buffer.0[64..].iter().all(|&b| b == 0));
    }
}
