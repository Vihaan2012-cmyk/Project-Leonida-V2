//! `LEONIDA_DRAW_TRACE=<count>`: notes the first `count` different draws the title records, told apart by pipeline,
//! topology and viewport: the pipeline's stages (where each program is in console memory), its targets, the
//! topology, the counts of that first draw, the viewport and the vertex buffers. For finding which draw puts
//! something wrong on screen. Each pipeline's programs are listed once, disassembled with what the translation made
//! of their inputs and outputs, in `pipeline-<key>.txt` in `LEONIDA_DRAW_TRACE_DIR` (default `Output/boot/draws`).

use std::collections::HashSet;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::{Mutex, OnceLock};

use crate::execute::{VertexBufferView, Viewport};
use crate::pipeline::Pipeline;

fn limit() -> usize {
    static LIMIT: OnceLock<usize> = OnceLock::new();
    *LIMIT.get_or_init(|| {
        std::env::var("LEONIDA_DRAW_TRACE")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(0)
    })
}

static SEEN: Mutex<Option<HashSet<u64>>> = Mutex::new(None);
static LISTED: Mutex<Option<HashSet<[u8; 32]>>> = Mutex::new(None);
static USER_DATA: Mutex<Option<HashSet<[u8; 32]>>> = Mutex::new(None);

/// The first user data a traced pipeline is replayed with, once per pipeline: `s0..s15`, and for each value that
/// is the address of a readable buffer descriptor, the descriptor's base and the first 16 words there as floats
/// (a constant buffer a program loads through a table pointer, as `s_load_dwordx4 s[0:3], s[8:9]` does).
pub(crate) fn user_data(key: &[u8; 32], sgprs: &[u32; 32]) {
    if !enabled() {
        return;
    }
    let mut noted = USER_DATA.lock().unwrap_or_else(|e| e.into_inner());
    if !noted.get_or_insert_with(HashSet::new).insert(*key) {
        return;
    }
    let name: String = key[..4].iter().map(|b| format!("{b:02x}")).collect();
    let mut text = format!(
        "user data of pipeline {name}: {}",
        sgprs[..16]
            .iter()
            .map(|v| format!("{v:#x}"))
            .collect::<Vec<_>>()
            .join(" ")
    );
    for (index, value) in sgprs[..16].iter().enumerate() {
        let address = u64::from(*value);
        if address < 0x1000 || !crate::resource::host::backed(address, 16, false) {
            continue;
        }
        if crate::resource::host::backed(address, 256, false) {
            let table = read_words(address, 64);
            for (slot, words) in table.chunks_exact(8).enumerate() {
                let words: [u32; 8] = words.try_into().expect("eight words");
                if let Some(image) = crate::descriptor::gfx10::decode_image(&words) {
                    text.push_str(&format!(
                        "; s{index}+{:#x} -> image {:#x} {}x{} format {} tile mode {} mips {} layers {} select {:?}",
                        slot * 32,
                        image.address,
                        image.width,
                        image.height,
                        image.format,
                        crate::descriptor::gfx10::tile_mode(&words),
                        image.resource_mips,
                        image.layer_count,
                        image.swizzle
                    ));
                } else if slot > 0 {
                    let base = u64::from(words[0]) | (u64::from(words[1] & 0xFFFF) << 32);
                    let records = words[2];
                    if base >= 0x1000 && records > 0 {
                        let count = (records as usize / 4).clamp(1, 40);
                        let floats = if crate::resource::host::backed(base, count as u64 * 4, false)
                        {
                            read_words(base, count)
                                .iter()
                                .map(|w| format!("{}", f32::from_bits(*w)))
                                .collect::<Vec<_>>()
                                .join(" ")
                        } else {
                            "(not host memory)".to_string()
                        };
                        text.push_str(&format!(
                            "; s{index}+{:#x} -> buffer {base:#x} records {records}: {floats}",
                            slot * 32
                        ));
                    }
                }
            }
        }
        let descriptor = read_words(address, 4);
        let base = u64::from(descriptor[0]) | (u64::from(descriptor[1] & 0xFFFF) << 32);
        if base < 0x1000 || !crate::resource::host::backed(base, 64, false) {
            continue;
        }
        let words = read_words(base, 16);
        text.push_str(&format!(
            "; s{index} -> descriptor {:08x} {:08x} {:08x} {:08x} -> {base:#x}: {}",
            descriptor[0],
            descriptor[1],
            descriptor[2],
            descriptor[3],
            words
                .iter()
                .map(|w| format!("{}", f32::from_bits(*w)))
                .collect::<Vec<_>>()
                .join(" ")
        ));
    }
    crate::com::note_once(text);
}

