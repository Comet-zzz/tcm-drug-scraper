//! Page-fetching layer (where the anti-ban strategy lives): three fetchers -- WebDriver /
//! HTTP / local file -- plus the robots.txt check and the "0 items" classified diagnosis.

use std::collections::HashMap;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{anyhow, Context, Result};
use encoding_rs::{Encoding, GB18030, UTF_16BE, UTF_16LE, UTF_8};
use fantoccini::{Client, ClientBuilder, Locator};
use rand::Rng;
use regex::Regex;
use serde_json::{json, Map, Value};
use url::Url;

use crate::config::Config;

/// Read a local HTML file, handling the encoding automatically.
///
/// "Save as" in Chrome normally writes UTF-8, but some older sites are saved as GBK/GB18030, and
/// reading those as UTF-8 turns the Chinese text into mojibake. This honours the declared charset,
/// then tries UTF-8 -> GB18030 -> UTF-16 in order.
pub fn read_html_file(path: &std::path::Path) -> Result<String> {
    let raw = std::fs::read(path).with_context(|| format!("cannot read {}", path.display()))?;
    Ok(decode_html(&raw, None))
}

/// Decode an HTML byte buffer into a string, using the HTTP `Content-Type` charset when available,
/// then a `<meta charset>` declaration, then charset detection.
pub fn decode_html(raw: &[u8], content_type: Option<&str>) -> String {
    if raw.starts_with(&[0xEF, 0xBB, 0xBF]) {
        let (text, _, _) = UTF_8.decode(raw);
        return text.into_owned();
    }
    if raw.starts_with(&[0xFF, 0xFE]) {
        let (text, _, _) = UTF_16LE.decode(raw);
        return text.into_owned();
    }
    if raw.starts_with(&[0xFE, 0xFF]) {
        let (text, _, _) = UTF_16BE.decode(raw);
        return text.into_owned();
    }

    let declared = content_type
        .and_then(charset_from_content_type)
        .or_else(|| charset_from_meta(raw));

    if let Some(label) = declared {
        if let Some(encoding) = Encoding::for_label(label.as_bytes()) {
            let (text, _, _) = encoding.decode(raw);
            return text.into_owned();
        }
    }

    // Strict UTF-8 first: valid UTF-8 is unambiguous and already common on modern pages.
    if let Ok(text) = std::str::from_utf8(raw) {
        return text.to_string();
    }

    // Chinese pages saved from older sites are usually GBK/GB18030.
    let (gb_text, _, had_errors) = GB18030.decode(raw);
    if !had_errors {
        return gb_text.into_owned();
    }

    // Otherwise let the detector pick (it handles Big5, Shift_JIS, windows-1252, …).
    let mut detector = chardetng::EncodingDetector::new();
    detector.feed(raw, true);
    let encoding = detector.guess(None, true);
    let (text, _, _) = encoding.decode(raw);
    text.into_owned()
}

