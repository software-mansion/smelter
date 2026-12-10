use decklink::{DisplayModeType, PixelFormat};

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub(super) struct Format {
    pub display_mode: DisplayModeType,
    pub pixel_format: PixelFormat,
}
