//! Secret requests: a public ask that a person fill in one structured item.
//!
//! A request names its fields (public name, role, order, required, concealed)
//! and the exact collection the answer is written into. It never carries a
//! value. Saving it creates one ordinary structured item through the same
//! sealing path as `add-login`, and in the same commit a public fact that the
//! new version fulfils the request. Declining writes a durable decline. Both
//! are queried where they are needed; there is no catalog of requests.
//!
//! Open world: two hosts saving the same request at once can each create an
//! item. Readers see every fulfilment; none is preferred.

use super::*;
use crate::item::{FieldInput, FieldValue, LaidOutField};
use crate::schema::*;
use triblespace::core::id::ExclusiveId;

/// What a requested or person-added field holds. Every value is encrypted
/// alike; the kind chooses the item role and whether it is shown concealed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum FieldKind {
    Username,
    Password,
    Url,
    Notes,
    CustomText,
    CustomSecret,
}

impl FieldKind {
    pub const ALL: [Self; 6] = [
        Self::Username,
        Self::Password,
        Self::Url,
        Self::Notes,
        Self::CustomText,
        Self::CustomSecret,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Self::Username => "username",
            Self::Password => "password",
            Self::Url => "url",
            Self::Notes => "notes",
            Self::CustomText => "custom-text",
            Self::CustomSecret => "custom-secret",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|kind| kind.name() == raw)
    }

    /// The existing item role this kind is stored under.
    pub fn role(self) -> Id {
        match self {
            Self::Username => ROLE_USERNAME,
            Self::Password => ROLE_PASSWORD,
            Self::Url => ROLE_URL,
            Self::Notes => ROLE_NOTES,
            Self::CustomText | Self::CustomSecret => ROLE_CUSTOM,
        }
    }

    pub fn concealed(self) -> bool {
        matches!(self, Self::Password | Self::CustomSecret)
    }

    /// The kind a request field's public role and concealment stand for.
    /// Unknown roles stay unknown: a reader cannot fill them in.
    pub fn of(role: Id, concealed: bool) -> Option<Self> {
        if role == ROLE_CUSTOM {
            return Some(if concealed {
                Self::CustomSecret
            } else {
                Self::CustomText
            });
        }
        Self::ALL.into_iter().find(|kind| kind.role() == role)
    }
}

/// One field a requester asks for. The name is public.
#[derive(Clone, Copy, Debug)]
pub struct RequestedField<'a> {
    pub name: &'a str,
    pub kind: FieldKind,
    pub required: bool,
}

pub struct RequestInput<'a> {
    /// Becomes the fulfilling item's public label.
    pub label: &'a str,
    /// One line: why the requester asks.
    pub reason: &'a str,
    pub requester: Id,
    pub recipient: Id,
    pub workspace: Option<Id>,
    /// In the order the form shows them.
    pub fields: &'a [RequestedField<'a>],
    pub created_at: IntervalValue,
}

/// Facts declaring one request, and its intrinsic id. The creation time is in
/// the identity, so asking again is a new request.
pub fn declare(destination: CollectionHandle, input: RequestInput<'_>) -> Result<(Id, Fragment)> {
    validate_shape(input.label, input.reason, input.fields)?;
    point_value("request creation time", input.created_at)?;
    let mut fields = Fragment::empty();
    for (ordinal, field) in input.fields.iter().enumerate() {
        fields += entity! {
            metadata::name: field.name.to_owned(),
            field_role: field.kind.role(),
            field_ordinal: ordinal as u64,
            field_required: field.required,
            field_concealed: field.kind.concealed(),
        };
    }
    let request = entity! {
        metadata::tag: KIND_REQUEST,
        metadata::name: input.label.to_owned(),
        metadata::created_at: input.created_at,
        request_reason: input.reason.to_owned(),
        request_requester: input.requester,
        request_recipient: input.recipient,
        request_destination: destination,
        request_workspace?: input.workspace,
        request_field*: fields,
    };
    let id = request
        .root()
        .ok_or_else(|| anyhow!("request has no root entity"))?;
    Ok((id, request))
}

