//! `OMSetDepthBounds` on the console list (slot 70): the two floats arrive in the second and third argument
//! registers and are recorded as one command. No GPU needed.
#![cfg(windows)]
#![allow(unsafe_code)]

use std::ffi::c_void;

use xbox_d3d12::com::{Guid, iid};
use xbox_d3d12::create_default_device;
use xbox_d3d12::stream::Command;

type Ptr = *mut c_void;

unsafe fn slot<F: Copy>(object: Ptr, index: usize) -> F {
    // SAFETY: the object's first word is its vtable; the caller names the right signature.
    unsafe {
        let address = *(*(object as *const *const usize)).add(index);
        std::mem::transmute_copy::<usize, F>(&address)
    }
}

fn guid(g: &Guid) -> [u8; 16] {
    // SAFETY: `Guid` is 16 bytes of plain data.
    unsafe { std::mem::transmute::<Guid, [u8; 16]>(*g) }
}

#[test]
fn slot_70_records_the_bounds() {
    let params = [0u32; 24];
    let mut device = std::ptr::null_mut();
    // SAFETY: valid pointers for each argument.
    let result = unsafe { create_default_device(params.as_ptr(), [7u8; 16].as_ptr(), &mut device) };
    assert_eq!(result, 0);
    let (mut allocator, mut list) = (std::ptr::null_mut(), std::ptr::null_mut());
    // SAFETY: device slots 9 and 73, list slots 70 and 9, with the console call shapes.
    let stream = unsafe {
        let create_allocator: unsafe extern "win64" fn(Ptr, u32, *const u8, *mut Ptr) -> u32 =
            slot(device, 9);
        assert_eq!(
            create_allocator(
                device,
                0,
                guid(&iid::COMMAND_ALLOCATOR).as_ptr(),
                &mut allocator
            ),
            0
        );
        let create_list: unsafe extern "win64" fn(
            Ptr,
            *const u32,
            Ptr,
            Ptr,
            *const u8,
            *mut Ptr,
        ) -> u32 = slot(device, 73);
        let desc = [0u32; 4];
        assert_eq!(
            create_list(
                device,
                desc.as_ptr(),
                allocator,
                std::ptr::null_mut(),
                guid(&iid::GRAPHICS_COMMAND_LIST).as_ptr(),
                &mut list
            ),
            0
        );
        let bounds: unsafe extern "win64" fn(Ptr, f32, f32) = slot(list, 70);
        bounds(list, 0.25, 0.75);
        bounds(list, 0.0, 1.0);
        let close: unsafe extern "win64" fn(Ptr) -> u32 = slot(list, 9);
        assert_eq!(close(list), 0);
        xbox_d3d12::list::closed_stream(list).expect("a closed list")
    };
    let recorded: Vec<(f32, f32)> = stream
        .commands
        .iter()
        .filter_map(|c| match c {
            Command::SetDepthBounds(min, max) => Some((*min, *max)),
            _ => None,
        })
        .collect();
    assert_eq!(recorded, [(0.25, 0.75), (0.0, 1.0)]);
}
