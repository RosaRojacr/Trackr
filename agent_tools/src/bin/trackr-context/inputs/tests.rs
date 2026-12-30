use clap::Parser;
use herdr_trackr::inspection::owner::{
    LiveContext, LiveScope, OwnerDocument, OwnerKey, RequestInputs, RequestObservation,
};
use serde_json::json;
use uuid::Uuid;

use super::{super::Arguments, target::Selection};

#[test]
fn exactly_one_owner_and_a_guard_for_each_body_or_change() {
    let parses = |args: &[&str]| Arguments::try_parse_from(["trackr-context", "inputs"].into_iter()
        .chain(args.iter().copied())).is_ok();
    let id = "eea704fc-ecb1-4559-8649-cfe1e6d2ee19";
    assert!(parses(&["--self", "list"]));
    assert!(parses(&["--managed", id, "--project-id", id, "--session-id", "s", "list"]));
    assert!(parses(&["--native", "pane", "--occupancy-id", id, "list"]));
    assert!(!parses(&["--native", "pane", "list"]));
    assert!(!parses(&["--self", "--managed", id, "list"]));
    assert!(!parses(&["list"]));
    for action in ["show", "remove", "restore", "exclude"] {
        assert!(!parses(&["--self", action, "row"]));
        assert!(parses(&["--self", action, "row", "--guard", "guard"]));
    }
    let replace = ["--self", "replace", "row", "--guard", "guard"];
    assert!(!parses(&replace));
    assert!(parses(&[&replace[..], &["--file", "-"]].concat()));
    assert!(parses(&[&replace[..], &["--image", "/pic"]].concat()));
    assert!(!parses(&[&replace[..], &["--file", "-", "--image", "/pic"]].concat()));
}

fn selection() -> Selection {
    let scope = LiveScope { session_id: "s".into(), epoch: Uuid::new_v4() };
    let mut live = LiveContext::from_projection("s".into(), "stamp".into(), Default::default(), vec![], vec![], vec![]);
    live.request_inputs = Some(serde_json::from_value(json!({"revision":"future:1", "rows":[
        {"id":"a","category":"system","label":"same","kind":"text","effect":"original","text":"sensitive"},
        {"id":"b","category":"system","label":"same","kind":"text","effect":"original","text":"sensitive"},
        {"id":"c","category":"system","label":"protected","kind":"invariant","effect":"protected","reason":"fixed"}
    ]})).unwrap());
    Selection {
        origin: "http://127.0.0.1:8000".into(), project: Uuid::new_v4(),
        owner: OwnerKey::Managed { agent_id: Uuid::new_v4() }, scope: scope.clone(),
        document: OwnerDocument { live_scope: Some(scope), live: Some(live), connected: Some(true), ..Default::default() },
    }
}

#[test]
fn future_request_guards_bind_the_exact_source_and_scope_not_unrelated_turns() {
    let mut selected = selection();
    let guard = |s: &Selection| s.rows().unwrap()[0].guard(s).unwrap();
    let original = guard(&selected);
    {
        let rows = selected.rows().unwrap();
        assert_eq!(rows.len(), 3); // two editable inputs and note:add, no protected or journal targets
        assert_ne!(original, rows[1].guard(&selected).unwrap());
        assert!(!rows[0].describe(&selected).unwrap().to_string().contains("sensitive"));
        assert_eq!(rows[0].show().unwrap()["text"], "sensitive");
    }
    let inputs = selected.document.live.as_mut().unwrap().request_inputs.as_mut().unwrap();
    inputs.revision = "future:2".into();
    inputs.rows.pop();
    assert_eq!(original, guard(&selected));
    selected.document.live.as_mut().unwrap().request_inputs.as_mut().unwrap().rows[0].text = Some("modified".into());
    assert_ne!(original, guard(&selected));
    let changed = guard(&selected);
    selected.scope.epoch = Uuid::new_v4();
    assert_ne!(changed, guard(&selected));
}

#[test]
fn receipt_only_and_readonly_projections_cannot_supply_inputs() {
    let mut selected = selection();
    selected.document.live.as_mut().unwrap().stamp = "read:stamp".into();
    assert_eq!(selected.rows().unwrap().len(), 1);
    let request_inputs: RequestInputs = selected.document.live.take().unwrap().request_inputs.unwrap();
    selected.document.request_observation = Some(RequestObservation { session_id: "s".into(), request_inputs });
    assert_eq!(selected.rows().unwrap()[0].id, "note:add");
    assert_eq!(selected.rows().unwrap().len(), 1);
}
