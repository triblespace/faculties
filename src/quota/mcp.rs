//! Quota MCP tools: literal readings with an explicit host.

use super::{render, Quota as Operations};
use crate::mcp::{decode_arguments, Faculty, Tool};
use crate::out::Out;
use crate::quota::{self, Observation};
use anybytes::Bytes;
use anyhow::{bail, Result};
use serde::Deserialize;
use std::path::PathBuf;

const TOOLS: &[Tool] = &[
    Tool {
        name: "quota_record",
        description: "Record one provider-reported reading of one rate-limit window. provider is claude, codex or gemini; account is an opaque digest (never a raw account id or email); window_secs is the window length; used is the used percentage as reported; resets_at and observed_at are unix seconds (observed_at defaults to now). host is explicit: the server's own host name is not assumed to be the observer's. bucket is optional: the provider-side allowance name (e.g. a Codex rateLimitsByLimitId key or Gemini bucket name), so two allowances with the same window length stay apart; omit it when the provider has none.",
        input_schema: r#"{"type":"object","properties":{"provider":{"type":"string","enum":["claude","codex","gemini"]},"account":{"type":"string"},"window_secs":{"type":"integer","minimum":1},"used":{"type":"number","minimum":0},"resets_at":{"type":"integer"},"observed_at":{"type":"integer"},"host":{"type":"string"},"bucket":{"type":"string","minLength":1}},"required":["provider","account","window_secs","used","resets_at","host"],"additionalProperties":false}"#,
    },
    Tool {
        name: "quota_show",
        description: "Show the latest weekly reading per provider, account and bucket. Other windows remain available in quota_history. Reports quota remaining/used %, window remaining/elapsed % and time left, signed pace in percentage points (used minus elapsed: positive is faster usage than an even pace, negative is slower; a planning heuristic with a 5-point margin), the age of the last recorded observation (STALE after 6 h, never dropped), and the reset time in UTC and Europe/Berlin. When any were recorded, also the latest reading of each provider's own public status page (the provider's claim, not a measurement; STALE after 1 h). States how many observations it examined.",
        input_schema: r#"{"type":"object","properties":{"json":{"type":"boolean","default":false}},"additionalProperties":false}"#,
    },
    Tool {
        name: "quota_history",
        description: "Read all stored quota observations in the half-open observed-time interval [since, until), as JSON. Both bounds are Unix seconds. Keeps provider, account, window and bucket separate, preserves repeated recorded values, and does not interpolate missing history or fetch provider data.",
        input_schema: r#"{"type":"object","properties":{"since":{"type":"integer"},"until":{"type":"integer"}},"required":["since","until"],"additionalProperties":false}"#,
    },
    Tool {
        name: "quota_provider_status",
        description: "Sample each provider's own public status page (Anthropic, OpenAI, Google Cloud) and record each readable reading into the quota collection under the explicit observing host. Returns the rendered status lines and fails if any provider's status page could not be read (leaving readable providers recorded).",
        input_schema: r#"{"type":"object","properties":{"host":{"type":"string","minLength":1}},"required":["host"],"additionalProperties":false}"#,
    },
];

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RecordArguments {
    provider: String,
    account: String,
    window_secs: u64,
    used: f64,
    resets_at: i64,
    observed_at: Option<i64>,
    host: String,
    bucket: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ShowArguments {
    #[serde(default)]
    json: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct HistoryArguments {
    since: i64,
    until: i64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ProviderStatusArguments {
    host: String,
}

pub struct Quota {
    operations: Operations,
}

impl Quota {
    pub fn new(pile: PathBuf, key: Option<PathBuf>) -> Self {
        Self::with_storage(crate::storage::Storage::new(pile, key))
    }

    pub fn with_storage(storage: crate::storage::Storage) -> Self {
        Self {
            operations: Operations::with_storage(storage),
        }
    }
}

impl Faculty for Quota {
    fn tools(&self) -> &[Tool] {
        TOOLS
    }

    fn required_roles(&self) -> &'static [triblespace::core::id::Id] {
        &[crate::schemas::quota::DEFAULT_SCOPE_ID]
    }

    fn call(&self, name: &str, arguments: Bytes, output: &mut Out<'_>) -> Result<()> {
        match name {
            "quota_record" => {
                let args: RecordArguments = decode_arguments(arguments)?;
                let observed_at = match args.observed_at {
                    Some(seconds) => seconds,
                    None => quota::tai_ns_to_unix(crate::clock::tai_nanoseconds_now()?),
                };
                let observation = Observation {
                    provider: quota::provider_id(&args.provider)?,
                    account: args.account,
                    window_secs: args.window_secs,
                    used_percent: args.used,
                    resets_at: args.resets_at,
                    observed_at,
                    host: args.host,
                    bucket: args.bucket,
                };
                render::record(&self.operations.record(observation)?, output)
            }
            "quota_history" => {
                let args: HistoryArguments = decode_arguments(arguments)?;
                let view = self.operations.history(args.since, args.until)?;
                output.notes(&view.notes)?;
                super::history::show_json(&view, output)
            }
            "quota_show" => {
                let args: ShowArguments = decode_arguments(arguments)?;
                let view = self.operations.show_read()?;
                output.notes(&view.notes)?;
                if args.json {
                    render::show_json(&view, output)
                } else {
                    render::show(&view, output)
                }
            }
            "quota_provider_status" => {
                let args: ProviderStatusArguments = decode_arguments(arguments)?;
                if args.host.trim().is_empty() {
                    bail!("host must not be empty");
                }
                let outcomes = self.operations.provider_status(
                    quota::status::fetch_summary,
                    || Ok(quota::tai_ns_to_unix(crate::clock::tai_nanoseconds_now()?)),
                    &args.host,
                )?;
                render::provider_status(&outcomes, output)?;
                let failed: Vec<&str> = outcomes
                    .iter()
                    .filter(|outcome| outcome.result.is_err())
                    .map(|outcome| {
                        quota::known_provider_name(outcome.provider).unwrap_or("unknown")
                    })
                    .collect();
                if !failed.is_empty() {
                    let failed = failed.join(", ");
                    bail!("status page unreadable for {failed}; nothing recorded for {failed}");
                }
                Ok(())
            }
            other => bail!("Quota MCP has no tool {other:?}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn history_is_registered_and_rejects_reversed_bounds_before_storage() {
        let adapter = Quota::new(PathBuf::from("unused.pile"), None);
        assert!(adapter
            .tools()
            .iter()
            .any(|tool| tool.name == "quota_history"));
        let error = adapter
            .call(
                "quota_history",
                Bytes::from(br#"{"since":200,"until":100}"#.to_vec()),
                &mut Out::new(&mut |_| Ok(())),
            )
            .unwrap_err();
        assert!(error.to_string().contains("since must be before until"));
        assert!(serde_json::from_str::<HistoryArguments>(r#"{"since":100}"#).is_err());
        assert!(serde_json::from_str::<HistoryArguments>(
            r#"{"since":100,"until":200,"pile":"elsewhere"}"#,
        )
        .is_err());
    }

    #[test]
    fn record_tool_schema_accepts_gemini() {
        let adapter = Quota::new(PathBuf::from("unused.pile"), None);
        let record = adapter
            .tools()
            .iter()
            .find(|tool| tool.name == "quota_record")
            .unwrap();
        let schema: serde_json::Value = serde_json::from_str(record.input_schema).unwrap();
        let providers = schema["properties"]["provider"]["enum"].as_array().unwrap();
        assert!(providers.iter().any(|value| value == "claude"));
        assert!(providers.iter().any(|value| value == "codex"));
        assert!(providers.iter().any(|value| value == "gemini"));
    }

    #[test]
    fn provider_status_tool_is_registered_and_rejects_empty_host_before_network() {
        let adapter = Quota::new(PathBuf::from("unused.pile"), None);
        let tool = adapter
            .tools()
            .iter()
            .find(|tool| tool.name == "quota_provider_status")
            .expect("quota_provider_status must be registered");
        let schema: serde_json::Value = serde_json::from_str(tool.input_schema).unwrap();
        assert_eq!(schema["required"], serde_json::json!(["host"]));
        let error = adapter
            .call(
                "quota_provider_status",
                Bytes::from(br#"{"host":"   "}"#.to_vec()),
                &mut Out::new(&mut |_| Ok(())),
            )
            .unwrap_err();
        assert!(error.to_string().contains("host must not be empty"));
        assert!(serde_json::from_str::<ProviderStatusArguments>(r#"{}"#).is_err());
        assert!(
            serde_json::from_str::<ProviderStatusArguments>(r#"{"host":"sky","extra":1}"#).is_err()
        );
    }
}
