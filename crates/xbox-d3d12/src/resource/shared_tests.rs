use ash::vk::{self, Handle};

use super::shared::SharedImages;

fn image(n: u64) -> vk::Image {
    vk::Image::from_raw(n)
}

#[test]
fn an_unshared_image_is_destroyed_by_its_only_owner() {
    let mut images = SharedImages::default();
    assert!(!images.is_shared(image(1)));
    assert!(images.release(image(1)));
}

#[test]
fn a_shared_image_is_destroyed_by_its_last_owner_only() {
    let mut images = SharedImages::default();
    images.share(image(1));
    images.share(image(1));
    assert!(images.is_shared(image(1)));
    assert!(!images.release(image(1)));
    assert!(!images.release(image(1)));
    assert!(!images.is_shared(image(1)));
    assert!(images.release(image(1)));
}

#[test]
fn images_are_counted_apart() {
    let mut images = SharedImages::default();
    images.note_made();
    images.note_made();
    images.share(image(1));
    assert_eq!((images.made, images.reused), (2, 1));
    assert!(images.release(image(2)));
    assert!(!images.release(image(1)));
}
