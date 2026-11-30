//! The other views of the pages a range is mapped from, as `xmem::aliases` reports them.
#![cfg(windows)]
#![allow(unsafe_code)]

use std::ffi::c_void;

use shims::xmem::aliases;

const PAGE: usize = 64 * 1024;

type Reserve = unsafe extern "win64" fn(*mut c_void, usize, u32, u64, u32) -> *mut c_void;
type Allocate = unsafe extern "win64" fn(usize, *mut usize, *mut usize) -> i32;
type Map = unsafe extern "win64" fn(*mut c_void, usize, *const usize) -> i32;

fn shim<T: Copy>(name: &str) -> T {
    let address = shims::builtin()
        .into_iter()
        .find(|s| s.name == name)
        .unwrap_or_else(|| panic!("{name} registered"))
        .address;
    assert_eq!(std::mem::size_of::<T>(), std::mem::size_of::<usize>());
    // SAFETY: `T` is the function pointer type matching the shim's measured shape.
    unsafe { std::mem::transmute_copy(&address) }
}

struct Pages {
    reserve: Reserve,
    map: Map,
    pages: [usize; 4],
}

fn setup() -> Pages {
    let allocate: Allocate = shim("XMemAllocatePhysicalPages");
    let mut count = 4usize;
    let mut pages = [0usize; 4];
    // SAFETY: the shape the executable uses; every pointer is valid.
    assert_eq!(
        unsafe { allocate(0x280, &mut count, pages.as_mut_ptr()) },
        1
    );
    Pages {
        reserve: shim("XMemVirtualAlloc"),
        map: shim("XMemMapPhysicalPages"),
        pages,
    }
}

impl Pages {
    fn view(&self, pages: &[usize]) -> usize {
        // SAFETY: the shapes the executable uses; every pointer is valid.
        unsafe {
            let at =
                (self.reserve)(std::ptr::null_mut(), 4 * PAGE, 0x2040_2000, 0x23, 0x2004) as usize;
            assert!(at != 0);
            self.map_at(at, pages);
            at
        }
    }

    fn map_at(&self, at: usize, pages: &[usize]) {
        for (i, page) in pages.iter().enumerate() {
            if *page != 0 {
                // SAFETY: one page into a reservation of four.
                assert_eq!(
                    unsafe { (self.map)((at + i * PAGE) as *mut c_void, 1, page) },
                    1
                );
            }
        }
    }
}

#[test]
fn a_range_with_no_other_view_has_no_aliases() {
    let p = setup();
    let only = p.view(&p.pages);
    assert!(aliases(only, 4 * PAGE).is_empty());
    assert!(aliases(only, 0).is_empty());
    assert!(aliases(0x10, 100).is_empty());
}

#[test]
fn a_view_in_the_same_order_is_one_run_and_offsets_inside_a_page_carry_over() {
    let p = setup();
    let cpu = p.view(&p.pages);
    let gpu = p.view(&p.pages);
    assert_eq!(aliases(cpu, 4 * PAGE), [(gpu, 4 * PAGE)]);
    assert_eq!(
        aliases(cpu + 100, 2 * PAGE),
        [(gpu + 100, 2 * PAGE)],
        "the run starts and ends where the range does"
    );
}

fn pages_covered(runs: &[(usize, usize)]) -> Vec<usize> {
    let mut pages: Vec<usize> = runs
        .iter()
        .flat_map(|&(at, len)| (at..at + len).step_by(PAGE))
        .collect();
    pages.sort_unstable();
    pages
}

#[test]
fn a_view_with_some_of_the_pages_or_another_order_still_gets_the_pages_it_holds() {
    let p = setup();
    let cpu = p.view(&p.pages);
    let [a, b, c, d] = p.pages;
    let partial = p.view(&[0, b, 0, d]);
    let swapped = p.view(&[c, a, b, 0]);
    let mut expected = vec![
        partial + PAGE,
        partial + 3 * PAGE,
        swapped,
        swapped + PAGE,
        swapped + 2 * PAGE,
    ];
    expected.sort_unstable();
    assert_eq!(pages_covered(&aliases(cpu, 4 * PAGE)), expected);
}

#[test]
fn a_page_mapped_after_an_earlier_lookup_shows_in_the_next_one() {
    let p = setup();
    let cpu = p.view(&p.pages);
    assert!(aliases(cpu, 4 * PAGE).is_empty());
    let late = p.view(&[0, 0, 0, 0]);
    assert!(aliases(cpu, 4 * PAGE).is_empty());
    p.map_at(late, &[p.pages[0], 0, p.pages[2]]);
    assert_eq!(
        pages_covered(&aliases(cpu, 4 * PAGE)),
        [late, late + 2 * PAGE]
    );
    assert!(
        aliases(cpu + PAGE, PAGE).is_empty(),
        "a range whose pages have no other view has none"
    );
}
