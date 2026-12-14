//! Reusable, framework-independent Liquid Glass UI component library backed by
//! our real D3D11 HLSL optical controls shader (`shaders/glass_controls.hlsl`).
//!
//! Every component (`button`, `toggle`, `slider`, `badge`) is self-contained, owns its
//! own 144Hz spring physics and hit-testing, and emits GPU primitives + optional track/label
//! paints so any native DirectComposition Liquid Glass window can compose them cleanly.

pub mod badge;
pub mod button;
pub mod primitive;
pub mod raster;
pub mod slider;
pub mod spring;
pub mod toggle;
