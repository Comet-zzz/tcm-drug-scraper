//! Crawling layer: listing-page pagination and detail-page traversal (online), plus batch parsing
//! of a local folder (offline).

use std::collections::HashSet;
use std::path::Path;
use std::time::Duration;

use anyhow::{anyhow, Context, Result};
use url::Url;
use walkdir::WalkDir;

use crate::config::{Config, LIST_ITEM, LIST_ITEM_LINK, LIST_ITEM_NAME, LIST_NEXT_PAGE};
use crate::fetch::{diagnose_empty_result, read_html_file, Fetcher, RobotsCache};
use crate::parse::{DrugPageParser, Record, SelectorEngine};
use crate::utils::{backoff_delay, clean_text, polite_sleep, random_ua};

/// Web-page extensions supported in folder mode.
pub const SUPPORTED_PAGE_SUFFIXES: &[&str] = &["html", "htm", "xhtml"];

/// Folder mode: treat every page file in a local folder as one label and parse it directly.
///
/// This serves the "log in manually, then save pages" route:
/// * no listing page, no link pairing, no network requests;
/// * the filename acts as a fallback for the drug name (so name files like `黄芩片.html`);
/// * a single file failing only skips that file, never the rest.
pub fn crawl_folder(cfg: &Config) -> Vec<Record> {
    let folder = Path::new(&cfg.list_url);
    if !folder.exists() {
        tracing::error!(
            "Folder does not exist: {}\nCheck the path (Windows example: D:\\project\\saved_pages), or create the folder and save pages into it.",
            folder.display()
        );
        return Vec::new();
    }

    let files: Vec<_> = WalkDir::new(folder)
        .sort_by_file_name()
        .into_iter()
        .filter_map(|entry| entry.ok())
        .filter(|entry| entry.file_type().is_file())
        .map(|entry| entry.into_path())
        .filter(|path| {
            path.extension()
                .and_then(|ext| ext.to_str())
                .map(|ext| SUPPORTED_PAGE_SUFFIXES.contains(&ext.to_ascii_lowercase().as_str()))
                .unwrap_or(false)
        })
        .collect();

    if files.is_empty() {
        tracing::error!(
            "No web pages found in folder {} (supported: {}).\nCheck that (1) the save location is correct; (2) you chose \"Webpage, HTML Only\" rather than .mhtml.",
            folder.display(),
            SUPPORTED_PAGE_SUFFIXES.join(", ")
        );
        return Vec::new();
    }

    tracing::info!(
        "Folder mode: found {} page files under {}, parsing each (offline)",
        files.len(),
        folder.display()
    );
    if !cfg.name_filter.trim().is_empty() {
        tracing::info!(
            "Note: folder mode does not filter by keyword; it parses every page in the chosen folder (the configured keyword \"{}\" is ignored)",
            cfg.name_filter
        );
    }

    let mut records = Vec::new();
    for (idx, path) in files.iter().enumerate() {
        tracing::info!(
            "--- [{}/{}] Parsing local page: {}",
            idx + 1,
            files.len(),
            path.file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("?")
        );

        let html = match read_html_file(path) {
            Ok(html) => html,
            Err(err) => {
                tracing::error!("Read failed, skipping: {} ({})", path.display(), err);
                continue;
            }
        };

        let hint = path
            .file_stem()
            .and_then(|stem| stem.to_str())
            .unwrap_or_default();
        let source = path.display().to_string();
        let record = DrugPageParser::parse(&html, &source, Some(hint));
        let filled = record.filled_fields();
        tracing::info!(
            "Parsed: {} ({}/5 fields filled)",
            record.drug_name.as_deref().unwrap_or(hint),
            filled
        );
        if filled <= 1 {
            tracing::warn!(
                "Only the drug name was parsed from this file; the page may not have finished loading when saved, or a login page was saved: {}",
                path.display()
            );
        }
        records.push(record);
    }

    tracing::info!(
        "Folder mode finished: {}/{} files produced a record",
        records.len(),
        files.len()
    );
    records
}

