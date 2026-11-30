use shader_translate::images::{self, Number};

use super::gfx10::*;
use super::registry::*;

fn texture(format: u32, address: u64) -> ImageWords {
    encode_image(&Image {
        address,
        format,
        width: 64,
        height: 64,
        ..Image::default()
    })
}

fn sampler(linear: bool) -> SamplerWords {
    let filter = if linear {
        Filter::Bilinear
    } else {
        Filter::Point
    };
    encode_sampler(&Sampler {
        mag: filter,
        min: filter,
        ..Sampler::default()
    })
}

#[test]
fn a_registered_image_is_found_by_the_shaders_lookup() {
    let mut registry = Registry::new();
    let a = texture(56, 0x1_0000_0000);
    let b = texture(20, 0x1_0000_1000);
    let c = texture(21, 0x1_0000_2000);
    let first = registry.register_texture(&a).unwrap();
    assert_eq!(
        first,
        Registration {
            index: 1,
            new: true
        }
    );
    registry.register_texture(&b).unwrap();
    registry.register_texture(&c).unwrap();
    let tables = registry.tables().unwrap().clone();
    assert_eq!(
        images::lookup(&tables.textures, &a),
        images::slot(1, Number::Float)
    );
    assert_eq!(
        images::lookup(&tables.textures, &b),
        images::slot(2, Number::Uint)
    );
    assert_eq!(
        images::lookup(&tables.textures, &c),
        images::slot(3, Number::Sint)
    );
    assert_eq!(
        images::lookup(&tables.textures, &texture(56, 0x2_0000_0000)),
        0
    );
}

#[test]
fn registering_twice_gives_the_same_slot() {
    let mut registry = Registry::new();
    let a = texture(56, 0x1_0000_0000);
    let once = registry.register_texture(&a).unwrap();
    let again = registry.register_texture(&a).unwrap();
    assert_eq!(once.index, again.index);
    assert!(once.new && !again.new);
    assert_eq!(registry.texture_count(), 1);
    assert_eq!(registry.texture(once.index).unwrap().image.width, 64);
}

#[test]
fn samplers_are_found_by_their_four_words() {
    let mut registry = Registry::new();
    let (point, linear) = (sampler(false), sampler(true));
    let p = registry.register_sampler(&point);
    let l = registry.register_sampler(&linear);
    assert_ne!(p.index, l.index);
    let tables = registry.tables().unwrap().clone();
    let key = |s: &SamplerWords| images::sampler_key(s);
    assert_eq!(
        images::lookup(&tables.samplers, &key(&point)),
        images::slot(p.index, Number::Float)
    );
    assert_eq!(
        images::lookup(&tables.samplers, &key(&linear)),
        images::slot(l.index, Number::Float)
    );
    assert_eq!(images::lookup(&tables.samplers, &key(&[1, 2, 3, 4])), 0);
    assert!(registry.sampler(l.index).unwrap().sampler.mag.linear());
}

#[test]
fn a_released_slot_is_reused_and_leaves_the_table() {
    let mut registry = Registry::new();
    let a = texture(56, 0x1_0000_0000);
    let b = texture(56, 0x1_0000_1000);
    let c = texture(56, 0x1_0000_2000);
    registry.register_texture(&a).unwrap();
    let kept = registry.register_texture(&b).unwrap();
    assert!(registry.release_texture(&a));
    assert!(!registry.release_texture(&a));
    let tables = registry.tables().unwrap().clone();
    assert_eq!(images::lookup(&tables.textures, &a), 0);
    assert_ne!(images::lookup(&tables.textures, &b), 0);
    let reused = registry.register_texture(&c).unwrap();
    assert_eq!(reused.index, 1);
    assert_eq!(
        registry.texture_slot(&b),
        images::slot(kept.index, Number::Float)
    );
    assert_eq!(registry.texture_slot(&a), 0);
}

#[test]
fn tables_are_rebuilt_only_after_a_change() {
    let mut registry = Registry::new();
    registry
        .register_texture(&texture(56, 0x1_0000_0000))
        .unwrap();
    let first = registry.tables().unwrap().version;
    assert_eq!(registry.tables().unwrap().version, first);
    registry
        .register_texture(&texture(56, 0x1_0000_0000))
        .unwrap();
    assert_eq!(registry.tables().unwrap().version, first);
    registry.register_sampler(&sampler(true));
    assert_ne!(registry.tables().unwrap().version, first);
}

