//! What every bindless slot holds before a texture or sampler is written there, and again before a reused slot
//! takes its next one: a 1x1 image of each view kind and number type, sampled and stored, and a plain sampler.
//!
//! The arrays are partially bound, and a shader that names a T# with no storage view (a texture made without
//! unordered access, a format that cannot be stored to, a descriptor this layer could not resolve) stored through
//! an element nothing was ever written to. The GPU faulted writing to address 0 as the world's first frame ran.

use ash::vk;
use shader_translate::images::{self, NUMBERS, Number, VIEWS, View};

use crate::descriptor::format::dxgi;
use crate::memory::Handles;
use crate::resource::desc::{ALLOW_UNORDERED_ACCESS, Dimension, ResourceDesc};
use crate::resource::image::GpuImage;

pub struct Fallback {
    images: Vec<GpuImage>,
    views: Vec<vk::ImageView>,
    sampled: [[vk::ImageView; 3]; 3],
    storage: [[vk::ImageView; 3]; 3],
    atomic: [vk::ImageView; 3],
    /// The 64-bit atomic views, where the device has 64-bit image atomics.
    wide: Option<[vk::ImageView; 3]>,
    pub sampler: vk::Sampler,
}

fn view_index(view: View) -> usize {
    match view {
        View::D2 => 0,
        View::D2Array => 1,
        View::D3 => 2,
    }
}

fn number_index(number: Number) -> usize {
    match number {
        Number::Float => 0,
        Number::Uint => 1,
        Number::Sint => 2,
    }
}

impl Fallback {
    pub fn new(h: &Handles, device: &ash::Device, atomics64: bool) -> Option<Fallback> {
        let mut images = Vec::new();
        let mut views = Vec::new();
        let mut make = |format: u32,
                        volume: bool,
                        kind: vk::ImageViewType,
                        view_format: Option<vk::Format>|
         -> Option<vk::ImageView> {
            let mut desc = ResourceDesc::texture_2d(format, 1, 1, 1);
            desc.flags |= ALLOW_UNORDERED_ACCESS;
            if volume {
                desc.dimension = Dimension::Texture3D;
                desc.depth_or_array_size = 1;
            }
            let image = GpuImage::create_with(h, &desc, vk::ImageUsageFlags::STORAGE).ok()?;
            let info = vk::ImageViewCreateInfo::default()
                .image(image.image)
                .view_type(kind)
                .format(view_format.unwrap_or(image.format))
                .subresource_range(
                    vk::ImageSubresourceRange::default()
                        .aspect_mask(vk::ImageAspectFlags::COLOR)
                        .level_count(1)
                        .layer_count(1),
                );
            // SAFETY: a view of an image made just above, destroyed in `destroy`.
            let view = unsafe { device.create_image_view(&info, None) }.ok()?;
            images.push(image);
            views.push(view);
            Some(view)
        };
        let formats = [
            dxgi::R32G32B32A32_FLOAT,
            dxgi::R32G32B32A32_UINT,
            dxgi::R32G32B32A32_SINT,
        ];
        let kinds = [
            (false, vk::ImageViewType::TYPE_2D),
            (false, vk::ImageViewType::TYPE_2D_ARRAY),
            (true, vk::ImageViewType::TYPE_3D),
        ];
        let mut sampled = [[vk::ImageView::null(); 3]; 3];
        for (v, (volume, kind)) in kinds.iter().enumerate() {
            for (n, format) in formats.iter().enumerate() {
                sampled[v][n] = make(*format, *volume, *kind, None)?;
            }
        }
        let storage = sampled;
        let mut atomic = [vk::ImageView::null(); 3];
        for (v, (volume, kind)) in kinds.iter().enumerate() {
            atomic[v] = make(dxgi::R32_UINT, *volume, *kind, None)?;
        }
        let wide = if atomics64 {
            let mut wide = [vk::ImageView::null(); 3];
            for (v, (volume, kind)) in kinds.iter().enumerate() {
                wide[v] = make(
                    dxgi::R32G32_UINT,
                    *volume,
                    *kind,
                    Some(vk::Format::R64_UINT),
                )?;
            }
            Some(wide)
        } else {
            None
        };
        // SAFETY: a plain sampler, destroyed in `destroy`.
        let sampler =
            unsafe { device.create_sampler(&vk::SamplerCreateInfo::default(), None) }.ok()?;
        Some(Fallback {
            images,
            views,
            sampled,
            storage,
            atomic,
            wide,
            sampler,
        })
    }

