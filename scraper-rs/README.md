# TCM Drug-Label Collector

A single-machine tool that turns public Chinese-medicine drug-label pages into a clean,
provenance-tagged dataset. It collects structured label fields, cleans and de-duplicates them, and
exports a UTF-8-SIG CSV for downstream LLM-based toxicity extraction and database construction.

## Overview

The tool supports two routes:

- an **online crawler** for public listing pages (static HTML or JS-rendered pages);
- an **offline parser** that reads pages you saved by hand, so login-protected or paid sources can be
  used *without* bypassing authentication.

Collected fields: `drug_name`, `ingredients`, `adverse_reactions`, `contraindications`, `precautions`
— plus `source_url` and `scraped_at` for provenance.

> The tool targets Chinese-language drug-label pages, so the collected **values** and the section
> markers used during parsing (such as `【不良反应】`) are in Chinese. The column names, console
> output and documentation are in English.

## Features

- **Two collection routes** — online crawling and offline parsing of already-saved pages.
- **Three-tier field extraction** — explicit CSS selectors → Chinese section-marker regex →
  generic label-node / table scan. Extraction still recovers fields when a site's markup changes.
- **Responsible crawling by design** — robots.txt enforcement, rotating User-Agents, a randomised
  2–5 s request interval, and exponential-backoff retries. No login or CAPTCHA bypass.
- **Actionable diagnostics** — a run that yields nothing is classified (login wall / CAPTCHA /
  JS-rendered shell / selector mismatch) instead of failing silently.
- **Research-ready output** — business-key de-duplication and a UTF-8-SIG CSV in which every record
  carries its `source_url` and `scraped_at`.

## Requirements

- Rust 1.75+ (built and tested with 1.100)
- For `--mode selenium`: Chrome **and** `chromedriver` available on `PATH`, or a WebDriver server
  you start yourself (`--webdriver-url`).

## Build

```powershell
cd scraper-rs
cargo build --release
# binary: scraper-rs\target\release\tcm-scraper.exe
```

## Quick start

```powershell
# Offline (recommended first run): parse a folder of pages you saved by hand
cargo run -- --mode folder --url "saved_pages"

# Online, static pages: collect a public listing
cargo run -- --url "https://www.hnysfww.com/mobile/category.php?keywords=%E4%B8%B9%E5%8F%82" --mode requests --max-items 5

# Interactive setup wizard (writes config.json)
cargo run
```

## Dynamic pages (WebDriver)

`--mode selenium` (the default) drives Chrome through the WebDriver protocol.

1. Put `chromedriver.exe` on `PATH` (matching your Chrome major version), **or** start it manually:

   ```powershell
   chromedriver --port=9515
   ```

2. Run the collector. By default (`--webdriver-url auto`) it starts `chromedriver --port=9515`
   itself and connects to `http://127.0.0.1:9515`; if you started the server yourself, pass its
   endpoint explicitly:

   ```powershell
   cargo run -- --url "https://example.com/list" --mode selenium --webdriver-url "http://127.0.0.1:9515"
   ```

Use `--no-headless` to watch the browser while tuning selectors. This binary does not bundle a
driver manager: `chromedriver` must be present.

## Data fields

| Column | Meaning |
| --- | --- |
| `drug_name` | Drug name |
| `ingredients` | Main ingredients |
| `adverse_reactions` | Adverse reactions |
| `contraindications` | Contraindications |
| `precautions` | Precautions |
| `source_url` | Page the record was read from |
| `scraped_at` | Scrape timestamp |

## Architecture

| Module | Responsibility |
| --- | --- |
| `src/main.rs` | Entry point (`tcm-scraper`) |
| `src/config.rs` | **★ Configuration**: selectors, alias lists, defaults — the file to edit for a new site |
| `src/utils.rs` | Logging, text cleaning, rate limiting, selector syntax helpers |
| `src/fetch.rs` | WebDriver / HTTP / local-file fetchers, robots.txt, empty-result diagnosis |
| `src/parse.rs` | Selector engine and three-tier field extraction |
| `src/crawl.rs` | Listing pagination, detail traversal, local-folder batch parsing |
| `src/pipeline.rs` | Cleaning, de-duplication, CSV export |
| `src/cli.rs` | Arguments, config file, setup wizard, main flow |

## Configuration and selectors

`config.json` is read from the working directory (or `--config <path>`). Copy
`config.example.json` to `config.json` to start from a tested public target:

```json
{
  "list_url": "https://www.hnysfww.com/mobile/category.php?keywords=%E4%B8%B9%E5%8F%82",
  "name_filter": "丹参",
  "max_items": 5,
  "max_pages": 3,
  "mode": "requests",
  "headless": true,
  "min_delay": 2.0,
  "max_delay": 5.0
}
```

When adapting to a new site, edit the constants at the top of `src/config.rs`. Each selector entry
is a candidate list; parsing tries them in order and keeps the first that returns content. Prepend a
new selector when a site changes; old ones can stay.

Selectors are CSS. Two small extensions are supported on top of CSS:

- `a::attr(href)` — take an attribute instead of the text.
- `a:contains("下一页")` — keep only elements whose visible text contains the substring.

CSS sibling combinators (`div#sms_page span ~ a`) cover the common "next page" layouts. A selector
that uses XPath syntax is skipped with a debug log rather than failing the run.

## Parameters

| Parameter | Description |
| --- | --- |
| (no arguments) | Start the setup wizard (asks for URL, herb name, item count) |
| `--url` | Listing-page URL; a local file (`--mode local`); or a folder (`--mode folder`) |
| `--config` | Alternative config file (default `config.json`) |
| `--no-prompt` | Skip the wizard; run purely from config and CLI arguments |
| `--name` | Keyword filter (no filtering if omitted) |
| `--no-filter` | Disable keyword filtering and collect every item |
| `--max-items` | Max detail pages to fetch, default 20 |
| `--pages` | Max listing pages to paginate, default 3 |
| `--mode` | `selenium` (default) / `requests` / `local` / `folder` |
| `--min-delay` / `--max-delay` | Random delay range between requests, default 2–5 s (**do not lower**) |
| `--retries` | Max retries per request, default 3 |
| `--timeout` | Per-page timeout in seconds, default 30 |
| `--no-headless` | Show the browser window (debugging) |
| `--save-raw` | Save raw HTML to `output/raw_html/` |
| `--ignore-robots` | Skip the robots.txt check (use with caution) |
| `--webdriver-url` | WebDriver endpoint; `auto` starts a local `chromedriver` |
| `--log-level` | `DEBUG` / `INFO` / `WARNING` / `ERROR` |

## Output and logs

- CSV: `output/tcm_drug_data.csv` (UTF-8-SIG, Excel-safe)
- Log: `logs/tcm_scraper.log` (same lines as the console)
- Third-party crates are kept at `WARN`, so `--log-level DEBUG` shows only this project's
  selector/field decisions instead of thousands of CSS-match lines.

## Tests

```powershell
cd scraper-rs
cargo test
cargo clippy --all-targets -- -D warnings
cargo fmt --check
```

The test suite covers text cleaning, section-marker extraction, selector/label fallbacks, link
normalisation, robots.txt matching, GB18030 decoding, deduplication, and CLI overrides. Folder mode
has also been validated against real saved label pages.

## Compliance and ethics

This tool is for academic research only. Respect the target site's `robots.txt`, terms of use and
terms of service. The default 2–5 s delay and per-page caps are deliberate; **do not lower them**.
The scraped text remains copyrighted by the original rights holders. This tool and its output are
**not medical advice**.