#[test]
fn a_buffer_descriptor_is_not_an_image() {
    let mut registry = Registry::new();
    let v = encode_buffer(&Buffer::default());
    let mut words = [0; 8];
    words[..4].copy_from_slice(&v);
    assert!(matches!(
        registry.register_texture(&words),
        Err(RegistryError::NotAnImage(_))
    ));
}

#[test]
fn a_heap_the_game_wrote_itself_is_scanned() {
    let mut registry = Registry::new();
    let mut heap = vec![0u32; 32 * 4];
    let a = texture(56, 0x1_0000_0000);
    let b = texture(22, 0x1_0000_4000);
    heap[0..8].copy_from_slice(&a);
    heap[64..72].copy_from_slice(&b);
    let mut buffer = [0; 8];
    buffer[..4].copy_from_slice(&encode_buffer(&Buffer {
        address: 0x4000,
        num_records: 16,
        ..Buffer::default()
    }));
    heap[32..40].copy_from_slice(&buffer);
    let found = registry.scan_textures(&heap, 8);
    assert_eq!(
        found.iter().map(|(slot, _)| *slot).collect::<Vec<_>>(),
        vec![0, 8]
    );
    assert_eq!(registry.texture_count(), 2);
    let mut samplers = vec![0u32; 16];
    samplers[4..8].copy_from_slice(&sampler(true));
    let found = registry.scan_samplers(&samplers, 4);
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].0, 1);
}

#[test]
fn a_texture_no_heap_slot_holds_any_longer_is_released() {
    let mut registry = Registry::new();
    let a = texture(56, 0x1_0000_0000);
    let b = texture(56, 0x1_0000_1000);
    let mut heap = vec![0u32; 24];
    heap[0..8].copy_from_slice(&a);
    heap[8..16].copy_from_slice(&a);
    let mut released = Vec::new();
    registry.track_textures_with(0x5000, &heap, 8, |_| {}, |i| released.push(i));
    let index = registry.texture_slot(&a) & images::SLOT_MASK;
    heap[0..8].copy_from_slice(&b);
    registry.track_textures_with(0x5000, &heap, 8, |_| {}, |i| released.push(i));
    assert!(released.is_empty());
    assert_ne!(registry.texture_slot(&a), 0);
    heap[8..16].fill(0);
    registry.track_textures_with(0x5000, &heap, 8, |_| {}, |i| released.push(i));
    assert_eq!(released, vec![index]);
    assert_eq!(registry.texture_slot(&a), 0);
    assert_ne!(registry.texture_slot(&b), 0);
    assert_eq!(registry.texture_count(), 1);
}

#[test]
fn a_heap_scanned_again_reports_only_slots_written_since() {
    let mut registry = Registry::new();
    let a = texture(56, 0x1_0000_0000);
    let b = texture(56, 0x1_0000_1000);
    let mut heap = vec![0u32; 8 * 200];
    heap[0..8].copy_from_slice(&a);
    let mut seen = 0;
    registry.track_textures_with(0x5000, &heap, 8, |_| seen += 1, |_| {});
    assert_eq!(seen, 1);
    registry.track_textures_with(0x5000, &heap, 8, |_| seen += 1, |_| {});
    assert_eq!(seen, 1);
    heap[8 * 150..8 * 151].copy_from_slice(&b);
    registry.track_textures_with(0x5000, &heap, 8, |_| seen += 1, |_| {});
    assert_eq!(seen, 2);
    assert_ne!(registry.texture_slot(&b), 0);
}

#[test]
fn patched_tables_name_the_entries_that_changed() {
    let mut registry = Registry::new();
    let a = texture(56, 0x1_0000_0000);
    let b = texture(56, 0x1_0000_1000);
    registry.register_texture(&a).unwrap();
    registry.tables().unwrap();
    assert!(registry.take_dirty()[0].is_none());
    registry.register_texture(&b).unwrap();
    let words = registry.tables().unwrap().textures.clone();
    let [textures, samplers] = registry.take_dirty();
    let textures = textures.expect("patched in place");
    assert_eq!(textures.len(), 1);
    assert_eq!(words[textures[0]..textures[0] + 8], b[..]);
    assert_eq!(samplers, Some(Vec::new()));
}

