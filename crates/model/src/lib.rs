//! The GridCraft document model: workbooks, sheets, a copy-on-write cell store, interned
//! styles, defined names, tables, conditional formats, validation, comments, charts and print
//! settings. Pure data; calculation lives in `gridcraft-calc`.
#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unimplemented, clippy::todo, clippy::unreachable)]
#![forbid(unsafe_code)]

pub mod b64;
pub mod cell;
mod cellmap;
pub mod custom_properties;
pub mod features;
pub mod macros;
pub mod paper;
pub mod password;
pub mod preserved;
pub mod python;
pub mod sheet;
pub mod shift;
pub mod store;
pub mod style;
pub mod workbook;

pub use cell::{Cell, CellPicture, Formula, FormulaText};
pub use custom_properties::CustomProperties;
pub use features::*;
pub use macros::*;
pub use password::PasswordHash;
pub use preserved::{DroppedPart, Preserved, PreservedChart, PreservedPart, PreservedRel, PreservedSheet, PreservedXml};
pub use python::{PyCode, PyOutput};
pub use sheet::{DEFAULT_COL_WIDTH, DEFAULT_ROW_HEIGHT, LineIndex, Sheet, SheetUid, SheetViewMode, SheetViewZooms, Visibility, points_to_chars};
pub use shift::{RewriteError, range_after, rehost_rule};
pub use store::CellStore;
pub use style::{
    Alignment, BorderLine, BorderStyle, Borders, Color, Fill, Font, HAlign, NumFmt, PatternType, ReadingOrder, Style, StyleId, StyleTable, Theme,
    Underline, VAlign, VertAlign,
};
pub use workbook::{
    CalcMode, CalcSettings, DefinedName, DefinedNames, DocProps, EQUATION_BUDGET_MESSAGE, IndirectReferenceSyntax, MAX_EQUATION_LAYOUT_BYTES,
    NamesMut, PhoneticProps, PhoneticRun, PhoneticString, RefHost, ScriptDefault, ShowObjects, TextDefaults, Workbook, WorkbookView,
    WriteReservation,
};

#[cfg(any(test, feature = "test-support"))]
pub use store::{
    cell_update_calls, hinted_band_copies, hinted_pool_jobs, hinted_rewrite_cells, hinted_row_lookups, move_cols_copied_bands, move_cols_fused_rows,
    move_cols_in_place_rows, move_cols_pair_slack, move_cols_parallel_chunks, move_cols_reinserted_cells, parallel_hint_chunks,
    reset_cell_update_calls, reset_hinted_band_copies, reset_hinted_pool_jobs, reset_hinted_rewrite_cells, reset_hinted_row_lookups,
    reset_move_cols_counters, reset_parallel_hint_chunks, reset_retained_charge_workers, reset_rows_moved, reset_used_range_counters,
    retained_charge_workers, rows_put_cells, rows_taken_cells, used_range_cached, used_range_scans,
};
#[cfg(any(test, feature = "test-support"))]
pub use workbook::{
    reset_rewrite_formulas_adjusted, reset_rewrite_formulas_in_place, reset_rewrite_formulas_read, rewrite_formulas_adjusted,
    rewrite_formulas_in_place, rewrite_formulas_read,
};

/// Font used for new workbooks. Only a name: renderers substitute an available open font
/// (e.g. the metric-compatible Carlito) when it isn't installed.
pub const DEFAULT_FONT: &str = "Calibri";
pub const DEFAULT_FONT_SIZE: f32 = 11.0;
