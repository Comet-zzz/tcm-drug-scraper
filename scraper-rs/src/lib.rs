//! tcm_drug_scraper -- implementation library for the drug-label collector.
//!
//! The binary entry point is `src/main.rs`. Modules are split by responsibility:
//! * `config`   configuration and constants (selectors, field mapping, defaults)
//! * `utils`    logging, text cleaning, rate limiting, selector syntax helpers
//! * `fetch`    page fetching (WebDriver / HTTP / local file) + robots.txt + empty-result diagnosis
//! * `parse`    label-field parsing (selector -> section marker -> label node, three-tier fallback)
//! * `crawl`    listing-page pagination, detail-page traversal, local-folder batch parsing
//! * `pipeline` cleaning, de-duplication, CSV export
//! * `cli`      command-line arguments, setup wizard, main flow

pub mod cli;
pub mod config;
pub mod crawl;
pub mod fetch;
pub mod parse;
pub mod pipeline;
pub mod utils;
