//! Image views of the textures the descriptors name: made on first use and kept until the image goes.

use std::collections::HashMap;
use std::sync::Mutex;

use ash::vk;

use crate::descriptor::vulkan::ViewInfo;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct ViewKey {
    view_type: i32,
    format: i32,
    aspect: u32,
    mips: (u32, u32),
    layers: (u32, u32),
    components: [i32; 4],
    usage: u32,
}

/// Views by image, so an image going lets go of its own few: a search of every view for each image let go took
/// seconds when hundreds of idle textures were evicted at once.
pub struct ViewCache {
    device: ash::Device,
    views: Mutex<HashMap<vk::Image, Vec<(ViewKey, vk::ImageView)>>>,
}

pub fn identity() -> [vk::ComponentSwizzle; 4] {
    [vk::ComponentSwizzle::IDENTITY; 4]
}

impl ViewCache {
    pub fn new(device: ash::Device) -> ViewCache {
        ViewCache {
            device,
            views: Mutex::new(HashMap::new()),
        }
    }

    /// The view of `image` that `info` describes, over `aspect`, with `components` as the channel mapping. A
    /// non-empty `usage` limits what the view may be used for, as its format must support each use named.
    pub fn get(
        &self,
        image: vk::Image,
        info: &ViewInfo,
        aspect: vk::ImageAspectFlags,
        components: [vk::ComponentSwizzle; 4],
        usage: vk::ImageUsageFlags,
    ) -> Result<vk::ImageView, vk::Result> {
        let key = ViewKey {
            view_type: info.view_type.as_raw(),
            format: info.format.as_raw(),
            aspect: aspect.as_raw(),
            mips: (info.base_mip, info.mips),
            layers: (info.base_layer, info.layers),
            components: components.map(|c| c.as_raw()),
            usage: usage.as_raw(),
        };
        let mut views = self.views.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((_, view)) = views
            .get(&image)
            .and_then(|of| of.iter().find(|(k, _)| *k == key))
        {
            return Ok(*view);
        }
        let mut limit = vk::ImageViewUsageCreateInfo::default().usage(usage);
        let mut create = vk::ImageViewCreateInfo::default()
            .image(image)
            .view_type(info.view_type)
            .format(info.format)
            .components(vk::ComponentMapping {
                r: components[0],
                g: components[1],
                b: components[2],
                a: components[3],
            })
            .subresource_range(
                vk::ImageSubresourceRange::default()
                    .aspect_mask(aspect)
                    .base_mip_level(info.base_mip)
                    .level_count(info.mips)
                    .base_array_layer(info.base_layer)
                    .layer_count(info.layers),
            );
        if !usage.is_empty() {
            create = create.push_next(&mut limit);
        }
        // SAFETY: a plain create call on a live image of this device; the view is destroyed by `forget` or Drop.
        let view = unsafe { self.device.create_image_view(&create, None)? };
        views.entry(image).or_default().push((key, view));
        Ok(view)
    }

    /// Destroys every view of `image`, which is about to be destroyed; the GPU must be done with them.
    pub fn forget(&self, image: vk::Image) {
        if keep_views() {
            return;
        }
        let gone = self
            .views
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&image)
            .unwrap_or_default();
        // Destroyed on the reaper's thread: the driver took milliseconds a view here, behind the memory the
        // reaper frees, and a sweep of a few thousand idle textures held the submitting thread for seconds.
        crate::memory::reaper::reap(
            &self.device,
            crate::memory::reaper::Retired {
                views: gone.into_iter().map(|(_, view)| view).collect(),
                ..Default::default()
            },
        );
    }
}

impl Drop for ViewCache {
    fn drop(&mut self) {
        let views = self.views.get_mut().unwrap_or_else(|e| e.into_inner());
        for (_, view) in views.drain().flat_map(|(_, of)| of) {
            // SAFETY: the cache's owner is gone, so nothing uses the views.
            unsafe { self.device.destroy_image_view(view, None) };
        }
    }
}

/// `LEONIDA_KEEP_VIEWS=1`: views of images let go are never destroyed, for telling whether a device loss comes from
/// a descriptor naming a destroyed view.
fn keep_views() -> bool {
    static KEEP: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *KEEP.get_or_init(|| std::env::var("LEONIDA_KEEP_VIEWS").is_ok_and(|v| v == "1"))
}
