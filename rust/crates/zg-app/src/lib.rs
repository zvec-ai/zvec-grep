//! Request handling and result presentation shared by the CLI and MCP.

mod authorization;
mod highlight;
mod managed_rg;
mod path_lookup;
mod paths;
mod preview;
mod render;
mod setup;
pub mod theme;

use clap::ValueEnum;

pub use authorization::use_fts_only;
pub use managed_rg::{
    ManagedRgArgumentError, ParsedRgArgs, files_options, parse_byte_size, parse_managed_rg_args,
    parse_rg_args, takes_separate_value as managed_rg_takes_separate_value,
};
pub use path_lookup::write_path_lookup;
pub use paths::output_path;
pub use render::{
    drop_cleanup_notice, rg_path_heading, rg_warnings, write_context_status,
    write_context_status_with_options, write_context_with_options, write_definitions,
    write_mcp_context, write_relationships,
};
pub use setup::missing_image_index_error;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, ValueEnum)]
pub enum ColorMode {
    #[default]
    Auto,
    Always,
    Never,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, ValueEnum)]
pub enum PreviewMode {
    None,
    #[default]
    Short,
    Full,
    Detail,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct OutputOptions {
    pub debug: bool,
    pub trace: bool,
    pub preview: PreviewMode,
    pub color: ColorMode,
    pub workspace_status: WorkspaceStatus,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum WorkspaceStatus {
    /// Show the existing diagnostics and hit labels for shared renderers.
    #[default]
    Automatic,
    /// Omit workspace freshness diagnostics and indexed hit status from CLI queries.
    Hidden,
    /// Report the workspace status even when the index is fresh.
    Check,
}
