//! The Hacker News adapter: its API, and the Rust mapping `hn-item-v1`.
//!
//! Everything here is the Rust half of the feed design (goal ce9fc4aa): a
//! native fetch and a native mapping from one API JSON object to the generic
//! [`super::MappedItem`]. Nothing in it names a pile, a store or a
//! collection, so it is tested on stored API fixtures. When the Avalanche
//! rules language can read a parsed JSON tree, the mapping half is what a
//! versioned rule revision replaces; the raw JSON a sighting keeps is that
//! rule's input.
//!
//! API: <https://github.com/HackerNews/API>, base
//! `https://hacker-news.firebaseio.com/v0/`, no authentication, no documented
//! rate limit. `item/<id>.json` answers an item or the JSON literal `null`.

use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use serde_json::Value;

use super::MappedItem;

pub const API_BASE: &str = "https://hacker-news.firebaseio.com/v0";

/// What the API answered for one id.
#[derive(Clone, Debug, PartialEq)]
pub enum Answer {
    /// The API's explicit `null`: no such item.
    Null,
    /// An item, with the volatile counters the sighting keeps.
    Item {
        item: MappedItem,
        score: Option<u64>,
        descendants: Option<u64>,
    },
}

/// Read one `item/<id>.json` body. A body that is not JSON, not an object or
/// `null`, or an object for another id is an error: that request counts as
/// failed and its id stays unanswered.
pub fn parse_item(requested: u64, body: &[u8]) -> Result<Answer> {
    let value: Value = serde_json::from_slice(body).context("HN item body is not JSON")?;
    let object = match value {
        Value::Null => return Ok(Answer::Null),
        Value::Object(object) => object,
        other => bail!("HN item {requested}: expected an object or null, got {other}"),
    };
    let id = object
        .get("id")
        .and_then(Value::as_u64)
        .ok_or_else(|| anyhow!("HN item {requested}: no numeric id"))?;
    if id != requested {
        bail!("HN item {requested}: the API answered item {id}");
    }
    let text_field = |name: &str| -> Result<Option<String>> {
        match object.get(name) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(text)) => Ok(Some(text.clone())),
            Some(other) => bail!("HN item {requested}: {name} is not a string: {other}"),
        }
    };
    let number = |name: &str| -> Result<Option<u64>> {
        match object.get(name) {
            None | Some(Value::Null) => Ok(None),
            Some(value) => value
                .as_u64()
                .map(Some)
                .ok_or_else(|| anyhow!("HN item {requested}: {name} is not a u64: {value}")),
        }
    };
    // The volatile counters: HN answers `descendants: -1` on some items
    // (about 3% of a 2 Dec 2026 sample). A count below zero says nothing
    // countable, so the sighting has none; the kept raw JSON still holds it.
    let counter = |name: &str| -> Result<Option<u64>> {
        match object.get(name) {
            None | Some(Value::Null) => Ok(None),
            Some(value) => match (value.as_u64(), value.as_i64()) {
                (Some(count), _) => Ok(Some(count)),
                (None, Some(_negative)) => Ok(None),
                (None, None) => bail!("HN item {requested}: {name} is not an integer: {value}"),
            },
        }
    };
    let flag = |name: &str| -> Result<bool> {
        match object.get(name) {
            None | Some(Value::Null) => Ok(false),
            Some(Value::Bool(flag)) => Ok(*flag),
            Some(other) => bail!("HN item {requested}: {name} is not a bool: {other}"),
        }
    };
    let time = match object.get("time") {
        None | Some(Value::Null) => None,
        Some(value) => Some(
            value
                .as_i64()
                .ok_or_else(|| anyhow!("HN item {requested}: time is not an integer: {value}"))?,
        ),
    };
    let mut parts = Vec::new();
    match object.get("parts") {
        None | Some(Value::Null) => {}
        Some(Value::Array(values)) => {
            for value in values {
                parts.push(
                    value
                        .as_u64()
                        .ok_or_else(|| anyhow!("HN item {requested}: a part is not a u64"))?
                        .to_string(),
                );
            }
        }
        Some(other) => bail!("HN item {requested}: parts is not an array: {other}"),
    }
    // A pollopt names its poll in `poll`; everything else its `parent`. Both
    // are the entry boundary the item sits under.
    let parent = number("parent")?
        .or(number("poll")?)
        .map(|id| id.to_string());
    let item = MappedItem {
        external_id: id.to_string(),
        item_type: text_field("type")?,
        author: text_field("by")?,
        created_unix: time,
        title: text_field("title")?.map(|title| decode_entities(&title)),
        url: text_field("url")?,
        content: text_field("text")?.map(|html| html_to_text(&html)),
        parent,
        parts,
        deleted: flag("deleted")?,
        dead: flag("dead")?,
    };
    Ok(Answer::Item {
        item,
        score: counter("score")?,
        descendants: counter("descendants")?,
    })
}

