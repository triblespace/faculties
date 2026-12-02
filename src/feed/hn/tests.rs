//! The HN mapping on stored API responses (fetched 2 Dec 2026), one per type.

use super::*;

fn fixture(name: &str) -> &'static [u8] {
    match name {
        "story" => include_bytes!("../../../tests/fixtures/hn/story.json"),
        "comment" => include_bytes!("../../../tests/fixtures/hn/comment.json"),
        "ask" => include_bytes!("../../../tests/fixtures/hn/ask.json"),
        "job" => include_bytes!("../../../tests/fixtures/hn/job.json"),
        "poll" => include_bytes!("../../../tests/fixtures/hn/poll.json"),
        "pollopt" => include_bytes!("../../../tests/fixtures/hn/pollopt.json"),
        "deleted" => include_bytes!("../../../tests/fixtures/hn/deleted.json"),
        "dead" => include_bytes!("../../../tests/fixtures/hn/dead.json"),
        "null" => include_bytes!("../../../tests/fixtures/hn/null.json"),
        other => panic!("no fixture {other}"),
    }
}

fn item(name: &str, id: u64) -> (MappedItem, Option<u64>, Option<u64>) {
    match parse_item(id, fixture(name)).unwrap() {
        Answer::Item {
            item,
            score,
            descendants,
        } => (item, score, descendants),
        Answer::Null => panic!("{name} parsed as null"),
    }
}

#[test]
fn a_story_maps_title_url_author_and_time_and_keeps_counters_apart() {
    let (story, score, descendants) = item("story", 8863);
    assert_eq!(story.external_id, "8863");
    assert_eq!(story.item_type.as_deref(), Some("story"));
    assert_eq!(story.author.as_deref(), Some("dhouston"));
    assert_eq!(story.created_unix, Some(1175714200));
    assert_eq!(
        story.title.as_deref(),
        Some("My YC app: Dropbox - Throw away your USB drive")
    );
    assert_eq!(
        story.url.as_deref(),
        Some("http://www.getdropbox.com/u/2/screencast.html")
    );
    assert_eq!(story.parent, None);
    assert_eq!((score, descendants), (Some(104), Some(71)));
}

#[test]
fn a_comment_names_its_parent_and_its_html_becomes_paragraphs() {
    let (comment, score, _) = item("comment", 2921983);
    assert_eq!(comment.parent.as_deref(), Some("2921506"));
    assert_eq!(score, None);
    assert_eq!(
        comment.content.as_deref(),
        Some("Aw shucks, guys ... you make me blush with your compliments.\n\nTell you what, Ill make a deal: I'll keep writing if you keep reading. K?")
    );
}

#[test]
fn ask_job_poll_and_pollopt_map_their_own_shapes() {
    let (ask, _, _) = item("ask", 121003);
    assert_eq!(ask.item_type.as_deref(), Some("story"));
    assert!(ask
        .content
        .as_deref()
        .unwrap()
        .starts_with("or HN: the Next Iteration\n\nI get the impression"));
    let (job, _, _) = item("job", 192327);
    assert_eq!(job.item_type.as_deref(), Some("job"));
    assert!(job.content.as_deref().unwrap().contains("Responsibilities"));
    let (poll, _, _) = item("poll", 126809);
    assert_eq!(poll.item_type.as_deref(), Some("poll"));
    assert_eq!(poll.parts, ["126810", "126811", "126812"]);
    let (pollopt, score, _) = item("pollopt", 160705);
    // A pollopt's poll is its parent: the entry boundary it sits under.
    assert_eq!(pollopt.parent.as_deref(), Some("160704"));
    assert_eq!(score, Some(335));
    assert_eq!(
        pollopt.content.as_deref(),
        Some("Yes, ban them; I'm tired of seeing Valleywag stories on News.YC.")
    );
}

#[test]
fn deleted_and_dead_are_flags_and_a_deleted_item_has_no_author() {
    let (deleted, _, _) = item("deleted", 40000006);
    assert!(deleted.deleted && !deleted.dead);
    assert_eq!(deleted.author, None);
    assert_eq!(deleted.parent.as_deref(), Some("39999000"));
    let (dead, score, _) = item("dead", 40000015);
    assert!(dead.dead && !dead.deleted);
    assert_eq!(dead.author.as_deref(), Some("JattMannu"));
    assert_eq!(score, Some(1));
}

