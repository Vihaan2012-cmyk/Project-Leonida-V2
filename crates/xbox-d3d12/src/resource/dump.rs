//! `LEONIDA_DUMP=<seconds>[/<w>x<h>]`: once, at the first submission `seconds` after the first one, reads back every 8-bit
//! RGBA, BGRA or R texture of that size (3840x2160 by default) and notes its mean colour, and writes it a quarter
//! across to `Output/boot/dump/<id>.ppm`. For telling which of the frame's images holds what is drawn.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use super::store::Resources;
use crate::descriptor::format::dxgi;

struct Request {
    at: f64,
    size: (u64, u32),
}

fn request() -> Option<&'static Request> {
    static REQUEST: OnceLock<Option<Request>> = OnceLock::new();
    REQUEST
        .get_or_init(|| {
            let text = std::env::var("LEONIDA_DUMP").ok()?;
            let (at, size) = match text.split_once('/') {
                Some((at, size)) => (at, Some(size)),
                None => (text.as_str(), None),
            };
            let size = match size.and_then(|s| s.split_once('x')) {
                Some((w, h)) => (w.trim().parse().ok()?, h.trim().parse().ok()?),
                None => (3840, 2160),
            };
            Some(Request {
                at: at.trim().parse().ok()?,
                size,
            })
        })
        .as_ref()
}

fn started() -> Instant {
    static START: OnceLock<Instant> = OnceLock::new();
    *START.get_or_init(Instant::now)
}

/// Call after a submission has finished on the GPU, with the address space unlocked.
pub fn maybe(resources: &Resources) {
    static DONE: AtomicBool = AtomicBool::new(false);
    let Some(request) = request() else {
        return;
    };
    if started().elapsed().as_secs_f64() < request.at || DONE.swap(true, Ordering::Relaxed) {
        return;
    }
    let folder = std::path::Path::new("Output/boot/dump");
    let _ = std::fs::create_dir_all(folder);
    for r in resources.textures() {
        let (bgra, texel) = match r.desc.format {
            dxgi::R8G8B8A8_UNORM | dxgi::R8G8B8A8_UNORM_SRGB | dxgi::R8G8B8A8_TYPELESS => {
                (false, 4)
            }
            dxgi::B8G8R8A8_UNORM | dxgi::B8G8R8A8_UNORM_SRGB | dxgi::B8G8R8A8_TYPELESS => (true, 4),
            dxgi::R8_UNORM => (false, 1),
            _ => continue,
        };
        if (r.desc.width, r.desc.height) != request.size {
            continue;
        }
        let Some(image) = r.image.as_ref() else {
            continue;
        };
        let (w, h) = (r.desc.width as usize, r.desc.height as usize);
        let texels = match image.download(&resources.handles_for_dump(), 0, 0, w * h * texel) {
            Ok(t) if texel == 4 => t,
            Ok(t) => t.iter().flat_map(|&v| [v, v, v, 255]).collect(),
            Err(e) => {
                crate::com::note(format!("LEONIDA_DUMP: {:?} could not be read: {e}", r.id));
                continue;
            }
        };
        let mut sum = [0u64; 4];
        for texel in texels.chunks_exact(4) {
            for (s, &v) in sum.iter_mut().zip(texel) {
                *s += u64::from(v);
            }
        }
        let n = (w * h) as u64;
        let mean = sum.map(|s| s / n.max(1));
        let (r_, b_) = if bgra { (2, 0) } else { (0, 2) };
        crate::com::note(format!(
            "LEONIDA_DUMP: {:?} {:?} format {} flags {:#x} at {:#x}: mean red {} green {} blue {} alpha {}",
            r.id,
            r.origin,
            r.desc.format,
            r.desc.flags,
            r.address,
            mean[r_],
            mean[1],
            mean[b_],
            mean[3]
        ));
        let (sw, sh) = (w / 4, h / 4);
        let mut ppm = format!("P6\n{sw} {sh}\n255\n").into_bytes();
        for y in 0..sh {
            for x in 0..sw {
                let at = ((y * 4) * w + x * 4) * 4;
                ppm.extend_from_slice(&[texels[at + r_], texels[at + 1], texels[at + b_]]);
            }
        }
        let _ = std::fs::write(folder.join(format!("{}.ppm", u64::from(r.id))), ppm);
    }
}
