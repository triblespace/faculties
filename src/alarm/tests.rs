use ed25519_dalek::SigningKey;
use triblespace::core::blob::encodings::UnknownBlob;
use triblespace::core::collection::{CollectionRead, CollectionStore, CollectionStoreExt};
use triblespace::core::repo::memoryrepo::MemoryRepo;
use triblespace::core::repo::{BlobStoreGet, BlobStoreList, BlobStorePut, SnapshotSource};
use triblespace::core::trible::TribleSet;
use triblespace::macros::id_hex;

use super::guards::{decide, Decision, HOUR, THE_CHECK};
use super::ladder::{next_action, Capabilities, Due, Next};
use super::*;
use crate::schemas::alarm::*;

const JP: Id = id_hex!("10101010101010101010101010101010");
const CC: Id = id_hex!("11111111111111111111111111111111");
const ASTRA: Id = id_hex!("12121212121212121212121212121212");
/// 2026-11-11 in TAI nanoseconds, roughly; only differences matter.
const T0: i128 = 1_978_000_000 * SECOND;

fn id(byte: u8) -> Id {
    Id::new([byte; 16]).unwrap()
}

fn raise(what: &str) -> Raise {
    Raise {
        raiser: CC,
        for_person: JP,
        class: CLASS_DATA_LOSS,
        host: "sky".to_owned(),
        raised_at: T0,
        what: what.to_owned(),
        decays: "the APFS snapshot cycles out at 04:00".to_owned(),
        evidence: "self.pile is 19 KB, was 6.1 GB at 01:00".to_owned(),
        incident: None,
        test: false,
    }
}

fn ack(alarm: Id, at: i128) -> (Fragment, Id) {
    ack_fragment(&Ack {
        alarm,
        by: JP,
        via: VIA_CLI,
        at,
        discord_message: None,
        note: None,
    })
    .unwrap()
}

fn resolve(alarm: Id, at: i128, false_alarm: bool) -> (Fragment, Id) {
    resolve_fragment(&Resolve {
        alarm,
        by: CC,
        at,
        reason: "restored from the snapshot".to_owned(),
        false_alarm,
    })
    .unwrap()
}

fn step(alarm: Id, rung: Id, started: i128) -> (Fragment, Id) {
    step_fragment(&Step {
        alarm,
        rung,
        host: "sky".to_owned(),
        started,
        finished: started + SECOND,
        outcome: Outcome::Delivered,
        discord_message: None,
        discord_message_id: None,
        say_request: None,
    })
    .unwrap()
}

// ---- step 2: constructors and readers ---------------------------------------

#[test]
fn an_exact_alarm_retry_converges_on_one_entity() {
    let (first, first_id) = raise_fragment(&raise("pile truncated")).unwrap();
    let (second, second_id) = raise_fragment(&raise("pile truncated")).unwrap();
    assert_eq!(first, second);
    assert_eq!(first_id, second_id);
    let mut union = first.facts().clone();
    union += second.facts().clone();
    let rows = list(&union);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].alarm, first_id);
    assert_eq!(rows[0].raised, T0);
    assert_eq!(rows[0].classes, vec![CLASS_DATA_LOSS]);
    assert_eq!(rows[0].raisers, vec![CC]);
    assert_eq!(rows[0].what, vec![text_handle("pile truncated")]);
    assert!(rows[0].open && !rows[0].test);
    // A different text is a different alarm.
    assert_ne!(raise_fragment(&raise("other")).unwrap().1, first_id);
}

#[test]
fn an_alarm_ack_closes_it_and_so_does_a_resolve() {
    let (raised, alarm) = raise_fragment(&raise("pile truncated")).unwrap();
    assert!(is_open(raised.facts(), alarm));
    let mut acked = raised.facts().clone();
    acked += ack(alarm, T0 + MINUTE).0.facts().clone();
    assert!(!is_open(&acked, alarm));
    assert!(!list(&acked)[0].open);
    assert_eq!(closed_at(&acked, alarm), Some(T0 + MINUTE));
    let mut resolved = raised.facts().clone();
    resolved += resolve(alarm, T0 + 2 * MINUTE, false).0.facts().clone();
    assert!(!is_open(&resolved, alarm));
    // An ack about another alarm closes nothing here.
    let mut elsewhere = raised.facts().clone();
    elsewhere += ack(id(0x77), T0).0.facts().clone();
    assert!(is_open(&elsewhere, alarm));
}

