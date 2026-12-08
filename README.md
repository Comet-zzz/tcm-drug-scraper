<div align="center">

# TCM Drug-Label Data Collector

![Rust](https://img.shields.io/badge/Rust-1.75%2B-orange?logo=rust&logoColor=white)
![Fetching](https://img.shields.io/badge/fetching-static%20%7C%20dynamic-informational)
![Output](https://img.shields.io/badge/output-UTF--8--SIG%20CSV-orange)
![Purpose](https://img.shields.io/badge/purpose-academic%20research-lightgrey)

**A single-machine tool that turns public Chinese-medicine drug-label pages into a clean, provenance-tagged dataset.**

</div>

## Overview

The collector gathers structured label fields for Chinese-medicine (TCM) products from public
drug-label pages, cleans and de-duplicates them, and exports a UTF-8-SIG CSV for downstream
LLM-based toxicity extraction and database construction.

It supports two routes:

- an **online crawler** for listing pages, static or JS-rendered, with automatic pagination;
- an **offline parser** that reads pages you saved by hand, so login-protected or paid sources can
  be used *without* bypassing authentication.

Collected fields: `drug_name`, `ingredients`, `adverse_reactions`, `contraindications`, `precautions`
— plus `source_url` and `scraped_at` for provenance.

> The tool targets Chinese-language drug-label pages, so the collected **values** and the section
> markers used during parsing (such as `【不良反应】`) are in Chinese. Column names, console output
> and documentation are in English.

## Features

- **Two collection routes** — online crawling (static HTTP / browser automation) and offline parsing
  of manually saved pages.
- **Three-tier field extraction** — explicit CSS selectors → Chinese section-marker regex → generic
  label-node / table scan. Fields are still recovered when a site's markup changes.
- **Responsible crawling by design** — robots.txt enforcement, rotating User-Agents, a randomised
  2–5 s request interval, and exponential-backoff retries. No login or CAPTCHA bypass.
- **Actionable diagnostics** — a run that yields nothing is classified (login wall / CAPTCHA /
  JS-rendered shell / selector mismatch) instead of failing silently.
- **Research-ready output** — business-key de-duplication and a UTF-8-SIG CSV in which every record
  carries its `source_url` and `scraped_at`.

## Requirements

- Rust 1.75+ (built and tested with 1.100)
- For browser automation: Chrome **and** `chromedriver` on `PATH`, or a WebDriver server you start
  yourself.

## Build

```powershell
cd scraper-rs
cargo build --release
# binary: scraper-rs\target\release\tcm-scraper.exe
```

## Quick start

```powershell
cd scraper-rs

# Offline: parse a folder of pages you saved by hand
cargo run -- --mode folder --url "saved_pages"

# Online: collect from a public listing page
cargo run -- --url "https://www.hnysfww.com/mobile/category.php?keywords=%E4%B8%B9%E5%8F%82" --mode requests --max-items 5

# Interactive setup wizard (writes config.json)
cargo run
```

## Configuration

`config.json` is read from the working directory, so when you run from `scraper-rs/` it lives at
`scraper-rs/config.json`. Copy `scraper-rs/config.example.json` to get a tested starting point:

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

Changing `mode` to `selenium` enables browser automation for JS-rendered pages; `--no-headless`
shows the browser window while tuning selectors. The setup wizard fills this file in interactively
and remembers the answers for the next run.

## Data fields

| Column | Meaning | Example value |
| --- | --- | --- |
| `drug_name` | Drug name | `黄芩片` |
| `ingredients` | Main ingredients | `黄芩` |
| `adverse_reactions` | Adverse reactions | `偶见皮疹、瘙痒等过敏反应` |
| `contraindications` | Contraindications | `尚不明确` |
| `precautions` | Precautions | `孕妇慎用` |
| `source_url` | Page the record was read from | `https://…/goods.php?id=5156` |
| `scraped_at` | Scrape timestamp | `2026-09-22 00:46:29` |

## Output and logs

- CSV: `output/tcm_drug_data.csv` (UTF-8-SIG, Excel-safe)
- Log: `logs/tcm_scraper.log` (same lines as the console)
- Missing values are written as `N/A`; records without a drug name are dropped.
- De-duplication: first by `drug_name + ingredients`, then by `drug_name + source_url`.

Example (truncated):

```csv
drug_name,ingredients,adverse_reactions,contraindications,precautions,source_url,scraped_at
复方丹参滴丸,丹参、三七、冰片,上市后不良反应监测数据显示…,对本品及所含成份过敏者禁用…,孕妇慎用…,https://www.hnysfww.com/mobile/goods.php?id=5361,2026-09-22 00:46:58
```

## Selector tuning

Site-specific selectors live at the top of `scraper-rs/src/config.rs`. Each entry is a candidate
list; parsing tries them in order and keeps the first that returns content. Add a new selector at
the front when a site changes — old ones can stay.

Selectors are CSS, with two small extensions:

| Syntax | Meaning |
| --- | --- |
| `div.content`, `table tbody tr` | standard CSS selector |
| `a::attr(href)` | take an attribute instead of the text |
| `a:contains("下一页")` | keep only elements whose visible text contains the substring |

In Chrome, open the page → F12 → select the element → right-click `Copy → Copy selector`, then paste
it into the matching list. Use `--no-headless --log-level DEBUG` to watch what each selector matches,
or `--save-raw` to store the fetched HTML under `output/raw_html/` and iterate offline.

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

## Source layout

```
scraper-rs/
├── src/
│   ├── config.rs     # selectors, field aliases, defaults — edit this for a new site
│   ├── utils.rs      # logging, text cleaning, rate limiting
│   ├── fetch.rs      # HTTP / WebDriver / local-file fetchers, robots.txt, diagnostics
│   ├── parse.rs      # selector engine and three-tier field extraction
│   ├── crawl.rs      # listing pagination, detail traversal, folder batch parsing
│   ├── pipeline.rs   # cleaning, de-duplication, CSV export
│   ├── cli.rs        # arguments, config file, setup wizard
│   ├── lib.rs
│   └── main.rs
├── config.example.json
├── README.md         # full reference: WebDriver setup, troubleshooting, architecture
└── Cargo.toml
```

## Troubleshooting

| Symptom | Cause and fix |
| --- | --- |
| Header row but no data | Read the classified diagnosis at the end of the log: login wall / CAPTCHA / empty shell / selector mismatch |
| `Could not start Chrome` | `chromedriver` is missing or not on `PATH`. Install it, or start `chromedriver --port=9515` and pass `--webdriver-url` |
| Garbled console text | Console code-page issue; run `chcp 65001`. The log file is always valid UTF-8 |
| 0 items / mostly `N/A` | Saved page was not fully rendered, or the listing/detail selectors need tuning |
| Login wall or CAPTCHA | The tool does not log in or bypass CAPTCHAs; save the pages manually and use `--mode folder` |
| Cannot paginate | `next_page` selector mismatch, or the site paginates via JS; inspect the real request in F12 → Network |
| Want it faster | The bottleneck is the deliberate 2–5 s delay; lowering it risks bans |

## Documentation

- [`scraper-rs/README.md`](scraper-rs/README.md) — complete reference: build, WebDriver setup,
  configuration, architecture, tests.

## Compliance and ethics

This tool is for academic research only. Respect the target site's `robots.txt`, terms of use and
terms of service. The default 2–5 s delay and per-page caps are deliberate; **do not lower them**.
The scraped text remains copyrighted by the original rights holders. This tool and its output are
**not medical advice**.
