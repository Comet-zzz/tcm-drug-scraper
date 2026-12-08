//! Main program: command-line arguments, config.json read/write, the interactive setup wizard, and
//! the main flow.

use std::io::{self, Write};
use std::path::{Path, PathBuf};

use anyhow::{anyhow, Context, Result};
use clap::Parser;
use serde_json::{Map, Value};

use crate::config::{Config, Mode, CONFIG_NOTES, PERSISTED_KEYS};
use crate::crawl::{crawl_folder, Crawler};
use crate::fetch::{build_fetcher, is_local_url, looks_like_folder, read_html_file};
use crate::parse::DrugPageParser;
use crate::pipeline::{build_dataset, export_csv};
use crate::utils::setup_logging;

const DEFAULT_CONFIG_FILE: &str = "config.json";

#[derive(Parser, Debug)]
#[command(
    name = "tcm-scraper",
    version,
    about = "Collector for public Chinese-medicine drug-label information",
    long_about = None
)]
struct Args {
    /// Listing-page URL; or a local folder path (with --mode folder) to parse saved pages
    #[arg(long)]
    url: Option<String>,

    /// Config-file location (default: config.json in the working directory)
    #[arg(long)]
    config: Option<PathBuf>,

    /// Skip the setup wizard and run purely from the config file and CLI arguments
    #[arg(long)]
    no_prompt: bool,

    /// Output CSV path (default output/tcm_drug_data.csv)
    #[arg(long)]
    out: Option<PathBuf>,

    /// Page-fetching mode: folder = parse saved pages in a local folder (offline)
    #[arg(long, value_enum)]
    mode: Option<Mode>,

    /// Maximum number of detail pages to fetch
    #[arg(long)]
    max_items: Option<usize>,

    /// Maximum number of listing pages to paginate
    #[arg(long)]
    pages: Option<usize>,

    /// Keyword filter (no filtering if omitted)
    #[arg(long)]
    name: Option<String>,

    /// Disable keyword filtering and collect every item on the page
    #[arg(long)]
    no_filter: bool,

    /// Lower bound of the random delay between requests (seconds)
    #[arg(long)]
    min_delay: Option<f64>,

    /// Upper bound of the random delay between requests (seconds)
    #[arg(long)]
    max_delay: Option<f64>,

    /// Per-page timeout (seconds)
    #[arg(long)]
    timeout: Option<u64>,

    /// Maximum retries per request
    #[arg(long)]
    retries: Option<u32>,

    /// Show the browser window (for tuning selectors)
    #[arg(long)]
    no_headless: bool,

    /// Save raw HTML to output/raw_html/
    #[arg(long)]
    save_raw: bool,

    /// Skip the robots.txt check (use with caution)
    #[arg(long)]
    ignore_robots: bool,

    /// Log level: DEBUG/INFO/WARNING/ERROR
    #[arg(long, default_value = "INFO")]
    log_level: String,

    /// WebDriver endpoint; `auto` starts a local chromedriver process
    #[arg(long)]
    webdriver_url: Option<String>,
}

fn config_file_path(custom: Option<&Path>) -> PathBuf {
    custom
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from(DEFAULT_CONFIG_FILE))
}

/// Read config.json. A corrupt or missing file never aborts the run: warnings are returned and the
/// defaults stay in place.
fn load_config_file(path: &Path, cfg: &mut Config) -> (bool, Vec<String>) {
    let mut warnings = Vec::new();
    if !path.exists() {
        return (false, warnings);
    }

    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(err) => {
            warnings.push(format!(
                "Failed to read config file {} ({}); using defaults for this run",
                path.display(),
                err
            ));
            return (false, warnings);
        }
    };

    let value: Value = match serde_json::from_str(&text) {
        Ok(value) => value,
        Err(err) => {
            warnings.push(format!(
                "Failed to parse config file {} ({}); using defaults for this run",
                path.display(),
                err
            ));
            return (false, warnings);
        }
    };

    let Some(object) = value.as_object() else {
        warnings.push(format!(
            "Config file {} has the wrong format (expected a JSON object); ignoring it",
            path.display()
        ));
        return (false, warnings);
    };

    for (key, value) in object {
        if key.starts_with('_') {
            continue;
        }
        if !PERSISTED_KEYS.contains(&key.as_str()) {
            warnings.push(format!(
                "Config key \"{key}\" is not a recognised setting; ignoring it"
            ));
            continue;
        }
        if let Err(err) = apply_config_value(key, value, cfg) {
            warnings.push(format!("Config key \"{key}\" is invalid: {err}"));
        }
    }
    (true, warnings)
}