#[test]
fn the_union_of_an_acked_alarm_pile_and_a_stepped_one_is_closed_with_the_step() {
    let (raised, alarm) = raise_fragment(&raise("pile truncated")).unwrap();
    let mut a = raised.facts().clone();
    a += ack(alarm, T0 + 4 * MINUTE).0.facts().clone();
    let mut b = raised.facts().clone();
    let (stepped, step_id) = step(alarm, RUNG_MAC_SOUND, T0 + 6 * MINUTE);
    b += stepped.facts().clone();
    assert!(is_open(&b, alarm));
    let mut union = a.clone();
    union += b.clone();
    assert!(!is_open(&union, alarm));
    let rows = steps(&union, alarm);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].step, step_id);
    assert_eq!(rows[0].rung, RUNG_MAC_SOUND);
    assert_eq!(rows[0].started, T0 + 6 * MINUTE);
    assert!(rows[0].delivered && !rows[0].failed);
    // The other order gives the same answer.
    let mut other = b;
    other += a;
    assert!(!is_open(&other, alarm));
}

#[test]
fn an_unknown_fact_about_an_alarm_is_ignored() {
    let (raised, alarm) = raise_fragment(&raise("pile truncated")).unwrap();
    let before = list(raised.facts());
    let future = Attribute::<inlineencodings::GenId>::named("alarm_test_future_attribute");
    let unknown_kind = id(0x99);
    let mut facts = raised.facts().clone();
    // An extra fact on the raise itself, of an attribute this build lacks.
    facts += entity! { ExclusiveId::force_ref(&alarm) @ future: id(0x42) }.into_facts();
    // A record of a kind this build does not know, about the alarm.
    facts += entity! {
        metadata::tag: &unknown_kind,
        alarm::of: alarm,
        metadata::created_at: point_at(T0).unwrap(),
    }
    .into_facts();
    // A step carrying an extra tag and an extra fact.
    let (stepped, step_id) = step(alarm, RUNG_COLONY, T0);
    facts += stepped.facts().clone();
    facts += entity! { ExclusiveId::force_ref(&step_id) @
        metadata::tag: &unknown_kind,
        future: id(0x43),
    }
    .into_facts();
    assert!(is_open(&facts, alarm));
    let after = list(&facts);
    assert_eq!(after.len(), 1);
    assert_eq!(after[0].what, before[0].what);
    assert_eq!(after[0].raised, before[0].raised);
    assert_eq!(after[0].open, before[0].open);
    let rows = steps(&facts, alarm);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].step, step_id);
}

#[test]
fn an_alarm_raise_missing_optional_fields_still_lists() {
    let (raised, alarm) = raise_fragment(&raise("pile truncated")).unwrap();
    let rows = list(raised.facts());
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].alarm, alarm);
    assert!(rows[0].incident.is_empty());
    let facts = raised.facts();
    assert!(!exists!(
        pattern!(facts, [{ alarm @ alarm::incident: _?incident }])
    ));
    // A bare record with only its kind and time, as an older or foreign
    // writer might leave it, still lists.
    let bare = entity! {
        metadata::tag: &KIND_ALARM,
        metadata::created_at: point_at(T0 + SECOND).unwrap(),
    };
    let bare_id = bare.root().unwrap();
    let rows = list(bare.facts());
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].alarm, bare_id);
    assert!(rows[0].classes.is_empty() && rows[0].what.is_empty() && rows[0].open);
}