    /// Every image binding's element `index` set back to the fallback views, and the samplers' to the plain
    /// sampler when `samplers`.
    pub fn writes_at(
        &self,
        index: u32,
        out: &mut Vec<(u32, u32, vk::DescriptorType, vk::DescriptorImageInfo)>,
    ) {
        let image = |view| {
            vk::DescriptorImageInfo::default()
                .image_view(view)
                .image_layout(vk::ImageLayout::GENERAL)
        };
        for view in VIEWS {
            let v = view_index(view);
            for number in NUMBERS {
                let n = number_index(number);
                out.push((
                    images::binding(view, number),
                    index,
                    vk::DescriptorType::SAMPLED_IMAGE,
                    image(self.sampled[v][n]),
                ));
                out.push((
                    images::storage_binding(view, number),
                    index,
                    vk::DescriptorType::STORAGE_IMAGE,
                    image(self.storage[v][n]),
                ));
            }
            out.push((
                images::atomic_binding(view, false),
                index,
                vk::DescriptorType::STORAGE_IMAGE,
                image(self.atomic[v]),
            ));
            if let Some(wide) = &self.wide {
                out.push((
                    images::atomic_binding(view, true),
                    index,
                    vk::DescriptorType::STORAGE_IMAGE,
                    image(wide[v]),
                ));
            }
        }
    }

    /// Fills every element of every image and sampler array of `set` (each `count` long) with the fallbacks.
    pub fn fill(&self, device: &ash::Device, set: vk::DescriptorSet, count: u32) {
        let image = |view| {
            vec![
                vk::DescriptorImageInfo::default()
                    .image_view(view)
                    .image_layout(vk::ImageLayout::GENERAL);
                count as usize
            ]
        };
        let mut arrays: Vec<(u32, vk::DescriptorType, Vec<vk::DescriptorImageInfo>)> = Vec::new();
        for view in VIEWS {
            let v = view_index(view);
            for number in NUMBERS {
                let n = number_index(number);
                arrays.push((
                    images::binding(view, number),
                    vk::DescriptorType::SAMPLED_IMAGE,
                    image(self.sampled[v][n]),
                ));
                arrays.push((
                    images::storage_binding(view, number),
                    vk::DescriptorType::STORAGE_IMAGE,
                    image(self.storage[v][n]),
                ));
            }
            arrays.push((
                images::atomic_binding(view, false),
                vk::DescriptorType::STORAGE_IMAGE,
                image(self.atomic[v]),
            ));
            if let Some(wide) = &self.wide {
                arrays.push((
                    images::atomic_binding(view, true),
                    vk::DescriptorType::STORAGE_IMAGE,
                    image(wide[v]),
                ));
            }
        }
        let samplers =
            vec![vk::DescriptorImageInfo::default().sampler(self.sampler); count as usize];
        for binding in [images::SAMPLERS, images::COMPARE_SAMPLERS] {
            arrays.push((binding, vk::DescriptorType::SAMPLER, samplers.clone()));
        }
        let writes: Vec<vk::WriteDescriptorSet> = arrays
            .iter()
            .map(|(binding, kind, infos)| {
                vk::WriteDescriptorSet::default()
                    .dst_set(set)
                    .dst_binding(*binding)
                    .descriptor_type(*kind)
                    .image_info(infos)
            })
            .collect();
        // SAFETY: the set is new and unused; the infos outlive the call.
        unsafe { device.update_descriptor_sets(&writes, &[]) };
    }

    /// # Safety
    /// Nothing reads the set any more.
    pub unsafe fn destroy(&mut self, h: &Handles, device: &ash::Device) {
        // SAFETY: as the caller promises.
        unsafe {
            for view in self.views.drain(..) {
                device.destroy_image_view(view, None);
            }
            device.destroy_sampler(self.sampler, None);
        }
        for image in self.images.drain(..) {
            image.destroy(h);
        }
    }
}