/// One item to fetch, as parsed from a listing page.
#[derive(Clone, Debug, Default)]
pub struct DetailLink {
    pub url: String,
    /// Link anchor text (e.g. "view label").
    pub title: String,
    /// Full text of the containing row (includes the drug name; used for keyword filtering).
    pub context: String,
    /// Drug name extracted from the row separately (used as a detail-page fallback).
    pub name: String,
}

/// Crawl scheduler: listing-page pagination, detail-page traversal, and end-to-end pacing and
/// fault tolerance.
pub struct Crawler<'a> {
    cfg: &'a Config,
    fetcher: &'a mut Fetcher,
    robots: RobotsCache,
}

impl<'a> Crawler<'a> {
    pub fn new(cfg: &'a Config, fetcher: &'a mut Fetcher) -> Self {
        Self {
            cfg,
            fetcher,
            robots: RobotsCache::new(),
        }
    }

    // ---------------- listing page ----------------
    /// Paginate and collect detail-page links, bounded by `max_pages` / `max_items` / `name_filter`.
    pub async fn collect_detail_links(&mut self, list_url: &str) -> Vec<DetailLink> {
        let mut links: Vec<DetailLink> = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();
        let mut current_url = Some(list_url.to_string());
        let mut page_no = 1usize;
        let mut parsed_count = 0usize;
        let mut filtered_count = 0usize;
        let max_pages = self.cfg.max_pages.max(1);
        let max_items = self.cfg.max_items.max(1);

        while let Some(url) = current_url.clone() {
            if page_no > max_pages {
                break;
            }
            tracing::info!("--- Listing page {}: {}", page_no, url);

            if self.cfg.respect_robots && !self.robots.allows(&url, random_ua()).await {
                tracing::error!("robots.txt disallows fetching this listing page; stopping.");
                break;
            }

            let html = match self.fetch_with_retry(&url).await {
                Ok(html) => html,
                Err(err) => {
                    tracing::error!("Listing page fetch failed; stopping pagination: {}", err);
                    break;
                }
            };

            self.maybe_dump_html(&html, &url, &format!("list_p{page_no}"));
            let page_links = self.parse_detail_links(&html, &url);
            parsed_count += page_links.len();
            tracing::info!(
                "Page {} yielded {} candidate items",
                page_no,
                page_links.len()
            );

            if page_links.is_empty() {
                diagnose_empty_result(&html, &url);
                break;
            }

            let mut reached_limit = false;
            for link in page_links {
                let key = link.url.split('#').next().unwrap_or("").to_string();
                if seen.contains(&key) {
                    continue;
                }
                if !self.passes_name_filter(&link) {
                    filtered_count += 1;
                    tracing::debug!(
                        "Excluded by keyword filter: {}",
                        if link.context.is_empty() {
                            &link.url
                        } else {
                            &link.context
                        }
                    );
                    continue;
                }
                seen.insert(key);
                links.push(link);
                if links.len() >= max_items {
                    tracing::info!("Reached max_items={}; stopping link collection", max_items);
                    reached_limit = true;
                    break;
                }
            }
            if reached_limit {
                return links;
            }

            current_url = self.parse_next_page(&html, &url);
            page_no += 1;
            if current_url.is_some() {
                polite_sleep(self.cfg.min_delay, self.cfg.max_delay).await;
            }
        }

        if links.is_empty() && filtered_count > 0 {
            let keyword = self.cfg.name_filter.trim();
            tracing::error!(
                "Parsed {} items on the page, but all were removed by the keyword \"{}\", leaving none.\nTo collect everything: at wizard step 2 type \"all\", or re-run with --no-filter.",
                parsed_count,
                keyword
            );
        }
        links
    }