/// A commit can arrive before its member blob (knowledge db1046cc, instance 4):
/// it is left out and counted, never an error. Raw arrival alone stays
/// pending; explicit host upkeep makes the newly arrived input readable.
#[test]
fn alarm_raw_arrival_stays_pending_until_host_upkeep() {
    let signer = SigningKey::from_bytes(&[7; 32]);
    let mut source = MemoryRepo::for_host(signer.verifying_key());
    let root = crate::collection_names::open(&mut source, DEFAULT_SCOPE_ID, signer.verifying_key())
        .unwrap();
    let (_, rank9) = crate::storage::attach_fact_indexes(&mut source, root).unwrap();
    let (first, first_id) = raise_fragment(&raise("pile truncated")).unwrap();
    let mut late = raise("host hung");
    late.class = CLASS_HUNG_HOST;
    let (second, second_id) = raise_fragment(&late).unwrap();
    source.commit(root, &signer, first).unwrap();
    let in_flight = source.commit(root, &signer, second).unwrap().data();
    let full = source.snapshot().unwrap();

    let mut local = MemoryRepo::for_host(signer.verifying_key());
    let mut withheld = None;
    for blob in full.blobs() {
        let handle = blob.unwrap().handle;
        if handle.raw == in_flight.raw {
            withheld = Some(handle);
        } else {
            local
                .put::<UnknownBlob, _>(full.get::<anybytes::Bytes, _>(handle).unwrap())
                .unwrap();
        }
    }
    let withheld = withheld.expect("the in-flight payload is a blob of the source");
    for record in full.records().unwrap() {
        local.insert(record.unwrap()).unwrap();
    }
    let observed = observe(&local.snapshot().unwrap(), rank9)
        .expect("a commit whose bytes are in flight must not fail the read");
    assert_eq!(
        observed.unread, 2,
        "neither raw foundation has a stored attachment"
    );
    assert!(list(&observed.facts).is_empty());
    let before = local.snapshot().unwrap().records().unwrap().count();
    let _ = observe(&local.snapshot().unwrap(), rank9).unwrap();
    assert_eq!(
        local.snapshot().unwrap().records().unwrap().count(),
        before,
        "passive Alarm observation must not build or publish"
    );

    // This mirrors the explicit upkeep in normal Alarm.state/list callers.
    crate::storage::carry_facts(&mut local, root, &signer);
    let observed = observe(&local.snapshot().unwrap(), rank9).unwrap();
    assert_eq!(observed.unread, 1);
    let rows = list(&observed.facts);
    assert_eq!(
        rows.iter().map(|row| row.alarm).collect::<Vec<_>>(),
        vec![first_id]
    );

    // The bytes arrive, but the next ordinary read still names the gap.
    local
        .put::<UnknownBlob, _>(full.get::<anybytes::Bytes, _>(withheld).unwrap())
        .unwrap();
    let observed = observe(&local.snapshot().unwrap(), rank9).unwrap();
    assert_eq!(observed.unread, 1);
    assert_eq!(
        list(&observed.facts)
            .iter()
            .map(|row| row.alarm)
            .collect::<Vec<_>>(),
        vec![first_id]
    );
    crate::storage::carry_facts(&mut local, root, &signer);
    let observed = observe(&local.snapshot().unwrap(), rank9).unwrap();
    assert_eq!(observed.unread, 0);
    let mut seen: Vec<Id> = list(&observed.facts).iter().map(|row| row.alarm).collect();
    seen.sort();
    let mut expected = vec![first_id, second_id];
    expected.sort();
    assert_eq!(seen, expected);
}

#[test]
fn the_alarm_writers_refuse_what_is_not_a_record() {
    let mut unknown = raise("x");
    unknown.class = id(0x55);
    assert!(raise_fragment(&unknown).is_err());
    let mut blank = raise("x");
    blank.decays = "  ".to_owned();
    assert!(raise_fragment(&blank).is_err());
    let mut empty_incident = raise("x");
    empty_incident.incident = Some(String::new());
    assert!(raise_fragment(&empty_incident).is_err());
    assert!(ack_fragment(&Ack {
        alarm: id(1),
        by: JP,
        via: id(0x56),
        at: T0,
        discord_message: None,
        note: None,
    })
    .is_err());
    assert!(step_fragment(&Step {
        alarm: id(1),
        rung: id(0x57),
        host: "sky".to_owned(),
        started: T0,
        finished: T0,
        outcome: Outcome::Delivered,
        discord_message: None,
        discord_message_id: None,
        say_request: None,
    })
    .is_err());
    assert!(class_id("Data-Loss").is_ok());
    assert!(class_id("unsure").is_err());
}

#[test]
fn a_failed_alarm_step_reads_back_as_failed() {
    let (raised, alarm) = raise_fragment(&raise("pile truncated")).unwrap();
    let (failed, _) = step_fragment(&Step {
        alarm,
        rung: RUNG_HUE_ALERT,
        host: "stars".to_owned(),
        started: T0,
        finished: T0 + SECOND,
        outcome: Outcome::Failed("unreachable from stars".to_owned()),
        discord_message: None,
        discord_message_id: None,
        say_request: None,
    })
    .unwrap();
    let mut facts = raised.facts().clone();
    facts += failed.facts().clone();
    let rows = steps(&facts, alarm);
    assert_eq!(rows.len(), 1);
    assert!(rows[0].failed && !rows[0].delivered);
}

