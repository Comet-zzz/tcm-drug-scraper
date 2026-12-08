//! Parsing layer (selector / section marker / label node -- three-tier fallback).
//!
//! Tier 1: CSS selectors from `config` (most precise, tried first)
//! Tier 2: Chinese label-marker regex (`【不良反应】…【禁忌】…`)
//! Tier 3: generic label-node / table-pair scan
//!
//! Selector extensions on top of CSS:
//! * `a::attr(href)` -- take an attribute instead of the text
//! * `a:contains("下一页")` -- keep only elements whose visible text contains the substring
//!
//! Selectors are CSS only. A leftover XPath-looking selector is skipped with a debug log rather
//! than failing the run.

use std::collections::HashMap;
use std::sync::OnceLock;

use regex::Regex;
use scraper::{ElementRef, Html, Selector};

use crate::config::{detail_selectors, field_labels, FIELDS, LABEL_SECTION_RE};
use crate::utils::{
    clean_text, is_legacy_xpath, normalize_label, now_timestamp, strip_attr_suffix, wants_attr,
};

/// Unified node wrapper returned by the selector engine.
#[derive(Clone, Debug, Default)]
pub struct Node {
    pub text: String,
    pub attrs: HashMap<String, String>,
    /// The element's inner HTML (the listing page needs it to locate the detail link inside a row).
    pub html: String,
}

/// Selector engine: CSS (via `scraper`) plus the small `:contains()` / `::attr()` extensions.
pub struct SelectorEngine {
    doc: Html,
}

impl SelectorEngine {
    pub fn new(html: &str) -> Self {
        Self {
            doc: Html::parse_document(html),
        }
    }

    /// Try the candidate selectors in order and return every node matched by the first selector
    /// that yields a result. An empty list means "field not found"; never an error.
    pub fn find_nodes(&self, selectors: &[&str]) -> Vec<Node> {
        for selector in selectors {
            match self.find_once(selector) {
                Ok(nodes) if !nodes.is_empty() => return nodes,
                Ok(_) => {}
                Err(err) => tracing::debug!("Selector failed [{}]: {}", selector, err),
            }
        }
        Vec::new()
    }

    /// Return the text of the first node matched by the first working candidate selector.
    pub fn first_text(&self, selectors: &[&str]) -> Option<String> {
        self.find_nodes(selectors)
            .first()
            .and_then(|node| clean_text(&node.text))
    }

    fn find_once(&self, selector: &str) -> anyhow::Result<Vec<Node>> {
        let selector = selector.trim();
        if selector.is_empty() {
            return Ok(Vec::new());
        }
        if is_legacy_xpath(selector) {
            tracing::debug!(
                "Legacy XPath selector skipped (use CSS instead): {}",
                selector
            );
            return Ok(Vec::new());
        }

        let attr = wants_attr(selector);
        let base = strip_attr_suffix(selector);
        let (base, contains) = split_contains(&base);
        let css = Selector::parse(&base).map_err(|err| anyhow::anyhow!("invalid CSS: {err:?}"))?;

        let mut nodes = Vec::new();
        for element in self.doc.select(&css).take(200) {
            if let Some(needle) = &contains {
                if !node_text(&element).contains(needle) {
                    continue;
                }
            }
            if let Some(attr) = &attr {
                if let Some(value) = element.attr(attr) {
                    let mut attrs = HashMap::new();
                    attrs.insert(attr.clone(), value.to_string());
                    nodes.push(Node {
                        text: value.to_string(),
                        attrs,
                        html: String::new(),
                    });
                }
            } else {
                nodes.push(node_from_element(&element));
            }
        }
        Ok(nodes)
    }

    /// Extract links as `(href, anchor text)` pairs.
    pub fn find_links(&self, selectors: &[&str]) -> Vec<(String, String)> {
        for selector in selectors {
            match self.links_once(selector) {
                Ok(links) if !links.is_empty() => return links,
                Ok(_) => {}
                Err(err) => tracing::debug!("Link selector failed [{}]: {}", selector, err),
            }
        }
        Vec::new()
    }

    fn links_once(&self, selector: &str) -> anyhow::Result<Vec<(String, String)>> {
        let selector = selector.trim();
        if selector.is_empty() || is_legacy_xpath(selector) {
            return Ok(Vec::new());
        }
        let attr = wants_attr(selector).unwrap_or_else(|| "href".to_string());
        let base = strip_attr_suffix(selector);
        let (base, contains) = split_contains(&base);
        let css = Selector::parse(&base).map_err(|err| anyhow::anyhow!("invalid CSS: {err:?}"))?;

        let mut links = Vec::new();
        for element in self.doc.select(&css).take(200) {
            if let Some(needle) = &contains {
                if !node_text(&element).contains(needle) {
                    continue;
                }
            }
            if let Some(href) = element.attr(&attr) {
                links.push((href.to_string(), node_text(&element)));
            }
        }
        Ok(links)
    }

