use std::ffi::c_void;
use std::sync::Arc;

use super::*;
use crate::com::{Guid, iid};
use crate::device::{Integration, create_device};

type Ptr = *mut c_void;
type ModeListFn = unsafe extern "win64" fn(Ptr, u32, u32, *mut u32, *mut u8) -> u32;
type OutParamFn = unsafe extern "win64" fn(Ptr, *mut Ptr) -> u32;
type EnumOutputsFn = unsafe extern "win64" fn(Ptr, u32, *mut Ptr) -> u32;

fn slot<F: Copy>(object: Ptr, index: usize) -> F {
    assert_eq!(std::mem::size_of::<F>(), std::mem::size_of::<usize>());
    // SAFETY: a COM object's first word is its vtable and `index` is a slot of this layer's tables.
    unsafe {
        let address = *(*(object as *const *const usize)).add(index);
        std::mem::transmute_copy::<usize, F>(&address)
    }
}

fn guid_bytes(g: &Guid) -> [u8; 16] {
    // SAFETY: `Guid` is 16 plain bytes.
    unsafe { std::mem::transmute::<Guid, [u8; 16]>(*g) }
}

fn release_object(object: Ptr) -> u32 {
    let f: unsafe extern "win64" fn(Ptr) -> u32 = slot(object, 2);
    // SAFETY: a live object with a reference to give up.
    unsafe { f(object) }
}

fn query(object: Ptr, wanted: &Guid) -> (u32, Ptr) {
    let f: unsafe extern "win64" fn(Ptr, *const u8, *mut Ptr) -> u32 = slot(object, 0);
    let id = guid_bytes(wanted);
    let mut out = std::ptr::null_mut();
    // SAFETY: valid pointers for each argument.
    let result = unsafe { f(object, id.as_ptr(), &mut out) };
    (result, out)
}

fn device_with(display: Arc<dyn DisplaySource>) -> Ptr {
    let integration = Integration {
        display,
        ..Default::default()
    };
    let params = [0u32; 24];
    let unknown_iid = [7u8; 16];
    let mut device = std::ptr::null_mut();
    // SAFETY: valid pointers for each argument.
    let result = unsafe {
        create_device(
            params.as_ptr(),
            unknown_iid.as_ptr(),
            &mut device,
            integration,
        )
    };
    assert_eq!(result, S_OK);
    device
}

fn topology(width: u32, height: u32, millihz: u32) -> DisplayTopology {
    DisplayTopology {
        adapter: AdapterDesc {
            name: "Test adapter".into(),
            vendor_id: 0x10de,
            device_id: 0x2684,
            dedicated_video_memory: 24 << 30,
        },
        outputs: vec![OutputDesc {
            name: "Test output".into(),
            width,
            height,
            refresh_millihz: millihz,
            hdr: false,
        }],
    }
}

struct Host(DisplayTopology, Vec<HostMode>);

impl DisplaySource for Host {
    fn topology(&self) -> DisplayTopology {
        self.0.clone()
    }

    fn modes(&self, index: usize) -> Vec<DisplayMode> {
        modes_for(&self.0.outputs[index], &self.1)
    }
}

fn host(w: u32, h: u32, hz: u32) -> HostMode {
    HostMode {
        width: w,
        height: h,
        hz,
    }
}

fn entry(bytes: &[u8], i: usize) -> [u32; 8] {
    let mut words = [0u32; 8];
    for (w, chunk) in words
        .iter_mut()
        .zip(bytes[i * 32..(i + 1) * 32].chunks_exact(4))
    {
        *w = u32::from_le_bytes(chunk.try_into().unwrap());
    }
    words
}

fn first_output(dxgi: Ptr) -> (Ptr, Ptr) {
    let get_adapter: OutParamFn = slot(dxgi, 7);
    let mut adapter = std::ptr::null_mut();
    // SAFETY: a DXGI device and a writable out parameter.
    assert_eq!(unsafe { get_adapter(dxgi, &mut adapter) }, S_OK);
    let enum_outputs: EnumOutputsFn = slot(adapter, 7);
    let mut output = std::ptr::null_mut();
    // SAFETY: a DXGI adapter and a writable out parameter.
    assert_eq!(unsafe { enum_outputs(adapter, 0, &mut output) }, S_OK);
    (adapter, output)
}

