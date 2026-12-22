//! Feed over MCP: the read side only. Fetching (`feed hn backfill`, `tail`,
//! `cutoff`) is a long-running writer and stays a CLI run in its own unit.

use anybytes::Bytes;
use anyhow::{bail, Result};
use serde::Deserialize;

use super::{source_by_label, Feed};
use crate::mcp::{decode_arguments, invalid_arguments, Faculty, Tool};
use crate::out::Out;

static TOOLS: &[Tool] = &[
    Tool {
        name: "feed_show",
        description: "One feed item by its source id (HN: the item number): its parent chain, each version with its newest sighting's score, and the items in the pile that name it as parent. raw adds the newest sighting's kept JSON.",
        input_schema: r#"{"type":"object","properties":{"id":{"type":"string","minLength":1},"source":{"type":"string","default":"hn"},"raw":{"type":"boolean","default":false}},"required":["id"],"additionalProperties":false}"#,
    },
    Tool {
        name: "feed_search",
        description: "BM25 over feed item titles (weight 1) and texts (weight 0.5), ranked per item. Needs the covers registered once with `feed index`.",
        input_schema: r#"{"type":"object","properties":{"query":{"type":"string","minLength":1},"top":{"type":"integer","minimum":1,"default":20}},"required":["query"],"additionalProperties":false}"#,
    },
    Tool {
        name: "feed_coverage",
        description: "A numbered source's ids in the pile: answered (items and nulls) and unanswered (failed or never asked) over from..=to (default: through the newest cutoff), with the first unanswered ranges.",
        input_schema: r#"{"type":"object","properties":{"source":{"type":"string","default":"hn"},"from":{"type":"integer","minimum":1,"default":1},"to":{"type":"integer","minimum":1},"gaps":{"type":"integer","minimum":0,"default":10}},"additionalProperties":false}"#,
    },
];

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Show {
    id: String,
    #[serde(default = "hn")]
    source: String,
    #[serde(default)]
    raw: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Search {
    query: String,
    #[serde(default = "twenty")]
    top: usize,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Coverage {
    #[serde(default = "hn")]
    source: String,
    #[serde(default = "one")]
    from: u64,
    to: Option<u64>,
    #[serde(default = "ten")]
    gaps: usize,
}

fn hn() -> String {
    "hn".to_owned()
}
fn twenty() -> usize {
    20
}
fn one() -> u64 {
    1
}
fn ten() -> usize {
    10
}

pub struct FeedMcp {
    feed: Feed,
}

impl FeedMcp {
    pub fn with_storage(storage: crate::storage::Storage) -> Self {
        Self {
            feed: Feed::new(storage),
        }
    }
}

impl Faculty for FeedMcp {
    fn tools(&self) -> &[Tool] {
        TOOLS
    }

    fn required_roles(&self) -> &'static [triblespace::core::id::Id] {
        &[crate::schemas::feed::DEFAULT_SCOPE_ID]
    }

    fn call(&self, name: &str, arguments: Bytes, out: &mut Out<'_>) -> Result<()> {
        match name {
            "feed_show" => {
                let args: Show = decode_arguments(arguments)?;
                if args.id.trim().is_empty() {
                    return Err(invalid_arguments("feed item id is empty"));
                }
                let source = source_by_label(&args.source).map_err(invalid_arguments)?;
                super::cli::show(&self.feed, &source, args.id.trim(), args.raw, out)
            }
            "feed_search" => {
                let args: Search = decode_arguments(arguments)?;
                if args.query.trim().is_empty() {
                    return Err(invalid_arguments("feed search query is empty"));
                }
                super::cli::search(&self.feed, &args.query, args.top.max(1), out)
            }
            "feed_coverage" => {
                let args: Coverage = decode_arguments(arguments)?;
                let source = source_by_label(&args.source).map_err(invalid_arguments)?;
                if args.from == 0 || args.to.is_some_and(|to| to < args.from) {
                    return Err(invalid_arguments("coverage needs 1 <= from <= to"));
                }
                super::cli::coverage(&self.feed, &source, args.from, args.to, args.gaps, out)
            }
            other => bail!("Feed MCP has no tool {other:?}"),
        }
    }
}