    /// Full page text with block boundaries preserved as newlines (for the marker fallback).
    pub fn full_text(&self) -> String {
        self.doc
            .root_element()
            .text()
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Scan the whole page and build a "label text -> field value" map (tier 3).
    pub fn build_label_index(&self) -> HashMap<String, String> {
        let mut norm_to_field: HashMap<String, &'static str> = HashMap::new();
        for field in FIELDS {
            for alias in field_labels(field) {
                norm_to_field
                    .entry(normalize_label(alias))
                    .or_insert(*field);
            }
        }

        let mut result: HashMap<String, String> = HashMap::new();
        let root = self.doc.root_element();
        let elements = std::iter::once(root).chain(root.descendent_elements());

        for element in elements {
            let raw = node_text(&element);
            if raw.is_empty() || raw.chars().count() > 16 {
                continue;
            }
            let norm = normalize_label(&raw);
            let Some(field) = norm_to_field.get(&norm) else {
                continue;
            };
            if result.contains_key(*field) {
                continue;
            }
            if let Some(value) = value_after_label(&element, &raw) {
                result.insert((*field).to_string(), value);
                tracing::debug!("Label-node fallback matched field [{}]", field);
            }
        }
        result
    }
}

fn split_contains(selector: &str) -> (String, Option<String>) {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re =
        RE.get_or_init(|| Regex::new(r#":contains\(\s*(?:"([^"]*)"|'([^']*)')\s*\)"#).unwrap());
    if let Some(caps) = re.captures(selector) {
        let needle = caps
            .get(1)
            .or_else(|| caps.get(2))
            .map(|m| m.as_str().to_string())
            .unwrap_or_default();
        let base = re.replace(selector, "").trim().to_string();
        return (base, Some(needle));
    }
    (selector.trim().to_string(), None)
}

fn node_text(element: &ElementRef) -> String {
    element
        .text()
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

fn node_from_element(element: &ElementRef) -> Node {
    let mut attrs = HashMap::new();
    for (name, value) in element.value().attrs() {
        attrs.insert(name.to_string(), value.to_string());
    }
    Node {
        text: node_text(element),
        attrs,
        // Outer HTML (not inner): the listing parser queries this fragment for the detail link, and
        // the item container itself may be the anchor.
        html: element.html(),
    }
}

fn chars_skip(text: &str, count: usize) -> String {
    text.chars().skip(count).collect()
}

/// Starting from a "label node", try four common layouts to obtain the field value.
fn value_after_label(tag: &ElementRef, label_text: &str) -> Option<String> {
    // Layout 1: label and value in the same cell, e.g. <td>禁忌：尚不明确</td>
    let whole = node_text(tag);
    let label_len = label_text.chars().count();
    if whole.chars().count() > label_len + 1 {
        if let Some(rest) = clean_text(chars_skip(&whole, label_len)) {
            return Some(rest);
        }
    }

    // Layout 2: the next sibling element, e.g. <span>禁忌</span><div>尚不明确</div>
    if let Some(sibling) = tag.next_sibling().and_then(ElementRef::wrap) {
        let sibling_text = node_text(&sibling);
        if sibling_text.chars().count() > 1 {
            if let Some(clean) = clean_text(&sibling_text) {
                return Some(clean);
            }
        }
    }

    // Layout 3: the parent's whole text minus the label itself
    if let Some(parent) = tag.parent().and_then(ElementRef::wrap) {
        let parent_name = parent.value().name();
        if parent_name != "body" && parent_name != "html" {
            let parent_text = clean_text(node_text(&parent)).unwrap_or_default();
            let remainder = parent_text.replacen(label_text, "", 1);
            if remainder.chars().count() > 3 {
                if let Some(clean) = clean_text(&remainder) {
                    return Some(clean);
                }
            }
        }
    }

    // Layout 4: table layout, label in <th>/<td> and value in the cell to its right
    let name = tag.value().name();
    if name == "th" || name == "td" {
        if let Some(row) = find_ancestor(tag, "tr") {
            let cells: Vec<ElementRef> = row
                .child_elements()
                .filter(|cell| matches!(cell.value().name(), "td" | "th"))
                .collect();
            for (idx, cell) in cells.iter().enumerate() {
                if *cell == *tag && idx + 1 < cells.len() {
                    if let Some(next) = clean_text(node_text(&cells[idx + 1])) {
                        return Some(next);
                    }
                }
            }
        }
    }
    None
}

fn find_ancestor<'a>(element: &ElementRef<'a>, name: &str) -> Option<ElementRef<'a>> {
    let mut current = element.parent();
    while let Some(node) = current {
        if let Some(parent) = ElementRef::wrap(node) {
            if parent.value().name() == name {
                return Some(parent);
            }
        }
        current = node.parent();
    }
    None
}

/// One parsed label page.
#[derive(Clone, Debug, Default)]
pub struct Record {
    pub drug_name: Option<String>,
    pub ingredients: Option<String>,
    pub adverse_reactions: Option<String>,
    pub contraindications: Option<String>,
    pub precautions: Option<String>,
    pub source_url: String,
    pub scraped_at: String,
}

impl Record {
    pub fn get(&self, field: &str) -> Option<&str> {
        match field {
            "drug_name" => self.drug_name.as_deref(),
            "ingredients" => self.ingredients.as_deref(),
            "adverse_reactions" => self.adverse_reactions.as_deref(),
            "contraindications" => self.contraindications.as_deref(),
            "precautions" => self.precautions.as_deref(),
            _ => None,
        }
    }

    pub fn set(&mut self, field: &str, value: Option<String>) {
        match field {
            "drug_name" => self.drug_name = value,
            "ingredients" => self.ingredients = value,
            "adverse_reactions" => self.adverse_reactions = value,
            "contraindications" => self.contraindications = value,
            "precautions" => self.precautions = value,
            _ => {}
        }
    }

    /// Number of the five label fields that were filled.
    pub fn filled_fields(&self) -> usize {
        FIELDS
            .iter()
            .filter(|field| self.get(field).is_some())
            .count()
    }
}

/// Label-page parser: runs the three-tier fallback for each field.
pub struct DrugPageParser;

impl DrugPageParser {
    /// Parse one page. Missing fields become `None`; this function never raises.
    pub fn parse(html: &str, url: &str, hint_name: Option<&str>) -> Record {
        let engine = SelectorEngine::new(html);
        let mut record = Record::default();
        let mut label_index: Option<HashMap<String, String>> = None;

        for field in FIELDS {
            // ---------- Tier 1: selectors ----------
            let mut value = if *field == "drug_name" {
                let mut name = clean_drug_name(engine.first_text(detail_selectors(field)));
                if name.is_none() {
                    name = title_fallback(&engine).or_else(|| clean_text(hint_name.unwrap_or("")));
                }
                name
            } else {
                reject_foreign_label(engine.first_text(detail_selectors(field)), field)
            };

            // ---------- Tier 2: section markers ----------
            if value.is_none() && *field != "drug_name" {
                value = extract_by_markers(&engine.full_text(), field);
            }

            // ---------- Tier 3: label node / table pair ----------
            if value.is_none() && *field != "drug_name" {
                if label_index.is_none() {
                    label_index = Some(engine.build_label_index());
                }
                value = label_index
                    .as_ref()
                    .and_then(|index| index.get(*field))
                    .and_then(|v| clean_text(v.as_str()));
            }

            if let Some(found) = &value {
                tracing::debug!(
                    "Field [{}] extracted, length {}",
                    field,
                    found.chars().count()
                );
            } else {
                tracing::debug!("Field [{}] not found; treated as missing", field);
            }
            record.set(field, value);
        }

        // Provenance: a research workflow must be able to trace a record back to the original page.
        record.source_url = url.to_string();
        record.scraped_at = now_timestamp();
        record
    }
}

/// Cut a field's content out of the full text using markers such as `【不良反应】…【禁忌】`.
pub fn extract_by_markers(full_text: &str, field: &str) -> Option<String> {
    let aliases = field_labels(field);
    if aliases.is_empty() || full_text.is_empty() {
        return None;
    }

    let labels = aliases
        .iter()
        .map(|alias| regex::escape(alias))
        .collect::<Vec<_>>()
        .join("|");
    let pattern = LABEL_SECTION_RE.replace("{labels}", &labels);
    let re = Regex::new(&pattern).ok()?;
    let matched = re.find(full_text)?;

    let rest = &full_text[matched.end()..];
    static NEXT_RE: OnceLock<Regex> = OnceLock::new();
    let next_re = NEXT_RE.get_or_init(|| Regex::new(r"[【\[]\s*[^】\]]{1,20}\s*[】\]]").unwrap());
    let segment = match next_re.find(rest) {
        Some(next) => &rest[..next.start()],
        None => rest,
    };
    clean_text(segment)
}

fn reject_foreign_label(value: Option<String>, field: &str) -> Option<String> {
    let value = value?;
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| Regex::new(r"^[【\[]\s*([^】\]]{1,20})\s*[】\]]\s*").unwrap());
    let Some(caps) = re.captures(&value) else {
        return Some(value);
    };
    let label = caps.get(1).map(|m| m.as_str()).unwrap_or("");
    let own = field_labels(field)
        .iter()
        .map(|alias| normalize_label(alias))
        .collect::<Vec<_>>();
    if own.contains(&normalize_label(label)) {
        return clean_text(&value[caps.get(0).unwrap().end()..]);
    }
    None
}

fn clean_drug_name(name: Option<String>) -> Option<String> {
    let name = name?;
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| Regex::new(r"(?s)\s*(?:药品)?说明书.*$").unwrap());
    clean_text(re.replace(&name, ""))
}