/// Read `maxitem.json`.
pub fn parse_maxitem(body: &[u8]) -> Result<u64> {
    let value: Value = serde_json::from_slice(body).context("HN maxitem body is not JSON")?;
    value
        .as_u64()
        .ok_or_else(|| anyhow!("HN maxitem is not a u64: {value}"))
}

/// Read `updates.json`: the item ids it names (profiles are not stored).
pub fn parse_updates(body: &[u8]) -> Result<Vec<u64>> {
    let value: Value = serde_json::from_slice(body).context("HN updates body is not JSON")?;
    let items = value
        .get("items")
        .and_then(Value::as_array)
        .ok_or_else(|| anyhow!("HN updates has no items array"))?;
    items
        .iter()
        .map(|id| {
            id.as_u64()
                .ok_or_else(|| anyhow!("HN updates: an item id is not a u64: {id}"))
        })
        .collect()
}

/// HN's comment HTML as plain text: `<p>` starts a paragraph (a blank line),
/// `<br>` a line, `<pre>`/`<code>` content is kept verbatim, a link becomes
/// its `href` (HN shows the URL, often shortened with "..."), every other tag
/// is dropped, and entities are decoded.
pub fn html_to_text(html: &str) -> String {
    let mut out = String::with_capacity(html.len());
    let mut rest = html;
    while let Some(open) = rest.find('<') {
        out.push_str(&decode_entities(&rest[..open]));
        let after = &rest[open..];
        let Some(close) = after.find('>') else {
            // A stray '<' with no tag end is text.
            out.push_str(&decode_entities(after));
            rest = "";
            break;
        };
        let tag = &after[1..close];
        rest = &after[close + 1..];
        let name: String = tag
            .trim_start_matches('/')
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric())
            .collect::<String>()
            .to_ascii_lowercase();
        let closing = tag.starts_with('/');
        match (name.as_str(), closing) {
            ("p", false) => {
                let trimmed = out.trim_end_matches([' ', '\n']).len();
                out.truncate(trimmed);
                if !out.is_empty() {
                    out.push_str("\n\n");
                }
            }
            ("br", _) => out.push('\n'),
            ("pre", false) => {
                if !out.is_empty() && !out.ends_with('\n') {
                    out.push('\n');
                }
            }
            ("pre", true) => {
                if !out.ends_with('\n') {
                    out.push('\n');
                }
            }
            ("a", false) => {
                if let Some(href) = attribute(tag, "href") {
                    let href = decode_entities(href);
                    // Skip the anchor text: HN's is the href itself, shortened.
                    if let Some(end) = find_ascii_case_insensitive(rest, "</a>") {
                        out.push_str(&href);
                        rest = &rest[end + 4..];
                    } else {
                        out.push_str(&href);
                    }
                }
            }
            _ => {}
        }
    }
    out.push_str(&decode_entities(rest));
    out
}

fn find_ascii_case_insensitive(haystack: &str, needle: &str) -> Option<usize> {
    haystack
        .as_bytes()
        .windows(needle.len())
        .position(|window| window.eq_ignore_ascii_case(needle.as_bytes()))
}

fn attribute<'a>(tag: &'a str, name: &str) -> Option<&'a str> {
    let lower = tag.to_ascii_lowercase();
    let start = lower.find(&format!("{name}=\""))? + name.len() + 2;
    let end = tag[start..].find('"')? + start;
    Some(&tag[start..end])
}

