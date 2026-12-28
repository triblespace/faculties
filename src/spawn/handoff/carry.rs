//! Agy clips long checkpoints in transcript_full.jsonl. For this one shape
//! check the structured user requests in the original conversation, read-only.
//! Never infer delivery from a summary, a matching ID, or a missing suffix.
use super::*;
use prost::Message;
use rusqlite::{Connection, OpenFlags};

const HEADER: &str = "# User Requests\nThe following were user requests from the truncated conversation in chronological order:\n";
const TAIL: &str = " bytes>\n\nNOTE: The output was truncated because it was too long. Use a more targeted query or a smaller range to get the information you need.";
const CLIP: &str = "\n<truncated ";

// Agy step_payload. Only the exact request fields are evidence.
#[derive(Message)]
struct Step {
    #[prost(message, optional, tag = "19")]
    user: Option<User>,
    #[prost(message, optional, tag = "30")]
    checkpoint: Option<Checkpoint>,
}
#[derive(Message)]
struct User {
    #[prost(string, tag = "2")]
    text: String,
}
#[derive(Message)]
struct Checkpoint {
    #[prost(message, repeated, tag = "30")]
    requests: Vec<Request>,
    #[prost(string, tag = "5")]
    summary: String,
}
#[derive(Message)]
struct Request {
    #[prost(string, tag = "1")]
    text: String,
}

pub(super) fn verified(
    home: &FsPath,
    conversation: &str,
    index: u64,
    content: &str,
    text: &str,
    nonce: &str,
) -> Option<()> {
    if !super::super::agy::plain_id(conversation) {
        return None;
    }
    let (shown, missing) = content.rsplit_once(CLIP)?;
    if shown.len() + "# Resuming from a compaction\n".len() != 48 * 1024 {
        return None;
    }
    let missing: usize = missing.strip_suffix(TAIL)?.parse().ok()?;
    let (_, prefix) = shown.split_once(HEADER)?;
    if prefix.is_empty() || missing == 0 {
        return None;
    }
    let db = home
        .join(".gemini/antigravity-cli/conversations")
        .join(format!("{conversation}.db"));
    let con = Connection::open_with_flags(db, OpenFlags::SQLITE_OPEN_READ_ONLY).ok()?;
    // One statement pins the same snapshot for ingress and checkpoint.
    let (input, checkpoint): (Vec<u8>, Vec<u8>) = con
        .query_row(
            "SELECT a.step_payload, b.step_payload FROM steps a JOIN steps b ON b.idx=a.idx+1
         WHERE a.idx=?1 AND a.step_type=14 AND b.step_type=23
           AND a.status=3 AND b.status=3 AND a.step_format=0 AND b.step_format=0",
            [index],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .ok()?;
    let input = Step::decode(input.as_slice()).ok()?;
    let ck = Step::decode(checkpoint.as_slice()).ok()?;
    if input.checkpoint.is_some() || ck.user.is_some() || input.user?.text != text {
        return None;
    }
    let ck = ck.checkpoint?;
    if ck.requests.last()?.text != text
        || !ck.summary.starts_with("<summary>")
        || ck.summary.contains(nonce)
    {
        return None;
    }
    use std::fmt::Write as _;
    let mut list = String::new();
    for (i, request) in ck.requests.iter().enumerate() {
        if i != 0 {
            list.push('\n');
        }
        write!(list, "{}. {}", i + 1, request.text).ok()?;
    }
    // Only the visible request prefix must match. Never reconstruct the
    // clipped export or assume the length of the provider's closing trailer.
    (list.starts_with(prefix)
        && list.len() > prefix.len()
        && list.len() - prefix.len() + ck.summary.len() <= missing
        && list.matches(nonce).count() == 1)
        .then_some(())
}

#[cfg(test)]
pub(super) fn fixture(
    home: &FsPath,
    conversation: &str,
    input: &str,
    requests: &[&str],
    summary: &str,
) {
    let dir = home.join(".gemini/antigravity-cli/conversations");
    std::fs::create_dir_all(&dir).unwrap();
    let db = Connection::open(dir.join(format!("{conversation}.db"))).unwrap();
    db.execute_batch("CREATE TABLE IF NOT EXISTS steps(idx INTEGER PRIMARY KEY, step_type INTEGER, status INTEGER, step_format INTEGER, step_payload BLOB)").unwrap();
    let a = Step {
        user: Some(User {
            text: input.to_owned(),
        }),
        checkpoint: None,
    };
    let b = Step {
        user: None,
        checkpoint: Some(Checkpoint {
            summary: summary.into(),
            requests: requests
                .iter()
                .map(|text| Request {
                    text: text.to_string(),
                })
                .collect(),
        }),
    };
    db.execute(
        "INSERT OR REPLACE INTO steps VALUES (1,14,3,0,?1),(2,23,3,0,?2)",
        [a.encode_to_vec(), b.encode_to_vec()],
    )
    .unwrap();
}
