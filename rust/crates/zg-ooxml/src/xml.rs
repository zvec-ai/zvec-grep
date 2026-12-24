//! Unified `quick-xml 0.42` namespace-aware reader, XML resource budgeting,
//! Transitional/Strict OOXML namespace normalization, and ISO/IEC 29500-3 Markup Compatibility.

use std::collections::{HashMap, HashSet};

use quick_xml::events::{BytesStart, Event};
use quick_xml::name::{Namespace, QName, ResolveResult};
use quick_xml::{NsReader, XmlVersion};

use crate::error::{OoxmlError, Result};
use crate::limits::OoxmlLimits;

// --- Transitional & Strict OOXML Namespace URIs ---

pub const NS_W_TRANSITIONAL: &str = "http://schemas.openxmlformats.org/wordprocessingml/2006/main";
pub const NS_W_STRICT: &str = "http://purl.oclc.org/ooxml/wordprocessingml/main";

pub const NS_R_TRANSITIONAL: &str =
    "http://schemas.openxmlformats.org/officeDocument/2006/relationships";
pub const NS_R_STRICT: &str = "http://purl.oclc.org/ooxml/officeDocument/relationships";

pub const NS_M_TRANSITIONAL: &str = "http://schemas.openxmlformats.org/officeDocument/2006/math";
pub const NS_M_STRICT: &str = "http://purl.oclc.org/ooxml/officeDocument/math";

pub const NS_WP_TRANSITIONAL: &str =
    "http://schemas.openxmlformats.org/drawingml/2006/wordprocessingDrawing";
pub const NS_WP_STRICT: &str = "http://purl.oclc.org/ooxml/drawingml/wordprocessingDrawing";

pub const NS_A_TRANSITIONAL: &str = "http://schemas.openxmlformats.org/drawingml/2006/main";
pub const NS_A_STRICT: &str = "http://purl.oclc.org/ooxml/drawingml/main";

pub const NS_PIC_TRANSITIONAL: &str = "http://schemas.openxmlformats.org/drawingml/2006/picture";
pub const NS_PIC_STRICT: &str = "http://purl.oclc.org/ooxml/drawingml/picture";

pub const NS_MC: &str = "http://schemas.openxmlformats.org/markup-compatibility/2006";
pub const NS_WPS: &str = "http://schemas.microsoft.com/office/word/2010/wordprocessingShape";
pub const NS_WPG: &str = "http://schemas.microsoft.com/office/word/2010/wordprocessingGroup";
pub const NS_VML: &str = "urn:schemas-microsoft-com:vml";
pub const NS_OFFICE: &str = "urn:schemas-microsoft-com:office:office";
pub const NS_ADEC: &str = "http://schemas.microsoft.com/office/drawing/2017/decorative";
pub const NS_XML: &str = "http://www.w3.org/XML/1998/namespace";

pub const NS_PKG_RELS: &str = "http://schemas.openxmlformats.org/package/2006/relationships";
pub const NS_CONTENT_TYPES: &str = "http://schemas.openxmlformats.org/package/2006/content-types";
pub const NS_DC: &str = "http://purl.org/dc/elements/1.1/";
pub const NS_DCTERMS: &str = "http://purl.org/dc/terms/";
pub const NS_CP: &str = "http://schemas.openxmlformats.org/package/2006/metadata/core-properties";

/// Canonicalized OOXML namespace family (unifies Transitional and Strict URIs).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum OoxmlNs {
    Word,
    Relationships,
    Math,
    WpDrawing,
    DrawingMain,
    Picture,
    MarkupCompat,
    WordShape,
    WordGroup,
    Vml,
    Office,
    Decorative,
    Xml,
    PackageRels,
    ContentTypes,
    DublinCore,
    DublinCoreTerms,
    CoreProperties,
    None,
    Other,
}

