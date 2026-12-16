//! Generated Slint dashboard components for `scootie-ui`.
//!
//! Kept as its own crate so the generated code and embedded resources do not
//! re-link when only the Rust UI logic changes; the multicall linker layout
//! places this crate before the applet tail.
slint::include_modules!();

#[cfg(test)]
mod fbo_guard;
