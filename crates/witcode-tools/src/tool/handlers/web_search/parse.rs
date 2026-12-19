//! Pure parsers for the eight native search engines.
//!
//! Parsing rules follow the observable structures of the upstream
//! `ZCode-Search-Aggregation` project (MIT, https://github.com/zmcnet/ZCode-Search-Aggregation),
//! re-expressed as Rust `regex` parsers. Only `http`/`https` result URLs are
//! accepted; `javascript:`/`data:` links are dropped.

use std::sync::OnceLock;

use regex::Regex;
use url::Url;

/// One normalized result row before cross-engine de-duplication.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedResult {
    pub title: String,
    pub url: String,
    pub snippet: String,
}

/// Engine identifiers (canonical, as exposed to the model and settings).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Engine {
    Baidu,
    Bing,
    So,
    Sogou,
    Github,
    Google,
    Yahoo,
    DuckDuckGo,
}

impl Engine {
    pub const ALL: [Engine; 8] = [
        Engine::Baidu,
        Engine::Bing,
        Engine::So,
        Engine::Sogou,
        Engine::Github,
        Engine::Google,
        Engine::Yahoo,
        Engine::DuckDuckGo,
    ];

    pub fn id(self) -> &'static str {
        match self {
            Engine::Baidu => "baidu",
            Engine::Bing => "bing",
            Engine::So => "so",
            Engine::Sogou => "sogou",
            Engine::Github => "github",
            Engine::Google => "google",
            Engine::Yahoo => "yahoo",
            Engine::DuckDuckGo => "ddg",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Engine::Baidu => "Baidu",
            Engine::Bing => "Bing",
            Engine::So => "360 Search",
            Engine::Sogou => "Sogou",
            Engine::Github => "GitHub",
            Engine::Google => "Google News",
            Engine::Yahoo => "Yahoo",
            Engine::DuckDuckGo => "DuckDuckGo",
        }
    }

    pub fn region(self) -> &'static str {
        match self {
            Engine::Baidu | Engine::Bing | Engine::So | Engine::Sogou => "cn",
            Engine::Github | Engine::Google | Engine::Yahoo | Engine::DuckDuckGo => "global",
        }
    }

    pub fn needs_proxy(self) -> bool {
        self.region() == "global"
    }

    /// Resolves a canonical id or the upstream aliases `so360` / `duckduckgo`.
    pub fn from_id(id: &str) -> Option<Self> {
        match id.trim().to_ascii_lowercase().as_str() {
            "baidu" => Some(Engine::Baidu),
            "bing" => Some(Engine::Bing),
            "so" | "so360" => Some(Engine::So),
            "sogou" => Some(Engine::Sogou),
            "github" => Some(Engine::Github),
            "google" => Some(Engine::Google),
            "yahoo" => Some(Engine::Yahoo),
            "ddg" | "duckduckgo" => Some(Engine::DuckDuckGo),
            _ => None,
        }
    }

    /// Request URL for one query. `format=rss` is used for Bing; Google uses
    /// the news RSS endpoint; GitHub uses the public REST search API.
    pub fn request_url(self, query: &str, limit: usize) -> String {
        let q = encode_component(query);
        match self {
            Engine::Baidu => format!(
                "https://www.baidu.com/s?wd={q}&rn={}&ie=utf-8",
                (limit + 10).min(50)
            ),
            Engine::Bing => format!(
                "https://www.bing.com/search?q={q}&format=rss&count={}",
                (limit + 5).min(20)
            ),
            Engine::So => format!("https://www.so.com/s?q={q}&pn=1"),
            Engine::Sogou => format!("https://www.sogou.com/web?query={q}"),
            Engine::Github => format!(
                "https://api.github.com/search/repositories?q={q}&per_page={}",
                limit.min(30)
            ),
            Engine::Google => {
                format!("https://news.google.com/rss/search?q={q}&hl=zh-CN&ceid=CN:zh-Hans")
            }
            Engine::Yahoo => {
                format!(
                    "https://search.yahoo.com/search?p={q}&n={}",
                    (limit + 5).min(30)
                )
            }
            Engine::DuckDuckGo => format!("https://html.duckduckgo.com/html/?q={q}"),
        }
    }
}