/// The checks `declare` makes on what a caller typed, without any storage:
/// a label, a one-line reason, at least one field and every field named.
pub fn validate_shape(label: &str, reason: &str, fields: &[RequestedField<'_>]) -> Result<()> {
    validate_name("request label", label)?;
    validate_line("request reason", reason)?;
    if fields.is_empty() {
        bail!("a request asks for at least one field");
    }
    for field in fields {
        validate_name("requested field name", field.name)?;
    }
    Ok(())
}

fn validate_line(field: &str, value: &str) -> Result<()> {
    validate_name(field, value)?;
    if value.contains('\n') {
        bail!("{field} is one line");
    }
    Ok(())
}

/// Public metadata of one request. Text stays a handle until displayed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RequestRow {
    pub id: Id,
    pub label: TextHandle,
    pub reason: TextHandle,
    pub requester: Id,
    pub recipient: Id,
    pub created_at: IntervalValue,
    pub destination: CollectionHandle,
}

/// One requested field, public facts only.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FieldRow {
    pub id: Id,
    pub name: TextHandle,
    pub role: Id,
    pub ordinal: u64,
    pub required: bool,
    pub concealed: bool,
}

impl FieldRow {
    pub fn kind(&self) -> Option<FieldKind> {
        FieldKind::of(self.role, self.concealed)
    }
}

/// Every request row in these facts, optionally for one recipient.
pub fn requests<P: TriblePattern>(facts: &P, recipient: Option<Id>) -> Vec<RequestRow> {
    find!((id: Id, label: TextHandle, reason: TextHandle, requester: Id, to: Id,
            created_at: IntervalValue, destination: CollectionHandle),
        pattern!(facts, [{ ?id @ metadata::tag: KIND_REQUEST, metadata::name: ?label,
            metadata::created_at: ?created_at, request_reason: ?reason,
            request_requester: ?requester, request_recipient: ?to,
            request_destination: ?destination }]))
    .filter(|row| recipient.map_or(true, |recipient| row.4 == recipient))
    .map(
        |(id, label, reason, requester, recipient, created_at, destination)| RequestRow {
            id,
            label,
            reason,
            requester,
            recipient,
            created_at,
            destination,
        },
    )
    .collect()
}

/// The requested fields of one request, in their public order. A field whose
/// ordinal or flags are missing is not a field a form can show.
pub fn fields<P: TriblePattern>(facts: &P, request: Id) -> Vec<FieldRow> {
    let mut rows: Vec<FieldRow> = find!((field: Id, name: TextHandle, role: Id, ordinal: u64,
        required: bool, concealed: bool),
    pattern!(facts, [
        { request @ request_field: ?field },
        { ?field @ metadata::name: ?name, field_role: ?role, field_ordinal: ?ordinal,
            field_required: ?required, field_concealed: ?concealed },
    ]))
    .map(|(id, name, role, ordinal, required, concealed)| FieldRow {
        id,
        name,
        role,
        ordinal,
        required,
        concealed,
    })
    .collect();
    rows.sort_by_key(|row| (row.ordinal, row.id));
    rows
}

/// Item versions saved to fulfil one request.
pub fn fulfilments<P: TriblePattern>(facts: &P, request: Id) -> Vec<Id> {
    let mut items: Vec<Id> = find!(item: Id, pattern!(facts, [
        { ?item @ metadata::tag: KIND_ITEM_VERSION, fulfils_request: request }
    ]))
    .collect();
    items.sort();
    items.dedup();
    items
}

pub fn declined<P: TriblePattern>(facts: &P, request: Id) -> bool {
    exists!(pattern!(facts, [
        { metadata::tag: KIND_REQUEST_DECLINE, declines_request: request }
    ]))
}

/// Requests in this collection for this recipient with neither a fulfilment
/// nor a decline. A dismissed request is still pending.
pub fn pending<P: TriblePattern>(
    facts: &P,
    collection: CollectionHandle,
    recipient: Id,
) -> Vec<RequestRow> {
    let mut rows: Vec<_> = requests(facts, Some(recipient))
        .into_iter()
        .filter(|row| row.destination == collection)
        .filter(|row| fulfilments(facts, row.id).is_empty() && !declined(facts, row.id))
        .collect();
    rows.sort_by_key(|row| row.id);
    rows.dedup_by_key(|row| row.id);
    rows
}

/// A durable decline: intrinsic, so declining twice is one decline.
pub fn decline_fragment(request: Id, by: Option<Id>) -> Fragment {
    entity! {
        metadata::tag: KIND_REQUEST_DECLINE,
        declines_request: request,
        decided_by?: by,
    }
}

/// A value the person entered for one requested field, by its field id.
pub struct ProvidedValue<'a> {
    pub field: Id,
    pub value: &'a str,
}

/// A field the person added before saving. It belongs to the item only.
pub struct AddedField<'a> {
    pub name: &'a str,
    pub kind: FieldKind,
    pub value: &'a str,
}

