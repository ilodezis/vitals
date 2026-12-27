//! Lab results & parser service. Public surface mirrors
//! `vitals/services/labs_service.py`.

pub use crate::labs_data::{
    CRITICAL_MARGIN, CRITICAL_WIDTH_FACTOR, DIFFERENTIAL, EXTRACT_SYSTEM, OUT_OF_RANGE_KEY,
    RETEST_DUE_KEY, VALUE_ABS_MAX,
};
pub use crate::labs_logic::{
    base_marker_key, compute_flag, compute_flag_with, convertible, display_decimals,
    effective_flag, effective_range, format_general, group_lab_results, is_critical,
    is_implausible, is_out_of_range, lab_flag, normalize_extracted, normalize_marker,
    parse_date_value, parse_num_value, rule_value, unit_class, units_compatible, ExtractedRow,
    GroupedLabResult, LabFreshness, LabsGrouping, LATEST_WINDOW_DAYS,
};

pub use crate::labs_alerts::refresh_alerts;
pub use crate::labs_catalog::{
    create_marker, defer_retest, ensure_marker, get_marker, get_marker_by_id, list_markers,
    marker_for_unit, markers_map, update_marker,
};
pub use crate::labs_collect::{
    classify_marker_category, collect, collect_with_catalog, collect_with_catalog_opts,
};
pub use crate::labs_extract::{
    confirm_extracted, confirm_upload, extract_from_file, extract_with_urls, parse_upload,
    parse_upload_with_vision, reject_upload,
};
pub use crate::labs_ingest::ingest_extracted;
pub use crate::labs_results::{
    add_result, bulk_add_results, bulk_delete_results, delete_result, get_result, grouping,
    latest_per_marker, list_markers_for_view, list_results, list_results_range, marker_history,
    resolve_latest, update_result, update_result_with_override,
};
pub use crate::labs_types::{
    ConfirmResult, HistoryPoint, IngestSummary, LabLlmClient, LabPreview, MarkerInput, MarkerLike,
    MarkerPatch, NewLabResult, UpdateLabResult, UploadParseResult,
};
pub use crate::vision_support::new_file_key as upload_file_key;
