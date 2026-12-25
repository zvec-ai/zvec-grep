//! Multi-dimensional resource budgets frozen for bounded OOXML/DOCX extraction.

/// Resource budgets enforced across ZIP container, XML parsing, styles, tables, and media.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OoxmlLimits {
    /// Maximum raw input `.docx` file size in bytes (v2.2 default: 64 MiB).
    pub max_raw_file_bytes: u64,
    /// Maximum ZIP entry count (default: 4,096).
    pub max_zip_entries: usize,
    /// Maximum ZIP central directory metadata size in bytes checked before indexing (default: 8 MiB).
    pub max_central_directory_bytes: u64,
    /// Maximum actual decompressed bytes for any single XML part (v2.2 default: 32 MiB).
    pub max_single_xml_bytes: u64,
    /// Maximum UTF-8 byte length after character transcoding of any single XML part (default: 64 MiB).
    pub max_transcoded_utf8_bytes: usize,
    /// Cumulative actual decompressed bytes across all XML and media reads (v2.2 default: 256 MiB).
    pub max_total_decompressed_bytes: u64,
    /// Uncompressed part threshold above which a high compression ratio emits a diagnostic warning (8 MiB).
    pub ratio_diagnostic_min_bytes: u64,
    /// Compression ratio threshold for emitting a diagnostic warning (100x).
    pub ratio_diagnostic_threshold: u64,
    /// Uncompressed part threshold above which an extreme ratio triggers strict rejection if enabled (16 MiB).
    pub ratio_strict_min_bytes: u64,
    /// Extreme compression ratio threshold (500x).
    pub ratio_strict_threshold: u64,
    /// Whether to hard-reject parts exceeding `ratio_strict_min_bytes` and `ratio_strict_threshold`.
    pub reject_extreme_ratio: bool,
    /// Maximum XML nesting depth checked on both Start and Empty elements (default: 256).
    pub max_xml_depth: usize,
    /// Maximum total XML events parsed across a single document (default: 4,000,000).
    pub max_xml_events: usize,
    /// Maximum attributes allowed on any single XML element (default: 256).
    pub max_attributes_per_element: usize,
    /// Maximum single XML event payload size in bytes (default: 1 MiB).
    pub max_single_event_bytes: usize,
    /// Maximum style inheritance chain depth (default: 64).
    pub max_style_depth: usize,
    /// Maximum cumulative relationships parsed across all `.rels` parts (default: 65,536).
    pub max_relationships: usize,
    /// Maximum cumulative logical table cells across a document (default: 500,000).
    pub max_table_cells: usize,
    /// Maximum cumulative `MediaOccurrence` count (images + formulas) per document (default: 4,096).
    pub max_media_occurrences: usize,
    /// Maximum embedded image occurrences per document (default: 2,048).
    pub max_image_occurrences: usize,
    /// Maximum display math formula occurrences per document (default: 2,048).
    pub max_formula_occurrences: usize,
}

impl Default for OoxmlLimits {
    fn default() -> Self {
        Self {
            max_raw_file_bytes: 64 * 1024 * 1024,
            max_zip_entries: 4_096,
            max_central_directory_bytes: 8 * 1024 * 1024,
            max_single_xml_bytes: 32 * 1024 * 1024,
            max_transcoded_utf8_bytes: 64 * 1024 * 1024,
            max_total_decompressed_bytes: 256 * 1024 * 1024,
            ratio_diagnostic_min_bytes: 8 * 1024 * 1024,
            ratio_diagnostic_threshold: 100,
            ratio_strict_min_bytes: 16 * 1024 * 1024,
            ratio_strict_threshold: 500,
            reject_extreme_ratio: false,
            max_xml_depth: 256,
            max_xml_events: 4_000_000,
            max_attributes_per_element: 256,
            max_single_event_bytes: 1024 * 1024,
            max_style_depth: 64,
            max_relationships: 65_536,
            max_table_cells: 500_000,
            max_media_occurrences: 4_096,
            max_image_occurrences: 2_048,
            max_formula_occurrences: 2_048,
        }
    }
}
