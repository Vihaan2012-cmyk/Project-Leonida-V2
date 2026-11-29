//! A smaller output for the Series X image (build 1.0.2.1), `LEONIDA_OUTPUT=1440p`, `1080p` or `WxH`.
//!
//! On Series X the title presents at 3840x2160, its scene drawn smaller and scaled up by its own temporal pass, and
//! its 4K targets take about 4 GiB of the card. Its video settings carry the output size; Series S's preset sets
//! three of them (a legacy UI flag, the legacy UI size the menus are authored for, 3840x2160, and the output size),
//! and with those the title lays its UI out at 4K and scales it onto smaller targets. Found by reading the code
//! (addresses are RVAs; the offsets are those of the settings collection, whose video block starts at `+0x450`):
//!
//! - every settings store goes through one copy, `sub_01d70750`, `rsi` the destination; its last store of the
//!   video block is `vmovups [rsi+0x638], ymm0` at `0x1d70b98`, then `vzeroupper` (11 bytes). The legacy UI flag is
//!   the byte at `+0x638`, the legacy UI size the words at `+0x63c` and `+0x640`, the output size those at `+0x654`
//!   and `+0x658`. The patch jumps from there to a cave that makes the same store, writes the three settings, and
//!   comes back;
//! - the UI memory pool is sized by `mov ecx, 0x4000000` at `0x247ad4a` (Series X), with Series S's `0x5200000`
//!   picked by `cmovne` on the console check. The UI setup then makes its surfaces in it and checks at `0x247af25`
//!   that what is left, plus a global, is under 2 MiB: the pool must fit them closely. A surface is RGBA8 in 64 KiB
//!   tiles of 128 by 128 texels; Series X makes two of the output's size (63.75 MiB of its 64), Series S two of the
//!   legacy 4K size and two of its 1080p output (80.6 MiB of its 82). The pool is set to the surfaces the chosen
//!   settings make plus the 256 KiB Series X leaves. By default only the output size is set and the UI keeps
//!   Series X's layout, larger on the smaller output; `LEONIDA_OUTPUT_UI=series-s` asks for the three settings.
//!
//! The settings' places follow the notes of a GPL-3.0 project for this build (VIctory-NVIDIA,
//! `apps/victory/src/native_1440p.rs`); the instructions and bytes here were read from the executable.

use crate::camera_mouse::{CAVE_SLOT, rel32, slack, slack_patch};
use crate::patch::{Finder, Patch, PatchError};

pub const COPY_STORE: u32 = 0x01d7_0b98;
const COPY_BYTES: [u8; 11] = [
    0xc5, 0xfc, 0x11, 0x86, 0x38, 0x06, 0x00, 0x00, 0xc5, 0xf8, 0x77,
];
pub const UI_POOL: u32 = 0x0247_ad4a;
const UI_POOL_BYTES: [u8; 5] = [0xb9, 0x00, 0x00, 0x00, 0x04];

/// One UI surface of `width` by `height`: RGBA8 in 64 KiB tiles of 128 by 128 texels.
fn ui_surface(width: u32, height: u32) -> u64 {
    u64::from(width.next_multiple_of(128)) * u64::from(height.next_multiple_of(128)) * 4
}

/// The UI pool for an output of `size`: two surfaces of it, and with `ui` two of the legacy 4K size as well, plus
/// the slack Series X's own pool leaves, rounded to 64 KiB.
pub fn ui_pool((width, height): (u32, u32), ui: bool) -> u32 {
    let mut bytes = 2 * ui_surface(width, height) + (256 << 10);
    if ui {
        bytes += 2 * ui_surface(3840, 2160);
    }
    bytes.next_multiple_of(64 << 10) as u32
}
/// The cave's place in the code section's slack, after the mouse look routine's.
const CAVE_AT: u32 = CAVE_SLOT;
const CAVE_LEN: u32 = 0x80;

/// The output size `LEONIDA_OUTPUT` asks for: `1440p`, `1080p`, or `WxH` (multiples of 8, 1280x720 to 3840x2160).
pub fn requested() -> Option<(u32, u32)> {
    let value = std::env::var("LEONIDA_OUTPUT").ok()?;
    parse(&value)
}

pub fn parse(value: &str) -> Option<(u32, u32)> {
    let value = value.trim().to_ascii_lowercase();
    let (w, h) = match value.as_str() {
        "1440p" => (2560, 1440),
        "1080p" => (1920, 1080),
        "900p" => (1600, 900),
        "720p" => (1280, 720),
        other => {
            let (w, h) = other.split_once('x')?;
            (w.parse().ok()?, h.parse().ok()?)
        }
    };
    let fits = (1280..=3840).contains(&w) && (720..=2160).contains(&h);
    (fits && w % 8 == 0 && h % 8 == 0).then_some((w, h))
}

fn store(offset: u32, value: u32) -> Vec<u8> {
    let mut code = vec![0xc7, 0x86];
    code.extend_from_slice(&offset.to_le_bytes());
    code.extend_from_slice(&value.to_le_bytes());
    code
}

