use super::*;
use herdr_trackr::inspection::{ContextCategory, ContextEntry, owner::LoadedSnapshot};

fn inspector() -> Inspector {
    Inspector::roster(Owner::Managed(Uuid::from_u128(1), Uuid::from_u128(2)), "Selected".into(), "")
}

fn scoped(epoch: u128) -> OwnerDocument {
    OwnerDocument {
        connected: Some(true),
        live_scope: Some(LiveScope { epoch: Uuid::from_u128(epoch), session_id: "session".into() }),
        ..Default::default()
    }
}

fn sample(epoch: u128, stamp: &str, body: Option<&str>) -> OwnerDocument {
    let mut snapshot = LoadedSnapshot::default();
    if let Some(body) = body {
        snapshot.categories.push(ContextCategory { id: "instructions".into(), estimate: None });
        snapshot.entries.push(ContextEntry {
            category: "instructions".into(), label: "Loaded".into(), raw: Some(body.into()),
            timestamp_ms: None, estimate: None, tool: None, truncated: false,
        });
    }
    OwnerDocument {
        live: Some(LiveContext::from_projection("session".into(), stamp.into(), snapshot, vec![], vec![], vec![])),
        ..scoped(epoch)
    }
}

// Drive the same receiver, selection and projection transfer used by the roster's C view.
fn receive(view: &mut Inspector, result: anyhow::Result<OwnerDocument>) {
    let (tx, reply) = mpsc::sync_channel(1);
    view.owner_panel.as_mut().unwrap().pending = Some(Pending { reply, write: false });
    tx.send(result).unwrap();
    view.load(&[], None);
}

#[test]
fn opening_during_a_request_shows_the_first_disclosed_idle_body_not_the_old_index() {
    let mut view = inspector();
    let mut busy = scoped(3);
    busy.request_observation = Some(serde_json::from_value(serde_json::json!({
        "session_id":"session", "request_inputs":{
            "revision":"in-flight", "rows":[{"id":"text", "kind":"text", "category":"messages",
                "label":"Request", "effect":"original", "text":"in-flight only"}],
            "receipt":{"id":"receipt", "sha256":"a".repeat(64), "bindings":[{"row":"text", "path":"/messages/0/content"}]}
        }
    })).unwrap());
    receive(&mut view, Ok(busy));
    assert!(view.observation_index());
    let mut idle = sample(3, "idle", Some("loaded body"));
    let snapshot = &mut idle.live.as_mut().unwrap().snapshot;
    snapshot.categories.push(ContextCategory { id: "reasoning".into(), estimate: None });
    snapshot.entries.insert(0, ContextEntry {
        category: "reasoning".into(), label: "Withheld".into(), raw: None,
        timestamp_ms: None, estimate: None, tool: None, truncated: false,
    });
    receive(&mut view, Ok(idle));
    assert_eq!(view.copy_text(false), "loaded body");
    assert!(!view.entries[0].available);
    assert!(view.entries.iter().all(|e| e.text != "in-flight only"));
}

#[test]
fn a_cold_miss_or_empty_projection_does_not_pin_an_empty_reader_to_a_stamp() {
    let mut view = inspector();
    receive(&mut view, Ok(scoped(3)));
    let panel = view.owner_panel.as_ref().unwrap();
    assert!(panel.refresh_at.unwrap() < Instant::now() + SAMPLE_INTERVAL / 2);
    assert!(view.runtime.sampled_at_ms.is_none() && view.entries.is_empty());
    receive(&mut view, Ok(sample(3, "same", None)));
    assert!(matches!(view.owner_panel.as_ref().unwrap().next_read(), Operation::Read));
    receive(&mut view, Ok(sample(3, "same", Some("now disclosed"))));
    assert_eq!(view.copy_text(false), "now disclosed");
    assert!(matches!(view.owner_panel.as_ref().unwrap().next_read(), Operation::ReadSince { .. }));
    // A newly attested empty body is not the same as a transient busy response.
    receive(&mut view, Ok(sample(3, "cleared", None)));
    assert!(view.entries.is_empty() && view.copy_text(false).is_empty());
}

#[test]
fn failed_conditional_read_recovers_with_an_authorized_full_read_and_clears_failure_feedback() {
    let mut view = inspector();
    receive(&mut view, Ok(sample(3, "before", Some("previous"))));
    receive(&mut view, Err(OwnerFailure::Unavailable.into()));
    let panel = view.owner_panel.as_ref().unwrap();
    assert!(matches!(panel.next_read(), Operation::Read));
    assert!(panel.locked() && !panel.feedback().is_empty());
    assert_eq!(view.copy_text(false), "previous");
    receive(&mut view, Ok(sample(3, "after", Some("current"))));
    let panel = view.owner_panel.as_ref().unwrap();
    assert!(panel.feedback().is_empty() && !panel.locked());
    assert!(matches!(panel.next_read(), Operation::ReadSince { stamp, .. } if stamp == "after"));
    assert_eq!(view.copy_text(false), "current");
}

#[test]
fn only_exact_scope_busy_retains_bytes_and_denial_drops_the_cursor() {
    for unavailable in [Ok(scoped(4)), Ok(OwnerDocument::default()), Err(OwnerFailure::Denied.into())] {
        let mut view = inspector();
        receive(&mut view, Ok(sample(3, "before", Some("private"))));
        receive(&mut view, Ok(scoped(3)));
        assert_eq!(view.copy_text(false), "private");
        assert!(view.owner_panel.as_ref().unwrap().locked());
        receive(&mut view, unavailable);
        assert!(view.entries.is_empty() && view.runtime.sampled_at_ms.is_none() && view.runtime.owner_epoch.is_none());
        assert!(matches!(view.owner_panel.as_ref().unwrap().next_read(), Operation::Read));
    }
}