fn charset_from_content_type(content_type: &str) -> Option<String> {
    static RE: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    let re = RE.get_or_init(|| Regex::new(r#"(?i)charset\s*=\s*["']?([\w-]+)"#).unwrap());
    re.captures(content_type)
        .and_then(|caps| caps.get(1).map(|m| m.as_str().to_string()))
}

fn charset_from_meta(raw: &[u8]) -> Option<String> {
    let head_len = raw.len().min(2048);
    let head = String::from_utf8_lossy(&raw[..head_len]).to_ascii_lowercase();
    static RE: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    let re = RE.get_or_init(|| Regex::new(r#"charset\s*=\s*["']?([a-z0-9_\-]+)"#).unwrap());
    re.captures(&head)
        .and_then(|caps| caps.get(1).map(|m| m.as_str().to_string()))
}

/// Tell whether the input is a local folder (for the "manually saved pages" folder mode).
pub fn looks_like_folder(value: &str) -> bool {
    if value.is_empty() || value.starts_with("http://") || value.starts_with("https://") {
        return false;
    }
    std::path::Path::new(value).is_dir()
}

/// Decide whether the target is a local file (`file://` or a disk path).
pub fn is_local_url(url: &str) -> bool {
    if url.is_empty() {
        return false;
    }
    if url.starts_with("file://") {
        return true;
    }
    if url.len() > 2 && url.as_bytes()[1] == b':' && matches!(url.as_bytes()[2], b'\\' | b'/') {
        return true;
    }
    if url.to_ascii_lowercase().starts_with("http://")
        || url.to_ascii_lowercase().starts_with("https://")
    {
        return false;
    }
    std::path::Path::new(url).exists()
}

// ---------------------------------------------------------------------------------------------
// Local file fetcher
// ---------------------------------------------------------------------------------------------

pub struct LocalFetcher;

impl LocalFetcher {
    fn to_path(url: &str) -> std::path::PathBuf {
        if let Ok(parsed) = Url::parse(url) {
            if parsed.scheme() == "file" {
                let path = parsed.path();
                if path.len() > 2
                    && path.starts_with('/')
                    && path.as_bytes()[1].is_ascii_alphabetic()
                    && path.as_bytes()[2] == b':'
                {
                    return std::path::PathBuf::from(&path[1..]);
                }
                return std::path::PathBuf::from(path);
            }
        }
        std::path::PathBuf::from(url)
    }

    pub fn get_html(&self, url: &str) -> Result<String> {
        let path = Self::to_path(url);
        tracing::debug!("Reading local file: {}", path.display());
        if !path.exists() {
            return Err(anyhow!("Local file not found: {}", path.display()));
        }
        read_html_file(&path)
    }
}

// ---------------------------------------------------------------------------------------------
// HTTP fetcher
// ---------------------------------------------------------------------------------------------

pub struct HttpFetcher {
    client: reqwest::Client,
    timeout: Duration,
    max_attempts: u32,
}

impl HttpFetcher {
    pub fn new(cfg: &Config) -> Result<Self> {
        let client = reqwest::Client::builder()
            .cookie_store(true)
            .timeout(Duration::from_secs(cfg.timeout.max(1)))
            .build()
            .context("failed to build the HTTP client")?;
        Ok(Self {
            client,
            timeout: Duration::from_secs(cfg.timeout.max(1)),
            max_attempts: cfg.max_retries.max(1),
        })
    }

    pub async fn get_html(&mut self, url: &str) -> Result<String> {
        tracing::info!("GET(requests) {}", url);
        let mut last_err: Option<anyhow::Error> = None;

        for attempt in 1..=self.max_attempts {
            let request = self
                .client
                .get(url)
                .timeout(self.timeout)
                .header("User-Agent", crate::utils::random_ua())
                .header(
                    "Accept",
                    "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8",
                )
                .header("Accept-Language", "zh-CN,zh;q=0.9,en;q=0.8");

            match request.send().await {
                Ok(resp) => {
                    let status = resp.status();
                    let content_type = resp
                        .headers()
                        .get(reqwest::header::CONTENT_TYPE)
                        .and_then(|value| value.to_str().ok())
                        .map(str::to_string);
                    if status.as_u16() >= 400 {
                        last_err = Some(anyhow!("HTTP {}: {}", status.as_u16(), url));
                    } else {
                        let body = resp
                            .bytes()
                            .await
                            .context("failed to read the response body")?;
                        return Ok(decode_html(&body, content_type.as_deref()));
                    }
                }
                Err(err) => {
                    last_err = Some(anyhow!("request failed: {err}"));
                }
            }

            if attempt < self.max_attempts {
                let wait = crate::utils::backoff_delay(attempt, 1.5);
                tracing::warn!(
                    "Fetch failed: {}; retrying in {:.1}s (attempt {}/{})",
                    last_err.as_ref().map(|e| e.to_string()).unwrap_or_default(),
                    wait,
                    attempt + 1,
                    self.max_attempts
                );
                tokio::time::sleep(Duration::from_secs_f64(wait)).await;
            }
        }

        Err(last_err.unwrap_or_else(|| anyhow!("request failed: {url}")))
    }
}

// ---------------------------------------------------------------------------------------------
// WebDriver (Chrome) fetcher
// ---------------------------------------------------------------------------------------------

pub struct WebFetcher {
    client: Client,
    child: Option<Child>,
    timeout: Duration,
    wait_css: String,
}

const DEFAULT_WEBDRIVER_PORT: u16 = 9515;

impl WebFetcher {
    pub async fn new(cfg: &Config, wait_css: &str) -> Result<Self> {
        let endpoint = cfg.webdriver_url.trim();
        let mut child = None;

        let endpoint = if endpoint.is_empty() || endpoint.eq_ignore_ascii_case("auto") {
            let port = DEFAULT_WEBDRIVER_PORT;
            let url = format!("http://127.0.0.1:{port}");
            tracing::info!("Starting a local chromedriver on port {port} ...");
            match Command::new(if cfg!(windows) { "chromedriver.exe" } else { "chromedriver" })
                .arg(format!("--port={port}"))
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
            {
                Ok(spawned) => child = Some(spawned),
                Err(err) => tracing::warn!(
                    "Could not start chromedriver automatically ({err}); trying to connect to {url} anyway"
                ),
            }
            url
        } else {
            endpoint.to_string()
        };

        let client = match Self::connect_with_retry(&endpoint, cfg).await {
            Ok(client) => client,
            Err(err) => {
                if let Some(mut spawned) = child.take() {
                    let _ = spawned.kill();
                    let _ = spawned.wait();
                }
                return Err(err);
            }
        };

        Ok(Self {
            client,
            child,
            timeout: Duration::from_secs(cfg.timeout.max(1)),
            wait_css: wait_css.trim().to_string(),
        })
    }

    async fn connect_with_retry(endpoint: &str, cfg: &Config) -> Result<Client> {
        let mut last_err: Option<anyhow::Error> = None;
        let attempts = if endpoint.contains("127.0.0.1") || endpoint.contains("localhost") {
            40
        } else {
            1
        };

        for attempt in 1..=attempts {
            let caps = Self::capabilities(cfg);
            let mut builder = ClientBuilder::rustls().map_err(|err| {
                anyhow!("failed to initialise the rustls WebDriver client: {err}")
            })?;
            match builder.capabilities(caps).connect(endpoint).await {
                Ok(client) => {
                    tracing::info!("Chrome driver connected: {endpoint}");
                    return Ok(client);
                }
                Err(err) => {
                    last_err = Some(anyhow!("{err}"));
                    if attempt < attempts {
                        tokio::time::sleep(Duration::from_millis(400)).await;
                    }
                }
            }
        }

        Err(anyhow!(
            "Could not start Chrome. Make sure Chrome and chromedriver are installed and on PATH, \
             or start chromedriver manually and pass --webdriver-url. Original error: {}",
            last_err
                .map(|e| e.to_string())
                .unwrap_or_else(|| "unknown".to_string())
        ))
    }

    fn capabilities(cfg: &Config) -> Map<String, Value> {
        let mut rng = rand::thread_rng();
        let mut args: Vec<String> = vec![
            "--disable-blink-features=AutomationControlled".to_string(),
            "--disable-gpu".to_string(),
            "--no-sandbox".to_string(),
            "--disable-dev-shm-usage".to_string(),
            "--lang=zh-CN".to_string(),
            format!("--user-agent={}", crate::utils::random_ua()),
            format!(
                "--window-size={},{}",
                rng.gen_range(1200..1600),
                rng.gen_range(800..1000)
            ),
        ];
        if cfg.headless {
            args.push("--headless=new".to_string());
        }

        let mut prefs = Map::new();
        prefs.insert(
            "profile.managed_default_content_settings.images".to_string(),
            json!(2),
        );
        let mut chrome_options = Map::new();
        chrome_options.insert("args".to_string(), json!(args));
        chrome_options.insert("prefs".to_string(), Value::Object(prefs));

        let mut caps = Map::new();
        caps.insert("browserName".to_string(), json!("chrome"));
        caps.insert(
            "goog:chromeOptions".to_string(),
            Value::Object(chrome_options),
        );
        caps
    }

    pub async fn get_html(&mut self, url: &str) -> Result<String> {
        tracing::info!("GET(selenium) {}", url);

        match tokio::time::timeout(self.timeout, self.client.goto(url)).await {
            Ok(Ok(())) => {}
            Ok(Err(err)) => return Err(anyhow!("navigation failed: {err}")),
            Err(_) => tracing::warn!(
                "Page load timed out after {}s; continuing",
                self.timeout.as_secs()
            ),
        }

        if !self.wait_css.is_empty() {
            let wait = self
                .client
                .wait()
                .at_most(self.timeout)
                .for_element(Locator::Css(&self.wait_css))
                .await;
            if let Err(err) = wait {
                tracing::debug!(
                    "Wait for element '{}' timed out (continuing to parse): {}",
                    self.wait_css,
                    err
                );
            }
        }

        // Give asynchronous endpoints a little buffer time.
        let jitter: f64 = rand::thread_rng().gen_range(0.5..1.5);
        tokio::time::sleep(Duration::from_secs_f64(jitter)).await;

        if let Ok(title) = self.client.title().await {
            if title.contains("登录") && !title.contains("说明书") {
                tracing::warn!(
                    "Page title looks like a login page; a login wall may have been hit: {}",
                    title
                );
            }
        }

        self.client
            .source()
            .await
            .map_err(|err| anyhow!("failed to read the page source: {err}"))
    }

    pub async fn quit(&mut self) {
        let _ = self.client.clone().close().await;
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Fetcher facade
// ---------------------------------------------------------------------------------------------

pub enum Fetcher {
    Local(LocalFetcher),
    Http(HttpFetcher),
    Web(WebFetcher),
}

impl Fetcher {
    pub async fn get_html(&mut self, url: &str) -> Result<String> {
        match self {
            Fetcher::Local(fetcher) => fetcher.get_html(url),
            Fetcher::Http(fetcher) => fetcher.get_html(url).await,
            Fetcher::Web(fetcher) => fetcher.get_html(url).await,
        }
    }

    /// Whether retries are already handled inside the fetcher (HTTP) or need an outer loop.
    pub fn retries_builtin(&self) -> bool {
        matches!(self, Fetcher::Http(_))
    }

    pub async fn quit(&mut self) {
        if let Fetcher::Web(fetcher) = self {
            fetcher.quit().await;
        }
    }
}

pub async fn build_fetcher(cfg: &Config) -> Result<Fetcher> {
    if is_local_url(&cfg.list_url) {
        tracing::info!(
            "Local target detected; using the local file fetcher (offline, no network requests)"
        );
        return Ok(Fetcher::Local(LocalFetcher));
    }
    if cfg.mode == crate::config::Mode::Requests {
        return Ok(Fetcher::Http(HttpFetcher::new(cfg)?));
    }
    Ok(Fetcher::Web(
        WebFetcher::new(cfg, crate::config::DETAIL_WAIT_FOR).await?,
    ))
}

// ---------------------------------------------------------------------------------------------
// Empty-result diagnosis
// ---------------------------------------------------------------------------------------------

/// Feature words for login walls / human verification: used to translate "0 items" into a
/// user-comprehensible cause.
const LOGIN_WALL_HINTS: &[&str] = &[
    "登录之后",
    "请先登录",
    "立即登录",
    "登录后查看",
    "登录后使用",
    "会员登录",
    "账号登录",
    "注册登录",
    "登录/注册",
    "用户登录",
    "请登录",
    "去登录",
];

const CAPTCHA_HINTS: &[&str] = &[
    "验证码",
    "拖动滑块",
    "人机验证",
    "安全验证",
    "滑动验证",
    "点击验证",
];

/// When 0 detail links are found, inspect what the page actually is and report a plain-language cause.
pub fn diagnose_empty_result(html: &str, url: &str) {
    let _ = url;
    if html.trim().is_empty() {
        tracing::error!(
            "Page content is empty; the network may have dropped or the request was blocked."
        );
        return;
    }

    let text = page_text(html, 20_000);
    let lower_html = html.to_ascii_lowercase();
    let has_password_box = lower_html.contains("type=\"password\"");

    if LOGIN_WALL_HINTS.iter().any(|hint| text.contains(hint)) || has_password_box {
        tracing::error!(
            "This page requires login before its content is visible, so no drug list could be parsed.\n\
             This tool does not bypass login walls or solve CAPTCHAs. Options:\n\
             (a) switch to a public source that needs no login and adjust the selectors in src/config.rs;\n\
             (b) log in with a browser, save the page as HTML, and parse it offline with --mode folder."
        );
        return;
    }

    if CAPTCHA_HINTS.iter().any(|hint| text.contains(hint)) {
        tracing::error!(
            "This page shows a human-verification / CAPTCHA step, which this tool cannot pass (no bypass provided). Switch to a public source."
        );
        return;
    }

    if text.chars().count() < 200 {
        tracing::error!(
            "The page body is empty (visible in a browser but absent from the source, usually JS-loaded or blocked).\n\
             Try re-running with --no-headless --save-raw and inspect the raw HTML under output/raw_html/."
        );
        return;
    }

    tracing::error!(
        "No drug-detail links were found on the page. Possible causes:\n\
         (1) the address is a single drug's detail page, not a search-results listing page;\n\
         (2) the listing HTML structure does not match the current selectors.\n\
         Run with --no-headless to open the browser window and adjust LIST_ITEM in src/config.rs."
    );
}

fn page_text(html: &str, limit: usize) -> String {
    let doc = scraper::Html::parse_document(html);
    let raw: String = doc.root_element().text().collect::<Vec<_>>().join(" ");
    let collapsed = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    collapsed.chars().take(limit).collect()
}

// ---------------------------------------------------------------------------------------------
// robots.txt
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Default)]
struct RobotsRules {
    rules: Vec<(bool, Regex, usize)>,
}

impl RobotsRules {
    fn allows(&self, path: &str) -> bool {
        let mut best: Option<(bool, usize)> = None;
        for (allow, re, len) in &self.rules {
            if re.is_match(path) {
                match best {
                    Some((best_allow, best_len)) => {
                        if *len > best_len || (*len == best_len && *allow && !best_allow) {
                            best = Some((*allow, *len));
                        }
                    }
                    None => best = Some((*allow, *len)),
                }
            }
        }
        best.map(|(allow, _)| allow).unwrap_or(true)
    }
}

type RobotGroup = (Vec<String>, Vec<(bool, String)>);

fn parse_robots(text: &str, agent: &str) -> RobotsRules {
    let agent_lc = agent.to_ascii_lowercase();
    let mut groups: Vec<RobotGroup> = Vec::new();
    let mut current: Option<usize> = None;
    let mut collecting_agents = false;

    for line in text.lines() {
        let line = line.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            collecting_agents = false;
            continue;
        }
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        let key = key.trim().to_ascii_lowercase();
        let value = value.trim();

        match key.as_str() {
            "user-agent" => {
                if !collecting_agents {
                    groups.push((Vec::new(), Vec::new()));
                    current = Some(groups.len() - 1);
                    collecting_agents = true;
                }
                if let Some(idx) = current {
                    groups[idx].0.push(value.to_ascii_lowercase());
                }
            }
            "allow" | "disallow" => {
                collecting_agents = false;
                let Some(idx) = current else { continue };
                if key == "disallow" && value.is_empty() {
                    continue;
                }
                if value.is_empty() {
                    continue;
                }
                groups[idx].1.push((key == "allow", value.to_string()));
            }
            _ => {}
        }
    }

    let mut rules = RobotsRules::default();
    for (agents, group_rules) in groups {
        let applies = agents
            .iter()
            .any(|ua| ua == "*" || ua.contains(&agent_lc) || agent_lc.contains(ua.as_str()));
        if !applies {
            continue;
        }
        for (allow, pattern) in group_rules {
            if let Some(re) = robots_pattern_to_regex(&pattern) {
                rules.rules.push((allow, re, pattern.len()));
            }
        }
    }
    rules
}

fn robots_pattern_to_regex(pattern: &str) -> Option<Regex> {
    let mut ends_anchored = false;
    let mut body = pattern;
    if let Some(stripped) = body.strip_suffix('$') {
        body = stripped;
        ends_anchored = true;
    }
    let mut regex = String::new();
    for ch in body.chars() {
        match ch {
            '*' => regex.push_str(".*"),
            _ => regex.push_str(&regex::escape(&ch.to_string())),
        }
    }
    regex.insert(0, '^');
    if ends_anchored {
        regex.push('$');
    }
    Regex::new(&regex).ok()
}

/// Per-run robots.txt cache (one entry per origin).
pub struct RobotsCache {
    client: reqwest::Client,
    cache: HashMap<String, Arc<RobotsRules>>,
}

impl RobotsCache {
    pub fn new() -> Self {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(10))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self {
            client,
            cache: HashMap::new(),
        }
    }

    pub async fn allows(&mut self, url: &str, user_agent: &str) -> bool {
        let Ok(parsed) = Url::parse(url) else {
            return true;
        };
        if !parsed.scheme().starts_with("http") {
            return true;
        }
        let origin = format!(
            "{}://{}",
            parsed.scheme(),
            parsed.host_str().unwrap_or_default()
        );

        if !self.cache.contains_key(&origin) {
            let rules = self.fetch_rules(&origin, user_agent).await;
            self.cache.insert(origin.clone(), Arc::new(rules));
        }

        let path = if parsed.path().is_empty() {
            "/"
        } else {
            parsed.path()
        };
        let allowed = self
            .cache
            .get(&origin)
            .map(|rules| rules.allows(path))
            .unwrap_or(true);
        if !allowed {
            tracing::warn!("robots.txt disallows fetching: {}", url);
        }
        allowed
    }

    async fn fetch_rules(&self, origin: &str, user_agent: &str) -> RobotsRules {
        let robots_url = format!("{origin}/robots.txt");
        match self
            .client
            .get(&robots_url)
            .header("User-Agent", user_agent)
            .send()
            .await
        {
            Ok(resp) if resp.status().is_success() => {
                let body = resp.text().await.unwrap_or_default();
                tracing::info!("Loaded robots.txt: {}", origin);
                parse_robots(&body, "tcm-scraper")
            }
            Ok(resp) => {
                tracing::info!(
                    "robots.txt not found (HTTP {}); treated as unrestricted",
                    resp.status().as_u16()
                );
                RobotsRules::default()
            }
            Err(err) => {
                tracing::warn!("Failed to fetch robots.txt ({}); skipping the check", err);
                RobotsRules::default()
            }
        }
    }
}

impl Default for RobotsCache {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn robots_rules_use_longest_match() {
        let rules = parse_robots(
            "User-agent: *\nDisallow: /private\nAllow: /private/ok\n",
            "tcm-scraper",
        );
        assert!(!rules.allows("/private/x"));
        assert!(rules.allows("/private/ok/1"));
        assert!(rules.allows("/public"));
    }

    #[test]
    fn decodes_gb18030() {
        let (bytes, _, _) = GB18030.encode("黄芩片");
        assert_eq!(decode_html(&bytes, None).trim(), "黄芩片");
    }

    #[test]
    fn detects_windows_paths() {
        assert!(is_local_url("D:\\data\\x.html"));
        assert!(!is_local_url("https://example.com"));
    }
}
