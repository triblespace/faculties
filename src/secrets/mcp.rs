//! Explicit credential operations. Discovery/listing never opens plaintext.
use super::Secrets as Operations;
use crate::mcp::{decode_arguments, invalid_arguments, Faculty, Tool};
use crate::out::Out;
use anybytes::Bytes;
use anyhow::{bail, Result};
use faculties_secrets::encrypted::Encrypted;
use faculties_secrets::resource::{DeliveryLimits, SecretTarget};
use serde::Deserialize;
use std::path::PathBuf;
use triblespace::prelude::{blobencodings, inlineencodings, Blob, Id, Inline, IntoBlob};
use zeroize::Zeroizing;

/// The largest secret file `secrets_add` reads through `path`.
const MAX_SECRET_FILE_BYTES: u64 = 16 << 20;

/// Read a host file straight into one zeroizing buffer allocated at the
/// full limit up front. The read fills that buffer in place, so it is never
/// reallocated and no partial copy of the plaintext is freed unwiped, even
/// when the file grows between its stat and its read.
fn read_secret_file(path: &str) -> Result<Zeroizing<Vec<u8>>> {
    let path = crate::mcp::input::absolute(path)?;
    let file = crate::mcp::input::open_regular(path)?;
    let too_large = || {
        invalid_arguments(format!(
            "{} is larger than the {MAX_SECRET_FILE_BYTES}-byte secret limit",
            path.display()
        ))
    };
    // A quick refusal only; the bound that holds is the read's own.
    if file.metadata()?.len() > MAX_SECRET_FILE_BYTES {
        return Err(too_large());
    }
    read_capped(file, MAX_SECRET_FILE_BYTES as usize)
        .map_err(|error| invalid_arguments(format!("read {}: {error}", path.display())))?
        .ok_or_else(too_large)
}