#[test]
fn the_title_walk_from_the_device_to_the_mode_list_succeeds() {
    let display = Host(
        topology(3840, 2160, 60_000),
        vec![
            host(3840, 2160, 60),
            host(3840, 2160, 120),
            host(1920, 1080, 144),
        ],
    );
    let device = device_with(Arc::new(display));

    let (result, dxgi) = query(device, &iid::DXGI_DEVICE);
    assert_eq!(result, S_OK);
    assert!(!dxgi.is_null());

    let (adapter, output) = first_output(dxgi);
    let enum_outputs: EnumOutputsFn = slot(adapter, 7);
    let mut none = 1 as Ptr;
    // SAFETY: a DXGI adapter and a writable out parameter.
    assert_eq!(
        unsafe { enum_outputs(adapter, 1, &mut none) },
        DXGI_ERROR_NOT_FOUND
    );
    assert!(none.is_null());

    let modes: ModeListFn = slot(output, 21);
    let mut count = 0u32;
    // SAFETY: a DXGI output and a writable count.
    assert_eq!(
        unsafe { modes(output, 0, 0, &mut count, std::ptr::null_mut()) },
        S_OK
    );
    assert_eq!(count, 2);
    let mut buffer = vec![0u8; count as usize * 32];
    // SAFETY: the buffer holds `count` entries.
    assert_eq!(
        unsafe { modes(output, 0, 0, &mut count, buffer.as_mut_ptr()) },
        S_OK
    );
    assert_eq!(count, 2);
    let found: Vec<u32> = (0..2).map(|i| entry(&buffer, i)[2]).collect();
    assert_eq!(found, vec![60, 120]);
    let second = entry(&buffer, 1);
    assert_eq!(&second[..2], &[3840, 2160]);
    assert_eq!(second[3], 1);
    assert_eq!(second[4], FORMAT_R8G8B8A8_UNORM);

    for object in [output, adapter, dxgi, device] {
        assert_eq!(release_object(object), 0);
    }
}

#[test]
fn a_short_buffer_gets_more_data_and_the_entries_that_fit() {
    let display = Host(
        topology(1920, 1080, 60_000),
        vec![host(1920, 1080, 60), host(1920, 1080, 120)],
    );
    let output = new_output(Arc::new(display), 0);
    let modes: ModeListFn = slot(output, 21);
    let mut count = 1u32;
    let mut buffer = vec![0u8; 32];
    // SAFETY: the buffer holds one entry.
    let result = unsafe { modes(output, 87, 0, &mut count, buffer.as_mut_ptr()) };
    assert_eq!(result, DXGI_ERROR_MORE_DATA);
    assert_eq!(count, 1);
    assert_eq!(entry(&buffer, 0)[2], 60);
    assert_eq!(entry(&buffer, 0)[4], 87);
    release_object(output);
}

#[test]
fn the_adapter_describes_itself() {
    let adapter = new_adapter(Arc::new(Host(topology(1920, 1080, 60_000), Vec::new())));
    let get_desc: unsafe extern "win64" fn(Ptr, *mut u8) -> u32 = slot(adapter, 8);
    let mut desc = vec![0u8; ADAPTER_DESC_SIZE];
    // SAFETY: the buffer is a `DXGI_ADAPTER_DESC`.
    assert_eq!(unsafe { get_desc(adapter, desc.as_mut_ptr()) }, S_OK);
    let name: Vec<u16> = desc[..256]
        .chunks_exact(2)
        .map(|c| u16::from_le_bytes([c[0], c[1]]))
        .take_while(|u| *u != 0)
        .collect();
    assert_eq!(String::from_utf16(&name).unwrap(), "Test adapter");
    assert_eq!(
        u32::from_le_bytes(desc[256..260].try_into().unwrap()),
        0x10de
    );
    assert_eq!(
        u32::from_le_bytes(desc[260..264].try_into().unwrap()),
        0x2684
    );
    assert_eq!(
        u64::from_le_bytes(desc[272..280].try_into().unwrap()),
        24 << 30
    );
    release_object(adapter);
}