// ---- step 3: the ladder ------------------------------------------------------

fn row(rung: Id, started_min: i128) -> StepRow {
    StepRow {
        step: id(0x30),
        rung,
        started: T0 + started_min,
        delivered: true,
        failed: false,
    }
}

fn run(rungs: &[(Id, i128)]) -> Next {
    Next::Run(
        rungs
            .iter()
            .map(|(rung, at)| Due {
                rung: *rung,
                at: *at,
            })
            .collect(),
    )
}

fn r0_steps() -> Vec<StepRow> {
    vec![row(RUNG_COLONY, 0), row(RUNG_DISCORD_MENTION, 0)]
}

fn through_r1() -> Vec<StepRow> {
    let mut steps = r0_steps();
    steps.extend([
        row(RUNG_DISCORD_MENTION, 3 * MINUTE),
        row(RUNG_DISCORD_VOICE, 3 * MINUTE),
        row(RUNG_MAC_NOTIFY, 3 * MINUTE),
    ]);
    steps
}

/// Every rung due before the stop, stepped at its last occurrence.
fn everything_before_stop() -> Vec<StepRow> {
    let mut steps = through_r1();
    steps.extend([
        row(RUNG_MAC_SOUND, 58 * MINUTE),
        row(RUNG_REACHY_SHOUT, 58 * MINUTE),
        row(RUNG_HUE_ALERT, 58 * MINUTE),
        row(RUNG_DISCORD_MENTION, 53 * MINUTE),
    ]);
    steps
}

#[test]
fn the_alarm_ladder_follows_its_table_on_a_fake_clock() {
    let voice = Capabilities {
        unreachable: vec![],
        jp_in_voice: true,
    };
    let no_voice = Capabilities::default();
    let no_hue = Capabilities {
        unreachable: vec![RUNG_HUE_ALERT],
        jp_in_voice: true,
    };
    let sec = SECOND;
    let min = MINUTE;
    let mut final_steps = everything_before_stop();
    final_steps.extend([
        row(RUNG_FINAL_DISCORD, 60 * MINUTE),
        row(RUNG_FINAL_COLONY, 60 * MINUTE),
    ]);
    let mut hue_failed = through_r1();
    hue_failed.extend([
        row(RUNG_MAC_SOUND, 6 * MINUTE),
        row(RUNG_REACHY_SHOUT, 6 * MINUTE),
        StepRow {
            failed: true,
            delivered: false,
            ..row(RUNG_HUE_ALERT, 10 * MINUTE)
        },
    ]);
    let failed_mention = vec![
        row(RUNG_COLONY, 0),
        StepRow {
            failed: true,
            delivered: false,
            ..row(RUNG_DISCORD_MENTION, 0)
        },
    ];
    #[rustfmt::skip]
    let table: Vec<(&str, i128, Vec<StepRow>, bool, bool, &Capabilities, Next)> = vec![
        ("t=0 runs R0", 0, vec![], true, false, &voice,
            run(&[(RUNG_COLONY, 0), (RUNG_DISCORD_MENTION, 0)])),
        ("t=2:59 waits for R1", 2 * min + 59 * sec, r0_steps(), true, false, &voice,
            Next::Wait(T0 + 3 * min)),
        ("t=3:00 runs R1", 3 * min, r0_steps(), true, false, &voice,
            run(&[(RUNG_DISCORD_MENTION, 3 * min), (RUNG_DISCORD_VOICE, 3 * min), (RUNG_MAC_NOTIFY, 3 * min)])),
        ("R1 without JP in voice skips the voice rung", 3 * min, r0_steps(), true, false, &no_voice,
            run(&[(RUNG_DISCORD_MENTION, 3 * min), (RUNG_MAC_NOTIFY, 3 * min)])),
        ("a rung already stepped is not repeated", 3 * min + 30 * sec, through_r1(), true, false, &voice,
            Next::Wait(T0 + 6 * min)),
        ("a failed step covers its occurrence", min, failed_mention, true, false, &voice,
            Next::Wait(T0 + 3 * min)),
        ("t=6 runs R2", 6 * min, through_r1(), true, false, &voice,
            run(&[(RUNG_MAC_SOUND, 6 * min), (RUNG_REACHY_SHOUT, 6 * min)])),
        ("an unreachable rung is returned once", 10 * min, through_r1(), true, false, &no_hue,
            run(&[(RUNG_MAC_SOUND, 6 * min), (RUNG_REACHY_SHOUT, 6 * min), (RUNG_HUE_ALERT, 10 * min)])),
        ("then never again", 13 * min, hue_failed, true, false, &no_hue,
            run(&[(RUNG_DISCORD_MENTION, 13 * min), (RUNG_MAC_SOUND, 13 * min), (RUNG_REACHY_SHOUT, 13 * min)])),
        ("a follower down for 20 min runs each overdue rung once", 20 * min, r0_steps(), true, false, &no_voice,
            run(&[(RUNG_DISCORD_MENTION, 13 * min), (RUNG_MAC_NOTIFY, 3 * min), (RUNG_MAC_SOUND, 19 * min), (RUNG_REACHY_SHOUT, 19 * min), (RUNG_HUE_ALERT, 19 * min)])),
        ("closed stops at once", 7 * min, through_r1(), false, false, &voice,
            Next::Stop),
        ("a test runs R0", 0, vec![], true, true, &voice,
            run(&[(RUNG_COLONY, 0), (RUNG_DISCORD_MENTION, 0)])),
        ("a test stops after R0", 3 * min, r0_steps(), true, true, &voice,
            Next::Stop),
        ("t>60 sends the final line and sounds nothing", 61 * min, through_r1(), true, false, &voice,
            run(&[(RUNG_FINAL_DISCORD, 60 * min), (RUNG_FINAL_COLONY, 60 * min)])),
        ("before the stop it waits for the next repeat", 58 * min + sec, everything_before_stop(), true, false, &voice,
            Next::Wait(T0 + 60 * min)),
        ("after the final line, nothing", 62 * min, final_steps, true, false, &voice,
            Next::Stop),
    ];
    let mut wrong = Vec::new();
    for (case, now, steps, open, is_test, capabilities, expected) in table {
        let got = next_action(T0, T0 + now, &steps, open, is_test, capabilities);
        if got != expected {
            wrong.push(format!("{case}: got {got:?}, expected {expected:?}"));
        }
    }
    assert!(
        wrong.is_empty(),
        "ladder cases wrong:\n{}",
        wrong.join("\n")
    );
}