fn apply_config_value(key: &str, value: &Value, cfg: &mut Config) -> Result<()> {
    match key {
        "list_url" => {
            cfg.list_url = value
                .as_str()
                .ok_or_else(|| anyhow!("expected a string"))?
                .to_string()
        }
        "name_filter" => {
            cfg.name_filter = value
                .as_str()
                .ok_or_else(|| anyhow!("expected a string"))?
                .to_string()
        }
        "max_items" => {
            cfg.max_items = value
                .as_u64()
                .ok_or_else(|| anyhow!("expected a positive integer"))?
                as usize
        }
        "max_pages" => {
            cfg.max_pages = value
                .as_u64()
                .ok_or_else(|| anyhow!("expected a positive integer"))?
                as usize
        }
        "mode" => {
            let raw = value.as_str().ok_or_else(|| anyhow!("expected a string"))?;
            cfg.mode = Mode::parse(raw).ok_or_else(|| anyhow!("unknown mode \"{raw}\""))?;
        }
        "headless" => {
            cfg.headless = value
                .as_bool()
                .ok_or_else(|| anyhow!("expected true or false"))?
        }
        "min_delay" => {
            cfg.min_delay = value.as_f64().ok_or_else(|| anyhow!("expected a number"))?
        }
        "max_delay" => {
            cfg.max_delay = value.as_f64().ok_or_else(|| anyhow!("expected a number"))?
        }
        _ => {}
    }
    Ok(())
}

/// Write the user's settings back to config.json so the next run reuses them.
fn save_config_file(path: &Path, cfg: &Config) -> Result<()> {
    let mut data = Map::new();
    for (key, note) in CONFIG_NOTES {
        data.insert((*key).to_string(), Value::String((*note).to_string()));
    }

    for key in PERSISTED_KEYS {
        let value = match *key {
            "list_url" => Value::String(cfg.list_url.clone()),
            "name_filter" => Value::String(cfg.name_filter.clone()),
            "max_items" => Value::from(cfg.max_items),
            "max_pages" => Value::from(cfg.max_pages),
            "mode" => Value::String(cfg.mode.as_str().to_string()),
            "headless" => Value::Bool(cfg.headless),
            "min_delay" => Value::from(cfg.min_delay),
            "max_delay" => Value::from(cfg.max_delay),
            _ => continue,
        };
        data.insert((*key).to_string(), value);
    }

    let text = serde_json::to_string_pretty(&Value::Object(data))? + "\n";
    std::fs::write(path, text)
        .with_context(|| format!("failed to save settings to {}", path.display()))?;
    tracing::info!(
        "Config saved to {} (press Enter to reuse it next time)",
        path.display()
    );
    Ok(())
}

/// Safe input helper: `None` means stdin reached EOF (non-interactive environment).
fn ask(prompt: &str) -> Result<Option<String>> {
    print!("{prompt}");
    io::stdout().flush()?;
    let mut line = String::new();
    let read = io::stdin().read_line(&mut line)?;
    if read == 0 {
        println!();
        return Ok(None);
    }
    Ok(Some(line.trim_end_matches(['\r', '\n']).to_string()))
}

fn require_answer(prompt: &str) -> Result<String> {
    match ask(prompt)? {
        Some(answer) => Ok(answer),
        None => Err(anyhow!(
            "No standard input detected (this environment may not support interactive input).\n\
             Run with command-line arguments instead, for example:\n    \
             tcm-scraper --url \"https://target-site\" --no-prompt"
        )),
    }
}

