use std::io::{self, Write};

use super::definition;
use crate::{
    ColorMode,
    theme::{StatusTheme, clean},
};
use zg_engine::api::definitions::DefinitionResult;

/// Writes exact definition locations and available signatures for CLI and MCP.
///
/// # Errors
/// Returns the underlying writer error.
pub fn write_definitions(
    mut writer: impl Write,
    result: &DefinitionResult,
    color: ColorMode,
    terminal: bool,
) -> io::Result<()> {
    let theme = StatusTheme::new(color, terminal);
    if result.matches.is_empty() {
        writeln!(writer, "No matches.")?;
    }
    for item in &result.matches {
        let symbol = &item.symbol;
        write!(writer, "{}", definition(symbol, theme))?;
        if symbol.end_line > symbol.start_line {
            write!(writer, "-{}", symbol.end_line)?;
        }
        if item.declaration {
            write!(writer, " (declaration)")?;
        }
        writeln!(writer)?;
        if let Some(signature) = &item.signature {
            writeln!(writer, "  {}", signature_preview(signature))?;
        }
    }
    if result.scan_incomplete {
        writeln!(
            writer,
            "{}",
            theme.warning("... source scan incomplete; narrow the globs or use an index")
        )?;
    }
    if result.truncated {
        writeln!(
            writer,
            "{}",
            theme.warning("... more matches omitted; narrow the scope or globs")
        )?;
    }
    Ok(())
}

fn signature_preview(signature: &str) -> String {
    const MAX_CHARS: usize = 512;
    let mut chars = signature.chars();
    let mut preview: String = chars.by_ref().take(MAX_CHARS).collect();
    if chars.next().is_some() {
        preview.pop();
        preview.push('…');
    }
    clean(&preview)
}

#[cfg(test)]
mod tests {
    use super::signature_preview;
    #[test]
    fn signature_preview_keeps_the_marker_inside_the_character_limit() {
        let prefix = "名".repeat(511);
        let exact = format!("{prefix}🦀");
        assert_eq!(signature_preview(&exact), exact);
        assert_eq!(
            signature_preview(&format!("{exact}x")),
            format!("{prefix}…")
        );
        assert_eq!(signature_preview("fn f(\nx: i32\t)"), "fn f( x: i32 )");
    }
}
