//! Everything related to text, fonts, text layout, cursors etc.

pub mod cursor;
mod font;
mod fonts;
pub mod hinted;
mod text_layout;
mod text_layout_types;

/// One `\t` character is this many spaces wide.
pub const TAB_SIZE: usize = 4;

pub use {
    fonts::{FontData, FontDefinitions, FontFamily, FontId, FontTweak, Fonts, FontsImpl},
    text_layout::layout,
    text_layout_types::*,
};

/// Suggested character to use to replace those in password text fields.
pub const PASSWORD_REPLACEMENT_CHAR: char = '•';

/// RustCord: whether glyphs that are never drawn with LCD antialiasing (the
/// icon fonts) mark themselves with a negative v in their texture
/// coordinates. That is how the glow shader tells them apart (it takes the
/// absolute value), but a renderer that samples the texture as it is, as
/// egui-wgpu does, then reads the wrong row of the atlas and draws nothing.
/// Turned off for wgpu (see `main`).
static GRAY_V_SIGN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);

/// RustCord: see [`GRAY_V_SIGN`]: true for the glow renderer, false for wgpu.
pub fn set_gray_v_sign(negative: bool) {
    GRAY_V_SIGN.store(negative, std::sync::atomic::Ordering::Relaxed);
}

/// RustCord: see [`GRAY_V_SIGN`].
pub(crate) fn gray_v_sign() -> bool {
    GRAY_V_SIGN.load(std::sync::atomic::Ordering::Relaxed)
}