/// Decode HTML character references (`&amp;`, `&#x27;`, `&#39;`, ...).
/// An unknown or malformed reference is kept as written.
pub fn decode_entities(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let after = &rest[amp..];
        let decoded = after.find(';').filter(|&end| end <= 10).and_then(|end| {
            let name = &after[1..end];
            let ch = match name {
                "amp" => Some('&'),
                "lt" => Some('<'),
                "gt" => Some('>'),
                "quot" => Some('"'),
                "apos" => Some('\''),
                "nbsp" => Some('\u{a0}'),
                _ if name.starts_with("#x") || name.starts_with("#X") => {
                    u32::from_str_radix(&name[2..], 16)
                        .ok()
                        .and_then(char::from_u32)
                }
                _ if name.starts_with('#') => name[1..].parse().ok().and_then(char::from_u32),
                _ => None,
            };
            ch.map(|ch| (ch, end))
        });
        match decoded {
            Some((ch, end)) => {
                out.push(ch);
                rest = &after[end + 1..];
            }
            None => {
                out.push('&');
                rest = &after[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

/// A blocking API client. One per worker thread.
pub struct Client {
    http: reqwest::blocking::Client,
    base: String,
}

/// How one id's fetch ended after its retries.
#[derive(Debug)]
pub enum Fetched {
    Answered { answer: Answer, raw: Vec<u8> },
    Failed(String),
}

impl Client {
    pub fn new(base: &str) -> Result<Self> {
        let http = reqwest::blocking::Client::builder()
            .user_agent("faculties-feed/1")
            .timeout(Duration::from_secs(30))
            .connect_timeout(Duration::from_secs(10))
            .build()
            .context("build HN HTTP client")?;
        Ok(Self {
            http,
            base: base.trim_end_matches('/').to_owned(),
        })
    }

    fn get(&self, path: &str) -> Result<Vec<u8>> {
        let url = format!("{}/{path}", self.base);
        let response = self
            .http
            .get(&url)
            .send()
            .with_context(|| format!("GET {url}"))?;
        let status = response.status();
        if !status.is_success() {
            bail!("GET {url}: HTTP {status}");
        }
        Ok(response
            .bytes()
            .with_context(|| format!("read {url}"))?
            .to_vec())
    }

    /// One GET with retries: `attempts` tries, backing off 1 s, 2 s, 4 s, ...
    fn get_retrying(&self, path: &str, attempts: u32) -> Result<Vec<u8>> {
        let mut last = None;
        for attempt in 0..attempts.max(1) {
            if attempt > 0 {
                std::thread::sleep(Duration::from_secs(1 << (attempt - 1).min(5)));
            }
            match self.get(path) {
                Ok(body) => return Ok(body),
                Err(error) => last = Some(error),
            }
        }
        Err(last.expect("at least one attempt"))
    }

    pub fn item(&self, id: u64, attempts: u32) -> Fetched {
        let path = format!("item/{id}.json");
        let mut last = String::new();
        for attempt in 0..attempts.max(1) {
            if attempt > 0 {
                std::thread::sleep(Duration::from_secs(1 << (attempt - 1).min(5)));
            }
            match self.get(&path) {
                // A body that does not parse fails at once: asking again
                // gets the same bytes. The id stays unanswered, so the next
                // backfill (or a fixed mapping) asks it again.
                Ok(raw) => {
                    return match parse_item(id, &raw) {
                        Ok(answer) => Fetched::Answered { answer, raw },
                        Err(error) => Fetched::Failed(format!("{error:#}")),
                    }
                }
                Err(error) => last = format!("{error:#}"),
            }
        }
        Fetched::Failed(last)
    }

    pub fn maxitem(&self, attempts: u32) -> Result<u64> {
        parse_maxitem(&self.get_retrying("maxitem.json", attempts)?)
    }

    pub fn updates(&self, attempts: u32) -> Result<Vec<u64>> {
        parse_updates(&self.get_retrying("updates.json", attempts)?)
    }
}

#[cfg(test)]
mod tests;
