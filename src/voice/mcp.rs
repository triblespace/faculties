//! Explicit MCP UX: a speech clip is an audio attachment, never an instruction
//! to play the server's speakers. Routing metadata is a separate operation.
use super::synthesis::{ModelSources, Synthesizer};
use super::{Channel, Voice as Operations};
use crate::mcp::{decode_arguments, invalid_arguments, Faculty, Tool};
use crate::out::Out;
use anybytes::Bytes;
use anyhow::{bail, Result};
use serde::Deserialize;
use std::path::PathBuf;

const TOOLS: &[Tool] = &[
    Tool { name: "voice_synthesize", description: "Synthesize literal text with the configured resident voice and return a WAV attachment, without host playback. Optional Breeze direction is delivery instruction, never spoken text; omit direction and cfg_scale to inherit startup defaults. clear_direction removes direction for this request and defaults CFG to 1; otherwise non-unit CFG requires an effective direction. Blank direction is invalid. Other backends reject delivery options. Requires configured model-asset routing and voice features; discovery opens none. No utterance is recorded as heard.", input_schema: r#"{"type":"object","properties":{"text":{"type":"string","minLength":1},"direction":{"type":"string","minLength":1,"description":"Breeze delivery instruction; omit to inherit startup direction. Conflicts with clear_direction."},"clear_direction":{"type":"boolean","default":false},"cfg_scale":{"type":"number","exclusiveMinimum":0,"description":"Finite Breeze guidance strength; omit to inherit, or 1 when clearing direction."}},"required":["text"],"additionalProperties":false}"# },
    Tool { name: "voice_route", description: "Read the latest stored private say and public shout routing policies (or built-in defaults). Metadata only: no device enumeration, Reachy probe, synthesis, or playback. Private say routing still rejects public devices even if its policy lists them.", input_schema: r#"{"type":"object","properties":{},"additionalProperties":false}"# },
    Tool { name: "voice_route_set", description: "Publish an ordered device-name preference list for local say or shout routing. Names are literal case-insensitive match patterns, not files. A new timestamped generation replaces older policy generations; exact timestamp ties are unioned. This changes future host routing only and does not play audio. The say privacy check cannot be configured away.", input_schema: r#"{"type":"object","properties":{"channel":{"type":"string","enum":["say","shout"]},"devices":{"type":"array","minItems":1,"items":{"type":"string","minLength":1}}},"required":["channel","devices"],"additionalProperties":false}"# },
    Tool { name: "voice_voiceprint_list", description: "List all active (unretired) speaker voiceprints enrolled in the Voice collection, with person IDs, Relations display labels when available, format, min_score, byte length, and timestamps. Read-only.", input_schema: r#"{"type":"object","properties":{},"additionalProperties":false}"# },
    Tool { name: "voice_voiceprint_enroll", description: "Enroll or update a Relations person's speaker voiceprint in the Voice collection, monotonically superseding prior heads for that person. Reads exact binary voiceprint bytes (e.g., VP03) from a Files file_id or an authorized absolute host path — never base64.", input_schema: r#"{"type":"object","properties":{"person":{"type":"string","minLength":1,"description":"Active Relations person label, alias, or 32-hex anchor ID."},"min_score":{"type":"number","description":"Finite attribution acceptance threshold (for example 0.1196 for discriminative RIR2VBoth VP03 or 0.35 for positive-only)."},"format":{"type":"string","minLength":1,"default":"VP03-voxtral-l16","description":"Voiceprint binary format tag (default VP03-voxtral-l16)."},"file_id":{"type":"string","pattern":"^[0-9a-fA-F]{32}$","description":"Exact 32-hex Files entity ID or single-file import ID of the binary voiceprint artifact."},"path":{"type":"string","minLength":1,"description":"Absolute path on the MCP server's host to the binary voiceprint artifact."}},"required":["person","min_score"],"oneOf":[{"required":["file_id"]},{"required":["path"]}],"additionalProperties":false}"# },
    Tool { name: "voice_voiceprint_retire", description: "Monotonically retire a Relations person's active speaker voiceprint heads in the Voice collection so live hearing stops attributing speech to them.", input_schema: r#"{"type":"object","properties":{"person":{"type":"string","minLength":1,"description":"Relations person label, alias, or 32-hex anchor ID."}},"required":["person"],"additionalProperties":false}"# },
];
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Text {
    text: String,
    direction: Option<String>,
    #[serde(default)]
    clear_direction: bool,
    cfg_scale: Option<f32>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RouteSet {
    channel: Channel,
    devices: Vec<String>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Empty {}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct VoiceprintEnroll {
    person: String,
    min_score: f64,
    format: Option<String>,
    file_id: Option<String>,
    path: Option<String>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct VoiceprintRetire {
    person: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn synthesis_transport_is_literal_and_advertises_delivery() {
        let schema: serde_json::Value = serde_json::from_str(TOOLS[0].input_schema).unwrap();
        for field in ["direction", "clear_direction", "cfg_scale"] {
            assert!(schema["properties"][field].is_object());
        }
        let request: Text = decode_arguments(
            r#"{"text":"(laugh) @literal","direction":"@also-literal","cfg_scale":2.5}"#
                .to_owned()
                .into(),
        )
        .unwrap();
        assert_eq!(request.text, "(laugh) @literal");
        assert_eq!(request.direction.as_deref(), Some("@also-literal"));
        assert_eq!(request.cfg_scale, Some(2.5));
        assert!(!request.clear_direction);
    }

    fn valid_vp03_bytes(dim: usize, seed: f32) -> Vec<u8> {
        let mut buf = Vec::with_capacity(8 + dim * 4 * 4);
        buf.extend_from_slice(b"VP03");
        buf.extend_from_slice(&(dim as u32).to_le_bytes());
        for i in 0..(dim * 4) {
            buf.extend_from_slice(&(seed + (i as f32) * 0.01).to_le_bytes());
        }
        buf
    }

    #[test]
    fn voiceprint_mcp_enroll_list_and_retire_via_files_and_path() {
        // Schema contract: every Voice MCP tool schema parses as valid JSON,
        // and voice_voiceprint_enroll has zero base64 properties (file_id / path only).
        for tool in TOOLS {
            let _: serde_json::Value = serde_json::from_str(tool.input_schema)
                .unwrap_or_else(|e| panic!("invalid JSON schema for {}: {e}", tool.name));
        }
        let enroll_tool = TOOLS
            .iter()
            .find(|t| t.name == "voice_voiceprint_enroll")
            .expect("voice_voiceprint_enroll tool registered");
        let schema: serde_json::Value = serde_json::from_str(enroll_tool.input_schema).unwrap();
        assert!(schema["properties"]["file_id"].is_object());
        assert!(schema["properties"]["path"].is_object());
        assert!(schema["properties"].get("base64").is_none());
        assert!(schema["properties"].get("data").is_none());

        let dir = tempfile::tempdir().unwrap();
        let pile = dir.path().join("voice-mcp.pile");
        let key = dir.path().join("voice-mcp.key");
        std::fs::File::create(&pile).unwrap();
        crate::storage::initialize_signer(&pile, Some(&key)).unwrap();
        let storage = crate::storage::Storage::new(pile, Some(key));
        let relations = crate::relations::Relations::with_storage(storage.clone());
        let person = relations
            .add(
                crate::relations::ProfileInput {
                    label: "Fabio".to_owned(),
                    ..Default::default()
                },
                None,
                &[],
            )
            .unwrap()
            .person;
        let retired_person = relations
            .add(
                crate::relations::ProfileInput {
                    label: "OldGuest".to_owned(),
                    ..Default::default()
                },
                None,
                &[],
            )
            .unwrap()
            .person;
        relations.retire("OldGuest").unwrap();

        // Store valid VP03 artifact in Files (no base64 in MCP).
        let files = crate::files::Files::with_storage(storage.clone());
        let added_id = files
            .add_bytes(
                Bytes::from_source(valid_vp03_bytes(8, 0.5)),
                "fabio-v1.vp03",
                "application/octet-stream",
                &[],
            )
            .unwrap();
        let file_id = format!("{added_id:x}");

        let faculty = Voice::with_storage(storage.clone());
        let run = |tool: &str, args: serde_json::Value| -> Result<String> {
            let mut text = String::new();
            let mut collect = |part: crate::out::Part| {
                match part {
                    crate::out::Part::Text { text: chunk } => text.push_str(&chunk),
                    crate::out::Part::Note { text: chunk } => {
                        text.push_str("note: ");
                        text.push_str(&chunk);
                        text.push('\n');
                    }
                    _ => {}
                }
                Ok(())
            };
            let mut out = Out::new(&mut collect);
            faculty.call(
                tool,
                Bytes::from_source(args.to_string().into_bytes()),
                &mut out,
            )?;
            Ok(text)
        };

        // 1. Empty list initially.
        assert!(run("voice_voiceprint_list", serde_json::json!({}))
            .unwrap()
            .contains("No active voiceprints"));

        // 2. Enroll by Relations label via Files file_id.
        let out1 = run(
            "voice_voiceprint_enroll",
            serde_json::json!({
                "person": "Fabio",
                "min_score": 0.1196,
                "file_id": file_id,
            }),
        )
        .unwrap();
        assert!(out1.contains("Enrolled voiceprint"), "{out1}");
        assert!(out1.contains(&format!("{person:x}")), "{out1}");
        assert!(out1.contains("(Fabio)"), "{out1}");

        // 3. List reflects the enrolled head.
        let listed1 = run("voice_voiceprint_list", serde_json::json!({})).unwrap();
        assert!(listed1.contains("(Fabio)"), "{listed1}");
        assert!(listed1.contains("min_score=0.1196"), "{listed1}");
        assert!(listed1.contains("created_at="), "{listed1}");
        assert_eq!(listed1.lines().count(), 1, "{listed1}");

        // 4. Supersede via authorized host path.
        let vp2_path = dir.path().join("fabio-v2.vp03");
        std::fs::write(&vp2_path, valid_vp03_bytes(8, 1.5)).unwrap();
        let out2 = run(
            "voice_voiceprint_enroll",
            serde_json::json!({
                "person": "Fabio",
                "min_score": 0.25,
                "path": vp2_path.to_str().unwrap(),
            }),
        )
        .unwrap();
        assert!(out2.contains("min_score=0.2500"), "{out2}");
        let listed2 = run("voice_voiceprint_list", serde_json::json!({})).unwrap();
        assert!(listed2.contains("min_score=0.2500"), "{listed2}");
        assert!(!listed2.contains("0.1196"), "old head must be superseded: {listed2}");
        assert_eq!(listed2.lines().count(), 1, "{listed2}");

        // 5. Reject corrupt VP03 bytes and retired/missing persons cleanly.
        let bad_path = dir.path().join("bad.vp03");
        std::fs::write(&bad_path, b"not-vp03").unwrap();
        assert!(run(
            "voice_voiceprint_enroll",
            serde_json::json!({
                "person": "Fabio",
                "min_score": 0.2,
                "path": bad_path.to_str().unwrap(),
            }),
        )
        .is_err());
        assert!(run(
            "voice_voiceprint_enroll",
            serde_json::json!({
                "person": format!("{retired_person:x}"),
                "min_score": 0.2,
                "path": vp2_path.to_str().unwrap(),
            }),
        )
        .is_err());
        assert!(run(
            "voice_voiceprint_enroll",
            serde_json::json!({
                "person": "NobodyHere",
                "min_score": 0.2,
                "path": vp2_path.to_str().unwrap(),
            }),
        )
        .is_err());

        // 6. Retire and verify list returns empty.
        let ret = run(
            "voice_voiceprint_retire",
            serde_json::json!({ "person": "Fabio" }),
        )
        .unwrap();
        assert!(ret.contains("Retired voiceprint heads"), "{ret}");
        assert!(run("voice_voiceprint_list", serde_json::json!({}))
            .unwrap()
            .contains("No active voiceprints"));

        storage.close().unwrap();
    }
}
pub struct Voice {
    operations: Operations,
    files: crate::files::Files,
    synthesizer: Option<Synthesizer>,
}
impl Voice {
    pub fn new(pile: PathBuf, key: Option<PathBuf>) -> Self {
        Self::with_storage(crate::storage::Storage::new(pile, key))
    }
    pub fn with_storage(storage: crate::storage::Storage) -> Self {
        if storage.collection_routes().is_some() {
            return Self {
                files: crate::files::Files::with_storage(storage.clone()),
                operations: Operations::with_storage(storage),
                synthesizer: None,
            };
        }
        let sources = ModelSources::from_environment(Some(storage.path()));
        Self::with_storage_and_sources(storage, sources)
    }
    pub fn with_sources(pile: PathBuf, key: Option<PathBuf>, sources: ModelSources) -> Self {
        Self::with_storage_and_sources(crate::storage::Storage::new(pile, key), sources)
    }
    pub fn with_storage_and_sources(
        storage: crate::storage::Storage,
        sources: ModelSources,
    ) -> Self {
        let synthesizer = storage
            .collection_routes()
            .is_none()
            .then(|| Synthesizer::new(sources));
        Self {
            files: crate::files::Files::with_storage(storage.clone()),
            operations: Operations::with_storage(storage),
            synthesizer,
        }
    }
}
impl Faculty for Voice {
    fn tools(&self) -> &[Tool] {
        TOOLS
    }

    fn required_roles(&self) -> &'static [triblespace::core::id::Id] {
        &[crate::schemas::voice::COLLECTION_SCOPE_ID]
    }
    fn call(&self, name: &str, arguments: Bytes, out: &mut Out<'_>) -> Result<()> {
        match name {
            "voice_synthesize" => {
                let args: Text = decode_arguments(arguments)?;
                super::operations::validate_text(&args.text).map_err(invalid_arguments)?;
                let options = super::options::SpeechOptions {
                    direction: args.direction,
                    clear_direction: args.clear_direction,
                    cfg_scale: args.cfg_scale,
                };
                options.validate().map_err(invalid_arguments)?;
                let synthesizer = self.synthesizer.as_ref().ok_or_else(|| {
                    anyhow::anyhow!(
                        "voice synthesize: workspace model-asset routing is unconfigured"
                    )
                })?;
                synthesizer
                    .validate_options(&options)
                    .map_err(invalid_arguments)?;
                let clip = synthesizer.synthesize_with_options(&args.text, &options)?;
                out.audio(clip.wav.clone(), super::AUDIO_WAV_MIME)?;
                out.line(format!(
                    "{} Hz mono, {} samples ({:.2}s); no host playback",
                    clip.sample_rate,
                    clip.sample_count,
                    clip.duration_seconds()
                ))
            }
            "voice_route" => {
                let _: Empty = decode_arguments(arguments)?;
                let routes = self.operations.routes()?;
                out.notes(&routes.notes)?;
                for policy in routes.value {
                    out.line(format!(
                        "{} policy (priority order): {}",
                        policy.channel.name(),
                        policy.devices.join(" → ")
                    ))?;
                }
                Ok(())
            }
            "voice_route_set" => {
                let args: RouteSet = decode_arguments(arguments)?;
                super::operations::validate_devices(&args.devices).map_err(invalid_arguments)?;
                self.operations
                    .set_route(args.channel, &args.devices)?
                    .emit(out)
            }
            "voice_voiceprint_list" => {
                let _: Empty = decode_arguments(arguments)?;
                let enrolled = self.operations.voiceprints()?;
                out.notes(&enrolled.notes)?;
                if enrolled.value.is_empty() {
                    return out.line("No active voiceprints enrolled.");
                }
                let relations = crate::relations::Relations::with_storage(
                    self.operations.storage_handle().clone(),
                );
                for entry in enrolled.value {
                    let label = relations
                        .label(entry.person)
                        .ok()
                        .filter(|l| !l.trim().is_empty())
                        .unwrap_or_else(|| format!("{:x}", entry.person));
                    let created_at = format_tai_ns_utc(entry.created_at.0);
                    out.line(format!(
                        "{:x}  person={:x} ({})  format={}  min_score={:.4}  bytes={}  created_at={}",
                        entry.id,
                        entry.person,
                        label,
                        entry.format,
                        entry.min_score,
                        entry.data.len(),
                        created_at
                    ))?;
                }
                Ok(())
            }
            "voice_voiceprint_enroll" => {
                let args: VoiceprintEnroll = decode_arguments(arguments)?;
                if args.person.trim().is_empty() {
                    return Err(invalid_arguments("person must not be empty"));
                }
                if !args.min_score.is_finite() {
                    return Err(invalid_arguments("min_score must be finite"));
                }
                if args.file_id.is_some() == args.path.is_some() {
                    return Err(invalid_arguments(
                        "voice_voiceprint_enroll requires exactly one of file_id or path",
                    ));
                }
                let format = args
                    .format
                    .as_deref()
                    .unwrap_or(super::VOICEPRINT_FORMAT_VP03);
                if format.trim().is_empty() {
                    return Err(invalid_arguments("format must not be empty"));
                }
                let (person, label) = self
                    .operations
                    .resolve_voiceprint_person(&args.person, false)?;
                let bytes = crate::mcp::input::InputBudget::per_call().reference(
                    &self.files,
                    args.file_id.as_deref(),
                    args.path.as_deref(),
                )?;
                let byte_len = bytes.len();
                let id = self.operations.enroll_voiceprint(
                    person,
                    bytes.as_ref().to_vec(),
                    args.min_score,
                    format,
                )?;
                let display = label.unwrap_or_else(|| format!("{person:x}"));
                out.line(format!(
                    "Enrolled voiceprint {id:x} for {person:x} ({display}) format={format} min_score={:.4} bytes={byte_len}",
                    args.min_score
                ))
            }
            "voice_voiceprint_retire" => {
                let args: VoiceprintRetire = decode_arguments(arguments)?;
                if args.person.trim().is_empty() {
                    return Err(invalid_arguments("person must not be empty"));
                }
                let (person, label) = self
                    .operations
                    .resolve_voiceprint_person(&args.person, true)?;
                let display = label.unwrap_or_else(|| format!("{person:x}"));
                match self.operations.retire_voiceprint(person)? {
                    Some(id) => out.line(format!(
                        "Retired voiceprint heads for {person:x} ({display}) via {id:x}"
                    )),
                    None => out.line(format!(
                        "No active voiceprint found for {person:x} ({display})."
                    )),
                }
            }
            _ => bail!("Voice MCP has no tool {name:?}"),
        }
    }
}

fn format_tai_ns_utc(ns: i128) -> String {
    let clamped = ns.clamp(i64::MIN as i128, i64::MAX as i128) as i64;
    let epoch =
        hifitime::Epoch::from_tai_duration(hifitime::Duration::from_truncated_nanoseconds(clamped));
    let (year, month, day, hour, minute, second, _) = epoch.to_gregorian_utc();
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z")
}
