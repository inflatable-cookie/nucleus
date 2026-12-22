use nucleus_core::QuestionDelivery;
use nucleus_store::{
    Store, StoreError, TellDelivery, TellDispatch, TellRows, TellState, TellSubmission,
};

use super::fixture_storage;

fn submit(
    store: &mut Store,
    key: &str,
    sender: &str,
    text: &str,
    at: i64,
    reply: Option<(&str, &str)>,
) -> Result<TellDelivery, StoreError> {
    let submission = TellSubmission {
        key,
        sender,
        direct: reply.map(|(thread, _)| thread),
        reply_to: reply.map(|(_, handle)| handle),
        from_project: sender,
        text,
        recorded_at: at,
        no_live_planners: &[],
    };
    store
        .record_tell(&submission, &[("target-project".into(), key.into())])
        .map(|mut rows| rows.remove(0))
}

fn deliver(store: &mut Store, id: &str, recipient: &str, now: i64) -> String {
    let handle = format!("handle-{id}");
    store
        .settle_tells(
            TellRows::Receipt(id),
            TellDispatch::Send {
                notice: QuestionDelivery {
                    thread: recipient.into(),
                    command: id.into(),
                    payload: String::new(),
                    last_send_at_ms: None,
                },
                handle: handle.clone(),
            },
            now,
        )
        .unwrap();
    let row = store.tell_batch(id).unwrap().remove(0);
    assert!(matches!(row.state, TellState::InFlight(_)));
    assert_eq!(row.retry_at, Some(now + 5_000));
    store
        .settle_tells(
            TellRows::Receipt(id),
            TellDispatch::Advance(TellState::Delivered {
                at_ms: now,
                thread: recipient.into(),
            }),
            now,
        )
        .unwrap();
    assert!(store.tell_batch(id).unwrap()[0].retry_at.is_none());
    handle
}

#[test]
fn thirty_distinct_messages_to_one_project_and_thread_are_admitted_and_delivered() {
    let home = tempfile::tempdir().unwrap();
    let mut store = Store::open(&fixture_storage(home.path())).unwrap();
    for index in 0..30 {
        let sender = ["alpha", "beta", "gamma"][index % 3];
        let id = format!("message-{index}");
        let topic = char::from((b'a'..=b'j').nth(index / 3).unwrap());
        let text = format!("Please check topic {topic} for {sender}");
        let now = 100 + i64::try_from(index).unwrap() * 1_000;
        let row = submit(&mut store, &id, sender, &text, now, None).unwrap();
        assert_eq!(row.id, id);
        assert_eq!(row.retry_at, Some(now));
        deliver(&mut store, &id, "recipient", now);
    }
    assert!(store.next_tell().unwrap().is_none());
}

fn exchange(
    store: &mut Store,
    first_handle: String,
    steps: std::ops::Range<u8>,
    start: i64,
    spacing: i64,
) -> String {
    let mut handle = first_handle;
    for step in steps {
        let (sender, recipient) = if step % 2 == 0 {
            ("beta", "alpha")
        } else {
            ("alpha", "beta")
        };
        let at = start + i64::from(step + 1) * spacing;
        let id = format!("reply-{step}");
        let text = format!("Next topic is {}", char::from(b'a' + step));
        let row = submit(store, &id, sender, &text, at, Some((recipient, &handle))).unwrap();
        assert_eq!(row.id, id);
        handle = deliver(store, &id, recipient, at);
    }
    handle
}

#[test]
fn ninth_fast_reply_is_refused_until_the_gap_exceeds_two_minutes() {
    let home = tempfile::tempdir().unwrap();
    let storage = fixture_storage(home.path());
    let mut store = Store::open(&storage).unwrap();
    submit(&mut store, "opening", "alpha", "Opening", 100, None).unwrap();
    let first = deliver(&mut store, "opening", "beta", 100);
    let handle = exchange(&mut store, first, 0..8, 100, 120_000);
    drop(store);
    let mut store = Store::open(&storage).unwrap();
    let reply = |store: &mut Store, at| {
        submit(
            store,
            "ninth",
            "beta",
            "One more topic",
            at,
            Some(("alpha", &handle)),
        )
    };
    assert!(matches!(
        reply(&mut store, 100 + 9 * 120_000),
        Err(StoreError::TellReplyLoop(thread)) if thread == "alpha"
    ));
    assert!(!store.has_tell_request("ninth").unwrap());
    assert_eq!(reply(&mut store, 101 + 9 * 120_000).unwrap().id, "ninth");
}