/// Normalize a resolved XML namespace into a canonical [`OoxmlNs`].
#[must_use]
pub fn classify_ns(resolved: &ResolveResult<'_>) -> OoxmlNs {
    match resolved {
        ResolveResult::Unbound | ResolveResult::Unknown(_) => OoxmlNs::None,
        ResolveResult::Bound(Namespace(uri)) => match *uri {
            NS_W_TRANSITIONAL | NS_W_STRICT => OoxmlNs::Word,
            NS_R_TRANSITIONAL | NS_R_STRICT => OoxmlNs::Relationships,
            NS_M_TRANSITIONAL | NS_M_STRICT => OoxmlNs::Math,
            NS_WP_TRANSITIONAL | NS_WP_STRICT => OoxmlNs::WpDrawing,
            NS_A_TRANSITIONAL | NS_A_STRICT => OoxmlNs::DrawingMain,
            NS_PIC_TRANSITIONAL | NS_PIC_STRICT => OoxmlNs::Picture,
            NS_MC => OoxmlNs::MarkupCompat,
            NS_WPS => OoxmlNs::WordShape,
            NS_WPG => OoxmlNs::WordGroup,
            NS_VML => OoxmlNs::Vml,
            NS_OFFICE => OoxmlNs::Office,
            NS_ADEC => OoxmlNs::Decorative,
            NS_XML => OoxmlNs::Xml,
            NS_PKG_RELS => OoxmlNs::PackageRels,
            NS_CONTENT_TYPES => OoxmlNs::ContentTypes,
            NS_DC => OoxmlNs::DublinCore,
            NS_DCTERMS => OoxmlNs::DublinCoreTerms,
            NS_CP => OoxmlNs::CoreProperties,
            _ => OoxmlNs::Other,
        },
    }
}

/// Returns `true` if `uri` is in our `WordprocessingML` supported capability set for `mc:Choice/@Requires`.
#[must_use]
pub fn is_supported_namespace_uri(uri: &str) -> bool {
    matches!(
        uri,
        NS_W_TRANSITIONAL
            | NS_W_STRICT
            | NS_R_TRANSITIONAL
            | NS_R_STRICT
            | NS_M_TRANSITIONAL
            | NS_M_STRICT
            | NS_WP_TRANSITIONAL
            | NS_WP_STRICT
            | NS_A_TRANSITIONAL
            | NS_A_STRICT
            | NS_PIC_TRANSITIONAL
            | NS_PIC_STRICT
            | NS_MC
            | NS_WPS
            | NS_WPG
            | NS_VML
            | NS_OFFICE
            | NS_ADEC
            | NS_XML
    )
}

/// Shared XML event and depth budget tracked across all XML parts of one document.
#[derive(Debug, Clone)]
pub struct XmlBudget {
    max_depth: usize,
    max_events: usize,
    max_attrs: usize,
    max_event_bytes: usize,
    events_used: usize,
}

impl XmlBudget {
    /// Construct a new budget from [`OoxmlLimits`].
    #[must_use]
    pub const fn new(limits: &OoxmlLimits) -> Self {
        Self {
            max_depth: limits.max_xml_depth,
            max_events: limits.max_xml_events,
            max_attrs: limits.max_attributes_per_element,
            max_event_bytes: limits.max_single_event_bytes,
            events_used: 0,
        }
    }

    /// Charge one XML event and verify single-event byte cap.
    pub fn charge_event(&mut self, event_bytes: usize) -> Result<()> {
        self.events_used = self.events_used.saturating_add(1);
        if self.events_used > self.max_events {
            return Err(OoxmlError::BudgetExceeded {
                kind: "xml_events",
                limit: self.max_events as u64,
                observed: self.events_used as u64,
            });
        }
        if event_bytes > self.max_event_bytes {
            return Err(OoxmlError::BudgetExceeded {
                kind: "xml_single_event_bytes",
                limit: self.max_event_bytes as u64,
                observed: event_bytes as u64,
            });
        }
        Ok(())
    }