#[test]
fn the_alarm_ladder_stops_sounding_at_sixty_minutes() {
    let schedule = ladder::schedule();
    for (at, rung) in &schedule {
        if *at >= ladder::STOP_SOUNDING {
            assert!(ladder::FINAL.contains(rung), "{rung:x} at {at}");
        } else {
            assert!(!ladder::FINAL.contains(rung));
        }
    }
    assert!(schedule.windows(2).all(|pair| pair[0].0 <= pair[1].0));
}

// ---- step 4: guards ------------------------------------------------------------

fn with(fragments: &[&Fragment]) -> TribleSet {
    let mut facts = TribleSet::new();
    for fragment in fragments {
        facts += fragment.facts().clone();
    }
    facts
}

#[test]
fn an_alarm_raise_without_decays_or_with_an_unknown_class_is_refused() {
    let empty = TribleSet::new();
    let mut no_decay = raise("pile truncated");
    no_decay.decays = String::new();
    match decide(&empty, &no_decay, false, T0) {
        Decision::Refuse(why) => {
            assert!(why.contains("decays"), "{why}");
            assert!(why.contains(THE_CHECK), "{why}");
        }
        other => panic!("{other:?}"),
    }
    let mut no_evidence = raise("pile truncated");
    no_evidence.evidence = " ".to_owned();
    assert!(matches!(
        decide(&empty, &no_evidence, false, T0),
        Decision::Refuse(_)
    ));
    let mut unknown = raise("pile truncated");
    unknown.class = id(0x55);
    assert!(matches!(
        decide(&empty, &unknown, false, T0),
        Decision::Refuse(_)
    ));
    // Even a test must say what decays.
    no_decay.test = true;
    assert!(matches!(
        decide(&empty, &no_decay, false, T0),
        Decision::Refuse(_)
    ));
    assert_eq!(
        decide(&empty, &raise("pile truncated"), false, T0),
        Decision::Raise
    );
}

