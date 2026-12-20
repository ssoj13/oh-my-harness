//! Wikipedia lookup.
//!
//! Two ways to reach an article: search for one, then read it as plain text.
//! Both go to the MediaWiki API rather than to a page, so what comes back is
//! the article and not a navigation column, a cookie banner and three hatnotes.
//!
//! The endpoints and their response shapes were checked against the live API
//! rather than taken from documentation - including what a missing page looks
//! like, which is a `-1` page id rather than an error status.
//!
//! This is world knowledge, deliberately separate from the project memory in
//! `harness_core::memory`: one is what everyone knows, the other is what this
//! repository learned.

use std::time::Duration;

use serde_json::Value;

/// Wikipedia asks that clients identify themselves.
const USER_AGENT: &str = concat!(
    "oh-my-harness/",
    env!("CARGO_PKG_VERSION"),
    " (https://github.com/ssoj13/oh-my-harness)"
);

const TIMEOUT: Duration = Duration::from_secs(15);

/// A search hit.
#[derive(Debug, PartialEq, Eq)]
pub struct Hit {
    pub title: String,
    /// Why it matched, with the API's highlight markup removed.
    pub snippet: String,
}

/// An article, as plain text.
#[derive(Debug)]
pub struct Article {
    pub title: String,
    pub extract: String,
    pub url: String,
}

/// Reject anything that is not a language code.
///
/// The value becomes the host - `<lang>.wikipedia.org` - so a stray `/` or `@`
/// would send the request somewhere else entirely.
fn language(lang: Option<&str>) -> anyhow::Result<String> {
    let lang = lang.unwrap_or("en").trim().to_ascii_lowercase();
    let valid = (2..=12).contains(&lang.len())
        && lang
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-');

    if valid {
        Ok(lang)
    } else {
        Err(anyhow::anyhow!("not a Wikipedia language code: {lang:?}"))
    }
}

fn get(url: &str, query: &[(&str, &str)]) -> anyhow::Result<Value> {
    let agent = ureq::Agent::config_builder()
        .timeout_global(Some(TIMEOUT))
        .user_agent(USER_AGENT)
        .build()
        .new_agent();

    let mut request = agent.get(url);
    for (key, value) in query {
        request = request.query(*key, *value);
    }

    Ok(request.call()?.body_mut().read_json::<Value>()?)
}

/// Search article titles and text.
pub fn search(query: &str, lang: Option<&str>, limit: usize) -> anyhow::Result<Vec<Hit>> {
    let query = query.trim();
    if query.is_empty() {
        return Err(anyhow::anyhow!("nothing to search for"));
    }

    let lang = language(lang)?;
    let limit = limit.clamp(1, 50).to_string();
    let body = get(
        &format!("https://{lang}.wikipedia.org/w/api.php"),
        &[
            ("action", "query"),
            ("list", "search"),
            ("srsearch", query),
            ("srlimit", &limit),
            ("format", "json"),
        ],
    )?;

    Ok(parse_search(&body))
}

/// Read an article as plain text.
///
/// `intro_only` stops at the lead section, which is usually the answer; the
/// whole article can be tens of thousands of words, and a model pays for every
/// one of them.
pub fn read(title: &str, lang: Option<&str>, intro_only: bool) -> anyhow::Result<Article> {
    let title = title.trim();
    if title.is_empty() {
        return Err(anyhow::anyhow!("no article title given"));
    }

    let lang = language(lang)?;
    let mut query = vec![
        ("action", "query"),
        ("prop", "extracts"),
        ("explaintext", "1"),
        ("titles", title),
        ("format", "json"),
        // A search hit's title can be a redirect; follow it rather than
        // reporting the article as missing.
        ("redirects", "1"),
    ];
    if intro_only {
        query.push(("exintro", "1"));
    }

    let body = get(&format!("https://{lang}.wikipedia.org/w/api.php"), &query)?;
    let (title, extract) = parse_extract(&body)
        .ok_or_else(|| anyhow::anyhow!("no Wikipedia article called {title:?} in {lang}"))?;

    Ok(Article {
        url: article_url(&lang, &title),
        title,
        extract,
    })
}

fn article_url(lang: &str, title: &str) -> String {
    let slug = title
        .replace(' ', "_")
        .replace('%', "%25")
        .replace('#', "%23")
        .replace('?', "%3F");
    format!("https://{lang}.wikipedia.org/wiki/{slug}")
}