/// Interactive setup wizard: collects "target address / herb name / item count" and saves them to
/// config.json. Returns `false` when the user quits.
fn run_setup_wizard(cfg: &mut Config, cfg_path: &Path) -> Result<bool> {
    let line = "=".repeat(64);
    println!();
    println!("{line}");
    println!(" TCM Label Collector - Setup Wizard");
    println!("{line}");

    // ---------------- Step 1: page address ----------------
    let mut prev_url = cfg.list_url.trim().to_string();
    if prev_url == Config::default().list_url {
        prev_url.clear(); // the placeholder does not count as "the address used last time"
    }

    loop {
        println!();
        println!("[Step 1 / 3] Enter the target address. Three forms are supported:");
        println!(
            "    1. Search-results page URL (starts with http/https): the script collects online"
        );
        println!("    2. Local folder path: batch-parse already-saved pages (offline)");
        if !prev_url.is_empty() {
            println!("    3. Press Enter: reuse the previous address {prev_url}");
        }
        println!("    Type q to quit");

        let answer = require_answer("    Target > ")?;
        let answer = answer
            .trim()
            .trim_matches(|c| c == '"' || c == '\'')
            .to_string();

        if answer.eq_ignore_ascii_case("q") {
            println!("Exited; nothing was collected.");
            return Ok(false);
        }
        if answer.is_empty() && !prev_url.is_empty() {
            cfg.list_url = prev_url.clone();
            cfg.mode = if looks_like_folder(&prev_url) {
                Mode::Folder
            } else if is_local_url(&prev_url) {
                Mode::Local
            } else {
                cfg.mode
            };
            break;
        }
        if answer.is_empty() {
            println!("    x Input cannot be empty: paste a URL or a local folder path.");
            continue;
        }

        if looks_like_folder(&answer) {
            cfg.list_url = answer;
            cfg.mode = Mode::Folder;
            println!("    OK Recognised as a local folder: running in \"parse saved pages\" mode (offline).");
            break;
        }
        if is_local_url(&answer) {
            cfg.list_url = answer;
            cfg.mode = Mode::Local;
            println!("    OK Recognised as a local page file.");
            break;
        }
        if answer.starts_with("http://") || answer.starts_with("https://") {
            cfg.list_url = answer;
            println!("    OK URL recorded.");
            break;
        }
        println!("    x Invalid input: it is neither a URL nor an existing local folder or file.");
        println!("      To copy a folder path: hold Shift, right-click the folder in Explorer -> \"Copy as path\".");
    }

    // ---------------- Step 2: herb name ----------------
    println!();
    println!("[Step 2 / 3] Enter the herb name to filter by:");
    println!(
        "    Press Enter: {}",
        if cfg.name_filter.is_empty() {
            "no filtering (collect all items on the listing page)".to_string()
        } else {
            cfg.name_filter.clone()
        }
    );
    if !cfg.name_filter.is_empty() {
        println!("    Type \"all\": no filtering");
    }
    let answer = require_answer("    Herb name > ")?;
    let answer = answer.trim();
    if !answer.is_empty() {
        if matches!(answer, "all" | "any" | "*" | "全部" | "不限") {
            cfg.name_filter.clear();
            println!("    OK Recorded: no filtering.");
        } else {
            cfg.name_filter = answer.to_string();
            println!("    OK Recorded: {answer}.");
        }
    } else {
        println!(
            "    OK Keeping the current setting: {}.",
            if cfg.name_filter.is_empty() {
                "no filtering".to_string()
            } else {
                cfg.name_filter.clone()
            }
        );
    }

    // ---------------- Step 3: item count ----------------
    println!();
    println!("[Step 3 / 3] Enter the maximum number of items to collect per run:");
    println!("    A first run of 5 is recommended; increase it once the results look right.");
    println!("    Press Enter: {} items", cfg.max_items);
    let answer = require_answer("    Count > ")?;
    let answer = answer.trim();
    if !answer.is_empty() {
        match answer.parse::<usize>() {
            Ok(count) if count > 0 => {
                cfg.max_items = count;
                println!("    OK Recorded: {answer} items.");
            }
            _ => println!(
                "    x Invalid input: a positive integer is required; keeping {} for now.",
                cfg.max_items
            ),
        }
    } else {
        println!(
            "    OK Keeping the current setting: {} items.",
            cfg.max_items
        );
    }

    if let Err(err) = save_config_file(cfg_path, cfg) {
        println!("    ! Failed to save settings (does not affect this run): {err}");
    }

    println!();
    println!("{line}");
    println!(" Setup complete. Starting collection with:");
    if cfg.mode == Mode::Folder {
        println!("   Target:   {} (local folder, offline)", cfg.list_url);
    } else {
        println!("   Target:   {}", cfg.list_url);
    }
    println!(
        "   Herb filter: {}",
        if cfg.name_filter.is_empty() {
            "(none)".to_string()
        } else {
            cfg.name_filter.clone()
        }
    );
    println!(
        "   Limit:    {} items / at most {} pages",
        cfg.max_items, cfg.max_pages
    );
    println!("   Output:   {}", cfg.out_csv.display());
    println!("   These settings are saved; next time you can just press Enter.");
    println!("{line}");
    println!(" Run log: {}", cfg.log_file.display());
    println!();
    Ok(true)
}

