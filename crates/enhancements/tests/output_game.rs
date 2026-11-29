//! The output size patch against the real executable, read as plain bytes (never loaded or run). Skipped without
//! `LEONIDA_GAME_DIR`.

use enhancements::camera_mouse::{self, GAME, MouseLookSettings};
use enhancements::output_size::{self, COPY_STORE, UI_POOL};
use enhancements::patch::Finder;
use pe_image::Image;

fn executable() -> Option<Vec<u8>> {
    let dir = std::env::var_os("LEONIDA_GAME_DIR")?;
    let largest = std::fs::read_dir(dir)
        .ok()?
        .flatten()
        .filter(|e| e.path().extension().is_some_and(|x| x == "exe"))
        .max_by_key(|e| e.metadata().map(|m| m.len()).unwrap_or(0))?;
    std::fs::read(largest.path()).ok()
}

#[test]
fn the_output_size_patch_finds_its_sites_beside_the_mouse_cave() {
    let Some(bytes) = executable() else {
        return;
    };
    let image = Image::parse(&bytes).unwrap();
    let finder = Finder::new(&image);
    let built = output_size::patches(&finder, (2560, 1440), true).unwrap();
    assert_eq!(
        output_size::patches(&finder, (2560, 1440), false)
            .unwrap()
            .len(),
        3
    );
    let [cave, hook, pool] = built.as_slice() else {
        panic!("three patches");
    };
    assert_eq!(hook.rva, COPY_STORE);
    assert_eq!(hook.replacement[0], 0xe9);
    assert_eq!(pool.rva, UI_POOL);
    let size = output_size::ui_pool((2560, 1440), true).to_le_bytes();
    assert_eq!(pool.replacement, [0xb9, size[0], size[1], size[2], size[3]]);
    let mouse = camera_mouse::patches(&finder, &GAME, &MouseLookSettings::default()).unwrap();
    for other in &mouse.patches {
        let (a, b) = (cave.rva, cave.rva + cave.replacement.len() as u32);
        let (c, d) = (other.rva, other.rva + other.replacement.len() as u32);
        assert!(b <= c || d <= a, "the cave overlaps {}", other.name);
    }
}