/// Notes, once for each address, what a render target or depth view of `image` draws into.
pub(crate) fn target(
    image: &crate::descriptor::gfx10::Image,
    resource: Option<&crate::resource::Resource>,
) {
    static NOTED: Mutex<Option<HashSet<u64>>> = Mutex::new(None);
    if !NOTED
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get_or_insert_with(HashSet::new)
        .insert(image.address)
    {
        return;
    }
    let what = match resource {
        Some(r) => format!(
            "{:?} {:?} {}x{} format {} flags {:#x} at address {:#x}, memory {:#x}, image {}",
            r.id,
            r.origin,
            r.desc.width,
            r.desc.height,
            r.desc.format,
            r.desc.flags,
            r.address,
            r.memory,
            r.image
                .as_ref()
                .map_or(0, |i| ash::vk::Handle::as_raw(i.image))
        ),
        None => "nothing".to_string(),
    };
    crate::com::note(format!(
        "target view of {:#x} ({}x{} format {}) draws into {what}",
        image.address, image.width, image.height, image.format
    ));
}

fn read_words(address: u64, count: usize) -> Vec<u32> {
    // SAFETY: the caller found the range committed and readable.
    let bytes = unsafe { std::slice::from_raw_parts(address as usize as *const u8, count * 4) };
    bytes
        .chunks_exact(4)
        .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]))
        .collect()
}

pub fn enabled() -> bool {
    limit() > 0
}

/// `LEONIDA_SKIP_PIPELINES=<key>[,<key>...]`: draws with these pipelines (the 8 hex digits the trace names them by)
/// are left out, for finding which draw puts something on screen.
pub fn skips(pipeline: &Pipeline) -> bool {
    static SKIPPED: OnceLock<Vec<String>> = OnceLock::new();
    let skipped = SKIPPED.get_or_init(|| {
        std::env::var("LEONIDA_SKIP_PIPELINES")
            .map(|v| {
                v.split(',')
                    .map(|k| k.trim().to_ascii_lowercase())
                    .filter(|k| !k.is_empty())
                    .collect()
            })
            .unwrap_or_default()
    });
    if skipped.is_empty() {
        return false;
    }
    let key: String = pipeline.key[..4]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    skipped.contains(&key)
}

/// What the draw about to be recorded is drawn with.
pub struct Draw<'a> {
    pub pipeline: &'a Pipeline,
    pub topology: Option<u32>,
    pub viewport: Option<&'a Viewport>,
    pub vertex: &'a [Option<VertexBufferView>],
    pub counts: String,
}

/// The note for `draw` when it is one not seen before and the count is not reached.
pub fn first_sight(draw: &Draw) -> Option<String> {
    let mut hasher = DefaultHasher::new();
    draw.pipeline.key.hash(&mut hasher);
    draw.topology.hash(&mut hasher);
    if let Some(v) = draw.viewport {
        for value in [v.x, v.y, v.width, v.height, v.min_depth, v.max_depth] {
            value.to_bits().hash(&mut hasher);
        }
    }
    let signature = hasher.finish();
    let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
    let seen = seen.get_or_insert_with(HashSet::new);
    if seen.len() >= limit() || !seen.insert(signature) {
        return None;
    }
    let number = seen.len();
    let mut listed = LISTED.lock().unwrap_or_else(|e| e.into_inner());
    if listed
        .get_or_insert_with(HashSet::new)
        .insert(draw.pipeline.key)
    {
        list_programs(draw.pipeline);
    }
    Some(describe(number, draw))
}