/// Parses one engine response body. Returns only `http`/`https` rows.
pub fn parse_engine_body(engine: Engine, body: &str) -> Vec<ParsedResult> {
    let results = match engine {
        Engine::Baidu => parse_baidu(body),
        Engine::Bing => parse_bing(body),
        Engine::So => parse_so(body),
        Engine::Sogou => parse_sogou(body),
        Engine::Github => parse_github(body),
        Engine::Google => parse_google(body),
        Engine::Yahoo => parse_yahoo(body),
        Engine::DuckDuckGo => parse_ddg(body),
    };
    results
        .into_iter()
        .filter(|result| is_http_url(&result.url) && !result.title.is_empty())
        .collect()
}

/// Engine-specific anti-bot / verification markers that arrive with HTTP 200.
pub fn detect_block(engine: Engine, body: &str) -> Option<String> {
    match engine {
        Engine::Baidu => {
            if body.contains("百度安全验证")
                || body.contains("wappass.baidu.com")
                || body.contains("网络不给力")
            {
                Some("Baidu returned its security-verification page".to_string())
            } else {
                None
            }
        }
        Engine::So => {
            if body.contains("请输入验证码")
                || body.contains("verify.so.com")
                || body.contains("访问过于频繁")
            {
                Some("360 Search returned a verification/frequency-limit page".to_string())
            } else {
                None
            }
        }
        Engine::Sogou => {
            if body.contains("SourceVerifyCode")
                || body.contains("需要您协助验证")
                || body.contains("请输入验证码")
            {
                Some("Sogou returned a CAPTCHA/verification page".to_string())
            } else {
                None
            }
        }
        Engine::DuckDuckGo => {
            if !body.contains("result__a") && !body.contains("result__snippet") {
                let title = title_tag(body);
                if title.eq_ignore_ascii_case("DuckDuckGo") {
                    Some("DuckDuckGo returned an anti-bot shell page".to_string())
                } else {
                    None
                }
            } else {
                None
            }
        }
        Engine::Yahoo => {
            let lower = body.to_ascii_lowercase();
            if lower.contains("captcha") || lower.contains("challenge") {
                Some("Yahoo returned a challenge/CAPTCHA page".to_string())
            } else {
                None
            }
        }
        Engine::Bing | Engine::Github | Engine::Google => None,
    }
}

// -----------------------------------------------
// Shared helpers
// -----------------------------------------------

pub(crate) fn is_http_url(raw: &str) -> bool {
    Url::parse(raw.trim())
        .map(|url| matches!(url.scheme(), "http" | "https") && url.host_str().is_some())
        .unwrap_or(false)
}

pub(crate) fn encode_component(value: &str) -> String {
    url::form_urlencoded::Serializer::new(String::new())
        .append_pair("q", value)
        .finish()
        .strip_prefix("q=")
        .unwrap_or(value)
        .to_string()
}

/// Decodes HTML entities used by search result markup.
pub fn decode_entities(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let bytes = text.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'&' {
            if let Some(end) = text[index..].find(';').map(|offset| index + offset) {
                let entity = &text[index + 1..end];
                if let Some(decoded) = decode_entity(entity) {
                    out.push_str(&decoded);
                    index = end + 1;
                    continue;
                }
            }
        }
        let ch = text[index..].chars().next().unwrap_or('\u{fffd}');
        out.push(ch);
        index += ch.len_utf8();
    }
    out
}

fn decode_entity(entity: &str) -> Option<String> {
    let lower = entity.to_ascii_lowercase();
    let named = match lower.as_str() {
        "amp" => Some("&"),
        "lt" => Some("<"),
        "gt" => Some(">"),
        "quot" => Some("\""),
        "apos" => Some("'"),
        "nbsp" | "ensp" | "emsp" => Some(" "),
        _ => None,
    };
    if let Some(value) = named {
        return Some(value.to_string());
    }
    let code = if let Some(hex) = lower.strip_prefix("#x") {
        u32::from_str_radix(hex, 16).ok()?
    } else {
        lower.strip_prefix('#')?.parse::<u32>().ok()?
    };
    char::from_u32(code).map(String::from)
}