#[test]
fn slow_replies_do_not_form_a_loop() {
    let home = tempfile::tempdir().unwrap();
    let mut store = Store::open(&fixture_storage(home.path())).unwrap();
    submit(&mut store, "opening", "alpha", "Opening", 100, None).unwrap();
    let first = deliver(&mut store, "opening", "beta", 100);
    exchange(&mut store, first, 0..12, 100, 120_001);
}

#[test]
fn a_delay_between_sends_breaks_an_otherwise_fast_exchange() {
    let home = tempfile::tempdir().unwrap();
    let mut store = Store::open(&fixture_storage(home.path())).unwrap();
    submit(&mut store, "opening", "alpha", "Opening", 100, None).unwrap();
    let first = deliver(&mut store, "opening", "beta", 100);
    let handle = exchange(&mut store, first, 0..7, 100, 1_000);
    submit(
        &mut store,
        "delayed",
        "alpha",
        "Reply submitted promptly",
        8_100,
        Some(("beta", &handle)),
    )
    .unwrap();
    let handle = deliver(&mut store, "delayed", "beta", 127_101);
    assert_eq!(
        submit(
            &mut store,
            "ninth",
            "beta",
            "Reply after delivery",
            128_101,
            Some(("alpha", &handle)),
        )
        .unwrap()
        .id,
        "ninth"
    );
}

#[test]
fn a_third_thread_or_operator_notice_breaks_a_fast_exchange() {
    for sender in ["gamma", "Nucleus"] {
        let home = tempfile::tempdir().unwrap();
        let mut store = Store::open(&fixture_storage(home.path())).unwrap();
        submit(&mut store, "opening", "alpha", "Opening", 100, None).unwrap();
        let first = deliver(&mut store, "opening", "beta", 100);
        let handle = exchange(&mut store, first, 0..7, 100, 1_000);
        // The interruption arrives after the seventh reply, in the same clock tick.
        if sender == "Nucleus" {
            store
                .queue_internal_tell(
                    "target-project",
                    &TellSubmission {
                        key: "interruption",
                        sender,
                        direct: Some("alpha"),
                        reply_to: None,
                        from_project: "target-project",
                        text: "An operator answered a decision.",
                        recorded_at: 7_100,
                        no_live_planners: &[],
                    },
                )
                .unwrap();
        } else {
            submit(
                &mut store,
                "interruption",
                sender,
                "Separate discussion",
                7_100,
                None,
            )
            .unwrap();
        }
        deliver(&mut store, "interruption", "alpha", 7_100);
        exchange(&mut store, handle, 7..13, 100, 1_000);
    }
}

#[test]
fn messages_differing_only_in_a_number_are_both_delivered() {
    let home = tempfile::tempdir().unwrap();
    let mut store = Store::open(&fixture_storage(home.path())).unwrap();
    for (key, text, at) in [
        ("task-a", "#2161 has merged", 100),
        ("task-b", "#2162 has merged", 200),
        ("pr-a", "PR 1468 needs review", 300),
        ("pr-b", "PR 1469 needs review", 400),
        ("version-a", "v0.9.10 installed", 500),
        ("version-b", "v0.9.11 installed", 600),
    ] {
        assert_eq!(
            submit(&mut store, key, "alpha", text, at, None).unwrap().id,
            key
        );
    }
}

#[test]
fn near_duplicate_text_returns_the_original_receipt_within_the_hour() {
    let home = tempfile::tempdir().unwrap();
    let mut store = Store::open(&fixture_storage(home.path())).unwrap();
    let original = "Review task t-111aaa222bbb333ccc444ddd555eee66, build 14.";
    let similar = "REVIEW  Task t-999bbb222fff333aaa444ddd555abc66,\n\tbuild 14.";
    let different = "Review the migration for build 14.";
    assert_eq!(
        submit(&mut store, "original", "alpha", original, 100, None)
            .unwrap()
            .id,
        "original"
    );
    assert_eq!(
        submit(&mut store, "similar", "alpha", similar, 200, None)
            .unwrap()
            .id,
        "original"
    );
    assert_eq!(store.tell_batch("similar").unwrap()[0].text, original);
    // Only the original is queued when the repeat is submitted.
    deliver(&mut store, "original", "recipient", 200);
    assert!(store.next_tell().unwrap().is_none());
    assert_eq!(
        submit(&mut store, "different", "alpha", different, 300, None)
            .unwrap()
            .id,
        "different"
    );
    assert_eq!(
        submit(&mut store, "other-sender", "beta", similar, 400, None)
            .unwrap()
            .id,
        "other-sender"
    );
    assert_eq!(
        submit(&mut store, "later", "alpha", similar, 3_600_100, None)
            .unwrap()
            .id,
        "later"
    );
}