#[test]
fn a_second_alarm_raise_within_thirty_minutes_is_refused() {
    let (first, alarm) = raise_fragment(&raise("pile truncated")).unwrap();
    let (closed, _) = resolve(alarm, T0 + MINUTE, false);
    let facts = with(&[&first, &closed]);
    let mut second = raise("host hung");
    second.class = CLASS_HUNG_HOST;
    second.raised_at = T0 + 20 * MINUTE;
    match decide(&facts, &second, false, T0 + 20 * MINUTE) {
        Decision::Refuse(why) => assert!(why.contains(&format!("{alarm:x}")), "{why}"),
        other => panic!("{other:?}"),
    }
    // Another raiser is not limited by CC's raise.
    second.raiser = ASTRA;
    assert_eq!(
        decide(&facts, &second, false, T0 + 20 * MINUTE),
        Decision::Raise
    );
    // Nor is CC after 30 min.
    second.raiser = CC;
    assert_eq!(
        decide(&facts, &second, false, T0 + 31 * MINUTE),
        Decision::Raise
    );
    // A test raise is never limited.
    second.test = true;
    assert_eq!(
        decide(&facts, &second, false, T0 + 20 * MINUTE),
        Decision::Raise
    );
}

#[test]
fn the_same_alarm_incident_or_text_becomes_a_note() {
    let mut first = raise("pile truncated");
    first.incident = Some("pile-truncation:sky:self.pile".to_owned());
    let (raised, alarm) = raise_fragment(&first).unwrap();
    let mut again = raise("self.pile is 19 KB");
    again.raiser = ASTRA;
    again.incident = Some("pile-truncation:sky:self.pile".to_owned());
    let open = with(&[&raised]);
    assert!(matches!(
        decide(&open, &again, false, T0 + 2 * HOUR),
        Decision::Note { on, .. } if on == alarm
    ));
    // Closed five hours ago: still the same incident.
    let (closed, _) = resolve(alarm, T0 + HOUR, false);
    let closed = with(&[&raised, &closed]);
    assert!(matches!(
        decide(&closed, &again, false, T0 + 6 * HOUR),
        Decision::Note { on, .. } if on == alarm
    ));
    // Closed more than six hours ago: a new alarm.
    assert_eq!(
        decide(&closed, &again, false, T0 + 8 * HOUR),
        Decision::Raise
    );
    // Without an incident, the same text within 30 min, from anyone.
    let (plain, plain_id) = raise_fragment(&raise("pile truncated")).unwrap();
    let (plain_closed, _) = resolve(plain_id, T0 + MINUTE, false);
    let plain = with(&[&plain, &plain_closed]);
    let mut same_text = raise("  pile truncated ");
    same_text.raiser = ASTRA;
    assert!(matches!(
        decide(&plain, &same_text, false, T0 + 10 * MINUTE),
        Decision::Note { on, .. } if on == plain_id
    ));
    assert_eq!(
        decide(&plain, &same_text, false, T0 + 40 * MINUTE),
        Decision::Raise
    );
}

#[test]
fn an_alarm_raise_while_another_is_open_becomes_a_note() {
    let (raised, alarm) = raise_fragment(&raise("pile truncated")).unwrap();
    let facts = with(&[&raised]);
    let mut other = raise("sky is hung");
    other.raiser = ASTRA;
    other.class = CLASS_HUNG_HOST;
    let now = T0 + 2 * HOUR;
    assert!(matches!(
        decide(&facts, &other, false, now),
        Decision::Note { on, .. } if on == alarm
    ));
    // --separate with a different class starts a second ladder.
    assert_eq!(decide(&facts, &other, true, now), Decision::Raise);
    // --separate with the same class does not.
    other.class = CLASS_DATA_LOSS;
    assert!(matches!(
        decide(&facts, &other, true, now),
        Decision::Note { on, .. } if on == alarm
    ));
    // An open TEST alarm does not hold the ladder.
    let mut test = raise("drill");
    test.test = true;
    let (test, _) = raise_fragment(&test).unwrap();
    let tests_only = with(&[&test]);
    assert_eq!(decide(&tests_only, &other, false, now), Decision::Raise);
}