/// Removes tags/scripts, decodes entities and collapses whitespace.
pub fn plain_text(html: &str) -> String {
    static SCRIPT: OnceLock<Regex> = OnceLock::new();
    static STYLE: OnceLock<Regex> = OnceLock::new();
    static TAGS: OnceLock<Regex> = OnceLock::new();
    let script = SCRIPT.get_or_init(|| Regex::new(r"(?is)<script[\s\S]*?</script>").unwrap());
    let style = STYLE.get_or_init(|| Regex::new(r"(?is)<style[\s\S]*?</style>").unwrap());
    let tags = TAGS.get_or_init(|| Regex::new(r"(?s)<[^>]*>").unwrap());
    let stripped = script.replace_all(html, " ");
    let stripped = style.replace_all(&stripped, " ");
    let stripped = tags.replace_all(&stripped, " ");
    collapse_whitespace(&decode_entities(&stripped))
}

pub(crate) fn collapse_whitespace(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn decode_cdata(text: &str) -> String {
    text.replace("<![CDATA[", "")
        .replace("]]>", "")
        .trim()
        .to_string()
}

fn title_tag(body: &str) -> String {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| Regex::new(r"(?is)<title[^>]*>(.*?)</title>").unwrap());
    re.captures(body)
        .map(|caps| plain_text(&caps[1]))
        .unwrap_or_default()
}

/// Percent-decodes a URL component without treating `+` as a space.
pub(crate) fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            if let (Some(high), Some(low)) =
                (hex_value(bytes[index + 1]), hex_value(bytes[index + 2]))
            {
                out.push(high * 16 + low);
                index += 3;
                continue;
            }
        }
        out.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn push_result(out: &mut Vec<ParsedResult>, title: String, url: String, snippet: String) {
    let title = collapse_whitespace(&title);
    let url = decode_entities(url.trim());
    if title.is_empty() || !is_http_url(&url) {
        return;
    }
    out.push(ParsedResult {
        title,
        url,
        snippet: collapse_whitespace(&snippet).chars().take(300).collect(),
    });
}

fn absolute(base: &str, href: &str) -> Option<String> {
    let href = decode_entities(href.trim());
    if is_http_url(&href) {
        return Some(href);
    }
    Url::parse(base)
        .ok()
        .and_then(|base| base.join(&href).ok())
        .map(|url| url.to_string())
        .filter(|url| is_http_url(url))
}

// -----------------------------------------------
// Baidu
// -----------------------------------------------