/// Whether `LEONIDA_OUTPUT_UI=series-s` asks for Series S's UI settings and pool as well.
pub fn series_s_ui() -> bool {
    std::env::var("LEONIDA_OUTPUT_UI").is_ok_and(|v| v.eq_ignore_ascii_case("series-s"))
}

/// The cave at `cave`: the copy's own store, the output size (and Series S's UI settings when `ui`), `vzeroupper`,
/// and the jump back to `back`.
fn routine(
    cave: u32,
    back: u32,
    (width, height): (u32, u32),
    ui: bool,
) -> Result<Vec<u8>, PatchError> {
    let mut code = COPY_BYTES[..8].to_vec();
    if ui {
        code.extend_from_slice(&[0xc6, 0x86, 0x38, 0x06, 0x00, 0x00, 0x01]);
        code.extend(store(0x63c, 3840));
        code.extend(store(0x640, 2160));
    }
    code.extend(store(0x654, width));
    code.extend(store(0x658, height));
    code.extend_from_slice(&COPY_BYTES[8..]);
    code.push(0xe9);
    let next = cave + code.len() as u32 + 4;
    code.extend_from_slice(&rel32(next, back)?);
    Ok(code)
}

fn expect(finder: &Finder, rva: u32, bytes: &[u8]) -> Result<(), PatchError> {
    match finder.image().read(rva, bytes.len()) {
        Some(found) if found == bytes => Ok(()),
        found => Err(PatchError::Mismatch {
            rva,
            expected: bytes.to_vec(),
            found: found.map(<[u8]>::to_vec).unwrap_or_default(),
        }),
    }
}

/// The patches for an output of `size`: the cave and the hook into it, and with `ui` the UI pool. Refused on
/// another build.
pub fn patches(finder: &Finder, size: (u32, u32), ui: bool) -> Result<Vec<Patch>, PatchError> {
    expect(finder, COPY_STORE, &COPY_BYTES)?;
    expect(finder, UI_POOL, &UI_POOL_BYTES)?;
    let (code_start, code_end) = slack(finder, true)?;
    let cave = code_start + CAVE_AT;
    if cave + CAVE_LEN > code_end - crate::frame_timers::TICK_SLOT {
        return Err(PatchError::TooLong {
            old: (code_end - crate::frame_timers::TICK_SLOT).saturating_sub(cave) as usize,
            new: CAVE_LEN as usize,
        });
    }
    let code = routine(cave, COPY_STORE + COPY_BYTES.len() as u32, size, ui)?;
    if code.len() > CAVE_LEN as usize {
        return Err(PatchError::TooLong {
            old: CAVE_LEN as usize,
            new: code.len(),
        });
    }
    let mut jump = vec![0xe9];
    jump.extend_from_slice(&rel32(COPY_STORE + 5, cave)?);
    let mut pool = vec![0xb9];
    pool.extend_from_slice(&ui_pool(size, ui).to_le_bytes());
    Ok(vec![
        slack_patch(finder, "output size routine", cave, code)?,
        finder.patch_instructions("output size hook", COPY_STORE, COPY_BYTES.len(), &jump)?,
        finder.patch_instructions(
            "UI pool for the output",
            UI_POOL,
            UI_POOL_BYTES.len(),
            &pool,
        )?,
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_are_read_by_name_or_as_width_by_height() {
        assert_eq!(parse("1440p"), Some((2560, 1440)));
        assert_eq!(parse("1920x1080"), Some((1920, 1080)));
        assert_eq!(parse("1921x1080"), None);
        assert_eq!(parse("4000x3000"), None);
    }

    #[test]
    fn the_ui_pool_matches_both_consoles_stock_pools() {
        let x = ui_pool((3840, 2160), false);
        assert!((0x400_0000 - (2 << 20)..=0x400_0000 + (1 << 20)).contains(&x));
        let s = ui_pool((1920, 1080), true);
        assert!(s <= 0x520_0000 && 0x520_0000 - s < 2 << 20);
        assert_eq!(
            ui_pool((2560, 1440), false),
            2 * 2560 * 1536 * 4 + (256 << 10)
        );
    }

    #[test]
    fn the_routine_stores_the_settings_and_jumps_back() {
        let code = routine(0x1000, 0x2000, (2560, 1440), true).unwrap();
        assert_eq!(&code[..8], &COPY_BYTES[..8]);
        assert!(code.windows(4).any(|w| w == 2560u32.to_le_bytes()));
        assert!(code.windows(4).any(|w| w == 1440u32.to_le_bytes()));
        let n = code.len();
        assert_eq!(&code[n - 8..n - 5], &COPY_BYTES[8..]);
        assert_eq!(code[n - 5], 0xe9);
        let rel = i32::from_le_bytes(code[n - 4..].try_into().unwrap());
        assert_eq!((0x1000 + n as i64 + i64::from(rel)) as u32, 0x2000);
    }
}
