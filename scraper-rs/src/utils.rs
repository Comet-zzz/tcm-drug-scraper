//! Shared utilities: logging, text cleaning, rate limiting, selector syntax helpers.

use std::fmt;
use std::fs::File;
use std::io::{self, Write};
use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use rand::seq::SliceRandom;
use rand::Rng;
use regex::Regex;
use tracing_subscriber::fmt::MakeWriter;
use tracing_subscriber::EnvFilter;

use crate::config::USER_AGENTS;

pub const LOGGER_NAME: &str = "tcm_scraper";

/// Pick a random User-Agent from the pool.
pub fn random_ua() -> &'static str {
    let mut rng = rand::thread_rng();
    USER_AGENTS
        .choose(&mut rng)
        .copied()
        .unwrap_or(USER_AGENTS[0])
}

/// Random sleep between requests: turns a fixed rhythm into a random one, reducing ban risk and
/// easing load on the target server.
pub async fn polite_sleep(min_delay: f64, max_delay: f64) {
    let (lo, hi) = if min_delay <= max_delay {
        (min_delay, max_delay)
    } else {
        (max_delay, min_delay)
    };
    let delay = if (hi - lo).abs() < f64::EPSILON {
        lo
    } else {
        rand::thread_rng().gen_range(lo..hi)
    };
    tracing::debug!("Sleeping {:.2}s before continuing...", delay);
    tokio::time::sleep(Duration::from_secs_f64(delay.max(0.0))).await;
}

/// Stable exponential backoff with jitter for a given attempt (1-based).
pub fn backoff_delay(attempt: u32, base: f64) -> f64 {
    let jitter: f64 = rand::thread_rng().gen_range(0.8..1.2);
    base * 2_f64.powi(attempt.saturating_sub(1) as i32) * jitter
}

fn re_script() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?is)<script.*?</script>").unwrap())
}

fn re_style() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?is)<style.*?</style>").unwrap())
}

fn re_tag() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"<[^>]{1,200}>").unwrap())
}

fn re_ws_run() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"[ \t\f\v]{2,}").unwrap())
}

fn re_newlines() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"[\r\n\t\f\v]+").unwrap())
}

fn re_label_noise() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"[\s:：()（）\[\]【】]").unwrap())
}

/// Text cleaning: the single entry point for normalising a field.
///
/// Handles HTML entities/tags, full-width spaces, newlines and leading/trailing punctuation, and
/// maps stringified missing values (`nan`, `null`, `-`, …) to `None`.
pub fn clean_text(value: impl AsRef<str>) -> Option<String> {
    let raw = value.as_ref();
    if raw.is_empty() {
        return None;
    }

    // Unescape entities before stripping tags so that `&lt;br&gt;` does not slip past.
    let mut value = html_unescape(raw);
    value = re_script().replace_all(&value, " ").into_owned();
    value = re_style().replace_all(&value, " ").into_owned();
    value = re_tag().replace_all(&value, " ").into_owned();

    value = value
        .replace(['\u{3000}', '\u{a0}'], " ")
        .replace(['\u{200b}', '\u{feff}'], "");

    value = re_newlines().replace_all(&value, " ").into_owned();
    value = re_ws_run().replace_all(&value, " ").into_owned();

    let trimmed = value.trim();
    let cleaned = trimmed.trim_matches(|c: char| {
        matches!(
            c,
            ':' | '：' | ';' | '；' | ',' | '，' | '-' | '—' | '_' | '|' | '、' | '·' | '.' | '。'
        )
    });
    let cleaned = cleaned.trim();
    if cleaned.is_empty() || matches!(cleaned, "nan" | "NaN" | "None" | "null" | "NULL" | "-") {
        return None;
    }
    Some(cleaned.to_string())
}

/// Normalise label text such as `主要成分：` for comparison against the alias lists.
pub fn normalize_label(text: &str) -> String {
    re_label_noise().replace_all(text, "").into_owned()
}

