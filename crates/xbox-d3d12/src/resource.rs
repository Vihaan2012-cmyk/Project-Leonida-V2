//! Resources: committed, placed at a game address, reserved; their GPU addresses and console layouts.

pub mod desc;
pub mod dump;
pub mod host;
pub mod image;
pub mod layout;
pub mod shared;
pub mod store;
pub mod texel_watch;
pub mod tiling;
pub mod va;

pub use store::{HeapKind, Origin, Resource, ResourceError, ResourceId, Resources};

#[cfg(test)]
mod tiling_tests;

#[cfg(test)]
mod layout_tests;

#[cfg(test)]
mod desc_tests;

#[cfg(test)]
mod va_tests;

#[cfg(test)]
mod image_tests;

#[cfg(test)]
mod shared_tests;

#[cfg(test)]
mod store_tests;

#[cfg(test)]
mod release_tests;