fn title_fallback(engine: &SelectorEngine) -> Option<String> {
    let mut raw: Option<String> = None;

    if let Ok(selector) = Selector::parse("meta[property='og:title']") {
        if let Some(element) = engine.doc.select(&selector).next() {
            raw = element.attr("content").and_then(clean_text);
        }
    }
    if raw.is_none() {
        if let Ok(selector) = Selector::parse("title") {
            if let Some(element) = engine.doc.select(&selector).next() {
                raw = clean_text(node_text(&element));
            }
        }
    }

    let raw = raw?;
    static RE_DOC: OnceLock<Regex> = OnceLock::new();
    let re_doc = RE_DOC.get_or_init(|| Regex::new(r"(?s)\s*(?:药品)?说明书.*$").unwrap());
    let name = re_doc.replace(&raw, "");
    static RE_SEP: OnceLock<Regex> = OnceLock::new();
    let re_sep = RE_SEP.get_or_init(|| Regex::new(r"\s*[-_|｜]\s*").unwrap());
    let name = re_sep.split(&name).next().unwrap_or("").trim().to_string();
    let name = clean_text(name)?;

    if name.chars().count() < 2 || name.chars().count() > 40 {
        return None;
    }
    if ["查询", "搜索", "检索", "列表", "结果", "首页", "登录"]
        .iter()
        .any(|bad| name.contains(bad))
    {
        return None;
    }
    Some(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_by_section_marker() {
        let text = "【主要成分】黄芩、淀粉\n【不良反应】偶见皮疹\n【禁忌】孕妇慎用";
        assert_eq!(
            extract_by_markers(text, "ingredients").as_deref(),
            Some("黄芩、淀粉")
        );
        assert_eq!(
            extract_by_markers(text, "adverse_reactions").as_deref(),
            Some("偶见皮疹")
        );
    }

    #[test]
    fn rejects_foreign_label() {
        assert_eq!(
            reject_foreign_label(
                Some("【不良反应】偶见皮疹".to_string()),
                "adverse_reactions"
            )
            .as_deref(),
            Some("偶见皮疹")
        );
        assert_eq!(
            reject_foreign_label(Some("【禁忌】孕妇慎用".to_string()), "adverse_reactions"),
            None
        );
    }

    #[test]
    fn parses_sample_page() {
        let html = r#"
        <html><head><title>黄芩片说明书</title></head><body>
          <h1>黄芩片</h1>
          <div class="field-ingredients"><div class="content">黄芩</div></div>
          <div class="field-adverse"><div class="content">偶见皮疹</div></div>
          <div class="field-contraindications"><div class="content">尚不明确</div></div>
          <div class="field-precautions"><div class="content">孕妇慎用</div></div>
        </body></html>"#;
        let record = DrugPageParser::parse(html, "https://example.com/x", None);
        assert_eq!(record.drug_name.as_deref(), Some("黄芩片"));
        assert_eq!(record.ingredients.as_deref(), Some("黄芩"));
        assert_eq!(record.adverse_reactions.as_deref(), Some("偶见皮疹"));
        assert_eq!(record.contraindications.as_deref(), Some("尚不明确"));
        assert_eq!(record.precautions.as_deref(), Some("孕妇慎用"));
    }

    #[test]
    fn label_node_fallback_and_contains() {
        let html = r#"<html><body>
            <table><tr><td>不良反应</td><td>偶见皮疹</td></tr>
                   <tr><td>禁忌</td><td>尚不明确</td></tr></table>
            <div id="main"><div><span><a href="/page/2">下一页</a></span></div></div>
        </body></html>"#;
        let engine = SelectorEngine::new(html);
        let index = engine.build_label_index();
        assert_eq!(
            index.get("adverse_reactions").map(String::as_str),
            Some("偶见皮疹")
        );
        assert_eq!(
            index.get("contraindications").map(String::as_str),
            Some("尚不明确")
        );

        let next = engine.find_links(&["a:contains(\"下一页\")"]);
        assert_eq!(next.first().map(|(href, _)| href.as_str()), Some("/page/2"));
    }
}