fn parse_baidu(body: &str) -> Vec<ParsedResult> {
    static BLOCK: OnceLock<Regex> = OnceLock::new();
    static MU: OnceLock<Regex> = OnceLock::new();
    static HREF: OnceLock<Regex> = OnceLock::new();
    static TITLE: OnceLock<Regex> = OnceLock::new();
    static ABSTRACT: OnceLock<Regex> = OnceLock::new();
    static CONTENT_RIGHT: OnceLock<Regex> = OnceLock::new();
    static CONTENT: OnceLock<Regex> = OnceLock::new();

    let block_re = BLOCK.get_or_init(|| {
        Regex::new(r#"(?i)<div[^>]*class="(?:result|result-op)[^"]*c-container[^"]*""#).unwrap()
    });
    let mu_re = MU.get_or_init(|| Regex::new(r#"(?i)\bmu="([^"]+)""#).unwrap());
    let href_re =
        HREF.get_or_init(|| Regex::new(r#"(?is)<h3[^>]*>.*?<a[^>]*href="([^"]+)""#).unwrap());
    let title_re =
        TITLE.get_or_init(|| Regex::new(r#"(?is)<h3[^>]*>.*?<a[^>]*>(.*?)</a>"#).unwrap());
    let abstract_re = ABSTRACT.get_or_init(|| {
        Regex::new(r#"(?is)class="[^"]*c-abstract[^"]*"[^>]*>(.*?)</span>"#).unwrap()
    });
    let content_right_re = CONTENT_RIGHT.get_or_init(|| {
        Regex::new(r#"(?is)class="[^"]*content-right[^"]*"[^>]*>(.*?)</span>"#).unwrap()
    });
    let content_re = CONTENT.get_or_init(|| {
        Regex::new(r#"(?is)<span[^>]*class="[^"]*content[^"]*"[^>]*>(.*?)</span>"#).unwrap()
    });

    let mut out = Vec::new();
    for block in block_re.split(body).skip(1) {
        let Some(title_html) = title_re.captures(block).map(|caps| caps[1].to_string()) else {
            continue;
        };
        let mu = mu_re.captures(block).map(|caps| caps[1].to_string());
        let href = href_re.captures(block).map(|caps| caps[1].to_string());
        let Some(url) = pick_baidu_url(mu.as_deref(), href.as_deref()) else {
            continue;
        };
        let snippet = abstract_re
            .captures(block)
            .or_else(|| content_right_re.captures(block))
            .or_else(|| content_re.captures(block))
            .map(|caps| plain_text(&caps[1]))
            .unwrap_or_default();
        push_result(&mut out, plain_text(&title_html), url, snippet);
    }
    out
}

fn pick_baidu_url(mu: Option<&str>, href: Option<&str>) -> Option<String> {
    if let Some(mu) = mu {
        let candidate = decode_entities(mu.trim());
        if is_http_url(&candidate)
            && !candidate.contains("baidu.com/baidu.php")
            && !candidate.contains("baidu.com/link")
        {
            return Some(candidate);
        }
    }
    let href = href?;
    let candidate = decode_entities(href.trim());
    if is_http_url(&candidate)
        && !candidate.contains("baidu.com/baidu.php")
        && !candidate.contains("baidu.com/link")
    {
        return Some(candidate);
    }
    absolute("https://www.baidu.com/", &candidate)
}

// -----------------------------------------------
// Bing (RSS)
// -----------------------------------------------

fn parse_bing(body: &str) -> Vec<ParsedResult> {
    if !body.contains("<item>") {
        return Vec::new();
    }
    parse_rss_items(body, None)
}

type RssTitleMapper = dyn Fn(&str, &dyn Fn(&str) -> String) -> (String, String);

fn parse_rss_items(body: &str, map_title: Option<&RssTitleMapper>) -> Vec<ParsedResult> {
    static ITEM: OnceLock<Regex> = OnceLock::new();
    let item_re = ITEM.get_or_init(|| Regex::new(r"(?is)<item>(.*?)</item>").unwrap());
    let mut out = Vec::new();
    for caps in item_re.captures_iter(body) {
        let block = &caps[1];
        let pick = |tag: &str| -> String {
            let pattern = format!(r"(?is)<{tag}[^>]*>(.*?)</{tag}>");
            Regex::new(&pattern)
                .ok()
                .and_then(|re| re.captures(block))
                .map(|caps| decode_cdata(&caps[1]))
                .unwrap_or_default()
        };
        let raw_title = pick("title");
        let link = pick("link");
        if raw_title.is_empty() || link.is_empty() {
            continue;
        }
        let (title, snippet) = match map_title {
            Some(map) => map(&raw_title, &pick),
            None => (plain_text(&raw_title), plain_text(&pick("description"))),
        };
        push_result(&mut out, title, link, snippet);
    }
    out
}

// -----------------------------------------------
// 360 Search
// -----------------------------------------------

fn parse_so(body: &str) -> Vec<ParsedResult> {
    static LIST: OnceLock<Regex> = OnceLock::new();
    static TITLE: OnceLock<Regex> = OnceLock::new();
    static HREF: OnceLock<Regex> = OnceLock::new();
    static MDURL: OnceLock<Regex> = OnceLock::new();
    static DESC: OnceLock<Regex> = OnceLock::new();
    static RICH: OnceLock<Regex> = OnceLock::new();
    static P_DESC: OnceLock<Regex> = OnceLock::new();

    let list_re = LIST.get_or_init(|| Regex::new(r#"(?i)<li[^>]*class="res-list""#).unwrap());
    let title_re =
        TITLE.get_or_init(|| Regex::new(r#"(?is)<h3[^>]*>.*?<a[^>]*>(.*?)</a>"#).unwrap());
    let href_re =
        HREF.get_or_init(|| Regex::new(r#"(?is)<h3[^>]*>.*?<a[^>]*href="([^"]+)""#).unwrap());
    let mdurl_re = MDURL.get_or_init(|| Regex::new(r#"(?i)data-mdurl="([^"]+)""#).unwrap());
    let desc_re = DESC
        .get_or_init(|| Regex::new(r#"(?is)class="[^"]*res-desc[^"]*"[^>]*>(.*?)</p>"#).unwrap());
    let rich_re = RICH.get_or_init(|| {
        Regex::new(r#"(?is)class="[^"]*res-rich[^"]*"[^>]*>(.*?)</(?:p|div)>"#).unwrap()
    });
    let p_desc_re = P_DESC.get_or_init(|| {
        Regex::new(r#"(?is)<p[^>]*class="[^"]*res-desc[^"]*"[^>]*>(.*?)</p>"#).unwrap()
    });

    let mut out = Vec::new();
    for block in list_re.split(body).skip(1) {
        let Some(title_html) = title_re.captures(block).map(|caps| caps[1].to_string()) else {
            continue;
        };
        let href = href_re.captures(block).map(|caps| caps[1].to_string());
        let mdurl = mdurl_re.captures(block).map(|caps| caps[1].to_string());
        let Some(url) = pick_so_url(mdurl.as_deref(), href.as_deref()) else {
            continue;
        };
        let snippet = desc_re
            .captures(block)
            .or_else(|| rich_re.captures(block))
            .or_else(|| p_desc_re.captures(block))
            .map(|caps| plain_text(&caps[1]))
            .unwrap_or_default();
        push_result(&mut out, plain_text(&title_html), url, snippet);
    }
    out
}

fn pick_so_url(mdurl: Option<&str>, href: Option<&str>) -> Option<String> {
    if let Some(mdurl) = mdurl {
        let candidate = decode_entities(mdurl.trim());
        if is_http_url(&candidate) {
            return Some(candidate);
        }
    }
    let href = href?;
    let candidate = decode_entities(href.trim());
    if is_http_url(&candidate) && !candidate.contains("so.com/link") {
        return Some(candidate);
    }
    absolute("https://www.so.com/", &candidate)
}

// -----------------------------------------------
// Sogou
// -----------------------------------------------

fn parse_sogou(body: &str) -> Vec<ParsedResult> {
    static BLOCK: OnceLock<Regex> = OnceLock::new();
    static TITLE: OnceLock<Regex> = OnceLock::new();
    static SPACE: OnceLock<Regex> = OnceLock::new();
    static STR_INFO: OnceLock<Regex> = OnceLock::new();
    static TEXT_LAYOUT: OnceLock<Regex> = OnceLock::new();

    let block_re = BLOCK.get_or_init(|| Regex::new(r#"(?i)<div[^>]*class="vrwrap""#).unwrap());
    let title_re = TITLE.get_or_init(|| {
        Regex::new(
            r#"(?is)<h3[^>]*class="[^"]*vr-title[^"]*"[^>]*>.*?<a[^>]*href="([^"]+)"[^>]*>(.*?)</a>"#,
        )
        .unwrap()
    });
    let space_re = SPACE.get_or_init(|| {
        Regex::new(r#"(?is)class="[^"]*space-txt[^"]*"[^>]*>(.*?)</div>"#).unwrap()
    });
    let str_info_re = STR_INFO
        .get_or_init(|| Regex::new(r#"(?is)class="[^"]*str_info[^"]*"[^>]*>(.*?)</div>"#).unwrap());
    let text_layout_re = TEXT_LAYOUT.get_or_init(|| {
        Regex::new(r#"(?is)class="[^"]*text-layout[^"]*"[^>]*>(.*?)</div>"#).unwrap()
    });

    let mut out = Vec::new();
    for block in block_re.split(body).skip(1) {
        let Some(caps) = title_re.captures(block) else {
            continue;
        };
        let Some(url) = pick_sogou_url(&caps[1]) else {
            continue;
        };
        let snippet = space_re
            .captures(block)
            .or_else(|| str_info_re.captures(block))
            .or_else(|| text_layout_re.captures(block))
            .map(|caps| plain_text(&caps[1]))
            .unwrap_or_default();
        push_result(&mut out, plain_text(&caps[2]), url, snippet);
    }
    out
}

fn pick_sogou_url(href: &str) -> Option<String> {
    let candidate = decode_entities(href.trim());
    if candidate.starts_with("/link?") {
        return Some(format!("https://www.sogou.com{candidate}"));
    }
    if is_http_url(&candidate) {
        return Some(candidate);
    }
    absolute("https://www.sogou.com/", &candidate)
}

// -----------------------------------------------
// GitHub REST API
// -----------------------------------------------

fn parse_github(body: &str) -> Vec<ParsedResult> {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(body) else {
        return Vec::new();
    };
    let Some(items) = value.get("items").and_then(serde_json::Value::as_array) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for item in items {
        let Some(title) = item.get("full_name").and_then(serde_json::Value::as_str) else {
            continue;
        };
        let Some(url) = item.get("html_url").and_then(serde_json::Value::as_str) else {
            continue;
        };
        let description = item
            .get("description")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("(no description)");
        let stars = item
            .get("stargazers_count")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0);
        let language = item
            .get("language")
            .and_then(serde_json::Value::as_str)
            .map(|language| format!(" · {language}"))
            .unwrap_or_default();
        let snippet = format!(
            "{} · ⭐ {stars}{language}",
            description.chars().take(200).collect::<String>()
        );
        push_result(&mut out, title.to_string(), url.to_string(), snippet);
    }
    out
}

// -----------------------------------------------
// Google News RSS
// -----------------------------------------------

fn parse_google(body: &str) -> Vec<ParsedResult> {
    let map = |raw_title: &str, pick: &dyn Fn(&str) -> String| -> (String, String) {
        let source = raw_title.rsplit_once(" - ").map(|(title, source)| {
            (
                decode_entities(title.trim()),
                decode_entities(source.trim()),
            )
        });
        let (title, source) =
            source.unwrap_or_else(|| (decode_entities(raw_title.trim()), String::new()));
        let date = pick("pubDate");
        let day = chrono::DateTime::parse_from_rfc2822(date.trim())
            .map(|parsed| parsed.format("%Y-%m-%d").to_string())
            .unwrap_or_default();
        let snippet = [
            (!source.is_empty()).then(|| format!("Source: {source}")),
            (!day.is_empty()).then(|| format!("Date: {day}")),
        ]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(" · ");
        (title, snippet)
    };
    parse_rss_items(body, Some(&map))
}

// -----------------------------------------------
// Yahoo
// -----------------------------------------------

fn parse_yahoo(body: &str) -> Vec<ParsedResult> {
    static BLOCK: OnceLock<Regex> = OnceLock::new();
    static LINK: OnceLock<Regex> = OnceLock::new();
    static TITLE: OnceLock<Regex> = OnceLock::new();
    static COMP_TEXT: OnceLock<Regex> = OnceLock::new();
    static PARAGRAPH: OnceLock<Regex> = OnceLock::new();

    let block_re =
        BLOCK.get_or_init(|| Regex::new(r#"(?i)<div[^>]*class="dd[^"]*\balgo\b[^"]*""#).unwrap());
    let link_re = LINK.get_or_init(|| {
        Regex::new(r#"(?is)<a[^>]*data-matarget="algo"[^>]*href="([^"]+)""#).unwrap()
    });
    let title_re = TITLE.get_or_init(|| {
        Regex::new(r#"(?is)<h3[^>]*class="[^"]*\btitle\b[^"]*"[^>]*>(.*?)</h3>"#).unwrap()
    });
    let comp_re = COMP_TEXT
        .get_or_init(|| Regex::new(r#"(?is)class="[^"]*compText[^"]*"[^>]*>(.*?)</div>"#).unwrap());
    let paragraph_re = PARAGRAPH.get_or_init(|| Regex::new(r#"(?is)<p[^>]*>(.*?)</p>"#).unwrap());

    let mut out = Vec::new();
    for block in block_re.split(body).skip(1) {
        if !block.contains("data-matarget=\"algo\"") {
            continue;
        }
        let Some(link) = link_re.captures(block).map(|caps| caps[1].to_string()) else {
            continue;
        };
        let Some(url) = pick_yahoo_url(&link) else {
            continue;
        };
        let Some(title) = title_re.captures(block).map(|caps| plain_text(&caps[1])) else {
            continue;
        };
        let snippet = comp_re
            .captures(block)
            .or_else(|| paragraph_re.captures(block))
            .map(|caps| plain_text(&caps[1]))
            .unwrap_or_default();
        push_result(&mut out, title, url, snippet);
    }
    out
}

fn pick_yahoo_url(href: &str) -> Option<String> {
    static RU: OnceLock<Regex> = OnceLock::new();
    let candidate = decode_entities(href.trim());
    let ru = RU.get_or_init(|| Regex::new(r"(?i)/RU=([^/]+)/").unwrap());
    if let Some(caps) = ru.captures(&candidate) {
        let decoded = percent_decode(&caps[1]);
        if is_http_url(&decoded) {
            return Some(decoded);
        }
    }
    if is_http_url(&candidate) {
        return Some(candidate);
    }
    absolute("https://search.yahoo.com/", &candidate)
}

// -----------------------------------------------
// DuckDuckGo
// -----------------------------------------------

fn parse_ddg(body: &str) -> Vec<ParsedResult> {
    static TITLE: OnceLock<Regex> = OnceLock::new();
    static SNIPPET: OnceLock<Regex> = OnceLock::new();

    let title_re = TITLE.get_or_init(|| {
        Regex::new(r#"(?is)<a[^>]*class="result__a"[^>]*href="([^"]+)"[^>]*>(.*?)</a>"#).unwrap()
    });
    let snippet_re = SNIPPET
        .get_or_init(|| Regex::new(r#"(?is)class="result__snippet"[^>]*>(.*?)</a>"#).unwrap());

    let snippets: Vec<String> = snippet_re
        .captures_iter(body)
        .map(|caps| plain_text(&caps[1]))
        .collect();

    let mut out = Vec::new();
    for (index, caps) in title_re.captures_iter(body).enumerate() {
        let Some(url) = pick_ddg_url(&caps[1]) else {
            continue;
        };
        let snippet = snippets.get(index).cloned().unwrap_or_default();
        push_result(&mut out, plain_text(&caps[2]), url, snippet);
    }
    out
}

fn pick_ddg_url(href: &str) -> Option<String> {
    let candidate = decode_entities(href.trim());
    let normalized = if let Some(rest) = candidate.strip_prefix("//") {
        format!("https://{rest}")
    } else {
        candidate.clone()
    };
    if let Ok(parsed) = Url::parse(&normalized) {
        if let Some((_, decoded)) = parsed.query_pairs().find(|(key, _)| key == "uddg") {
            let decoded = decoded.into_owned();
            if is_http_url(&decoded) {
                return Some(decoded);
            }
        }
    }
    if is_http_url(&candidate) {
        return Some(candidate);
    }
    absolute("https://duckduckgo.com/", &candidate)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_baidu_fixture_structure() {
        let html = r#"
        <div class="result c-container new-pmd" mu="https://example.com/baidu-target">
          <h3 class="t"><a href="https://www.baidu.com/link?url=redirect">Example <em>Title</em></a></h3>
          <span class="c-abstract">A &amp; B snippet</span>
        </div>"#;
        let results = parse_engine_body(Engine::Baidu, html);
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].title, "Example Title");
        assert_eq!(results[0].url, "https://example.com/baidu-target");
        assert_eq!(results[0].snippet, "A & B snippet");
    }

    #[test]
    fn parses_bing_rss_and_decodes_cdata() {
        let rss = r#"
        <rss><channel><item>
          <title><![CDATA[Rust &amp; Web]]></title>
          <link>https://example.com/rust</link>
          <description><![CDATA[Snippet &lt;here&gt;]]></description>
        </item></channel></rss>"#;
        let results = parse_engine_body(Engine::Bing, rss);
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].title, "Rust & Web");
        assert_eq!(results[0].url, "https://example.com/rust");
        assert_eq!(results[0].snippet, "Snippet <here>");
    }

    #[test]
    fn drops_non_http_results() {
        let rss = r#"<item><title>x</title><link>javascript:alert(1)</link><description>y</description></item>"#;
        assert!(parse_engine_body(Engine::Bing, rss).is_empty());
    }

    #[test]
    fn normalizes_entities_and_percent_encoding() {
        assert_eq!(decode_entities("a&amp;b&#65;&#x42;"), "a&bAB");
        assert_eq!(
            percent_decode("https%3A%2F%2Fexample.com%2Fa"),
            "https://example.com/a"
        );
    }

    #[test]
    fn request_urls_encode_queries() {
        let url = Engine::Baidu.request_url("中文 & test", 8);
        assert!(url.contains("wd=%E4%B8%AD%E6%96%87+%26+test"), "{url}");
        assert!(Engine::Bing.request_url("x", 8).contains("format=rss"));
        assert!(Engine::Github
            .request_url("x", 8)
            .contains("api.github.com"));
    }
}