    fn parse_detail_links(&self, html: &str, base_url: &str) -> Vec<DetailLink> {
        let engine = SelectorEngine::new(html);
        let mut results = Vec::new();

        for item in engine.find_nodes(LIST_ITEM) {
            let fragment = SelectorEngine::new(&item.html);
            if let Some((href, anchor_text)) =
                fragment.find_links(LIST_ITEM_LINK).into_iter().next()
            {
                let Some(url) = normalize_url(&href, base_url) else {
                    continue;
                };
                let name = self.extract_item_name(&fragment, &anchor_text);
                results.push(DetailLink {
                    url,
                    title: anchor_text,
                    context: clean_text(&item.text).unwrap_or_default(),
                    name,
                });
            }
        }

        // Fallback: if the item-container selector is not configured, look for all links on the
        // page and filter them by URL features.
        if results.is_empty() {
            tracing::warn!(
                "Item selector did not match; falling back to \"all links + URL-feature filter\""
            );
            for (href, anchor_text) in engine.find_links(LIST_ITEM_LINK) {
                if let Some(url) = normalize_url(&href, base_url) {
                    if self.looks_like_detail(&url) {
                        results.push(DetailLink {
                            url,
                            title: anchor_text.clone(),
                            context: anchor_text,
                            name: String::new(),
                        });
                    }
                }
            }
        }
        results
    }

    fn extract_item_name(&self, fragment: &SelectorEngine, anchor_text: &str) -> String {
        // Some listing pages use action words like "查看说明书" as the link text, which must not be
        // used as a drug name; a blocklist plus a length cap excludes them.
        const BLACKLIST: &[&str] = &[
            "查看说明书",
            "查看",
            "详情",
            "详细信息",
            "更多",
            "查询",
            "说明书",
            "点击查看",
        ];

        for node in fragment.find_nodes(LIST_ITEM_NAME) {
            let Some(candidate) = clean_text(&node.text) else {
                continue;
            };
            if candidate.chars().count() > 40 {
                continue;
            }
            if BLACKLIST.contains(&candidate.as_str()) || candidate == anchor_text {
                continue;
            }
            return candidate;
        }
        String::new()
    }

    fn parse_next_page(&self, html: &str, base_url: &str) -> Option<String> {
        let engine = SelectorEngine::new(html);
        let node = engine.find_nodes(LIST_NEXT_PAGE).into_iter().next()?;
        let href = node
            .attrs
            .get("href")
            .cloned()
            .unwrap_or_else(|| node.text.clone());
        let next = normalize_url(&href, base_url)?;
        if next == base_url {
            None
        } else {
            Some(next)
        }
    }

    fn looks_like_detail(&self, url: &str) -> bool {
        let keyword = self.cfg.detail_link_keyword.trim();
        if !keyword.is_empty() {
            return url.contains(keyword);
        }
        let lowered = url.to_ascii_lowercase();
        if ["javascript", "login", "index.html", "home"]
            .iter()
            .any(|bad| lowered.contains(bad))
        {
            return false;
        }
        ["detail", "content", "info", "show", "view", "id=", ".html"]
            .iter()
            .any(|needle| lowered.contains(needle))
    }

    fn passes_name_filter(&self, link: &DetailLink) -> bool {
        let keyword = self.cfg.name_filter.trim();
        if keyword.is_empty() {
            return true;
        }
        let haystack = [
            link.context.as_str(),
            link.name.as_str(),
            link.title.as_str(),
        ]
        .iter()
        .filter(|part| !part.is_empty())
        .copied()
        .collect::<Vec<_>>()
        .join(" ");
        if haystack.is_empty() {
            return true;
        }
        haystack.contains(keyword)
    }

    // ---------------- detail page ----------------
    /// Fetch and parse each detail page; a single failure is logged and does not abort the run.
    pub async fn crawl_details(&mut self, links: &[DetailLink]) -> Vec<Record> {
        let mut records = Vec::new();

        for (idx, link) in links.iter().enumerate() {
            tracing::info!(
                "--- [{}/{}] Fetching detail: {}",
                idx + 1,
                links.len(),
                link.url
            );
            if self.cfg.respect_robots && !self.robots.allows(&link.url, random_ua()).await {
                tracing::warn!("robots.txt disallows it; skipping: {}", link.url);
                continue;
            }

            let html = match self.fetch_with_retry(&link.url).await {
                Ok(html) => html,
                Err(err) => {
                    tracing::error!("Detail page fetch failed, skipping: {} ({})", link.url, err);
                    continue;
                }
            };
            self.maybe_dump_html(&html, &link.url, &format!("detail_{}", idx + 1));

            let hint = if link.name.is_empty() {
                None
            } else {
                Some(link.name.as_str())
            };
            let record = DrugPageParser::parse(&html, &link.url, hint);
            let filled = record.filled_fields();
            tracing::info!(
                "Parsed: {} ({}/5 fields filled)",
                record.drug_name.as_deref().unwrap_or("unknown"),
                filled
            );
            records.push(record);

            if idx + 1 < links.len() {
                polite_sleep(self.cfg.min_delay, self.cfg.max_delay).await;
            }
        }
        records
    }

