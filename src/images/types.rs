use std::path::PathBuf;

use image::metadata::Orientation;

use super::probe::DecoderWorkBuffers;
use super::source::FileStamp;
use crate::terminal::TerminalTheme;

pub(super) const MAX_FILE_BYTES: u64 = 50 * 1024 * 1024;
pub(super) const MAX_IMAGE_DIM: u32 = 16_384;
pub(super) const MAX_IMAGE_PIXELS: u64 = 64_000_000;
pub(super) const MAX_DECODE_ALLOC: u64 = 256 * 1024 * 1024;
pub(super) const MAX_HEADER_ENTRIES: usize = 256;
pub(super) const MAX_FAILED_ENTRIES: usize = 256;
pub(super) const MAX_CACHED_IMAGES: usize = 64;
pub(super) const MAX_CACHED_BYTES: usize = 32 * 1024 * 1024;
pub(super) const MAX_TRANSIENT_RETRIES: u8 = 3;
pub(super) const TRANSIENT_RETRY_BASE_MS: u64 = 500;
pub(super) const WORKER_RESPONSE_BOUND: usize = 4;
pub(super) const MAX_PENDING_OPENS: usize = 8;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct CellSize {
    pub width: u16,
    pub height: u16,
}

impl Default for CellSize {
    fn default() -> Self {
        Self {
            width: 10,
            height: 20,
        }
    }
}

impl CellSize {
    pub fn detect() -> Self {
        let Ok(ws) = crossterm::terminal::window_size() else {
            return Self::default();
        };
        if ws.columns == 0 || ws.rows == 0 || ws.width == 0 || ws.height == 0 {
            return Self::default();
        }
        let width = (ws.width / ws.columns).clamp(4, 64);
        let height = (ws.height / ws.rows).clamp(6, 128);
        Self { width, height }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ImageMode {
    Block,
    Inline,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OpenTarget {
    Local(PathBuf),
    Remote(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ResolvedSource {
    Local(PathBuf),
    Remote(String),
    Invalid(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FallbackKind {
    Plain,
    Remote,
    Missing,
    Error,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReadyImage {
    pub id: u32,
    pub cols: u16,
    pub rows: u16,
    pub px_w: u32,
    pub px_h: u32,
    pub caption: Option<String>,
    pub open_target: Option<OpenTarget>,
}

#[cfg(test)]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LoadingImage {
    pub cols: u16,
    pub rows: u16,
    pub caption: Option<String>,
    pub open_target: Option<OpenTarget>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FallbackImage {
    pub label: String,
    pub kind: FallbackKind,
    pub open_target: Option<OpenTarget>,
}

#[cfg(test)]
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ImageDisplay {
    Ready(ReadyImage),
    Loading(LoadingImage),
    Fallback(FallbackImage),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum PlannedDisplay {
    Ready(ReadyImage, DecodeKey),
    Pending {
        key: DecodeKey,
        cols: u16,
        rows: u16,
        caption: Option<String>,
        open_target: Option<OpenTarget>,
    },
    Fallback(FallbackImage),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum AdmitOutcome {
    Ready { id: u32, px_w: u32, px_h: u32 },
    Loading,
    Deferred,
    Failed(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DisplayLayout {
    pub cols: u16,
    pub rows: u16,
    pub canvas_w: u32,
    pub canvas_h: u32,
    pub draw_w: u32,
    pub draw_h: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct FileDecodeSource {
    pub(super) stamp: FileStamp,
    pub(super) probed_dims: (u32, u32),
    pub(super) orientation: Orientation,
    pub(super) decoder_buffers: DecoderWorkBuffers,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct MathDecodeSource {
    pub(super) latex: String,
    pub(super) display: bool,
    pub(super) theme: TerminalTheme,
    pub(super) font_size_milli: u32,
    pub(super) padding_milli: u32,
    pub(super) y_offset: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum DecodeSource {
    File(FileDecodeSource),
    Math(MathDecodeSource),
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct DecodeKey {
    pub(super) source: DecodeSource,
    pub(super) canvas_w: u32,
    pub(super) canvas_h: u32,
    pub(super) draw_w: u32,
    pub(super) draw_h: u32,
    pub(super) center_y: bool,
}

impl DecodeKey {
    pub(super) fn file_stamp(&self) -> Option<&FileStamp> {
        match &self.source {
            DecodeSource::File(file) => Some(&file.stamp),
            DecodeSource::Math(_) => None,
        }
    }

    pub(crate) fn math_latex(&self) -> Option<&str> {
        match &self.source {
            DecodeSource::Math(math) => Some(&math.latex),
            DecodeSource::File(_) => None,
        }
    }
}
