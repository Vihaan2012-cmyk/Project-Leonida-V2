//! `XMemAlloc` and `XMemFree` against a title that exports many names: finding the hook table must not cost a
//! walk of the export directory per call.
#![cfg(windows)]
#![allow(unsafe_code)]

mod common;

use std::ffi::c_void;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

use common::{shim, without_hooks};
use shims::loader::set_main_module;

type Alloc = unsafe extern "win64" fn(usize, u64) -> *mut c_void;
type Free = unsafe extern "win64" fn(*mut c_void, u64);

static ALLOCS: AtomicUsize = AtomicUsize::new(0);
static FREES: AtomicUsize = AtomicUsize::new(0);

extern "win64" fn alloc_hook(_size: usize, _attributes: u64) -> *mut c_void {
    ALLOCS.fetch_add(1, Ordering::Relaxed);
    0x1234_0000 as *mut c_void
}

extern "win64" fn free_hook(_address: *mut c_void, _attributes: u64) {
    FREES.fetch_add(1, Ordering::Relaxed);
}

fn put16(image: &mut [u8], at: usize, value: u16) {
    image[at..at + 2].copy_from_slice(&value.to_le_bytes());
}

fn put32(image: &mut [u8], at: usize, value: u32) {
    image[at..at + 4].copy_from_slice(&value.to_le_bytes());
}

const NAMES: usize = 6000;
const TABLE_RVA: usize = 0x400;

/// A PE32+ image with `NAMES` exports; the hook table's export is the last of them, as a linear walk finds it
/// last.
fn image_with_many_exports(hooks: [usize; 2]) -> usize {
    let (functions, names, ordinals) = (0x2000usize, 0x2000 + 4 * NAMES, 0x2000 + 8 * NAMES);
    let strings = ordinals + 2 * NAMES;
    let size = strings + 40 * NAMES;
    let mut image = vec![0u8; size.next_multiple_of(0x1000)];
    put16(&mut image, 0, 0x5A4D);
    put32(&mut image, 0x3C, 0x80);
    put32(&mut image, 0x80, 0x0000_4550);
    put16(&mut image, 0x84, 0x8664);
    put16(&mut image, 0x94, 0xF0);
    put16(&mut image, 0x98, 0x20B);
    let total = image.len() as u32;
    put32(&mut image, 0x98 + 56, total);
    put32(&mut image, 0x98 + 108, 16);
    put32(&mut image, 0x98 + 112, 0x1000);
    put32(&mut image, 0x98 + 116, 0x100);
    put32(&mut image, 0x1000 + 20, NAMES as u32);
    put32(&mut image, 0x1000 + 24, NAMES as u32);
    put32(&mut image, 0x1000 + 28, functions as u32);
    put32(&mut image, 0x1000 + 32, names as u32);
    put32(&mut image, 0x1000 + 36, ordinals as u32);
    let mut at = strings;
    for index in 0..NAMES {
        let name = if index == NAMES - 1 {
            shims::xmem::EXPORT_NAME.to_string()
        } else {
            format!("__XMemAllocationHooks{index}__")
        };
        image[at..at + name.len()].copy_from_slice(name.as_bytes());
        put32(&mut image, names + 4 * index, at as u32);
        put16(&mut image, ordinals + 2 * index, index as u16);
        put32(
            &mut image,
            functions + 4 * index,
            TABLE_RVA as u32 + 0x10 * index as u32 + 0x800,
        );
        at += name.len() + 1;
    }
    put32(&mut image, functions + 4 * (NAMES - 1), TABLE_RVA as u32);
    for (k, hook) in hooks.into_iter().enumerate() {
        let at = TABLE_RVA + 8 * k;
        image[at..at + 8].copy_from_slice(&(hook as u64).to_le_bytes());
    }
    Box::leak(image.into_boxed_slice()).as_ptr() as usize
}

#[test]
fn the_hook_lookup_does_not_walk_the_exports_per_call() {
    let _lock = without_hooks();
    let base = image_with_many_exports([
        alloc_hook as *const () as usize,
        free_hook as *const () as usize,
    ]);
    set_main_module(base);
    let alloc: Alloc = shim("XMemAlloc");
    let free: Free = shim("XMemFree");
    let calls = 20_000;
    let start = Instant::now();
    for _ in 0..calls {
        // SAFETY: the hooks touch no memory.
        unsafe {
            let got = alloc(0x1000, 0xf081_4000);
            free(got, 0xf081_4000);
        }
    }
    let each = start.elapsed().as_nanos() / (2 * calls);
    println!("XMemAlloc/XMemFree through the hook with {NAMES} exports: {each} ns per call");
    assert_eq!(ALLOCS.load(Ordering::Relaxed), calls as usize);
    assert_eq!(FREES.load(Ordering::Relaxed), calls as usize);
    assert!(each < 2_000, "{each} ns per call");

    set_main_module(0);
    let start = Instant::now();
    // SAFETY: with no title the default allocation runs.
    unsafe {
        let got = alloc(0x1000, 0xf081_4000);
        free(got, 0xf081_4000);
    }
    println!("no title: {} ns for one pair", start.elapsed().as_nanos());
    assert_eq!(ALLOCS.load(Ordering::Relaxed), calls as usize);
}