#[test]
fn null_is_an_answer_and_garbage_or_another_id_is_a_failure() {
    assert_eq!(
        parse_item(999999999, fixture("null")).unwrap(),
        Answer::Null
    );
    assert!(parse_item(1, b"<html>rate limited</html>").is_err());
    assert!(parse_item(1, b"[1,2]").is_err());
    assert!(parse_item(8864, fixture("story")).is_err());
}

#[test]
fn html_to_text_keeps_code_links_and_entities() {
    assert_eq!(
        html_to_text("a<p>b &amp; c<p><pre><code>  let x = 1;\n  y\n</code></pre>after"),
        "a\n\nb & c\n\n  let x = 1;\n  y\nafter"
    );
    assert_eq!(
        html_to_text(
            "see <a href=\"https:&#x2F;&#x2F;example.com&#x2F;x\" rel=\"nofollow\">https:&#x2F;&#x2F;example.com&#x2F;...</a> ok"
        ),
        "see https://example.com/x ok"
    );
    assert_eq!(
        html_to_text("<i>it</i> 1 &lt; 2 &#39;q&#39; &bogus; a"),
        "it 1 < 2 'q' &bogus; a"
    );
}

#[test]
fn a_negative_counter_is_no_count_and_not_a_failure() {
    let body = br#"{"id":1013544,"type":"story","by":"a","descendants":-1,"score":3,"time":1,"title":"t"}"#;
    match parse_item(1013544, body).unwrap() {
        Answer::Item {
            score, descendants, ..
        } => assert_eq!((score, descendants), (Some(3), None)),
        Answer::Null => panic!("an item"),
    }
    assert!(parse_item(1, br#"{"id":1,"score":"many"}"#).is_err());
}

#[test]
fn maxitem_and_updates_parse() {
    assert_eq!(parse_maxitem(b"50727373").unwrap(), 50727373);
    assert_eq!(
        parse_updates(br#"{"items":[3,1,2],"profiles":["pg"]}"#).unwrap(),
        [3, 1, 2]
    );
}

/// A tiny HTTP server answering each request from `respond`, for the client.
fn serve(respond: impl Fn(&str) -> (u16, String) + Send + Sync + 'static) -> String {
    use std::io::{BufRead, BufReader, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let respond = std::sync::Arc::new(respond);
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let respond = respond.clone();
            std::thread::spawn(move || {
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut first = String::new();
                if reader.read_line(&mut first).is_err() {
                    return;
                }
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                        break;
                    }
                }
                let path = first.split_whitespace().nth(1).unwrap_or("").to_owned();
                let (status, body) = respond(&path);
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status} X\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
            });
        }
    });
    format!("http://{address}/v0")
}

#[test]
fn the_client_retries_and_tells_a_failure_from_a_null() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let tries = std::sync::Arc::new(AtomicUsize::new(0));
    let counter = tries.clone();
    let unparsable = std::sync::Arc::new(AtomicUsize::new(0));
    let parsed = unparsable.clone();
    let base = serve(move |path| match path {
        "/v0/item/1.json" => (200, "null".to_owned()),
        "/v0/item/2.json" => {
            // Fails once, then answers.
            if counter.fetch_add(1, Ordering::SeqCst) == 0 {
                (503, "busy".to_owned())
            } else {
                (
                    200,
                    r#"{"id":2,"type":"comment","by":"a","parent":1,"text":"hi","time":1}"#
                        .to_owned(),
                )
            }
        }
        "/v0/item/4.json" => {
            parsed.fetch_add(1, Ordering::SeqCst);
            (200, "<html>not json</html>".to_owned())
        }
        _ => (500, "down".to_owned()),
    });
    let client = Client::new(&base).unwrap();
    assert!(matches!(
        client.item(1, 1),
        Fetched::Answered {
            answer: Answer::Null,
            ..
        }
    ));
    assert!(matches!(
        client.item(2, 2),
        Fetched::Answered {
            answer: Answer::Item { .. },
            ..
        }
    ));
    assert_eq!(tries.load(Ordering::SeqCst), 2);
    assert!(matches!(client.item(3, 2), Fetched::Failed(_)));
    // A body that does not parse is not asked again.
    assert!(matches!(client.item(4, 3), Fetched::Failed(_)));
    assert_eq!(unparsable.load(Ordering::SeqCst), 1);
}

#[test]
fn the_api_base_is_the_official_firebase_endpoint() {
    assert_eq!(API_BASE, "https://hacker-news.firebaseio.com/v0");
}
