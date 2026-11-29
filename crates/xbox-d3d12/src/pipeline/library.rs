//! Graphics pipelines linked from libraries (`VK_EXT_graphics_pipeline_library`).
//!
//! A translated shader takes the driver one to twenty seconds to compile, and the game makes its pipelines from a
//! much smaller set of shaders: the same pixel shader under many blend states and target formats, the same vertex
//! shader under many pixel shaders. Built whole, each pipeline compiled its shaders again. Here the shaders are
//! compiled once into a pre-rasterization library (vertex, mesh or geometry shaders with the rasterizer state) and
//! a fragment shader library (the pixel shader with the depth, stencil and multisample state), each kept by what
//! went into it; a pipeline links the two with its vertex input and output state, which the driver does in well
//! under a millisecond.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

use ash::vk;

type Built = Arc<OnceLock<Result<vk::Pipeline, vk::Result>>>;

/// The libraries built so far, by the digest of what went into each. Two workers that want the same one build it
/// once: the second waits for the first.
#[derive(Default)]
pub struct Libraries {
    by_key: Mutex<HashMap<[u8; 32], Built>>,
}

impl Libraries {
    pub fn get_or_build(
        &self,
        key: [u8; 32],
        build: impl FnOnce() -> Result<vk::Pipeline, vk::Result>,
    ) -> Result<vk::Pipeline, vk::Result> {
        let slot = self
            .by_key
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(key)
            .or_default()
            .clone();
        let built = *slot.get_or_init(build);
        if built.is_err() {
            let mut by_key = self.by_key.lock().unwrap_or_else(|e| e.into_inner());
            if by_key.get(&key).is_some_and(|s| Arc::ptr_eq(s, &slot)) {
                by_key.remove(&key);
            }
        }
        built
    }

    pub fn len(&self) -> usize {
        self.by_key.lock().unwrap_or_else(|e| e.into_inner()).len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// # Safety
    /// No pipeline is being linked from these libraries any more.
    pub unsafe fn destroy(&self, device: &ash::Device) {
        for (_, built) in self
            .by_key
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .drain()
        {
            if let Some(Ok(pipeline)) = built.get() {
                // SAFETY: as the caller promises; a linked pipeline does not need its libraries.
                unsafe { device.destroy_pipeline(*pipeline, None) };
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ash::vk::Handle;

    #[test]
    fn a_library_is_built_once_per_key() {
        let libraries = Libraries::default();
        let mut builds = 0;
        for _ in 0..3 {
            let got = libraries.get_or_build([1; 32], || {
                builds += 1;
                Ok(vk::Pipeline::from_raw(7))
            });
            assert_eq!(got, Ok(vk::Pipeline::from_raw(7)));
        }
        assert_eq!(builds, 1);
        let failed = libraries.get_or_build([2; 32], || Err(vk::Result::ERROR_UNKNOWN));
        assert_eq!(failed, Err(vk::Result::ERROR_UNKNOWN));
        assert_eq!(libraries.len(), 1, "a failure is not kept");
        let again = libraries.get_or_build([2; 32], || Ok(vk::Pipeline::from_raw(9)));
        assert_eq!(again, Ok(vk::Pipeline::from_raw(9)));
    }
}