#[test]
fn dxgi_objects_answer_their_own_interfaces_and_refuse_others() {
    let dxgi = new_dxgi_device(Arc::new(FixedDisplay::default()));
    for wanted in [
        iid::UNKNOWN,
        iid::DXGI_OBJECT,
        iid::DXGI_DEVICE,
        iid::DXGI_DEVICE1,
    ] {
        let (result, again) = query(dxgi, &wanted);
        assert_eq!(result, S_OK);
        assert_eq!(again, dxgi);
        release_object(again);
    }
    let (result, none) = query(dxgi, &iid::DXGI_ADAPTER);
    assert_ne!(result, S_OK);
    assert!(none.is_null());
    let latency_set: unsafe extern "win64" fn(Ptr, u32) -> u32 = slot(dxgi, 12);
    let latency_get: unsafe extern "win64" fn(Ptr, *mut u32) -> u32 = slot(dxgi, 13);
    let mut latency = 0;
    // SAFETY: a DXGI device and a writable out parameter.
    unsafe {
        assert_eq!(latency_get(dxgi, &mut latency), S_OK);
        assert_eq!(latency, 3);
        assert_eq!(latency_set(dxgi, 1), S_OK);
        assert_eq!(latency_get(dxgi, &mut latency), S_OK);
        assert_eq!(latency, 1);
        assert_eq!(latency_set(dxgi, 0), E_INVALIDARG);
    }
    release_object(dxgi);
}

#[test]
fn the_default_device_has_a_display_at_sixty_hertz() {
    let device = device_with(Arc::new(FixedDisplay::default()));
    let (result, dxgi) = query(device, &iid::DXGI_DEVICE1);
    assert_eq!(result, S_OK);
    let (adapter, output) = first_output(dxgi);
    let modes: ModeListFn = slot(output, 21);
    let mut count = 0u32;
    let mut buffer = vec![0u8; 32];
    // SAFETY: a DXGI output, a writable count and room for one entry.
    unsafe {
        modes(output, 0, 0, &mut count, std::ptr::null_mut());
        assert_eq!(count, 1);
        assert_eq!(modes(output, 0, 0, &mut count, buffer.as_mut_ptr()), S_OK);
    }
    assert_eq!(entry(&buffer, 0)[2], 60);
    for object in [output, adapter, dxgi, device] {
        release_object(object);
    }
}

#[test]
fn modes_for_prefers_the_outputs_size_and_falls_back_to_any() {
    let output = topology(2560, 1440, 60_000).outputs.remove(0);
    let rates = |host: &[HostMode]| -> Vec<u32> {
        modes_for(&output, host)
            .iter()
            .map(|m| m.numerator)
            .collect()
    };
    let list = [
        host(2560, 1440, 144),
        host(2560, 1440, 60),
        host(2560, 1440, 144),
        host(1920, 1080, 240),
        host(2560, 1440, 0),
    ];
    assert_eq!(rates(&list), vec![60, 144]);
    assert_eq!(
        rates(&[host(1920, 1080, 120), host(1920, 1080, 60)]),
        vec![60, 120]
    );
    assert_eq!(rates(&[]), vec![60]);
    let sizes: Vec<(u32, u32)> = modes_for(&output, &list)
        .iter()
        .map(|m| (m.width, m.height))
        .collect();
    assert_eq!(sizes, vec![(2560, 1440); 2]);
}

#[test]
fn modes_for_keeps_the_highest_rates_when_the_list_is_long() {
    let output = topology(1920, 1080, 60_000).outputs.remove(0);
    let list: Vec<HostMode> = (1..=40).map(|hz| host(1920, 1080, hz)).collect();
    let modes = modes_for(&output, &list);
    assert_eq!(modes.len(), MAX_MODES);
    assert_eq!(modes.last().unwrap().numerator, 40);
}

#[test]
fn an_output_without_a_host_rate_uses_its_own() {
    let output = topology(1280, 720, 59_940).outputs.remove(0);
    assert_eq!(modes_for(&output, &[])[0].numerator, 60);
}

#[cfg(windows)]
#[test]
fn the_host_desktop_modes_are_well_formed() {
    let modes = host_modes();
    assert!(modes.iter().all(|m| m.hz > 0 && m.width > 0));
}