fn html_unescape(input: &str) -> String {
    // Minimal named-entity support plus numeric references, matching html.unescape's common cases.
    let mut out = String::with_capacity(input.len());
    let bytes = input.as_bytes();
    let mut i = 0;
    while i < input.len() {
        if bytes[i] == b'&' {
            if let Some(semi) = input[i..].find(';') {
                if semi <= 10 {
                    let entity = &input[i + 1..i + semi];
                    if let Some(replacement) = decode_entity(entity) {
                        out.push_str(&replacement);
                        i += semi + 1;
                        continue;
                    }
                }
            }
        }
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn decode_entity(entity: &str) -> Option<String> {
    if let Some(num) = entity
        .strip_prefix("#x")
        .or_else(|| entity.strip_prefix("#X"))
    {
        return u32::from_str_radix(num, 16)
            .ok()
            .and_then(char::from_u32)
            .map(String::from);
    }
    if let Some(num) = entity.strip_prefix('#') {
        return num
            .parse::<u32>()
            .ok()
            .and_then(char::from_u32)
            .map(String::from);
    }
    let ch = match entity.to_ascii_lowercase().as_str() {
        "amp" => '&',
        "lt" => '<',
        "gt" => '>',
        "quot" => '"',
        "apos" => '\'',
        "nbsp" => '\u{a0}',
        "ensp" => '\u{2002}',
        "emsp" => '\u{2003}',
        "ldquo" => '“',
        "rdquo" => '”',
        "lsquo" => '‘',
        "rsquo" => '’',
        "mdash" => '—',
        "ndash" => '–',
        "hellip" => '…',
        "middot" => '·',
        "times" => '×',
        "divide" => '÷',
        "copy" => '©',
        "reg" => '®',
        "trade" => '™',
        _ => return None,
    };
    Some(ch.to_string())
}

/// Decide whether a selector looks like XPath. XPath is not supported; the `xpath:` prefix and
/// `//`/`./`/`(` forms are recognised only to emit a clear warning and skip the selector.
pub fn is_legacy_xpath(selector: &str) -> bool {
    let s = selector.trim();
    s.starts_with("xpath:")
        || s.starts_with("//")
        || s.starts_with("./")
        || s.starts_with("(/")
        || s.starts_with('(')
}

/// Parse the custom `::attr(xxx)` suffix, used to "take an attribute instead of the text".
pub fn wants_attr(selector: &str) -> Option<String> {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| Regex::new(r"::attr\(([^)]+)\)\s*$").unwrap());
    re.captures(selector)
        .and_then(|caps| caps.get(1).map(|m| m.as_str().trim().to_string()))
}

/// Remove the `::attr(...)` suffix from a selector.
pub fn strip_attr_suffix(selector: &str) -> String {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| Regex::new(r"::attr\([^)]+\)\s*$").unwrap());
    re.replace(selector, "").trim().to_string()
}

/// Current local timestamp in the CSV format.
pub fn now_timestamp() -> String {
    chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string()
}

/// A `MakeWriter` that duplicates every log line to stdout and the optional log file.
#[derive(Clone, Default)]
pub struct LogWriter {
    file: Option<Arc<Mutex<File>>>,
}

impl LogWriter {
    pub fn new(log_file: Option<&Path>) -> io::Result<Self> {
        let file = match log_file {
            Some(path) => {
                if let Some(parent) = path.parent() {
                    if !parent.as_os_str().is_empty() {
                        std::fs::create_dir_all(parent)?;
                    }
                }
                Some(Arc::new(Mutex::new(
                    std::fs::OpenOptions::new()
                        .create(true)
                        .append(true)
                        .open(path)?,
                )))
            }
            None => None,
        };
        Ok(Self { file })
    }
}

impl<'a> MakeWriter<'a> for LogWriter {
    type Writer = LogWriterGuard;

    fn make_writer(&'a self) -> Self::Writer {
        LogWriterGuard {
            file: self.file.clone(),
        }
    }
}

pub struct LogWriterGuard {
    file: Option<Arc<Mutex<File>>>,
}

impl Write for LogWriterGuard {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let stdout = io::stdout();
        let mut handle = stdout.lock();
        handle.write_all(buf)?;
        handle.flush()?;
        if let Some(file) = &self.file {
            let mut file = file.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            file.write_all(buf)?;
            file.flush()?;
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        io::stdout().flush()?;
        if let Some(file) = &self.file {
            let mut file = file.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            file.flush()?;
        }
        Ok(())
    }
}

fn parse_level(level: &str) -> &'static str {
    match level.trim().to_ascii_uppercase().as_str() {
        "DEBUG" => "debug",
        "WARN" | "WARNING" => "warn",
        "ERROR" | "CRITICAL" => "error",
        _ => "info",
    }
}

/// Console/file log timestamp: `%Y-%m-%d %H:%M:%S`.
struct LocalTime;

impl tracing_subscriber::fmt::time::FormatTime for LocalTime {
    fn format_time(&self, w: &mut tracing_subscriber::fmt::format::Writer<'_>) -> fmt::Result {
        write!(w, "{}", chrono::Local::now().format("%Y-%m-%d %H:%M:%S"))
    }
}

/// Initialise logging: console plus optional file. Safe to call more than once; later calls are
/// ignored because a global subscriber can only be installed once.
pub fn setup_logging(log_file: Option<&Path>, level: &str) {
    let writer = match LogWriter::new(log_file) {
        Ok(writer) => writer,
        Err(err) => {
            eprintln!("Failed to open log file (continuing with console only): {err}");
            LogWriter::default()
        }
    };

    // Keep third-party crates (scraper/selectors/hyper, …) quiet; only our own modules follow the
    // requested level, so `DEBUG` shows selector/field decisions without thousands of CSS matches.
    let filter = EnvFilter::new(format!("warn,tcm_drug_scraper={}", parse_level(level)));

    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .with_writer(writer)
        .with_timer(LocalTime)
        .with_ansi(false)
        .try_init();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cleans_text_and_entities() {
        assert_eq!(
            clean_text("  【主要成分】\u{3000}黄芩&nbsp;&amp; 淀粉 \n"),
            Some("【主要成分】 黄芩 & 淀粉".to_string())
        );
        assert_eq!(clean_text("  ：； "), None);
        assert_eq!(clean_text("nan"), None);
    }

    #[test]
    fn normalises_labels() {
        assert_eq!(normalize_label(" 主要成分："), "主要成分");
    }

    #[test]
    fn parses_attr_suffix() {
        assert_eq!(wants_attr("a::attr(href)"), Some("href".to_string()));
        assert_eq!(strip_attr_suffix("a::attr(href)"), "a");
    }
}