fn apply_cli(args: &Args, cfg: &mut Config) {
    if let Some(url) = &args.url {
        cfg.list_url = url.clone();
    }
    if let Some(out) = &args.out {
        cfg.out_csv = out.clone();
    }
    if let Some(mode) = args.mode {
        cfg.mode = mode;
    }
    if let Some(value) = args.max_items {
        cfg.max_items = value;
    }
    if let Some(value) = args.pages {
        cfg.max_pages = value;
    }
    if let Some(value) = &args.name {
        cfg.name_filter = value.clone();
    }
    if args.no_filter {
        cfg.name_filter.clear();
    }
    if let Some(value) = args.min_delay {
        cfg.min_delay = value;
    }
    if let Some(value) = args.max_delay {
        cfg.max_delay = value;
    }
    if let Some(value) = args.timeout {
        cfg.timeout = value;
    }
    if let Some(value) = args.retries {
        cfg.max_retries = value;
    }
    if args.no_headless {
        cfg.headless = false;
    }
    if args.save_raw {
        cfg.save_raw_html = true;
    }
    if args.ignore_robots {
        cfg.respect_robots = false;
    }
    if let Some(value) = &args.webdriver_url {
        cfg.webdriver_url = value.clone();
    }

    let level = args.log_level.trim().to_ascii_uppercase();
    cfg.log_level = match level.as_str() {
        "DEBUG" | "INFO" | "WARNING" | "WARN" | "ERROR" | "CRITICAL" => level,
        _ => "INFO".to_string(),
    };
}

fn parse_single_local_file(cfg: &Config) -> Vec<crate::parse::Record> {
    let path = Path::new(&cfg.list_url);
    match read_html_file(path) {
        Ok(html) => {
            let hint = path
                .file_stem()
                .and_then(|stem| stem.to_str())
                .unwrap_or_default();
            let record = DrugPageParser::parse(&html, &cfg.list_url, Some(hint));
            tracing::info!(
                "Parsed local file: {} ({}/5 fields filled)",
                path.display(),
                record.filled_fields()
            );
            vec![record]
        }
        Err(err) => {
            tracing::error!("Failed to read the local file: {}", err);
            Vec::new()
        }
    }
}

