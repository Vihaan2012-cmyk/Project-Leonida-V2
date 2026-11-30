use crate::descriptor::format::dxgi;
use crate::memory::testing::{Region, TestGpu};
use crate::memory::{AddressSpace, Config, PAGE, SyncPolicy};
use crate::resource::desc::ResourceDesc;
use crate::resource::store::Resources;

fn each_gpu(body: impl Fn(&mut Resources)) {
    let gpus = TestGpu::open_all();
    if gpus.is_empty() {
        eprintln!("skipped: no GPU with sparse binding and host import");
    }
    for gpu in &gpus {
        let space = AddressSpace::new(
            gpu.handles.clone(),
            Config {
                base: 0,
                size: Some(1 << 34),
                chunk: 1 << 30,
            },
        )
        .unwrap();
        body(&mut Resources::new(space));
    }
}

fn texture() -> ResourceDesc {
    let mut desc = ResourceDesc::texture_2d(dxgi::R8G8B8A8_UNORM, 100, 60, 0);
    desc.depth_or_array_size = 2;
    desc
}

fn write_texels(desc: &ResourceDesc, region: &Region, seed: u32) -> Vec<Vec<u8>> {
    let info = desc.allocation_info().unwrap();
    let array = desc.array_layout().unwrap();
    // SAFETY: the region is ours and at least `info.size` bytes long.
    let memory =
        unsafe { std::slice::from_raw_parts_mut(region.address as *mut u8, info.size as usize) };
    let mut written = Vec::new();
    for slice in 0..desc.array_size() {
        for mip in 0..desc.mips() {
            let m = &array.slice.mips[mip as usize];
            let rows: Vec<u8> = (0..m.blocks_w * m.blocks_h * 4)
                .map(|i| (i * 3 + mip * 17 + slice * 29 + seed * 71) as u8)
                .collect();
            array.tile(slice, mip, &rows, memory).unwrap();
            written.push(rows);
        }
    }
    written
}

#[test]
fn a_texture_whose_bytes_did_not_change_is_not_made_again() {
    each_gpu(|resources| {
        let desc = texture();
        let size = desc.allocation_info().unwrap().size.next_multiple_of(PAGE);
        let region = Region::new(size + PAGE, false);
        resources
            .space_mut()
            .map_host(region.address, region.len, SyncPolicy::Always)
            .unwrap();
        write_texels(&desc, &region, 1);
        let id = resources.create_placed(region.address, &desc).unwrap();
        resources.ensure_image(id).unwrap();
        let over = [(region.address, region.address + size)];

        assert_eq!(resources.refresh_written_in(&over), 1, "no bytes seen yet");
        assert_eq!(resources.refresh_written_in(&over), 0, "the same bytes");
        let fresh = write_texels(&desc, &region, 2);
        // A texture read again waits a few submissions before the next read.
        resources.set_tick(100);
        assert_eq!(resources.refresh_written_in(&over), 1, "other bytes");
        let image = resources.get(id).unwrap().image.as_ref().unwrap();
        let handles = resources.space().handles().clone();
        let got = image.download(&handles, 0, 0, fresh[0].len()).unwrap();
        assert!(got == fresh[0]);
        resources.set_tick(200);
        assert_eq!(resources.refresh_written_in(&over), 0);
        resources.destroy(id).unwrap();
        resources
            .space_mut()
            .unmap(region.address, region.len)
            .unwrap();
        resources.space_mut().reclaim();
    });
}
