use std::path::PathBuf;

use image::metadata::Orientation;

use super::probe::SupportedFormat;
use super::source::FileStamp;
use crate::terminal::event::WindowPixels;

pub(super) const MAX_HEADER_ENTRIES: usize = 256;
pub(super) const MAX_FAILED_ENTRIES: usize = 256;
pub(super) const MAX_CACHED_IMAGES: usize = 64;
pub(super) const MAX_CACHED_BYTES: usize = 32 * 1024 * 1024;
pub(super) const WORKER_RESPONSE_BOUND: usize = 4;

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

/// Whether a single Kitty placement renders 1:1 in pixels or asks the terminal
/// to scale into its reserved cell rectangle.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum PlacementSizing {
    /// Omit `c=`/`r=` so the terminal draws the transmitted pixels 1:1 without
    /// rescaling to fit fractional cell pitches.
    PixelExact,
    /// Emit `c=`/`r=` so the terminal fits the placement into `cols` by `rows`.
    #[default]
    FitCells,
}

/// Terminal cell pixel metrics used when emitting Kitty graphics placements.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum PlacementMode {
    /// Cell pixel dimensions were measured from the terminal; omit `c=`/`r=`
    /// whenever the source rectangle fits within `cols * cell.width` by
    /// `rows * cell.height`.
    PixelExact(CellSize),
    /// Cell pixel dimensions are estimated or unavailable; always emit
    /// `c=`/`r=` so placements stay bounded to their reserved cells.
    #[default]
    FitCells,
}

impl PlacementMode {
    pub fn sizing_for(
        self,
        src_w: u32,
        src_h: u32,
        cols: u16,
        rows: u16,
    ) -> PlacementSizing {
        match self {
            Self::PixelExact(cell) => {
                let max_w = u32::from(cols).saturating_mul(u32::from(cell.width.max(1)));
                let max_h = u32::from(rows).saturating_mul(u32::from(cell.height.max(1)));
                if src_w <= max_w && src_h <= max_h {
                    PlacementSizing::PixelExact
                } else {
                    PlacementSizing::FitCells
                }
            }
            Self::FitCells => PlacementSizing::FitCells,
        }
    }
}

impl CellSize {
    /// Derives cell pixel dimensions and placement sizing from reported
    /// terminal window pixel geometry.
    ///
    /// Uses [`PlacementSizing::PixelExact`] only when the reported dimensions
    /// yield an unclamped cell pitch; otherwise falls back to
    /// [`PlacementSizing::FitCells`] so placements stay bounded inside their
    /// reserved cell grid.
    pub fn measure_window_pixels(ws: WindowPixels) -> (Self, PlacementSizing) {
        if ws.cols == 0 || ws.rows == 0 || ws.pixel_width == 0 || ws.pixel_height == 0 {
            return (Self::default(), PlacementSizing::FitCells);
        }
        let raw_w = ws.pixel_width / ws.cols;
        let raw_h = ws.pixel_height / ws.rows;
        let width = raw_w.clamp(4, 64);
        let height = raw_h.clamp(6, 128);
        let sizing = if width == raw_w && height == raw_h {
            PlacementSizing::PixelExact
        } else {
            PlacementSizing::FitCells
        };
        (Self { width, height }, sizing)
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
    pub(super) format: SupportedFormat,
    pub(super) orientation: Orientation,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct MathDecodeSource {
    pub(super) latex: String,
    pub(super) display: bool,
    pub(super) ink: [u8; 3],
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

    pub(super) fn canvas_bytes(&self) -> usize {
        (self.canvas_w as usize)
            .saturating_mul(self.canvas_h as usize)
            .saturating_mul(4)
    }
}

#[cfg(test)]
mod tests {
    use super::CellSize;
    use super::PlacementMode;
    use super::PlacementSizing;
    use crate::terminal::event::WindowPixels;

    #[test]
    fn measure_window_pixels_distinguishes_exact_from_clamped_and_missing() {
        let (cell, sizing) = CellSize::measure_window_pixels(WindowPixels {
            cols: 100,
            rows: 40,
            pixel_width: 1210,
            pixel_height: 980,
        });
        assert_eq!(
            cell,
            CellSize {
                width: 12,
                height: 24,
            }
        );
        assert_eq!(sizing, PlacementSizing::PixelExact);

        let (missing_cell, missing_sizing) = CellSize::measure_window_pixels(WindowPixels {
            cols: 100,
            rows: 40,
            pixel_width: 0,
            pixel_height: 980,
        });
        assert_eq!(missing_cell, CellSize::default());
        assert_eq!(missing_sizing, PlacementSizing::FitCells);

        let (clamped_cell, clamped_sizing) = CellSize::measure_window_pixels(WindowPixels {
            cols: 100,
            rows: 40,
            pixel_width: 200,
            pixel_height: 960,
        });
        assert_eq!(
            clamped_cell,
            CellSize {
                width: 4,
                height: 24,
            }
        );
        assert_eq!(clamped_sizing, PlacementSizing::FitCells);
    }

    #[test]
    fn placement_mode_falls_back_to_fit_cells_when_source_exceeds_box() {
        let mode = PlacementMode::PixelExact(CellSize {
            width: 10,
            height: 20,
        });
        assert_eq!(
            mode.sizing_for(820, 480, 82, 24),
            PlacementSizing::PixelExact
        );
        assert_eq!(mode.sizing_for(821, 480, 82, 24), PlacementSizing::FitCells);
        assert_eq!(mode.sizing_for(820, 481, 82, 24), PlacementSizing::FitCells);
        assert_eq!(
            PlacementMode::FitCells.sizing_for(40, 20, 4, 1),
            PlacementSizing::FitCells
        );
    }
}