async fn run(mut cfg: Config) -> i32 {
    tracing::info!("{}", "=".repeat(78));
    tracing::info!("Collection task starting | URL={}", cfg.list_url);
    tracing::info!(
        "Parameters: mode={} headless={} delay={:.1}~{:.1}s retries={} limit={} items/{} pages keyword={:?}",
        cfg.mode.as_str(),
        cfg.headless,
        cfg.min_delay,
        cfg.max_delay,
        cfg.max_retries,
        cfg.max_items,
        cfg.max_pages,
        cfg.name_filter
    );
    tracing::info!("{}", "=".repeat(78));

    if !cfg.headless && cfg.mode == Mode::Selenium {
        tracing::info!(
            "Browser window enabled: adjust the selectors in src/config.rs against the page (F12)."
        );
    }

    let target = cfg.list_url.clone();

    let result: Result<(Vec<crate::parse::Record>, usize)> = async {
        if cfg.mode == Mode::Folder && !looks_like_folder(&target) {
            cfg.mode = if is_local_url(&target) {
                Mode::Local
            } else {
                Mode::Selenium
            };
            tracing::warn!(
                "The config saved \"folder mode\", but this target is not a folder; switching to {} automatically.",
                cfg.mode.as_str()
            );
        }

        if cfg.mode == Mode::Folder || looks_like_folder(&target) {
            tracing::info!("Run mode: folder mode (parsing locally saved pages; offline, no browser)");
            let records = crawl_folder(&cfg);
            let total = records.len();
            Ok((records, total))
        } else if is_local_url(&target) {
            tracing::info!("Run mode: single local file (offline, no browser)");
            let records = parse_single_local_file(&cfg);
            let total = records.len();
            Ok((records, total))
        } else {
            tracing::info!("Run mode: online collection ({})", cfg.mode.as_str());
            let mut fetcher = build_fetcher(&cfg).await?;
            let (links, records) = {
                let mut crawler = Crawler::new(&cfg, &mut fetcher);
                let links = crawler.collect_detail_links(&target).await;
                tracing::info!("Collected {} detail page(s) to fetch", links.len());
                if links.is_empty() {
                    tracing::error!(
                        "No pages collected. See the classified diagnosis above (login wall / CAPTCHA / dynamic loading / selector mismatch)."
                    );
                }
                let records = crawler.crawl_details(&links).await;
                (links, records)
            };
            let total = links.len();
            fetcher.quit().await;
            Ok((records, total))
        }
    }
    .await;

    let (records, total) = match result {
        Ok(value) => value,
        Err(err) => {
            tracing::error!("Task aborted with an exception: {err:#}");
            return 1;
        }
    };

    let dataset = build_dataset(records);
    if let Err(err) = export_csv(&dataset, &cfg.out_csv) {
        tracing::error!("Failed to export the CSV: {err:#}");
        return 1;
    }

    tracing::info!(
        "Task finished: {} succeeded / {} targeted",
        dataset.len(),
        total
    );
    if dataset.is_empty() {
        1
    } else {
        0
    }
}

pub async fn main() -> i32 {
    let args = Args::parse();
    let cfg_path = config_file_path(args.config.as_deref());
    let mut cfg = Config::default();

    let (loaded, warnings) = load_config_file(&cfg_path, &mut cfg);
    apply_cli(&args, &mut cfg);

    // Interactive setup wizard: skipped when the target address is already given on the command line.
    if !args.no_prompt && args.url.is_none() {
        match run_setup_wizard(&mut cfg, &cfg_path) {
            Ok(true) => {}
            Ok(false) => return 0,
            Err(err) => {
                eprintln!("{err:#}");
                return 2;
            }
        }
    }

    setup_logging(Some(&cfg.log_file), &cfg.log_level);
    if loaded {
        tracing::info!("Loaded config file: {}", cfg_path.display());
    }
    for warning in warnings {
        tracing::warn!("{}", warning);
    }

    run(cfg).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_overrides_win() {
        let args = Args::parse_from([
            "tcm-scraper",
            "--url",
            "https://example.com/list",
            "--max-items",
            "5",
            "--no-filter",
            "--no-headless",
            "--retries",
            "1",
        ]);
        let mut cfg = Config::default();
        apply_cli(&args, &mut cfg);
        assert_eq!(cfg.list_url, "https://example.com/list");
        assert_eq!(cfg.max_items, 5);
        assert!(cfg.name_filter.is_empty());
        assert!(!cfg.headless);
        assert_eq!(cfg.max_retries, 1);
    }
}