#[test]
fn scans_of_overlapping_ranges_share_what_they_have_seen() {
    let mut registry = Registry::new();
    let a = texture(56, 0x1_0000_0000);
    let b = texture(56, 0x1_0000_1000);
    let mut heap = vec![0u32; 8 * 600];
    heap[8 * 300..8 * 301].copy_from_slice(&a);
    let (mut seen, mut released) = (0, Vec::new());
    registry.track_textures_with(0x10_0000, &heap, 8, |_| seen += 1, |i| released.push(i));
    assert_eq!(seen, 1);
    let tail = 8 * 200;
    registry.track_textures_with(
        0x10_0000 + tail as u64 * 4,
        &heap[tail..],
        8,
        |_| seen += 1,
        |i| released.push(i),
    );
    assert_eq!(seen, 1, "the slot was already seen by the first scan");
    heap[8 * 300..8 * 301].copy_from_slice(&b);
    registry.track_textures_with(
        0x10_0000 + tail as u64 * 4,
        &heap[tail..],
        8,
        |_| seen += 1,
        |i| released.push(i),
    );
    assert_eq!(seen, 2);
    assert_eq!(released.len(), 1);
    heap[8 * 300..8 * 301].copy_from_slice(&a);
    registry.track_textures_with(0x10_0000, &heap, 8, |_| seen += 1, |i| released.push(i));
    assert_eq!(
        seen, 3,
        "a slot written back to what an older scan saw is seen again"
    );
    assert_ne!(registry.texture_slot(&a), 0);
    assert_eq!(registry.texture_slot(&b), 0);
}

#[test]
fn a_range_ending_inside_a_block_leaves_the_rest_of_it_alone() {
    let mut registry = Registry::new();
    let a = texture(56, 0x1_0000_0000);
    let b = texture(56, 0x1_0000_1000);
    let mut heap = vec![0u32; 8 * 20];
    heap[0..8].copy_from_slice(&a);
    heap[8 * 19..8 * 20].copy_from_slice(&b);
    let mut seen = 0;
    registry.track_textures_with(0x8000, &heap[..8 * 10], 8, |_| seen += 1, |_| {});
    assert_eq!(seen, 1);
    assert_eq!(registry.texture_slot(&b), 0);
    registry.track_textures_with(0x8000, &heap, 8, |_| seen += 1, |_| {});
    assert_eq!(seen, 2);
    assert_ne!(registry.texture_slot(&b), 0);
}

#[test]
fn a_descriptor_that_cannot_be_registered_is_not_a_holder() {
    let mut registry = Registry::new();
    let a = texture(56, 0x1_0000_0000);
    let mut bad = a;
    bad[3] = (bad[3] & !7) | 2;
    assert!(is_image(&bad));
    assert!(registry.register_texture(&bad).is_err());
    let mut heap = vec![0u32; 16];
    heap[0..8].copy_from_slice(&bad);
    heap[8..16].copy_from_slice(&a);
    let (mut seen, mut released) = (0, Vec::new());
    registry.track_textures_with(0x5000, &heap, 8, |_| seen += 1, |i| released.push(i));
    registry.track_textures_with(0x5000, &heap, 8, |_| seen += 1, |i| released.push(i));
    assert_eq!(seen, 1);
    heap[0..8].fill(0);
    registry.track_textures_with(0x5000, &heap, 8, |_| seen += 1, |i| released.push(i));
    assert!(released.is_empty());
    assert_ne!(registry.texture_slot(&a), 0);
}

#[test]
fn memory_that_is_not_aligned_slots_is_only_registered_from() {
    let mut registry = Registry::new();
    let a = texture(56, 0x1_0000_0000);
    let mut heap = vec![0u32; 16];
    heap[4..12].copy_from_slice(&a);
    let mut seen = 0;
    registry.track_textures_with(0x5004, &heap, 8, |_| seen += 1, |_| {});
    assert_eq!(seen, 0);
    heap[0..8].copy_from_slice(&a);
    registry.track_textures_with(0x5004, &heap, 8, |_| seen += 1, |_| {});
    assert_eq!(seen, 1);
}