    /// Validate XML element nesting depth (called for BOTH `Start` and `Empty` elements).
    pub fn check_depth(&self, depth: usize) -> Result<()> {
        if depth > self.max_depth {
            return Err(OoxmlError::BudgetExceeded {
                kind: "xml_depth",
                limit: self.max_depth as u64,
                observed: depth as u64,
            });
        }
        Ok(())
    }

    /// Validate attribute count on one element.
    pub fn check_attrs(&self, count: usize) -> Result<()> {
        if count > self.max_attrs {
            return Err(OoxmlError::BudgetExceeded {
                kind: "xml_attributes_per_element",
                limit: self.max_attrs as u64,
                observed: count as u64,
            });
        }
        Ok(())
    }
}

/// Validated, decoded XML attribute with canonical namespace and local name.
#[derive(Debug, Clone)]
pub struct XmlAttr {
    pub ns: OoxmlNs,
    pub local: String,
    pub value: String,
}

/// Validate element attributes against `budget`, rejecting undeclared prefixes and unresolvable entities.
pub fn read_attrs(
    reader: &NsReader<&[u8]>,
    elem: &BytesStart<'_>,
    part: &str,
    budget: &XmlBudget,
) -> Result<Vec<XmlAttr>> {
    reject_undeclared_qname(reader, elem.name(), part)?;

    let mut attrs = Vec::new();
    for attr_res in elem.attributes() {
        let attr = attr_res.map_err(|err| OoxmlError::XmlError {
            part: part.to_owned(),
            detail: format!("malformed XML attribute: {err}"),
        })?;
        budget.check_attrs(attrs.len() + 1)?;

        let key = attr.key.as_ref();
        if key == "xmlns" || key.starts_with("xmlns:") {
            continue;
        }
        reject_undeclared_attr_qname(reader, attr.key, part)?;
        let (ns_res, local_name) = reader.resolver().resolve_attribute(attr.key);
        let ns = classify_ns(&ns_res);
        let local = local_name.as_ref().to_owned();
        let value = attr
            .normalized_value(XmlVersion::Explicit1_0)
            .map_err(|err| OoxmlError::XmlError {
                part: part.to_owned(),
                detail: format!("invalid or unsupported XML entity in attribute '{local}': {err}"),
            })?
            .into_owned();
        attrs.push(XmlAttr { ns, local, value });
    }
    Ok(attrs)
}

/// Reject an element whose `QName` has an explicit prefix not bound in `reader`.
pub fn reject_undeclared_qname(
    reader: &NsReader<&[u8]>,
    qname: QName<'_>,
    part: &str,
) -> Result<()> {
    let raw = qname.as_ref();
    if raw.contains(':') {
        let (resolved, _) = reader.resolver().resolve_element(qname);
        if matches!(resolved, ResolveResult::Unbound | ResolveResult::Unknown(_)) {
            return Err(OoxmlError::XmlError {
                part: part.to_owned(),
                detail: format!("undeclared namespace prefix on element <{raw}>"),
            });
        }
    }
    Ok(())
}

fn reject_undeclared_attr_qname(
    reader: &NsReader<&[u8]>,
    qname: QName<'_>,
    part: &str,
) -> Result<()> {
    let raw = qname.as_ref();
    if raw.contains(':') && !raw.starts_with("xml:") {
        let (resolved, _) = reader.resolver().resolve_attribute(qname);
        if matches!(resolved, ResolveResult::Unbound | ResolveResult::Unknown(_)) {
            return Err(OoxmlError::XmlError {
                part: part.to_owned(),
                detail: format!("undeclared namespace prefix on attribute '{raw}'"),
            });
        }
    }
    Ok(())
}

