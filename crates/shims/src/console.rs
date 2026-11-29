//! Which console the game is told it runs on: Series X unless `LEONIDA_CONSOLE=series-s`. The game reads the model
//! from the registry (`ConsoleMode` under `HKLM\Software\Microsoft\Windows NT\CurrentVersion\OEM`) and sizes its
//! render targets and memory budgets by it; Series S takes much less of both.

use std::sync::OnceLock;

pub fn series_s() -> bool {
    static SERIES_S: OnceLock<bool> = OnceLock::new();
    *SERIES_S.get_or_init(|| {
        std::env::var("LEONIDA_CONSOLE").is_ok_and(|v| {
            let v = v.to_ascii_lowercase().replace(['-', '_', ' '], "");
            matches!(v.as_str(), "s" | "seriess" | "lockhart")
        })
    })
}

/// The `ConsoleMode` value of the model: 0x64 for Series X, 0x60 for Series S.
pub fn console_mode() -> u32 {
    if series_s() { 0x60 } else { 0x64 }
}

/// The memory a title has on the model: 13.5 GiB on Series X (10 GiB GPU-optimal and 3.5 GiB standard), 7,776 MiB
/// on Series S.
pub fn title_memory() -> u64 {
    if series_s() { 7_776 << 20 } else { 27 << 29 }
}

/// The part of [`title_memory`] that is GPU-optimal: 10 GiB on Series X, none on Series S (one range).
pub fn gpu_optimal_memory() -> u64 {
    if series_s() { 0 } else { 10 << 30 }
}

pub fn name() -> &'static str {
    if series_s() {
        "Xbox Series S"
    } else {
        "Xbox Series X"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_models_report_their_values() {
        assert_eq!(27u64 << 29, 13_824 << 20);
        assert!(console_mode() == 0x64 || console_mode() == 0x60);
        assert!(title_memory() >= 7_776 << 20);
    }
}