#[test]
fn a_false_alarm_halves_the_raisers_daily_alarm_allowance() {
    // CC raised one alarm at T0, resolved within the minute.
    let (first, alarm) = raise_fragment(&raise("pile truncated")).unwrap();
    let (honest, _) = resolve(alarm, T0 + MINUTE, false);
    let (false_alarm, _) = resolve(alarm, T0 + MINUTE, true);
    let mut second = raise("host hung");
    second.class = CLASS_HUNG_HOST;
    let now = T0 + 2 * HOUR;
    second.raised_at = now;
    let honest = with(&[&first, &honest]);
    assert_eq!(guards::daily_allowance(&honest, CC, now), 3);
    assert_eq!(decide(&honest, &second, false, now), Decision::Raise);
    let falsely = with(&[&first, &false_alarm]);
    assert_eq!(guards::false_alarms(&falsely, CC, now), 1);
    assert_eq!(guards::daily_allowance(&falsely, CC, now), 1);
    match decide(&falsely, &second, false, now) {
        Decision::Refuse(why) => assert!(why.contains("allowance is 1"), "{why}"),
        other => panic!("{other:?}"),
    }
    // It halves only the raiser's allowance, and only for seven days.
    assert_eq!(guards::daily_allowance(&falsely, ASTRA, now), 3);
    assert_eq!(
        guards::daily_allowance(&falsely, CC, T0 + 8 * guards::DAY),
        3
    );
}

#[test]
fn two_false_resolutions_of_one_alarm_halve_the_allowance_once() {
    // One false alarm, resolved as false twice: by different zooids, at
    // different times, for different reasons, so the two resolves are two
    // entities. It is still one false alarm, and it halves once.
    let (first, alarm) = raise_fragment(&raise("pile truncated")).unwrap();
    let (by_cc, _) = resolve(alarm, T0 + MINUTE, true);
    let (by_astra, _) = resolve_fragment(&Resolve {
        alarm,
        by: ASTRA,
        at: T0 + 2 * MINUTE,
        reason: "the pile was never truncated; df read the wrong mount".to_owned(),
        false_alarm: true,
    })
    .unwrap();
    let now = T0 + 2 * HOUR;
    let twice = with(&[&first, &by_cc, &by_astra]);
    assert_eq!(guards::false_alarms(&twice, CC, now), 1);
    assert_eq!(guards::daily_allowance(&twice, CC, now), 1);
}

#[test]
fn a_false_resolved_test_alarm_leaves_the_real_allowance_whole() {
    // A test raise spends no allowance, so resolving it as false does not
    // halve the raiser's allowance for real alarms either.
    let mut drill = raise("drill");
    drill.test = true;
    let (drill, alarm) = raise_fragment(&drill).unwrap();
    let (false_alarm, _) = resolve(alarm, T0 + MINUTE, true);
    let now = T0 + 2 * HOUR;
    let facts = with(&[&drill, &false_alarm]);
    assert_eq!(guards::false_alarms(&facts, CC, now), 0);
    assert_eq!(guards::daily_allowance(&facts, CC, now), 3);
    let mut real = raise("host hung");
    real.class = CLASS_HUNG_HOST;
    real.raised_at = now;
    assert_eq!(decide(&facts, &real, false, now), Decision::Raise);
}

#[test]
fn the_colony_raises_at_most_five_alarms_a_day() {
    let mut fragments = Vec::new();
    for (index, raiser) in [CC, ASTRA, id(0x13), id(0x14), id(0x15)]
        .into_iter()
        .enumerate()
    {
        let mut draft = raise(&format!("incident {index}"));
        draft.raiser = raiser;
        draft.raised_at = T0 + index as i128 * HOUR;
        let (raised, alarm) = raise_fragment(&draft).unwrap();
        let (closed, _) = resolve(alarm, draft.raised_at + MINUTE, false);
        fragments.push(raised);
        fragments.push(closed);
    }
    let facts = with(&fragments.iter().collect::<Vec<_>>());
    let mut sixth = raise("incident 6");
    sixth.raiser = id(0x16);
    match decide(&facts, &sixth, false, T0 + 10 * HOUR) {
        Decision::Refuse(why) => assert!(why.contains("limit is 5"), "{why}"),
        other => panic!("{other:?}"),
    }
    assert_eq!(
        decide(&facts, &sixth, false, T0 + 25 * HOUR),
        Decision::Raise
    );
}