/// Look up an attribute value matching `(ns, local)` or unbound `local` when `allow_unbound`.
#[must_use]
pub fn attr_val<'a>(
    attrs: &'a [XmlAttr],
    ns: OoxmlNs,
    local: &str,
    allow_unbound: bool,
) -> Option<&'a str> {
    attrs
        .iter()
        .find(|a| a.local == local && (a.ns == ns || (allow_unbound && a.ns == OoxmlNs::None)))
        .map(|a| a.value.as_str())
}

/// Parse an OOXML `ST_OnOff` boolean attribute value (`"1" | "true" | "on"` => `true`, `"0" | "false" | "off"` => `false`).
#[must_use]
pub fn parse_on_off_str(val: &str) -> Option<bool> {
    match val.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "on" => Some(true),
        "0" | "false" | "off" => Some(false),
        _ => None,
    }
}

/// Parse an OOXML toggle element (`<w:vanish/>` => `true`, `<w:vanish w:val="0"/>` => `false`).
#[must_use]
pub fn parse_on_off_attr(attrs: &[XmlAttr], ns: OoxmlNs, local: &str) -> bool {
    match attr_val(attrs, ns, local, true) {
        None => true,
        Some(v) => parse_on_off_str(v).unwrap_or(true),
    }
}

/// Configure a fresh [`NsReader`] with strict defaults for bounded UTF-8 XML slices.
#[must_use]
pub fn new_ns_reader(xml: &str) -> NsReader<&[u8]> {
    let mut reader = NsReader::from_str(xml);
    reader.config_mut().check_end_names = true;
    reader.config_mut().expand_empty_elements = false;
    reader
}

/// Read the next resolved event from `reader`, returning canonical [`OoxmlNs`], charging `budget`, and rejecting `DOCTYPE`.
pub fn next_resolved_event<'a>(
    reader: &mut NsReader<&'a [u8]>,
    part: &str,
    budget: &mut XmlBudget,
) -> Result<(OoxmlNs, Event<'a>)> {
    let (ns_res, ev) = reader
        .read_resolved_event()
        .map_err(|err| OoxmlError::XmlError {
            part: part.to_owned(),
            detail: format!("XML syntax error: {err}"),
        })?;
    let ns = classify_ns(&ns_res);
    let event_bytes = match &ev {
        Event::Start(e) | Event::Empty(e) => e.len(),
        Event::End(e) => e.len(),
        Event::Text(e) | Event::Comment(e) => e.len(),
        Event::CData(e) => e.len(),
        Event::PI(e) => e.len(),
        Event::GeneralRef(e) => e.len(),
        Event::Decl(e) => e.len(),
        Event::DocType(_) => {
            return Err(OoxmlError::XmlError {
                part: part.to_owned(),
                detail: "XML DOCTYPE declaration is forbidden".to_owned(),
            });
        }
        Event::Eof => 0,
    };
    if !matches!(ev, Event::Eof) {
        budget.charge_event(event_bytes)?;
    }
    Ok((ns, ev))
}

/// Decode text content from `Event::Text`, `Event::CData`, or `Event::GeneralRef`, rejecting unknown entities.
pub fn decode_text_event(ev: &Event<'_>, part: &str) -> Result<Option<String>> {
    match ev {
        Event::Text(t) => Ok(Some(t.as_ref().to_owned())),
        Event::CData(c) => Ok(Some(c.as_ref().to_owned())),
        Event::GeneralRef(r) => {
            let raw = r.as_ref();
            if let Some(ch) = quick_xml::escape::resolve_xml_entity(raw) {
                Ok(Some(ch.to_owned()))
            } else if let Some(ch) = r.resolve_char_ref().map_err(|err| OoxmlError::XmlError {
                part: part.to_owned(),
                detail: format!("invalid XML char ref '&{raw};': {err}"),
            })? {
                let code = ch as u32;
                let legal = matches!(
                    code,
                    0x09 | 0x0A | 0x0D | 0x20..=0xD7FF | 0xE000..=0xFFFD | 0x1_0000..=0x10_FFFF
                );
                if !legal {
                    return Err(OoxmlError::XmlError {
                        part: part.to_owned(),
                        detail: format!("illegal XML 1.0 character reference U+{code:04X}"),
                    });
                }
                Ok(Some(ch.to_string()))
            } else {
                Err(OoxmlError::XmlError {
                    part: part.to_owned(),
                    detail: format!("unsupported XML general entity '&{raw};'"),
                })
            }
        }
        _ => Ok(None),
    }
}

