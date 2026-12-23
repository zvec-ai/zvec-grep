use std::io::{self, Write};

use super::definition;
use crate::{
    ColorMode,
    theme::{StatusTheme, clean},
};
use zg_engine::api::definitions::{DefinitionResult, DefinitionSource};

/// Writes exact definition locations, source and signatures for CLI and MCP.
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
    let mut mark_snapshot = result.indexed;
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
        match &item.source {
            Some(DefinitionSource::Complete(text) | DefinitionSource::Truncated(text)) => {
                if mark_snapshot {
                    writeln!(writer, "  [index snapshot]")?;
                    mark_snapshot = false;
                }
                let mut number = symbol.start_line;
                for line in text.lines() {
                    let line = line.replace(|c: char| c.is_control() && c != '\t', " ");
                    writeln!(writer, "  {number} | {line}")?;
                    number += 1;
                }
                if matches!(item.source, Some(DefinitionSource::Truncated(_))) {
                    writeln!(writer, "  … lines {number}-{} omitted", symbol.end_line)?;
                }
            }
            Some(DefinitionSource::Omitted) | None => {
                if let Some(signature) = &item.signature {
                    writeln!(writer, "  {}", signature_preview(signature))?;
                }
                if item.source.is_some() {
                    writeln!(
                        writer,
                        "  … source omitted (byte limit); read the file range above"
                    )?;
                }
            }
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
