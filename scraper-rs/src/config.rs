//! Configuration and constants: selectors, field mapping, default run parameters.
//!
//! When adapting to a new site, almost all edits belong in this file.

use std::path::PathBuf;

use clap::ValueEnum;
use serde::Serialize;

/// Pool of random User-Agents: reduces the chance of being fingerprinted as a single crawler.
pub const USER_AGENTS: &[&str] = &[
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/124.0.0.0 Safari/537.36",
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/122.0.0.0 Safari/537.36 Edg/122.0.0.0",
    "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/123.0.0.0 Safari/537.36",
    "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/17.4 Safari/605.1.15",
    "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/121.0.0.0 Safari/537.36",
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64; rv:124.0) Gecko/20100101 Firefox/124.0",
];

/// Standard Chinese label markers, e.g. `【不良反应】`. The second-tier fallback uses them to
/// delimit a field's text. `{labels}` must be wrapped in a `(?:...)` non-capturing group.
pub const LABEL_SECTION_RE: &str = r"[【\[]\s*(?:{labels})\s*[】\]]";

/// Infrastructure and provenance columns appended to the five label fields.
pub const EXTRA_COLUMNS: &[&str] = &["source_url", "scraped_at"];

/// Maps a field key to its CSV column name; the order here is the CSV column order.
pub const FIELD_COLUMNS: &[(&str, &str)] = &[
    ("drug_name", "drug_name"),
    ("ingredients", "ingredients"),
    ("adverse_reactions", "adverse_reactions"),
    ("contraindications", "contraindications"),
    ("precautions", "precautions"),
];

/// Chinese label aliases per field (used by the second- and third-tier fallback).
pub fn field_labels(field: &str) -> &'static [&'static str] {
    match field {
        "drug_name" => &["药品名称", "通用名称", "品名", "名称"],
        "ingredients" => &[
            "主要成分",
            "主要成份",
            "成份",
            "成分",
            "主要成份及含量",
            "处方",
            "成份/药理作用",
        ],
        "adverse_reactions" => &["不良反应", "不良反应与处理", "药物不良反应"],
        "contraindications" => &["禁忌", "禁忌症", "禁止"],
        "precautions" => &["注意事项", "注意", "警告", "特别提示"],
        _ => &[],
    }
}

/// Every label field, in CSV order.
pub const FIELDS: &[&str] = &[
    "drug_name",
    "ingredients",
    "adverse_reactions",
    "contraindications",
    "precautions",
];

/// ---------------- Listing page (search-results page) ----------------
/// A single result row (located at the container so both title and link can be read).
pub const LIST_ITEM: &[&str] = &[
    "div[id^='c_list'] li",
    "table tbody tr",
    "div.result-list div.item",
    "ul.list li",
];

/// Detail-page link inside a row. `::attr(href)` takes the attribute instead of the text.
pub const LIST_ITEM_LINK: &[&str] = &["a::attr(href)", "a[href]"];

/// Drug-name node inside a row (used for keyword filtering and as a name fallback).
pub const LIST_ITEM_NAME: &[&str] = &["td.name", "span.name", "div.drug-name", "h3", "h4"];

/// Next-page link. CSS `~` is the general-sibling combinator; `:contains()` is a custom extension
/// handled by the selector engine, filtering matched elements by their visible text.
pub const LIST_NEXT_PAGE: &[&str] = &[
    "div#sms_page span ~ a:contains(\"下一页\")",
    "div#sms_page span ~ a",
    "a.next::attr(href)",
    "a[title='下一页']::attr(href)",
    "a:contains(\"下一页\")",
    "a.next",
];

/// Element to wait for before the listing is considered rendered (WebDriver only; "" = no wait).
pub const LIST_WAIT_FOR: &str = "table tbody tr";

/// ---------------- Detail page (label page) ----------------
/// Drug name: usually in h1 / h2 / the detail title / breadcrumb.
pub const DETAIL_DRUG_NAME: &[&str] = &[
    "h1.drug-name",
    "div.detail-title h1",
    "div.drug-detail h1",
    "h1",
    "div.drug-name",
    "div.page-head h2",
    "h2",
    "[class*='title'] h1",
];

/// The four fields below each fall back through "selector -> section marker -> label node".
pub const DETAIL_INGREDIENTS: &[&str] = &[
    "div.field-ingredients div.content",
    "div.ingredients",
    "#ingredients",
];

