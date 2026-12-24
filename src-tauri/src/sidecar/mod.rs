pub mod rrdata;
pub mod xmp;

pub use rrdata::{
    COLOR_TAG_PREFIX, ImageFlag, ImageMetadata, SERIES_TAG_PREFIX, SidecarSummary,
    find_virtual_copy_sidecars, get_color_label, get_series_tags, get_sidecar_path,
    load_sidecar_summary, parse_series_tag, parse_sidecar_name, read_sidecar, remove_series_tag,
    set_color_label, set_series_tag, update_color_label, update_flag, update_rating,
    update_sidecar,
};
pub use xmp::{
    MAX_XMP_BYTES, get_darktable_xmp_path, get_xmp_path, read_xmp_summary, resolve_xmp_path,
    resolve_xmp_paths, sync_summary_to_specific_xmp_paths, sync_summary_to_xmp,
};