/// Check the request still stands for this destination and lay out the item
/// fields: requested fields in public order, then added ones.
pub(crate) fn layout<'a, P: TriblePattern, R: BlobStoreGet>(
    facts: &P,
    reader: &R,
    collection: CollectionHandle,
    request: Id,
    workspace: Option<Id>,
    expected_fields: &[Id],
    values: &'a [ProvidedValue<'a>],
    added: &'a [AddedField<'a>],
    names: &'a mut Vec<String>,
) -> Result<(String, Vec<LaidOutField<'a>>)> {
    let rows: Vec<_> = requests(facts, None)
        .into_iter()
        .filter(|row| row.id == request)
        .collect();
    let Some(row) = rows.first() else {
        bail!("request {request:X} is not in this collection's view");
    };
    if rows.iter().any(|row| row.destination != collection) {
        bail!("request {request:X} names another destination than this collection");
    }
    if declined(facts, request) {
        bail!("request {request:X} was declined");
    }
    // A request that names no workspace (an older declaration) may be saved
    // anywhere its destination is; one that names any other workspace than
    // the selected one is refused.
    let named: std::collections::BTreeSet<Id> = find!(
        named: Id,
        pattern!(facts, [{ request @ request_workspace: ?named }])
    )
    .collect();
    if named.iter().any(|named| Some(*named) != workspace) {
        bail!("request {request:X} names another workspace than the selected one");
    }
    let labels: std::collections::BTreeSet<_> = rows.iter().map(|row| row.label).collect();
    if labels.len() != 1 {
        bail!(
            "request {request:X} has {} labels; refusing to choose one",
            labels.len()
        );
    }
    let reasons: std::collections::BTreeSet<_> = rows.iter().map(|row| row.reason).collect();
    if reasons.len() != 1 {
        bail!(
            "request {request:X} has {} reasons; refusing to choose one",
            reasons.len()
        );
    }
    let label = read_text(reader, row.label)?;
    let requested = fields(facts, request);
    // Field ids are intrinsic: equal ids in equal order mean the same names,
    // kinds, flags and order the form showed, unless facts were added to an
    // id since, which shows up as more rows than ids.
    let current: Vec<Id> = requested.iter().map(|field| field.id).collect();
    if current != expected_fields {
        bail!("request {request:X} no longer has the fields the form showed");
    }
    let mut seen = std::collections::BTreeSet::new();
    for value in values {
        if !requested.iter().any(|field| field.id == value.field) {
            bail!("field {:X} is not requested by {request:X}", value.field);
        }
        if !seen.insert(value.field) {
            bail!("field {:X} has more than one value", value.field);
        }
    }
    names.clear();
    for field in &requested {
        names.push(read_text(reader, field.name)?);
    }
    let names: &'a Vec<String> = names;
    for field in added {
        validate_name("added field name", field.name)?;
        if !matches!(field.kind, FieldKind::CustomText | FieldKind::CustomSecret) {
            bail!("an added field is custom-text or custom-secret");
        }
        if field.value.is_empty() {
            bail!("added field {:?} has no value", field.name);
        }
    }
    let mut laid = Vec::new();
    let mut ordinal = 0u64;
    for (index, field) in requested.iter().enumerate() {
        let value = values
            .iter()
            .find(|value| value.field == field.id)
            .map(|value| value.value)
            .filter(|value| !value.is_empty());
        let Some(value) = value else {
            if field.required {
                bail!("required field {:?} has no value", names[index]);
            }
            continue;
        };
        laid.push(LaidOutField {
            field: FieldInput {
                role: field.role,
                label: Some(names[index].as_str()),
                value: FieldValue::Text(value),
            },
            ordinal,
            concealed: field.concealed,
        });
        ordinal += 1;
    }
    for field in added {
        laid.push(LaidOutField {
            field: FieldInput {
                role: field.kind.role(),
                label: Some(field.name),
                value: FieldValue::Text(field.value),
            },
            ordinal,
            concealed: field.kind.concealed(),
        });
        ordinal += 1;
    }
    if laid.is_empty() {
        bail!("nothing to save");
    }
    Ok((label, laid))
}

/// The fulfils fact, added to the commit that publishes the item.
pub(crate) fn fulfils_fragment(item: Id, request: Id, by: Option<Id>) -> Fragment {
    entity! { ExclusiveId::force_ref(&item) @ fulfils_request: request, decided_by?: by }
}

#[cfg(test)]
#[path = "request_tests.rs"]
mod tests;