/// Pull hits out of a search response.
fn parse_search(body: &Value) -> Vec<Hit> {
    body["query"]["search"]
        .as_array()
        .map(|hits| {
            hits.iter()
                .filter_map(|hit| {
                    Some(Hit {
                        title: hit["title"].as_str()?.to_string(),
                        snippet: strip_markup(hit["snippet"].as_str().unwrap_or_default()),
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Pull the article out of an extract response.
///
/// The pages object is keyed by page id, and a missing article is the key
/// `-1` carrying a `missing` marker and no extract - so an absent or empty
/// extract is the same answer either way: there is nothing to read.
fn parse_extract(body: &Value) -> Option<(String, String)> {
    let pages = body["query"]["pages"].as_object()?;
    pages.values().find_map(|page| {
        let extract = page["extract"].as_str()?.trim();
        (!extract.is_empty()).then(|| {
            (
                page["title"].as_str().unwrap_or_default().to_string(),
                extract.to_string(),
            )
        })
    })
}

/// Remove the highlight tags and entities the search API puts in snippets.
///
/// They are markup for a web page; to a reader they are noise.
fn strip_markup(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut in_tag = false;
    for ch in text.chars() {
        match ch {
            '<' => in_tag = true,
            '>' => in_tag = false,
            _ if !in_tag => out.push(ch),
            _ => {}
        }
    }

    out.replace("&quot;", "\"")
        .replace("&#039;", "'")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&nbsp;", " ")
        .replace("&amp;", "&")
        .trim()
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// The host is built from this value, so traversal and authority tricks
    /// have to be refused rather than trusted.
    #[test]
    fn language_codes_are_validated() {
        assert_eq!(language(None).unwrap(), "en");
        assert_eq!(language(Some("RU")).unwrap(), "ru");
        assert_eq!(language(Some("zh-yue")).unwrap(), "zh-yue");

        for bad in ["", "e", "en/../evil", "evil.com", "en@evil", "en:8080"] {
            assert!(language(Some(bad)).is_err(), "accepted {bad:?}");
        }
    }

    /// Shape taken from a live response, highlight markup included.
    #[test]
    fn search_results_are_parsed_and_cleaned() {
        let body = json!({
            "query": { "search": [
                {
                    "title": "Rust (programming language)",
                    "snippet": "<span class=\"searchmatch\">Rust</span> is a general-purpose language&nbsp;&amp; more"
                },
                { "title": "Outline of Rust", "snippet": "" }
            ]}
        });

        let hits = parse_search(&body);
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].title, "Rust (programming language)");
        assert_eq!(hits[0].snippet, "Rust is a general-purpose language & more");
        assert_eq!(hits[1].snippet, "");

        // An empty or unexpected body is no hits, not a panic.
        assert!(parse_search(&json!({})).is_empty());
    }

    /// A missing article comes back as page id -1 with no extract, not as an
    /// HTTP error - so the parser, not the status code, has to notice.
    #[test]
    fn a_missing_article_parses_as_absent() {
        let missing = json!({
            "query": { "pages": { "-1": { "ns": 0, "title": "Zzzznotarealpage", "missing": "" } } }
        });
        assert!(parse_extract(&missing).is_none());

        let empty = json!({
            "query": { "pages": { "1": { "title": "Blank", "extract": "   " } } }
        });
        assert!(parse_extract(&empty).is_none());

        let found = json!({
            "query": { "pages": { "29414838": { "title": "Rust", "extract": "Rust is a language." } } }
        });
        let (title, extract) = parse_extract(&found).expect("article");
        assert_eq!(title, "Rust");
        assert_eq!(extract, "Rust is a language.");
    }

    #[test]
    fn empty_input_is_refused_before_any_request() {
        assert!(search("   ", None, 5).is_err());
        assert!(read("", None, true).is_err());
    }

    #[test]
    fn strip_markup_does_not_double_unescape_and_article_url_escapes_reserved_chars() {
        assert_eq!(
            strip_markup("Use &amp;lt;tag&amp;gt; &amp; &quot;quotes&quot;"),
            "Use &lt;tag&gt; & \"quotes\""
        );
        assert_eq!(
            article_url("en", "C# (100% real?)"),
            "https://en.wikipedia.org/wiki/C%23_(100%25_real%3F)"
        );
    }
}
