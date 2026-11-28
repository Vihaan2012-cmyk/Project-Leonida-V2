//! Resources that share one image: the title places a texture again over the same memory with the same
//! description, which on the console costs nothing, and here would otherwise make a new image each time.

use std::collections::HashMap;

use ash::vk;

/// Extra owners of an image beyond the first. An image with no entry has one owner.
#[derive(Debug, Default)]
pub struct SharedImages {
    extra: HashMap<vk::Image, u32>,
    /// Images made so far, shared ones not counted.
    pub made: u64,
    /// Resources that took an existing image instead of making one.
    pub reused: u64,
}

impl SharedImages {
    pub fn note_made(&mut self) {
        self.made += 1;
    }

    /// A resource takes `image` as well.
    pub fn share(&mut self, image: vk::Image) {
        *self.extra.entry(image).or_insert(0) += 1;
        self.reused += 1;
    }

    pub fn is_shared(&self, image: vk::Image) -> bool {
        self.extra.contains_key(&image)
    }

    /// An owner is gone. True when it was the last, and the image is to be destroyed.
    pub fn release(&mut self, image: vk::Image) -> bool {
        match self.extra.get_mut(&image) {
            Some(n) if *n > 1 => {
                *n -= 1;
                false
            }
            Some(_) => {
                self.extra.remove(&image);
                false
            }
            None => true,
        }
    }
}