// --- Scope-tracked Namespace Bindings & ISO/IEC 29500-3 Markup Compatibility ---

#[derive(Debug, Clone)]
struct ElemScope {
    ns_decls: Vec<(String, String)>,
    ignorable_uris: HashSet<String>,
    process_content: HashSet<(String, String)>,
    unwrapped_ignored: bool,
}

#[derive(Debug, Clone)]
struct AltContentFrame {
    depth: usize,
    branch_selected: bool,
}

/// Inherited ISO/IEC 29500-3 Markup Compatibility state for parsing sub-fragments
/// (`oMathPara`, `oMath`, `txbxContent`, footnotes/endnotes) independently.
#[derive(Debug, Clone, Default)]
pub struct McSnapshot {
    pub ignorable_uris: HashSet<String>,
    pub process_content: HashSet<(String, String)>,
}

/// Tracks live `xmlns` bindings (for OMML extraction) and ISO/IEC 29500-3 Markup Compatibility.
#[derive(Debug, Default)]
pub struct XmlContext {
    base_mc: McSnapshot,
    scopes: Vec<ElemScope>,
    alt_frames: Vec<AltContentFrame>,
    skip_until_depth: Option<usize>,
}

/// Action returned by [`XmlContext::on_element`] telling the caller how to handle the element.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum McAction {
    Process,
    Transparent,
    Skip,
}

impl XmlContext {
    /// Construct a fresh [`XmlContext`] seeded with inherited Markup Compatibility declarations.
    #[must_use]
    pub fn with_mc_snapshot(base_mc: McSnapshot) -> Self {
        Self {
            base_mc,
            scopes: Vec::new(),
            alt_frames: Vec::new(),
            skip_until_depth: None,
        }
    }

    /// Snapshot currently active `mc:Ignorable` and `mc:ProcessContent` sets.
    #[must_use]
    pub fn mc_snapshot(&self) -> McSnapshot {
        self.scopes.last().map_or_else(
            || self.base_mc.clone(),
            |s| McSnapshot {
                ignorable_uris: s.ignorable_uris.clone(),
                process_content: s.process_content.clone(),
            },
        )
    }

    /// Current element nesting depth (number of open `Start` elements).
    #[must_use]
    pub fn depth(&self) -> usize {
        self.scopes.len()
    }

    /// Whether we are currently inside a skipped MC branch or ignored subtree.
    #[must_use]
    pub const fn is_skipping(&self) -> bool {
        self.skip_until_depth.is_some()
    }

    /// Snapshot all currently effective namespace bindings (`prefix -> uri`, where `""` is default `xmlns`).
    #[must_use]
    pub fn active_xmlns(&self) -> HashMap<String, String> {
        let mut map = HashMap::new();
        for scope in &self.scopes {
            for (prefix, uri) in &scope.ns_decls {
                if uri.is_empty() {
                    map.remove(prefix);
                } else {
                    map.insert(prefix.clone(), uri.clone());
                }
            }
        }
        map
    }

    /// Resolve a namespace prefix against currently active bindings.
    #[must_use]
    pub fn lookup_prefix(&self, prefix: &str) -> Option<&str> {
        for scope in self.scopes.iter().rev() {
            for (p, uri) in scope.ns_decls.iter().rev() {
                if p == prefix {
                    return if uri.is_empty() {
                        None
                    } else {
                        Some(uri.as_str())
                    };
                }
            }
        }
        if prefix == "xml" {
            return Some(NS_XML);
        }
        None
    }

