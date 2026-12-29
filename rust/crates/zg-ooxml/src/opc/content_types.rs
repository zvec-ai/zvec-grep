//! `[Content_Types].xml` parsing and strict `WordprocessingML` `.docx` admission.

use std::collections::HashMap;

use quick_xml::events::Event;

use crate::error::{OoxmlError, Result};
use crate::xml::{OoxmlNs, XmlBudget, attr_val, new_ns_reader, next_resolved_event, read_attrs};

/// Only standard non-macro, non-template `WordprocessingML` `.docx` main document content type is admitted in Phase 1.
pub const CT_DOCX_MAIN: &str =
    "application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml";

/// Parsed `[Content_Types].xml` lookup table (`Override` takes precedence over `Default`).
#[derive(Debug, Default, Clone)]
pub struct ContentTypes {
    defaults: HashMap<String, String>,
    overrides: HashMap<String, String>,
}

impl ContentTypes {
    /// Resolve the content type for a package-relative part path (case-insensitive per OPC §10.1.2.2).
    #[must_use]
    pub fn content_type_for(&self, part_path: &str) -> Option<&str> {
        let key = format!("/{}", part_path.trim_start_matches('/')).to_ascii_lowercase();
        if let Some(ct) = self.overrides.get(&key) {
            return Some(ct.as_str());
        }
        let ext = part_path
            .rsplit_once('.')
            .map(|(_, e)| e.to_ascii_lowercase())?;
        self.defaults.get(&ext).map(String::as_str)
    }

    /// Verify that `main_part` has the strict Phase-1 `.docx` main document content type.
    /// Rejects `.xlsx`, `.pptx`, `.docm` (macro-enabled), `.dotx`/`.dotm` (templates), and missing declarations.
    pub fn validate_docx_main_part(&self, main_part: &str) -> Result<()> {
        let Some(ct) = self.content_type_for(main_part) else {
            return Err(OoxmlError::UnsupportedContentType(format!(
                "no [Content_Types].xml entry for main document part '{main_part}'"
            )));
        };
        if ct.eq_ignore_ascii_case(CT_DOCX_MAIN) {
            Ok(())
        } else {
            Err(OoxmlError::UnsupportedContentType(format!(
                "expected '{CT_DOCX_MAIN}' for '{main_part}', found '{ct}'"
            )))
        }
    }
}

/// Parse `[Content_Types].xml`.
pub fn parse_content_types(xml: &str, budget: &mut XmlBudget) -> Result<ContentTypes> {
    const PART: &str = "[Content_Types].xml";
    let mut reader = new_ns_reader(xml);
    let mut ct = ContentTypes::default();
    let mut depth = 0usize;

    loop {
        let (ns, ev) = next_resolved_event(&mut reader, PART, budget)?;
        match ev {
            Event::Start(ref e) | Event::Empty(ref e) => {
                let is_empty = matches!(ev, Event::Empty(_));
                let cur_depth = depth + 1;
                budget.check_depth(cur_depth)?;
                if !is_empty {
                    depth = cur_depth;
                }
                if ns != OoxmlNs::ContentTypes && ns != OoxmlNs::None {
                    continue;
                }
                let local = e.local_name();
                match local.as_ref() {
                    "Default" => {
                        let attrs = read_attrs(&reader, e, PART, budget)?;
                        if let (Some(ext), Some(ctype)) = (
                            attr_val(&attrs, OoxmlNs::None, "Extension", true),
                            attr_val(&attrs, OoxmlNs::None, "ContentType", true),
                        ) {
                            ct.defaults
                                .insert(ext.to_ascii_lowercase(), ctype.to_owned());
                        }
                    }
                    "Override" => {
                        let attrs = read_attrs(&reader, e, PART, budget)?;
                        if let (Some(part_name), Some(ctype)) = (
                            attr_val(&attrs, OoxmlNs::None, "PartName", true),
                            attr_val(&attrs, OoxmlNs::None, "ContentType", true),
                        ) {
                            let norm = format!("/{}", part_name.trim_start_matches('/'))
                                .to_ascii_lowercase();
                            ct.overrides.insert(norm, ctype.to_owned());
                        }
                    }
                    _ => {}
                }
            }
            Event::End(_) => {
                depth = depth.saturating_sub(1);
            }
            Event::Eof => break,
            _ => {}
        }
    }
    Ok(ct)
}