/// Read `reader` to its end into a zeroizing buffer of exactly `cap + 1`
/// bytes, allocated once and filled in place; `None` (the buffer wiped)
/// when the reader holds more than `cap` bytes.
fn read_capped(
    mut reader: impl std::io::Read,
    cap: usize,
) -> std::io::Result<Option<Zeroizing<Vec<u8>>>> {
    let mut buffer = Zeroizing::new(vec![0_u8; cap + 1]);
    let mut filled = 0;
    while filled < buffer.len() {
        match reader.read(&mut buffer[filled..]) {
            Ok(0) => break,
            Ok(read) => filled += read,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    if filled > cap {
        return Ok(None);
    }
    // Truncation keeps the allocation, which Zeroizing wipes whole on drop.
    buffer.truncate(filled);
    Ok(Some(buffer))
}

const EMPTY: &str = r#"{"type":"object","properties":{},"additionalProperties":false}"#;
const TOOLS: &[Tool] = &[
    Tool {name:"secrets_item_totp", description:"Explicitly generate a current TOTP from one selected encrypted item text field, identified by exact version, body and child ciphertext handles. Returns only a short-lived code, inclusive valid_from_unix/exclusive valid_until_unix and generated_at_unix in Unix seconds, period, digits, algorithm, and normalized issuer/account metadata (null for a bare Base32 seed). The seed and full URI remain inside Secrets. Supports SHA1/SHA256/SHA512, 6/8 digits, positive period; no HOTP, client-supplied time, enrollment or mutation.", input_schema:r#"{"type":"object","properties":{"secret":{"type":"string"},"body":{"type":"string"},"child":{"type":"string"}},"required":["secret","body","child"],"additionalProperties":false}"#},
    Tool {name:"secrets_item_inspect", description:"Explicit read-only inspection of one exact private item body: known role names with opaque IDs, typed ciphertext child handles and encrypted label/filename handles. Does not decrypt values, labels or filenames. Repeated/unknown roles remain visible.", input_schema:r#"{"type":"object","properties":{"secret":{"type":"string"},"body":{"type":"string"}},"required":["secret","body"],"additionalProperties":false}"#},
    Tool {name:"secrets_find", description:"Find structured item versions by case-insensitive substring: a version matches when every term occurs in its public label (title), USERNAME or URL field; roles optionally restricts which of the three are searched. Returns version IDs, exact body handles, public labels and the matched role names, then counts of versions searched, user-protected versions (never unlocked; label searched only), versions this key cannot open, and general records it opens that are not password items (such as Care observations; label searched only). Never decrypts passwords, notes, custom fields, TOTP seeds or attachments, and never returns a field value: use secrets_item_inspect and secrets_item_export on a match to read one.", input_schema:r#"{"type":"object","properties":{"terms":{"type":"array","items":{"type":"string","minLength":1},"minItems":1},"roles":{"type":"array","items":{"type":"string","enum":["title","username","url"]},"default":[]}},"required":["terms"],"additionalProperties":false}"#},
    Tool {name:"secrets_items", description:"List structured encrypted item version IDs and explicit public labels only. Never decrypts values, private labels or filenames.", input_schema:EMPTY},
    Tool {name:"secrets_item_open", description:"Explicitly open a structured item. Without body, disclose body alternatives (advertised ciphertext metadata without unlocking for user-protected versions; decryptable alternatives for ordinary versions). With exact body, export that private native SimpleArchive as a binary resource; its child values remain encrypted handles. User-protected opening requires one local Erlkonig unlock; never supply a password in arguments. Does not read server files.", input_schema:r#"{"type":"object","properties":{"secret":{"type":"string"},"body":{"type":"string"}},"required":["secret"],"additionalProperties":false}"#},
    Tool {name:"secrets_item_export", description:"Explicitly decrypt one selected item child as a binary resource. Requires exact version, body and child ciphertext handles and encoding text or bytes. Reveals plaintext to the caller, not perception. No server files or stdin.", input_schema:r#"{"type":"object","properties":{"secret":{"type":"string"},"body":{"type":"string"},"child":{"type":"string"},"encoding":{"type":"string","enum":["text","bytes"]}},"required":["secret","body","child","encoding"],"additionalProperties":false}"#},
    Tool {name:"secrets_add", description:"Encrypt one immutable version from literal value text or the bytes of a file at an absolute path on the host the MCP server runs on, read with the server process's permissions, which are a capability, not authority: pass only paths the user or task authorizes, and workspace selection authorizes none straight into encryption (never through Files). Supply exactly one. Sealed into the colony vault, so every host the collection READ policy admits can open it at once. Returns its ID, never echoes plaintext, and never reads stdin. Repeating an add creates a new version.", input_schema:r#"{"type":"object","properties":{"name":{"type":"string"},"value":{"type":"string"},"path":{"type":"string","description":"Absolute path of a regular file of at most 16 MiB on the MCP server's host."}},"required":["name"],"oneOf":[{"required":["value"]},{"required":["path"]}],"additionalProperties":false}"#},
    Tool {name:"secrets_get", description:"Explicitly decrypt one exact immutable version and return its original plaintext bytes as an embedded binary resource. This reveals the selected secret to the caller; it is not a metadata query or image/audio perception. A user-protected version requires one local Erlkonig unlock; never supply a password in arguments, and do not automatically retry a denied or expired request.", input_schema:r#"{"type":"object","properties":{"secret":{"type":"string","description":"Exact nonzero 32-digit version ID"}},"required":["secret"],"additionalProperties":false}"#},
    Tool {name:"secrets_list", description:"List immutable secret version IDs and names in the configured collection. Does not decrypt secret values.", input_schema:EMPTY},
    Tool {name:"secrets_grant", description:"Grant future DEK delivery for one exact secret or resource. Does not grant collection READ/WRITE or reveal plaintext. Optional delivery deadlines do not expire already-delivered envelopes; delegate permits onward grants.", input_schema:r#"{"type":"object","properties":{"secret":{"type":"string"},"resource":{"type":"string"},"recipient":{"type":"string"},"not_before":{"type":"string","format":"date-time"},"expires_at":{"type":"string","format":"date-time"},"delegate":{"type":"boolean","default":false}},"required":["recipient"],"oneOf":[{"required":["secret"]},{"required":["resource"]}],"additionalProperties":false}"#},
    Tool {name:"secrets_request_declare", description:"Ask a person to fill in one structured item: publish a request with a public label (the item's label), a one-line reason, the requesting and asked Relations persons (labels or ids) and the fields in form order, each a public name, a kind (username, password, url, notes, custom-text, custom-secret) and whether it is required. The request lives in the selected workspace's Secrets collection and carries no value. Returns the request id. Saving happens in the person's Erlkönig app, never through tool arguments.", input_schema:r#"{"type":"object","properties":{"label":{"type":"string","minLength":1},"reason":{"type":"string","minLength":1},"requester":{"type":"string","minLength":1},"recipient":{"type":"string","minLength":1},"fields":{"type":"array","minItems":1,"items":{"type":"object","properties":{"name":{"type":"string","minLength":1},"kind":{"type":"string","enum":["username","password","url","notes","custom-text","custom-secret"]},"required":{"type":"boolean","default":true}},"required":["name","kind"],"additionalProperties":false}}},"required":["label","reason","requester","recipient","fields"],"additionalProperties":false}"#},
    Tool {name:"secrets_requests_pending", description:"List open requests for one Relations person (label or id) in the selected workspace's Secrets collection: neither saved nor declined. Shows public metadata and field names only.", input_schema:r#"{"type":"object","properties":{"recipient":{"type":"string","minLength":1}},"required":["recipient"],"additionalProperties":false}"#},
    Tool {name:"secrets_request_show", description:"Show one request: its public metadata, fields in order, and whether it was saved (with the fulfilling item version ids, which secrets_item_open reads) or declined. Never a value.", input_schema:r#"{"type":"object","properties":{"request":{"type":"string"}},"required":["request"],"additionalProperties":false}"#},
    Tool {name:"secrets_request_decline", description:"Durably decline one open request on behalf of the asked person, optionally naming who decided (a Relations label or id). Refuses a request already saved. Closing a form without deciding writes nothing.", input_schema:r#"{"type":"object","properties":{"request":{"type":"string"},"by":{"type":"string"}},"required":["request"],"additionalProperties":false}"#},
    Tool {name:"secrets_maintain", description:"Deliver existing encrypted DEKs to authorized resource-specific recipients. Optional secret/resource selections limit the pass; otherwise visits all bound resources the holder can open. No grants, body rewrites, or plaintext output.", input_schema:r#"{"type":"object","properties":{"secrets":{"type":"array","items":{"type":"string"},"default":[]},"resources":{"type":"array","items":{"type":"string"},"default":[]}},"additionalProperties":false}"#},
];
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Add {
    name: String,
    value: Option<String>,
    path: Option<String>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Get {
    secret: String,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ItemOpen {
    secret: String,
    body: Option<String>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ItemInspect {
    secret: String,
    body: String,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ItemExport {
    secret: String,
    body: String,
    child: String,
    encoding: ChildEncoding,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ItemTotp {
    secret: String,
    body: String,
    child: String,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Find {
    terms: Vec<String>,
    #[serde(default)]
    roles: Vec<String>,
}
#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum ChildEncoding {
    Text,
    Bytes,
}

fn item_id(raw: &str) -> Result<Id> {
    Id::from_hex(raw.trim())
        .ok_or_else(|| invalid_arguments("secret must be an exact nonzero 32-digit version ID"))
}
fn ciphertext_handle(raw: &str) -> Result<[u8; 32]> {
    hex::decode(raw.strip_prefix("blake3:").unwrap_or(raw))
        .map_err(|_| invalid_arguments("ciphertext handle must be 64 hexadecimal digits"))?
        .try_into()
        .map_err(|_| invalid_arguments("ciphertext handle must be 64 hexadecimal digits"))
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RequestDeclare {
    label: String,
    reason: String,
    requester: String,
    recipient: String,
    fields: Vec<RequestDeclareField>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RequestDeclareField {
    name: String,
    kind: String,
    #[serde(default = "default_true")]
    required: bool,
}
fn default_true() -> bool {
    true
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RequestsPending {
    recipient: String,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RequestShow {
    request: String,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RequestDecline {
    request: String,
    by: Option<String>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Empty {}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Grant {
    secret: Option<String>,
    resource: Option<String>,
    recipient: String,
    not_before: Option<String>,
    expires_at: Option<String>,
    #[serde(default)]
    delegate: bool,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Maintain {
    #[serde(default)]
    secrets: Vec<String>,
    #[serde(default)]
    resources: Vec<String>,
}

fn secret_target(raw: &str) -> Result<SecretTarget> {
    Id::from_hex(raw.trim())
        .map(SecretTarget::Secret)
        .ok_or_else(|| invalid_arguments("secret must be an exact nonzero 32-digit version ID"))
}

fn resource_target(raw: &str) -> Result<SecretTarget> {
    super::cli::parse_resource(raw)
        .map(SecretTarget::Resource)
        .map_err(invalid_arguments)
}

pub struct Secrets {
    operations: Operations,
}
impl Secrets {
    pub fn new(pile: PathBuf, key: Option<PathBuf>) -> Self {
        Self::with_storage(crate::storage::Storage::new(pile, key))
    }
    pub fn with_storage(storage: crate::storage::Storage) -> Self {
        Self {
            operations: Operations::with_storage(storage),
        }
    }
}
impl Faculty for Secrets {
    fn tools(&self) -> &[Tool] {
        TOOLS
    }

    fn required_roles(&self) -> &'static [triblespace::core::id::Id] {
        &[crate::secrets::DEFAULT_SCOPE_ID]
    }
    fn call(&self, name: &str, arguments: Bytes, out: &mut Out<'_>) -> Result<()> {
        match name {
            "secrets_item_totp" => {
                let args: ItemTotp = decode_arguments(arguments)?;
                let code = self.operations.item_totp(
                    item_id(&args.secret)?,
                    Inline::new(ciphertext_handle(&args.body)?),
                    Inline::new(ciphertext_handle(&args.child)?),
                )?;
                out.line(super::operations::totp_json(&code)?)
            }
            "secrets_item_inspect" => {
                let args: ItemInspect = decode_arguments(arguments)?;
                let id = item_id(&args.secret)?;
                let body = ciphertext_handle(&args.body)?;
                self.operations.inspect_item(id, Inline::new(body), out)
            }
            "secrets_find" => {
                let args: Find = decode_arguments(arguments)?;
                if args.terms.is_empty() || args.terms.iter().any(|term| term.is_empty()) {
                    return Err(invalid_arguments(
                        "terms must hold at least one non-empty term",
                    ));
                }
                let roles = args
                    .roles
                    .iter()
                    .map(|raw| {
                        super::operations::FindRole::parse(raw).ok_or_else(|| {
                            invalid_arguments("roles may hold title, username or url")
                        })
                    })
                    .collect::<Result<Vec<_>>>()?;
                let terms = args.terms.iter().map(String::as_str).collect::<Vec<_>>();
                let report = self.operations.find_items(&terms, &roles)?;
                super::operations::write_find(&report, out)
            }
            "secrets_items" => {
                let _: Empty = decode_arguments(arguments)?;
                let rows = self.operations.list_items()?;
                if rows.is_empty() {
                    out.line("(no structured items)")?;
                }
                for row in rows {
                    match row.name {
                        Some(name) => out.line(format!(
                            "{:x} body blake3:{} public-name {name}",
                            row.id,
                            hex::encode(row.body.raw)
                        ))?,
                        None => out.line(format!(
                            "{:x} body blake3:{} public-name-unavailable",
                            row.id,
                            hex::encode(row.body.raw)
                        ))?,
                    }
                }
                Ok(())
            }
            "secrets_item_open" => {
                let args: ItemOpen = decode_arguments(arguments)?;
                let id = item_id(&args.secret)?;
                if let Some(body) = args.body {
                    let body = ciphertext_handle(&body)?;
                    let facts = self.operations.open_item_body(id, Inline::new(body))?;
                    let blob: Blob<blobencodings::SimpleArchive> = facts.to_blob();
                    out.blob(
                        blob.bytes,
                        "application/octet-stream",
                        format!("secrets://{id:x}/{}/facts", hex::encode(body)),
                    )
                } else {
                    for body in self.operations.open_item(id)? {
                        out.line(format!("blake3:{}", hex::encode(body.raw)))?;
                    }
                    Ok(())
                }
            }
            "secrets_item_export" => {
                let args: ItemExport = decode_arguments(arguments)?;
                let id = item_id(&args.secret)?;
                let body = ciphertext_handle(&args.body)?;
                let child = ciphertext_handle(&args.child)?;
                let bytes =
                    match args.encoding {
                        ChildEncoding::Text => {
                            self.operations
                                .open_item_child(
                                    id,
                                    Inline::new(body),
                                    Inline::<
                                        inlineencodings::Handle<
                                            Encrypted<blobencodings::UTF8String>,
                                        >,
                                    >::new(child),
                                )?
                                .bytes
                        }
                        ChildEncoding::Bytes => {
                            self.operations
                                .open_item_child(
                                    id,
                                    Inline::new(body),
                                    Inline::<
                                        inlineencodings::Handle<Encrypted<blobencodings::RawBytes>>,
                                    >::new(child),
                                )?
                                .bytes
                        }
                    };
                out.blob(
                    bytes,
                    "application/octet-stream",
                    format!(
                        "secrets://{id:x}/{}/{}",
                        hex::encode(body),
                        hex::encode(child)
                    ),
                )
            }
            "secrets_add" => {
                let args: Add = decode_arguments(arguments)?;
                let plaintext = match (args.value, args.path) {
                    (Some(value), None) => Zeroizing::new(value.into_bytes()),
                    (None, Some(path)) => read_secret_file(&path)?,
                    _ => return Err(invalid_arguments("supply exactly one of value or path")),
                };
                let id = self.operations.add(&args.name, &plaintext)?;
                out.line(format!("secret {id:x}  {}", args.name))
            }
            "secrets_get" => {
                let args: Get = decode_arguments(arguments)?;
                let secret = Id::from_hex(args.secret.trim()).ok_or_else(|| {
                    invalid_arguments("secret must be an exact nonzero 32-digit version ID")
                })?;
                let plaintext = self.operations.get(secret)?;
                out.blob(
                    plaintext.to_vec(),
                    "application/octet-stream",
                    format!("secrets://{secret:x}"),
                )
            }
            "secrets_list" => {
                let _: Empty = decode_arguments(arguments)?;
                let rows = self.operations.list()?;
                if rows.is_empty() {
                    out.line("(no secrets)")?;
                }
                for row in rows {
                    out.line(format!("{:x}  {}", row.id, row.name))?;
                }
                Ok(())
            }
            "secrets_maintain" => {
                let args: Maintain = decode_arguments(arguments)?;
                let selected = args
                    .secrets
                    .iter()
                    .map(|raw| secret_target(raw))
                    .chain(args.resources.iter().map(|raw| resource_target(raw)))
                    .collect::<Result<Vec<_>>>()?;
                out.line(format!(
                    "added {} recipient envelope(s)",
                    self.operations.maintain_selected(&selected)?
                ))
            }
            "secrets_grant" => {
                let args: Grant = decode_arguments(arguments)?;
                let target = match (args.secret, args.resource) {
                    (Some(secret), None) => secret_target(&secret)?,
                    (None, Some(resource)) => resource_target(&resource)?,
                    _ => {
                        return Err(invalid_arguments(
                            "supply exactly one of secret or resource",
                        ))
                    }
                };
                let recipient = super::cli::parse_recipient_bytes(&args.recipient)
                    .map_err(invalid_arguments)?;
                let parse_time = |raw: String| {
                    raw.parse()
                        .map_err(|_| invalid_arguments("invalid delivery timestamp"))
                };
                let limits = DeliveryLimits {
                    not_before: args.not_before.map(parse_time).transpose()?,
                    expires_at: args.expires_at.map(parse_time).transpose()?,
                };
                for id in self
                    .operations
                    .grant_raw(target, recipient, limits, args.delegate)?
                {
                    out.line(format!("AUTH blake3:{}", hex::encode(id.raw)))?;
                }
                Ok(())
            }
            "secrets_request_declare" => {
                let args: RequestDeclare = decode_arguments(arguments)?;
                let fields = args
                    .fields
                    .iter()
                    .map(|field| {
                        Ok(faculties_secrets::request::RequestedField {
                            name: &field.name,
                            kind: faculties_secrets::request::FieldKind::parse(&field.kind)
                                .ok_or_else(|| invalid_arguments("unknown field kind"))?,
                            required: field.required,
                        })
                    })
                    .collect::<Result<Vec<_>>>()?;
                faculties_secrets::request::validate_shape(&args.label, &args.reason, &fields)
                    .map_err(|error| invalid_arguments(format!("{error:#}")))?;
                let requester = self.operations.resolve_person(&args.requester)?;
                let recipient = self.operations.resolve_person(&args.recipient)?;
                let id = self.operations.request_declare(
                    &args.label,
                    &args.reason,
                    requester,
                    recipient,
                    &fields,
                )?;
                out.line(format!("request {id:x}  {}", args.label))
            }
            "secrets_requests_pending" => {
                let args: RequestsPending = decode_arguments(arguments)?;
                let recipient = self.operations.resolve_person(&args.recipient)?;
                let forms = self.operations.requests_pending(recipient)?;
                if forms.is_empty() {
                    out.line("(no open requests)")?;
                }
                for form in &forms {
                    super::operations::write_request_form(form, out)?;
                }
                Ok(())
            }
            "secrets_request_show" => {
                let args: RequestShow = decode_arguments(arguments)?;
                let form = self.operations.request_form(item_id(&args.request)?)?;
                super::operations::write_request_form(&form, out)
            }
            "secrets_request_decline" => {
                let args: RequestDecline = decode_arguments(arguments)?;
                let request = item_id(&args.request)?;
                let by = args
                    .by
                    .as_deref()
                    .map(|by| self.operations.resolve_person(by))
                    .transpose()?;
                self.operations.request_decline(request, by)?;
                out.line(format!("declined {request:x}"))
            }
            _ => bail!("Secrets MCP has no tool {name:?}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::out::Part;
    use faculties_secrets::item::{FieldInput, FieldValue, ItemInput, PrivateText};
    use faculties_secrets::schema::{field_role, field_text, ROLE_PASSWORD};
    use triblespace::prelude::*;

    fn call(adapter: &Secrets, name: &str, args: serde_json::Value) -> Result<Vec<Part>> {
        let mut parts = Vec::new();
        adapter.call(
            name,
            serde_json::to_vec(&args)?.into(),
            &mut Out::new(&mut |part| {
                parts.push(part);
                Ok(())
            }),
        )?;
        Ok(parts)
    }

    fn totp_fixture() -> (
        tempfile::TempDir,
        PathBuf,
        PathBuf,
        Secrets,
        serde_json::Value,
    ) {
        let directory = tempfile::tempdir().unwrap();
        let pile = directory.path().join("totp.pile");
        let key = directory.path().join("totp.key");
        std::fs::File::create(&pile).unwrap();
        crate::storage::initialize_signer(&pile, Some(&key)).unwrap();
        let operations = Operations::new(pile.clone(), Some(key.clone()));
        let id = operations.add_item("public synthetic TOTP", ItemInput {
            fields: &[
                FieldInput { role: faculties_secrets::schema::ROLE_CUSTOM, label: Some("SYNTHETIC-PRIVATE-LABEL"),
                    value: FieldValue::Text("otpauth://totp/Example:alice?secret=MY&issuer=Example&period=45&digits=8&algorithm=SHA512") },
                FieldInput { role: faculties_secrets::schema::ROLE_CUSTOM, label: None,
                    value: FieldValue::Text("SYNTHETIC-PRIVATE-OTHER") },
            ], attachments: &[],
        }).unwrap();
        let bodies = operations.open_item(id).unwrap();
        assert_eq!(bodies.len(), 1);
        let body = bodies[0];
        let facts = operations.open_item_body(id, body).unwrap();
        let children = find!(child: PrivateText, pattern!(&facts, [{field_text: ?child}]));
        let child = children
            .into_iter()
            .find(|child| operations.item_totp(id, body, *child).is_ok())
            .unwrap();
        let arguments = serde_json::json!({"secret":format!("{id:x}"), "body":hex::encode(body.raw),
            "child":hex::encode(child.raw)});
        let adapter = Secrets::new(pile.clone(), Some(key.clone()));
        (directory, pile, key, adapter, arguments)
    }

    fn current_totp(adapter: &Secrets, args: serde_json::Value) -> serde_json::Value {
        let parts = call(adapter, "secrets_item_totp", args).unwrap();
        let [Part::Text { text }] = parts.as_slice() else {
            panic!("one JSON text result expected");
        };
        assert!(!text.contains("otpauth:"));
        assert!(!text.contains("secret="));
        assert!(!text.contains("SYNTHETIC-PRIVATE"));
        let value: serde_json::Value = serde_json::from_str(text).unwrap();
        assert_totp(&value);
        value
    }

    fn assert_totp(value: &serde_json::Value) {
        assert_eq!(value.as_object().unwrap().len(), 9);
        assert_eq!(value["issuer"], "Example");
        assert_eq!(value["account"], "alice");
        assert_eq!(value["algorithm"], "SHA512");
        assert_eq!(value["digits"], 8);
        assert_eq!(value["period"], 45);
        let generated = value["generated_at_unix"].as_u64().unwrap();
        assert_eq!(
            value["valid_from_unix"].as_u64().unwrap(),
            generated / 45 * 45
        );
        assert_eq!(
            value["valid_until_unix"].as_u64().unwrap(),
            generated / 45 * 45 + 45
        );
        let code = value["code"].as_str().unwrap();
        assert_eq!(code.len(), 8);
        assert!(code.bytes().all(|byte| byte.is_ascii_digit()));
    }

    #[test]
    fn totp_metadata_bounds_and_exact_selection_errors_are_native() {
        let (_directory, pile, _key, adapter, args) = totp_fixture();
        current_totp(&adapter, args.clone());
        let before = std::fs::metadata(&pile).unwrap().len();
        for name in ["secret", "body", "child"] {
            let mut invalid = args.clone();
            invalid[name] = if name == "secret" {
                "01".repeat(16)
            } else {
                "00".repeat(32)
            }
            .into();
            assert!(adapter
                .call(
                    "secrets_item_totp",
                    serde_json::to_vec(&invalid).unwrap().into(),
                    &mut Out::new(&mut |_| panic!("failed selection emitted output"))
                )
                .is_err());
        }
        assert_eq!(std::fs::metadata(&pile).unwrap().len(), before);
    }

    #[test]
    fn totp_invalid_arguments_do_not_open_storage() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("absent.pile");
        let adapter = Secrets::new(path.clone(), None);
        for args in [
            r#"{"secret":"bad","body":"bad","child":"bad"}"#,
            r#"{"secret":"01010101010101010101010101010101","body":"00","child":"00"}"#,
            r#"{"secret":"01010101010101010101010101010101","body":"00","child":"00","unix_seconds":59}"#,
            r#"{"secret":"01010101010101010101010101010101","secret":"02020202020202020202020202020202","body":"00","child":"00"}"#,
        ] {
            let error = adapter
                .call(
                    "secrets_item_totp",
                    args.to_owned().into(),
                    &mut Out::new(&mut |_| panic!("invalid arguments emitted output")),
                )
                .unwrap_err();
            assert!(error
                .downcast_ref::<crate::mcp::InvalidArguments>()
                .is_some());
            assert!(!path.exists());
        }
    }

    #[test]
    #[ignore = "manual: requires SECRETS_TEST_BIN pointing to this source's explicitly built secrets binary"]
    fn totp_cli_mcp_subprocess_parity() {
        let binary = std::env::var_os("SECRETS_TEST_BIN")
            .expect("SECRETS_TEST_BIN is required; do not silently skip");
        let (_directory, pile, key, adapter, args) = totp_fixture();
        let mcp = current_totp(&adapter, args.clone());
        let output = std::process::Command::new(binary)
            .arg("--pile")
            .arg(pile)
            .arg("--key")
            .arg(key)
            .args([
                "item-totp",
                "--secret",
                args["secret"].as_str().unwrap(),
                "--body",
                args["body"].as_str().unwrap(),
                "--child",
                args["child"].as_str().unwrap(),
            ])
            .env("DRIVE_ENDPOINT", "invalid-and-must-not-be-used")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let cli: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_totp(&cli);
        if cli["valid_from_unix"] == mcp["valid_from_unix"] {
            assert_eq!(cli["code"], mcp["code"]);
        }
    }

    #[test]
    fn structured_discovery_is_public_and_explicit_exports_are_native_resources() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mcp-items.pile");
        std::fs::File::create(&path).unwrap();
        crate::storage::initialize_signer(&path, None).unwrap();
        let operations = Operations::new(path.clone(), None);
        let opaque_role = genid().id;
        let id = operations
            .add_item(
                "public MCP label",
                ItemInput {
                    fields: &[
                        FieldInput {
                            role: ROLE_PASSWORD,
                            label: None,
                            value: FieldValue::Text("SYNTHETIC-MCP-PRIVATE"),
                        },
                        FieldInput {
                            role: ROLE_PASSWORD,
                            label: None,
                            value: FieldValue::Text("SYNTHETIC-MCP-PRIVATE"),
                        },
                        FieldInput {
                            role: opaque_role,
                            label: Some("SYNTHETIC-MCP-PRIVATE-LABEL"),
                            value: FieldValue::Text("SYNTHETIC-MCP-PRIVATE-UNKNOWN"),
                        },
                    ],
                    attachments: &[],
                },
            )
            .unwrap();
        let body_handle = operations.open_item(id).unwrap().remove(0);
        let private = operations.open_item_body(id, body_handle).unwrap();
        let body = hex::encode(body_handle.raw);
        let child = find!(value: PrivateText, pattern!(&private, [{field_role: ROLE_PASSWORD, field_text: ?value}]))
            .next()
            .unwrap();
        let adapter = Secrets::new(path, None);
        let listed = call(&adapter, "secrets_items", serde_json::json!({})).unwrap();
        assert!(listed.iter().all(
            |part| matches!(part, Part::Text {text} if !text.contains("SYNTHETIC-MCP-PRIVATE"))
        ));
        let alternatives = call(
            &adapter,
            "secrets_item_open",
            serde_json::json!({"secret":format!("{id:x}")}),
        )
        .unwrap();
        assert!(matches!(&alternatives[0], Part::Text {text} if text.contains(&body)));
        let facts = call(
            &adapter,
            "secrets_item_open",
            serde_json::json!({"secret":format!("{id:x}"),"body":body}),
        )
        .unwrap();
        let Part::Blob { bytes, .. } = &facts[0] else {
            panic!("native resource expected");
        };
        let archive: Blob<blobencodings::SimpleArchive> = Blob::new(bytes.clone());
        assert_eq!(archive.try_from_blob::<TribleSet>().unwrap(), private);
        let inspected = call(
            &adapter,
            "secrets_item_inspect",
            serde_json::json!({"secret":format!("{id:x}"), "body":body}),
        )
        .unwrap();
        assert!(inspected
            .iter()
            .any(|part| matches!(part, Part::Text {text} if text.contains("password"))));
        assert_eq!(
            inspected
                .iter()
                .filter(|part| matches!(part, Part::Text {text} if text.contains("password")))
                .count(),
            2
        );
        assert!(inspected.iter().any(|part| matches!(part, Part::Text {text} if text.contains(&format!("role {opaque_role:x}")))));
        assert!(inspected.iter().any(
            |part| matches!(part, Part::Text {text} if text.contains(&hex::encode(child.raw)))
        ));
        assert!(inspected.iter().all(
            |part| matches!(part, Part::Text {text} if !text.contains("SYNTHETIC-MCP-PRIVATE"))
        ));
        let exported = call(
            &adapter,
            "secrets_item_export",
            serde_json::json!({"secret":format!("{id:x}"),
            "body":body,"child":hex::encode(child.raw),"encoding":"text"}),
        )
        .unwrap();
        assert!(
            matches!(&exported[0], Part::Blob {bytes, mime_type, ..} if bytes.as_ref() == b"SYNTHETIC-MCP-PRIVATE" && mime_type == "application/octet-stream")
        );
        assert!(call(
            &adapter,
            "secrets_item_export",
            serde_json::json!({"secret":format!("{id:x}"),
            "body":body,"child":hex::encode(child.raw),"encoding":"bytes"})
        )
        .is_err());
    }

    #[test]
    fn find_returns_ids_labels_and_roles_never_values() {
        use faculties_secrets::schema::{ROLE_URL, ROLE_USERNAME};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mcp-find.pile");
        std::fs::File::create(&path).unwrap();
        crate::storage::initialize_signer(&path, None).unwrap();
        let operations = Operations::new(path.clone(), None);
        fn field(role: Id, value: &str) -> FieldInput<'_> {
            FieldInput {
                role,
                label: None,
                value: FieldValue::Text(value),
            }
        }
        let id = operations
            .add_item(
                "public MCP find label",
                ItemInput {
                    fields: &[
                        field(ROLE_USERNAME, "SYNTHETIC-MCP-USER@find.example"),
                        field(ROLE_URL, "https://SYNTHETIC-MCP-URL.find.example"),
                        field(ROLE_PASSWORD, "SYNTHETIC-MCP-PASSWORD-find.example"),
                    ],
                    attachments: &[],
                },
            )
            .unwrap();
        let adapter = Secrets::new(path, None);
        let text = |args| {
            call(&adapter, "secrets_find", args)
                .unwrap()
                .into_iter()
                .map(|part| match part {
                    Part::Text { text } => text,
                    _ => panic!("search renders text only"),
                })
                .collect::<String>()
        };
        let all = text(serde_json::json!({"terms":["FIND.example"]}));
        assert!(all.contains(&format!("{id:x} body blake3:")));
        assert!(all.contains("matched username,url public-name public MCP find label"));
        assert!(all.contains("1 match(es) in 1 version(s)"));
        assert!(!all.contains("SYNTHETIC-MCP"));
        let url = text(serde_json::json!({"terms":["synthetic-mcp-url"],"roles":["url"]}));
        assert!(url.contains("matched url public-name"));
        let none = text(serde_json::json!({"terms":["SYNTHETIC-MCP-PASSWORD"]}));
        assert!(none.starts_with("0 match(es) in 1 version(s)"));
        let title = text(serde_json::json!({"terms":["synthetic-mcp-url"],"roles":["title"]}));
        assert!(title.starts_with("0 match(es)"));
    }

    #[test]
    fn find_invalid_arguments_do_not_open_storage() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("absent.pile");
        let adapter = Secrets::new(path.clone(), None);
        for args in [
            r#"{"terms":[]}"#,
            r#"{"terms":[""]}"#,
            r#"{"roles":["url"]}"#,
            r#"{"terms":["x"],"roles":["password"]}"#,
            r#"{"terms":["x"],"roles":["notes"]}"#,
            r#"{"terms":"x"}"#,
            r#"{"terms":["x"],"path":"/tmp"}"#,
        ] {
            assert!(
                adapter
                    .call(
                        "secrets_find",
                        args.to_owned().into(),
                        &mut Out::new(&mut |_| panic!("invalid arguments emitted output")),
                    )
                    .unwrap_err()
                    .downcast_ref::<crate::mcp::InvalidArguments>()
                    .is_some(),
                "{args}"
            );
            assert!(!path.exists());
        }
    }

    /// A reader that keeps producing in small pieces, as a file growing
    /// after its stat would.
    struct Trickle {
        left: usize,
    }
    impl std::io::Read for Trickle {
        fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
            let n = buffer.len().min(self.left).min(7);
            buffer[..n].fill(0xA5);
            self.left -= n;
            Ok(n)
        }
    }

    #[test]
    fn a_secret_read_fills_one_allocation_and_refuses_past_the_cap() {
        let read = read_capped(Trickle { left: 100 }, 100).unwrap().unwrap();
        assert_eq!(read.as_slice(), [0xA5; 100].as_slice());
        // The one up-front allocation came back: nothing was reallocated.
        assert_eq!(read.capacity(), 101);
        let read = read_capped(Trickle { left: 3 }, 100).unwrap().unwrap();
        assert_eq!((read.len(), read.capacity()), (3, 101));
        // A reader that keeps growing past the cap is refused, not followed.
        assert!(read_capped(Trickle { left: 101 }, 100).unwrap().is_none());
        assert!(read_capped(Trickle { left: usize::MAX }, 100)
            .unwrap()
            .is_none());
        assert_eq!(
            read_capped(std::io::empty(), 100).unwrap().unwrap().len(),
            0
        );
    }

    #[test]
    fn a_secret_file_is_read_whole_within_the_limit() {
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("secret.bin");
        std::fs::write(&file, [0_u8, 1, 2, 255]).unwrap();
        let read = read_secret_file(file.to_str().unwrap()).unwrap();
        assert_eq!(read.as_slice(), [0_u8, 1, 2, 255].as_slice());
        assert_eq!(read.capacity(), MAX_SECRET_FILE_BYTES as usize + 1);
        let large = directory.path().join("large.bin");
        std::fs::File::create(&large)
            .unwrap()
            .set_len(MAX_SECRET_FILE_BYTES + 1)
            .unwrap();
        let error = read_secret_file(large.to_str().unwrap()).unwrap_err();
        assert!(format!("{error}").contains("secret limit"), "{error}");
    }
}