    /// Enter a `Start` or `Empty` element, enforcing depth budget and ISO/IEC 29500-3 MC rules.
    #[allow(clippy::too_many_lines)]
    pub fn on_element(
        &mut self,
        reader: &NsReader<&[u8]>,
        elem: &BytesStart<'_>,
        is_empty: bool,
        part: &str,
        budget: &XmlBudget,
    ) -> Result<McAction> {
        let new_depth = self.scopes.len() + 1;
        budget.check_depth(new_depth)?;

        let mut ns_decls = Vec::new();
        for attr_res in elem.attributes() {
            let attr = attr_res.map_err(|err| OoxmlError::XmlError {
                part: part.to_owned(),
                detail: format!("malformed attribute: {err}"),
            })?;
            let key = attr.key.as_ref();
            if key == "xmlns" {
                let val = attr
                    .normalized_value(XmlVersion::Explicit1_0)
                    .map_err(|err| OoxmlError::XmlError {
                        part: part.to_owned(),
                        detail: format!("invalid xmlns value: {err}"),
                    })?
                    .into_owned();
                ns_decls.push((String::new(), val));
            } else if let Some(prefix) = key.strip_prefix("xmlns:") {
                let val = attr
                    .normalized_value(XmlVersion::Explicit1_0)
                    .map_err(|err| OoxmlError::XmlError {
                        part: part.to_owned(),
                        detail: format!("invalid xmlns:{prefix} value: {err}"),
                    })?
                    .into_owned();
                ns_decls.push((prefix.to_owned(), val));
            }
        }

        let mut ignorable_uris = self.scopes.last().map_or_else(
            || self.base_mc.ignorable_uris.clone(),
            |s| s.ignorable_uris.clone(),
        );
        let mut process_content = self.scopes.last().map_or_else(
            || self.base_mc.process_content.clone(),
            |s| s.process_content.clone(),
        );

        self.scopes.push(ElemScope {
            ns_decls,
            ignorable_uris: HashSet::new(),
            process_content: HashSet::new(),
            unwrapped_ignored: false,
        });

        if self.skip_until_depth.is_some() {
            if is_empty {
                self.scopes.pop();
            }
            return Ok(McAction::Skip);
        }

        let attrs = read_attrs(reader, elem, part, budget)?;

        if let Some(must_understand) =
            attr_val(&attrs, OoxmlNs::MarkupCompat, "MustUnderstand", false)
        {
            for prefix in must_understand.split_whitespace() {
                let uri = self
                    .lookup_prefix(prefix)
                    .ok_or_else(|| OoxmlError::XmlError {
                        part: part.to_owned(),
                        detail: format!(
                            "mc:MustUnderstand references undeclared prefix '{prefix}'"
                        ),
                    })?;
                if !is_supported_namespace_uri(uri) {
                    return Err(OoxmlError::XmlError {
                        part: part.to_owned(),
                        detail: format!(
                            "unsupported mc:MustUnderstand namespace '{prefix}' ({uri})"
                        ),
                    });
                }
            }
        }

        if let Some(ignorable) = attr_val(&attrs, OoxmlNs::MarkupCompat, "Ignorable", false) {
            for prefix in ignorable.split_whitespace() {
                if let Some(uri) = self.lookup_prefix(prefix)
                    && !is_supported_namespace_uri(uri)
                {
                    ignorable_uris.insert(uri.to_owned());
                }
            }
        }

        if let Some(proc_content) = attr_val(&attrs, OoxmlNs::MarkupCompat, "ProcessContent", false)
        {
            for token in proc_content.split_whitespace() {
                if let Some((prefix, local)) = token.split_once(':')
                    && let Some(uri) = self.lookup_prefix(prefix)
                {
                    process_content.insert((uri.to_owned(), local.to_owned()));
                }
            }
        }

        if let Some(top) = self.scopes.last_mut() {
            top.ignorable_uris = ignorable_uris;
            top.process_content = process_content;
        }

        let (resolved_ns, local_name) = reader.resolver().resolve_element(elem.name());
        let ns = classify_ns(&resolved_ns);
        let local = local_name.as_ref();

        let action = if ns == OoxmlNs::MarkupCompat {
            match local {
                "AlternateContent" => {
                    if !is_empty {
                        self.alt_frames.push(AltContentFrame {
                            depth: new_depth,
                            branch_selected: false,
                        });
                    }
                    McAction::Transparent
                }
                "Choice" => {
                    let parent_state = self
                        .alt_frames
                        .last()
                        .filter(|f| f.depth + 1 == new_depth)
                        .map(|f| f.branch_selected);
                    match parent_state {
                        Some(true) => {
                            if !is_empty {
                                self.skip_until_depth = Some(new_depth);
                            }
                            McAction::Skip
                        }
                        Some(false) => {
                            let requires =
                                attr_val(&attrs, OoxmlNs::None, "Requires", true).unwrap_or("");
                            let all_supported = !requires.trim().is_empty()
                                && requires.split_whitespace().all(|prefix| {
                                    self.lookup_prefix(prefix)
                                        .is_some_and(is_supported_namespace_uri)
                                });
                            if all_supported {
                                if let Some(frame) = self.alt_frames.last_mut() {
                                    frame.branch_selected = true;
                                }
                                McAction::Transparent
                            } else {
                                if !is_empty {
                                    self.skip_until_depth = Some(new_depth);
                                }
                                McAction::Skip
                            }
                        }
                        None => McAction::Skip,
                    }
                }
                "Fallback" => {
                    let parent_alt = self
                        .alt_frames
                        .last_mut()
                        .filter(|f| f.depth + 1 == new_depth);
                    if let Some(frame) = parent_alt {
                        if frame.branch_selected {
                            if !is_empty {
                                self.skip_until_depth = Some(new_depth);
                            }
                            McAction::Skip
                        } else {
                            frame.branch_selected = true;
                            McAction::Transparent
                        }
                    } else {
                        McAction::Skip
                    }
                }
                _ => McAction::Skip,
            }
        } else if let ResolveResult::Bound(Namespace(uri)) = resolved_ns {
            let is_ignorable = self
                .scopes
                .last()
                .is_some_and(|s| s.ignorable_uris.contains(uri));
            if is_ignorable {
                let should_process_children = self.scopes.last().is_some_and(|s| {
                    s.process_content
                        .contains(&(uri.to_owned(), local.to_owned()))
                        || s.process_content
                            .contains(&(uri.to_owned(), "*".to_owned()))
                });
                if should_process_children {
                    if let Some(top) = self.scopes.last_mut() {
                        top.unwrapped_ignored = true;
                    }
                    McAction::Transparent
                } else {
                    if !is_empty {
                        self.skip_until_depth = Some(new_depth);
                    }
                    McAction::Skip
                }
            } else {
                McAction::Process
            }
        } else {
            McAction::Process
        };

        if is_empty {
            self.scopes.pop();
        }
        Ok(action)
    }

    /// Exit a `Start` element on matching `Event::End`.
    /// Returns `true` if the ended element was actively processed (not skipped and not transparent).
    pub fn on_end(&mut self) -> bool {
        let cur_depth = self.scopes.len();
        let was_skipping = self.skip_until_depth.is_some();
        if let Some(skip_d) = self.skip_until_depth
            && cur_depth <= skip_d
        {
            self.skip_until_depth = None;
        }
        if let Some(frame) = self.alt_frames.last()
            && frame.depth == cur_depth
        {
            self.alt_frames.pop();
        }
        let popped = self.scopes.pop();
        !was_skipping && popped.is_some_and(|s| !s.unwrapped_ignored)
    }
}
