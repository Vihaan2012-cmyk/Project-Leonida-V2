use std::path::PathBuf;

use anyhow::{Result, bail};
use game_package::{Manifest, default_roots, find_packages, match_version};

/// How many folder levels below each search root a package may be.
const SEARCH_DEPTH: usize = 2;

/// The game folder to use: the one given, or the only supported copy found on this PC.
/// Has the NVIDIA driver keep its own shader cache in the game's folder (`Leonida Cache/NVIDIA`), unless
/// `__GL_SHADER_DISK_CACHE_PATH` already names a place, rather than under the user's profile on the system drive,
/// which parallel pipeline builds kept busy. Call it before any other thread starts.
#[allow(unsafe_code)]
pub fn place_driver_cache(game: &std::path::Path) {
    const VARIABLE: &str = "__GL_SHADER_DISK_CACHE_PATH";
    if std::env::var_os(VARIABLE).is_some() {
        return;
    }
    let folder = game.join("Leonida Cache").join("NVIDIA");
    if std::fs::create_dir_all(&folder).is_ok() {
        // SAFETY: the caller runs before any other thread, so nothing reads the environment concurrently.
        unsafe { std::env::set_var(VARIABLE, &folder) };
    }
}

pub fn resolve_game(given: Option<&PathBuf>, manifests: &[Manifest]) -> Result<PathBuf> {
    if let Some(path) = given {
        if !path.is_dir() {
            bail!("game folder not found: {}", path.display());
        }
        return Ok(path.clone());
    }
    let candidates: Vec<PathBuf> = find_packages(&default_roots(), SEARCH_DEPTH)
        .into_iter()
        .filter(|path| match_version(path, manifests).is_some())
        .collect();
    match candidates.as_slice() {
        [] => bail!(
            "no supported copy of the game was found in Downloads, Desktop, Documents, Games, your home folder or \
             the top of any drive. Pass --game <folder> (the folder that holds MicrosoftGame.Config)."
        ),
        [only] => Ok(only.clone()),
        many => {
            let list: Vec<String> = many
                .iter()
                .map(|path| format!("  {}", path.display()))
                .collect();
            bail!(
                "more than one copy was found; pick one with --game:\n{}",
                list.join("\n")
            )
        }
    }
}