    // ---------------- shared: fetch a page with retries ----------------
    async fn fetch_with_retry(&mut self, url: &str) -> Result<String> {
        if self.fetcher.retries_builtin() {
            return self.fetcher.get_html(url).await;
        }

        let max_attempts = self.cfg.max_retries.max(1);
        let mut last_err: Option<anyhow::Error> = None;
        for attempt in 1..=max_attempts {
            if attempt > 1 {
                tracing::info!("Retry {}/{}: {}", attempt, max_attempts, url);
            }
            match self.fetcher.get_html(url).await {
                Ok(html) => return Ok(html),
                Err(err) => {
                    last_err = Some(err);
                    if attempt >= max_attempts {
                        break;
                    }
                    let wait = backoff_delay(attempt, 1.5);
                    tracing::warn!(
                        "Fetch failed: {}; retrying in {:.1}s",
                        last_err.as_ref().map(|e| e.to_string()).unwrap_or_default(),
                        wait
                    );
                    tokio::time::sleep(Duration::from_secs_f64(wait)).await;
                }
            }
        }
        Err(last_err.unwrap_or_else(|| anyhow!("fetch failed: {url}")))
    }

    // ---------------- optional raw-HTML dump ----------------
    fn maybe_dump_html(&self, html: &str, url: &str, tag: &str) {
        if !self.cfg.save_raw_html {
            return;
        }
        let result = (|| -> Result<()> {
            std::fs::create_dir_all(&self.cfg.raw_html_dir)
                .with_context(|| format!("cannot create {}", self.cfg.raw_html_dir.display()))?;
            static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
            let re = RE.get_or_init(|| regex::Regex::new(r"[^\w.-]+").unwrap());
            let safe: String = re
                .replace_all(&format!("{tag}_{url}"), "_")
                .chars()
                .take(120)
                .collect();
            let path = self.cfg.raw_html_dir.join(format!("{safe}.html"));
            std::fs::write(&path, html)
                .with_context(|| format!("cannot write {}", path.display()))?;
            tracing::debug!("Raw HTML saved: {}", path.display());
            Ok(())
        })();
        if let Err(err) = result {
            tracing::debug!("Failed to save raw HTML (ignorable): {}", err);
        }
    }
}

/// Turn relative links into absolute ones and drop invalid links such as `javascript:` / `#`.
pub fn normalize_url(href: &str, base_url: &str) -> Option<String> {
    let href = href.trim();
    if href.is_empty()
        || href.starts_with('#')
        || href.starts_with("javascript:")
        || href.starts_with("void(")
        || href.to_ascii_lowercase().starts_with("mailto:")
    {
        return None;
    }
    let base = Url::parse(base_url).ok()?;
    base.join(href).ok().map(|url| url.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalises_links() {
        assert_eq!(
            normalize_url("../goods.php?id=1", "https://example.com/mobile/list.htm").as_deref(),
            Some("https://example.com/goods.php?id=1")
        );
        assert_eq!(normalize_url("#top", "https://example.com/a"), None);
        assert_eq!(
            normalize_url("javascript:void(0)", "https://example.com/a"),
            None
        );
    }

    #[test]
    fn filters_by_keyword() {
        let cfg = Config {
            name_filter: "丹参".to_string(),
            ..Config::default()
        };
        let mut fetcher = Fetcher::Local(crate::fetch::LocalFetcher);
        let crawler = Crawler::new(&cfg, &mut fetcher);
        assert!(crawler.passes_name_filter(&DetailLink {
            context: "复方丹参滴丸 查看说明书".to_string(),
            ..Default::default()
        }));
        assert!(!crawler.passes_name_filter(&DetailLink {
            context: "黄芩片".to_string(),
            ..Default::default()
        }));
    }
}
