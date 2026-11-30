//! Destroys images and buffers and frees memory on a thread of its own: the driver took the submitting thread tens
//! of milliseconds a submission to free what a streaming world gave up and the textures it evicted.

use std::sync::Mutex;
use std::sync::mpsc::{Sender, channel};
use std::thread::JoinHandle;

use ash::vk;

#[derive(Default)]
pub struct Retired {
    pub views: Vec<vk::ImageView>,
    pub images: Vec<vk::Image>,
    pub buffers: Vec<vk::Buffer>,
    pub memory: Vec<vk::DeviceMemory>,
}

impl Retired {
    fn is_empty(&self) -> bool {
        self.views.is_empty()
            && self.images.is_empty()
            && self.buffers.is_empty()
            && self.memory.is_empty()
    }
}

struct Reaper {
    device: vk::Device,
    to: Sender<Retired>,
    thread: JoinHandle<()>,
}

static REAPER: Mutex<Option<Reaper>> = Mutex::new(None);

/// Starts the thread for `device`; until `close`, what is retired on it is destroyed there.
pub fn open(device: &ash::Device) {
    let mut reaper = REAPER.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if reaper.is_some() {
        return;
    }
    let (to, from) = channel::<Retired>();
    let owned = device.clone();
    if let Ok(thread) = std::thread::Builder::new()
        .name("leonida-reaper".into())
        .spawn(move || {
            for retired in from {
                destroy(&owned, retired);
            }
        })
    {
        *reaper = Some(Reaper {
            device: device.handle(),
            to,
            thread,
        });
    }
}

/// Destroys everything handed over so far and stops the thread; later retirements are destroyed at once.
pub fn close(device: &ash::Device) {
    let reaper = {
        let mut reaper = REAPER.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if reaper.as_ref().is_none_or(|r| r.device != device.handle()) {
            return;
        }
        reaper.take()
    };
    if let Some(Reaper { to, thread, .. }) = reaper {
        drop(to);
        let _ = thread.join();
    }
}

/// Destroys `retired`, now or on the thread. The GPU must be done with all of it, and nothing else may hold it.
pub fn reap(device: &ash::Device, retired: Retired) {
    if retired.is_empty() {
        return;
    }
    let left = {
        let reaper = REAPER.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        match reaper.as_ref() {
            Some(r) if r.device == device.handle() => match r.to.send(retired) {
                Ok(()) => return,
                Err(e) => e.0,
            },
            _ => retired,
        }
    };
    destroy(device, left);
}

fn destroy(device: &ash::Device, retired: Retired) {
    // SAFETY: `reap`'s caller promises the GPU no longer uses them and nothing else holds them.
    unsafe {
        for view in retired.views {
            device.destroy_image_view(view, None);
        }
        for image in retired.images {
            device.destroy_image(image, None);
        }
        for buffer in retired.buffers {
            device.destroy_buffer(buffer, None);
        }
        for memory in retired.memory {
            device.free_memory(memory, None);
        }
    }
}