pub const DETAIL_ADVERSE: &[&str] = &[
    "div.field-adverse div.content",
    "div.adverse-reactions",
    "#adverse-reactions",
];

pub const DETAIL_CONTRAINDICATIONS: &[&str] = &[
    "div.field-contraindications div.content",
    "div.contraindications",
    "#contraindications",
];

pub const DETAIL_PRECAUTIONS: &[&str] = &[
    "div.field-precautions div.content",
    "div.precautions",
    "#precautions",
];

/// Element to wait for before the detail page is considered rendered.
pub const DETAIL_WAIT_FOR: &str = "body";

/// Candidate selectors for a detail field.
pub fn detail_selectors(field: &str) -> &'static [&'static str] {
    match field {
        "drug_name" => DETAIL_DRUG_NAME,
        "ingredients" => DETAIL_INGREDIENTS,
        "adverse_reactions" => DETAIL_ADVERSE,
        "contraindications" => DETAIL_CONTRAINDICATIONS,
        "precautions" => DETAIL_PRECAUTIONS,
        _ => &[],
    }
}

/// Page-fetching mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    /// Dynamic pages rendered in a real browser through WebDriver.
    Selenium,
    /// Fast, suited to server-rendered pages.
    Requests,
    /// Parse a single local HTML file.
    Local,
    /// Parse every HTML file in a local folder (offline).
    Folder,
}

impl Mode {
    pub fn as_str(self) -> &'static str {
        match self {
            Mode::Selenium => "selenium",
            Mode::Requests => "requests",
            Mode::Local => "local",
            Mode::Folder => "folder",
        }
    }

    pub fn parse(value: &str) -> Option<Mode> {
        match value.trim().to_ascii_lowercase().as_str() {
            "selenium" => Some(Mode::Selenium),
            "requests" => Some(Mode::Requests),
            "local" => Some(Mode::Local),
            "folder" => Some(Mode::Folder),
            _ => None,
        }
    }
}

/// Final, merged run configuration.
#[derive(Clone, Debug)]
pub struct Config {
    pub list_url: String,
    pub mode: Mode,
    pub headless: bool,
    pub min_delay: f64,
    pub max_delay: f64,
    pub max_retries: u32,
    pub timeout: u64,
    pub max_items: usize,
    pub max_pages: usize,
    pub name_filter: String,
    pub out_csv: PathBuf,
    pub log_file: PathBuf,
    pub respect_robots: bool,
    pub save_raw_html: bool,
    pub raw_html_dir: PathBuf,
    pub detail_link_keyword: String,
    /// WebDriver endpoint. `auto` starts a local `chromedriver` process.
    pub webdriver_url: String,
    pub log_level: String,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            list_url: "https://www.nmpa.gov.cn/datasearch/home-index.html#category=yp".to_string(),
            mode: Mode::Selenium,
            headless: true,
            min_delay: 2.0,
            max_delay: 5.0,
            max_retries: 3,
            timeout: 30,
            max_items: 20,
            max_pages: 3,
            name_filter: String::new(),
            out_csv: PathBuf::from("output/tcm_drug_data.csv"),
            log_file: PathBuf::from("logs/tcm_scraper.log"),
            respect_robots: true,
            save_raw_html: false,
            raw_html_dir: PathBuf::from("output/raw_html"),
            detail_link_keyword: String::new(),
            webdriver_url: "auto".to_string(),
            log_level: "INFO".to_string(),
        }
    }
}

/// Settings persisted to `config.json` (internal parameters stay out of the file).
pub const PERSISTED_KEYS: &[&str] = &[
    "list_url",
    "name_filter",
    "max_items",
    "max_pages",
    "mode",
    "headless",
    "min_delay",
    "max_delay",
];

/// Notes written at the top of the generated `config.json`.
pub const CONFIG_NOTES: &[(&str, &str)] = &[
    (
        "_note",
        "This line is a note and does not affect execution. Usually no manual edit is needed: just run the tool and answer the setup wizard, which saves the settings automatically.",
    ),
    (
        "_list_url",
        "Target page address (search-results listing page), or a local folder path in folder mode",
    ),
    (
        "_name_filter",
        "Herb name used for filtering; leave empty for no filtering (collect all items)",
    ),
    ("_max_items", "Maximum number of items to collect per run"),
];