fn list_programs(pipeline: &Pipeline) {
    let folder = std::env::var_os("LEONIDA_DRAW_TRACE_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::PathBuf::from("Output/boot/draws"));
    let key: String = pipeline.key[..4]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let mut text = String::new();
    for attribute in &pipeline.vertex_attributes {
        text.push_str(attribute);
        text.push('\n');
    }
    for stage in &pipeline.stages {
        let t = &stage.translated;
        let (listing, invalid) = rdna::disassemble(&t.code, !t.wave64, t.code_start as usize);
        text.push_str(&format!(
            "== {:?} at {:#x}: first half {}, wave64 {}, user sgprs {}, {invalid} undecodable\n\
             vertex inputs {:?}\nexports {:?}\ninterpolants {:?}\noutputs {:?}\nsignature {:?}\n{listing}\n",
            stage.user,
            stage.code_va,
            t.first_half,
            t.wave64,
            t.user_sgprs,
            t.vertex_inputs,
            t.exports,
            t.interpolants,
            t.outputs,
            t.interface,
        ));
    }
    let _ = std::fs::create_dir_all(&folder);
    let _ = std::fs::write(folder.join(format!("pipeline-{key}.txt")), text);
}

fn describe(number: usize, draw: &Draw) -> String {
    let p = draw.pipeline;
    let key: String = p.key[..4].iter().map(|b| format!("{b:02x}")).collect();
    let stages: Vec<String> = p
        .stages
        .iter()
        .map(|s| format!("{:?} at {:#x}", s.user, s.code_va))
        .collect();
    let viewport = draw.viewport.map_or("none".to_string(), |v| {
        format!(
            "{},{} {}x{} depth {}..{}",
            v.x, v.y, v.width, v.height, v.min_depth, v.max_depth
        )
    });
    let buffers: Vec<String> = draw
        .vertex
        .iter()
        .enumerate()
        .filter_map(|(slot, v)| {
            v.map(|v| {
                format!(
                    "{slot}: {:#x} stride {} size {} starting {}",
                    v.va,
                    v.stride,
                    v.size,
                    first_bytes(v.va, u64::from(v.size).min(48))
                )
            })
        })
        .collect();
    format!(
        "draw {number}: pipeline {key} {:?} [{}], topology {}, {}, viewport {viewport}, targets {:?} depth {:?}, \
         vertex buffers [{}]",
        p.kind,
        stages.join(", "),
        draw.topology.map_or("unset".to_string(), |t| t.to_string()),
        draw.counts,
        p.render_targets,
        p.depth_format,
        buffers.join("; ")
    )
}

/// The first vertices an indexed draw reads: each index, then the vertex's first 16 bytes from slot 0 as hex and
/// as floats.
pub fn indexed_vertices(
    index: Option<crate::execute::IndexBufferView>,
    first_index: u32,
    base_vertex: i32,
    vertex: &[Option<VertexBufferView>],
) -> String {
    let (Some(index), Some(Some(slot0))) = (index, vertex.first()) else {
        return String::new();
    };
    let width: u64 = if index.format == 57 { 2 } else { 4 };
    let count = 6u64;
    let at = index.va + u64::from(first_index) * width;
    if !crate::resource::host::backed(at, count * width, false) {
        return " (indices unmapped)".to_string();
    }
    let mut text = String::from(" first vertices:");
    for k in 0..count {
        // SAFETY: the index range was found readable above.
        let value = unsafe {
            let p = (at + k * width) as usize as *const u8;
            if width == 2 {
                u64::from(u16::from_le_bytes([*p, *p.add(1)]))
            } else {
                u64::from(u32::from_le_bytes([*p, *p.add(1), *p.add(2), *p.add(3)]))
            }
        };
        let number = value as i64 + i64::from(base_vertex);
        let address = slot0
            .va
            .wrapping_add((number as u64).wrapping_mul(u64::from(slot0.stride)));
        text.push_str(&format!(" [{value}] {}", first_bytes(address, 16)));
    }
    text
}

/// The first `len` bytes at a game address as hex, and the first floats they hold.
fn first_bytes(address: u64, len: u64) -> String {
    if !crate::resource::host::backed(address, len, false) {
        return "(unmapped)".to_string();
    }
    // SAFETY: the range was just found committed and readable; the title may be writing it, which only changes
    // the bytes read.
    let bytes = unsafe { std::slice::from_raw_parts(address as usize as *const u8, len as usize) };
    let hex: Vec<String> = bytes.iter().map(|b| format!("{b:02x}")).collect();
    let floats: Vec<String> = bytes
        .chunks_exact(4)
        .take(8)
        .map(|c| format!("{}", f32::from_le_bytes([c[0], c[1], c[2], c[3]])))
        .collect();
    format!("{} (as floats {})", hex.join(" "), floats.join(" "))
}
