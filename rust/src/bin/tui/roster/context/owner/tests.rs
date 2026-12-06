use super::*;
use herdr_trackr::inspection::{ContextCategory, ContextEntry, ContextWindow, owner::{LiveScope, LoadedSnapshot}};

fn managed(id: u128) -> Owner { Owner::Managed(Uuid::from_u128(11), Uuid::from_u128(id)) }
fn doc() -> OwnerDocument {
    OwnerDocument { revision: 6, notes: vec![Note { id: Uuid::from_u128(9), text: "same".into() }],
        origins: vec![OwnerOrigin { session_id: "branch-A".into(), origin_id: "first".into(), text: "same".into() },
            OwnerOrigin { session_id: "branch-B".into(), origin_id: "first".into(), text: "same".into() }],
        exclusions: vec![Exclusion { session_id: "branch-C".into(), origin_id: "second".into() }],
        connected: Some(true), applied_revision: Some(3), ..OwnerDocument::default() }
}
fn live_doc(stamp: &str, text: &str) -> OwnerDocument {
    let entries = if text.is_empty() { vec![] } else {
        vec![LiveEntry { id: "context_notes".into(), label: "Context notes".into(), text: text.into() }]
    };
    let snapshot = LoadedSnapshot {
        window: Some(ContextWindow { capacity: Some(12345), used: Some(300), threshold: None, reserve: None, free: None, headroom: None }),
        categories: vec![ContextCategory { id: "instructions".into(), estimate: Some(7) },
            ContextCategory { id: "builtin".into(), estimate: None }],
        entries: vec![ContextEntry { category: "instructions".into(), label: "Loaded instructions".into(),
            raw: Some("Loaded from selected root".into()), estimate: Some(7), timestamp_ms: None, tool: None, truncated: false }],
    };
    let edit_guards = entries.iter().map(|e| e.id.as_str()).chain(["add"]).map(|id|
        herdr_trackr::inspection::owner::EditGuard { id: id.into(), fence: "active-notebook".into(), category_stamp: text.into() }).collect();
    OwnerDocument { live: Some(LiveContext { session_id: "session-A".into(), stamp: stamp.into(), entries, snapshot, edit_guards }),
        live_scope: Some(LiveScope { session_id: "session-A".into(), epoch: Uuid::from_u128(123) }), ..doc() }
}
fn key(code: KeyCode) -> KeyEvent { KeyEvent::new(code, KeyModifiers::NONE) }

#[test]
fn preset_requests_use_the_dialogs_exact_bound_root_without_policy_or_snapshot_data() {
    let mut panel = Panel::new(&managed(1), "private");
    assert!(panel.pin_preset().is_none());
    panel.finish(Ok(live_doc("v1", "secret notes")), false);
    let guard = panel.pin_preset().unwrap();
    let envelope = panel.preset_envelope(&guard, PresetCommand::Save("Alpha".into())).unwrap();
    assert_eq!(envelope.project_id, Uuid::from_u128(11));
    assert_eq!(envelope.owner, OwnerKey::Managed { agent_id: Uuid::from_u128(1) });
    assert!(envelope.expected_revision.is_none());
    assert!(matches!(envelope.action, Operation::SavePreset { name, session_id, stamp }
        if name == "Alpha" && session_id == "session-A" && stamp == "v1"));

    let rejects = |p: &Panel| assert!(p.preset_envelope(&guard, PresetCommand::Load("Alpha".into())).is_err());
    let mut other = Panel::new(&managed(2), "private");
    other.finish(Ok(live_doc("v1", "different agent")), false);
    rejects(&other);
    panel.finish(Ok(live_doc("v2", "newer")), false);
    rejects(&panel);
    let mut restarted = live_doc("v1", "reused identifiers");
    restarted.live_scope.as_mut().unwrap().epoch = Uuid::from_u128(456);
    panel.finish(Ok(restarted), false);
    rejects(&panel);
    panel.stale = true;
    assert!(panel.pin_preset().is_none());
    panel.finish(Ok(live_doc("", "no stamp")), false);
    assert!(panel.pin_preset().is_none());
    panel.api.clear();
    panel.finish(Ok(live_doc("v1", "no private reader")), false);
    assert!(panel.pin_preset().is_none());
}

#[test]
fn preset_footer_navigation_matches_pointer_geometry_and_save_is_modal() {
    use InspectorAction::{CopyRaw, LoadPreset, SavePreset};
    for (width, height) in [(160, 46), (64, 18)] {
        let mut i = Inspector::roster(managed(1), "Alpha".into(), "private");
        i.owner_panel.as_mut().unwrap().finish(Ok(live_doc("v1", "notebook")), false);
        i.load(&[], None);
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(width, height)).unwrap();
        let mut scene = Scene::default();
        term.draw(|f| i.draw(f, &mut scene)).unwrap();
        let [save, load, raw] = [SavePreset, LoadPreset, CopyRaw].map(|a|
            i.hits.iter().find(|(_, hit)| *hit == Hit::Action(a)).expect("visible footer control").0);
        assert!(save.right() < load.x && load.right() < raw.x && save.y == raw.y);
        let mut clipboard = Clipboard::Memory(String::new());
        i.focus = CopyRaw.focus();
        i.key(key(KeyCode::Left), &mut clipboard);
        assert_eq!(i.focus, LoadPreset.focus());
        i.key(key(KeyCode::Left), &mut clipboard);
        assert_eq!(i.focus, SavePreset.focus());
        i.key(key(KeyCode::Enter), &mut clipboard);
        assert!(i.preset.is_some());
        term.draw(|f| i.draw_dialog(f, &mut scene)).unwrap();
        i.paste("design baseline");
        i.key(key(KeyCode::F(9)), &mut clipboard);
        assert!(i.page == Page::Live && i.preset.is_some());
        i.key(key(KeyCode::Esc), &mut clipboard);
        assert!(i.preset.is_none());
        i.owner_panel.as_mut().unwrap().stale = true;
        term.draw(|f| i.draw(f, &mut scene)).unwrap();
        assert!(!i.hits.iter().any(|(_, hit)| matches!(hit, Hit::Action(SavePreset | LoadPreset))));
        assert!(!matches!(i.hit_at(save.x, save.y), Some(Hit::Action(SavePreset))));
    }
}

#[test]
fn taskless_read_renders_saved_and_witnessed_revisions_separately() {
    let mut i = Inspector::roster(managed(1), "Alpha".into(), "");
    let p = i.owner_panel.as_mut().unwrap();
    assert!(p.due()); // Opening schedules an automatic read; no task or grant required.
    p.finish(Ok(live_doc("v1", "current notebook")), false);
    i.load(&[], None);
    assert!(i.task_id.is_none());
    assert_eq!(i.copy_text(false), "Loaded from selected root");
    assert!(i.category_rows[1].visible && i.category_rows[3].visible); // present without a count
    assert_eq!(i.usage.capacity(), Some(12345));
    let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(220, 48)).unwrap();
    terminal.draw(|f| i.draw(f, &mut Scene::default())).unwrap();
    let buf = terminal.backend().buffer();
    let screen: String = (0..buf.area.height).flat_map(|y| (0..buf.area.width).map(move |x| buf[(x,y)].symbol())).collect();
    for label in ["CONTEXT BREAKDOWN", "Live OMP context", "Instruction Files", "Built-in Tools", "Loaded from selected root"] {
        assert!(screen.contains(label), "{label}");
    }
    assert!(!screen.contains("current notebook") && !screen.contains("Policy note"));
    i.key(key(KeyCode::F(9)), &mut Clipboard::Memory(String::new()));
    terminal.draw(|f| i.draw(f, &mut Scene::default())).unwrap();
    let buf = terminal.backend().buffer();
    let screen: String = (0..buf.area.height).flat_map(|y| (0..buf.area.width).map(move |x| buf[(x,y)].symbol())).collect();
    for label in ["Policy revision", "Policy witnessed", "Live: Context notes", "current notebook", "Policy note", "Add live"] {
        assert!(screen.contains(label), "{label}");
    }
    let p = i.owner_panel.as_ref().unwrap();
    assert_eq!(p.revision(), Some(6)); assert_eq!(p.applied_revision(), Some(3));
    assert!(p.action_allowed(Action::Add));
}

#[test]
fn conflict_retains_unsaved_text_but_denial_clears_private_contents() {
    let mut p = Panel::new(&managed(1), ""); let mut c = Clipboard::Memory(String::new());
    p.finish(Ok(live_doc("v1", "original")), false);
    p.key(key(KeyCode::Char('n')), &mut c); p.paste("new note");
    assert!(!p.can_leave()); assert!(p.action_allowed(Action::Save));
    p.finish(Err(OwnerFailure::Conflict.into()), true);
    assert_eq!(p.editor.as_ref().unwrap().input.text, "new note");
    assert!(!p.action_allowed(Action::Save));
    assert_eq!(p.doc.as_ref().unwrap().notes[0].text, "same");
    p.key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL), &mut c);
    p.key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL), &mut c);
    assert_eq!(c.paste().unwrap(), "new note");
    p.finish(Err(OwnerFailure::Denied.into()), true);
    assert!(p.doc.is_none() && p.editor.is_none() && !p.action_allowed(Action::Add));
}

#[test]
fn duplicates_never_determine_which_session_or_note_to_change() {
    let mut p = Panel::new(&managed(1), ""); let mut c = Clipboard::Memory(String::new());
    p.finish(Ok(doc()), false);
    assert!(!p.action_allowed(Action::Edit) && !p.action_allowed(Action::Add));
    p.act(Action::Add); p.act(Action::Edit); p.paste("not a policy note");
    assert!(p.mode == Mode::Read && !p.action_allowed(Action::Save));
    assert_eq!(p.editor.as_ref().unwrap().input.text, "same");
    assert!(matches!(p.confirmed_change(Action::Remove), Some(Operation::Remove { id }) if id == Uuid::from_u128(9)));
    p.act(Action::Select(2)); p.key(key(KeyCode::Delete), &mut c);
    assert!(matches!(p.mode, Mode::ConfirmPolicy(Action::Remove)) && p.pending.is_none());
    assert!(matches!(p.confirmed_change(Action::Remove), Some(Operation::Exclude { session_id, origin_id }) if session_id == "branch-B" && origin_id == "first"));
    assert!(!p.action_allowed(Action::Select(1)));
    p.key(key(KeyCode::Esc), &mut c);
    p.act(Action::Select(3)); p.key(key(KeyCode::Char('u')), &mut c);
    assert!(matches!(p.confirmed_change(Action::Restore), Some(Operation::Restore { session_id, origin_id }) if session_id == "branch-C" && origin_id == "second"));
    assert!(matches!(p.mode, Mode::ConfirmPolicy(Action::Restore)));
    p.key(key(KeyCode::Esc), &mut c);
    let mut next = doc(); next.origins[0].origin_id.clear(); p.finish(Ok(next), false);
    p.act(Action::Select(1)); assert!(!p.action_allowed(Action::Remove) && !p.action_allowed(Action::Edit));
}

#[test]
fn n_edit_and_delete_capture_live_baselines_instead_of_policy_revision_or_row() {
    let mut p = Panel::new(&managed(1), ""); let mut c = Clipboard::Memory(String::new());
    p.finish(Ok(live_doc("v1", "old")), false);
    p.act(Action::Select(1)); // Select a legacy note first. N still appends to OMP, never policy.
    p.key(key(KeyCode::Char('n')), &mut c); p.paste("new");
    assert!(matches!(p.save_change(), Some(Operation::SaveLive { session_id, stamp, id: None, text: Some(text) })
        if session_id == "session-A" && stamp == "v1" && text == "new"));
    assert!(!p.message.contains("Applied"));
    p.finish(Ok(live_doc("v2", "old\n\nnew")), true);
    assert!(p.message.contains("Applied") && matches!(p.selected(), Some(Item::Live(_, e)) if e.id == "context_notes"));
    assert_eq!(p.editor.as_ref().unwrap().input.text, "old\n\nnew");

    p.key(key(KeyCode::Char('e')), &mut c);
    assert!(!p.action_allowed(Action::Save)); // Unchanged notebook.
    p.key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL), &mut c); p.paste("replacement");
    p.doc.as_mut().unwrap().live.as_mut().unwrap().stamp = "newer-sample".into();
    assert!(matches!(p.save_change(), Some(Operation::SaveLive { session_id, stamp, id: Some(id), text: Some(text) })
        if session_id == "session-A" && stamp == "v2" && id == "context_notes" && text == "replacement"));
    p.finish(Ok(live_doc("v3", "replacement")), true);
    p.key(key(KeyCode::Delete), &mut c);
    p.doc.as_mut().unwrap().live = None;
    assert!(p.action_allowed(Action::Confirm));
    assert!(matches!(p.confirmed_change(Action::Remove), Some(Operation::SaveLive { session_id, stamp, id: Some(id), text: None })
        if session_id == "session-A" && stamp == "v3" && id == "context_notes"));
    p.finish(Err(OwnerFailure::Unavailable.into()), true);
    assert!(!p.action_allowed(Action::Confirm)); // No retry or conversion to policy removal.
}

#[test]
fn add_follows_the_runtime_destination_not_a_policy_or_previous_live_row() {
    let mut p = Panel::new(&managed(1), "");
    p.finish(Ok(live_doc("v1", "old")), false);
    p.act(Action::Add); p.paste("new");
    let mut next = live_doc("v2", "old");
    next.live.as_mut().unwrap().entries.push(LiveEntry {
        id: "message_tip".into(), label: "Operator context message".into(), text: "new".into(),
    });
    p.finish(Ok(next), true);
    assert!(matches!(p.selected(), Some(Item::Live(_, e)) if e.id == "message_tip"));
}

#[test]
fn busy_lost_ack_and_unverified_readback_retain_draft_without_resending() {
    for response in [Err(OwnerFailure::Unavailable.into()), Err(OwnerFailure::Unknown.into()),
        Err(anyhow::anyhow!("interrupted")), Ok(doc()), Ok(live_doc("v1", "original"))] {
        let mut p = Panel::new(&managed(1), "");
        p.finish(Ok(live_doc("v1", "original")), false);
        p.act(Action::Add); p.paste("unsaved");
        p.finish(response, true);
        assert!(p.editing() && !p.action_allowed(Action::Save) && !p.due());
        assert!(!p.message.contains("Applied"));
        assert_eq!(p.editor.as_ref().unwrap().input.text, "unsaved");
        p.act(Action::Save); p.poll();
        assert!(p.pending.is_none() && p.action_allowed(Action::Cancel));
    }
}

#[test]
fn switching_drops_the_previous_reply_and_never_uses_legacy_occupancy() {
    let mut a = Inspector::roster(managed(1), "Same name".into(), "");
    let (tx,reply) = mpsc::sync_channel(1);
    a.owner_panel.as_mut().unwrap().pending = Some(Pending { reply, write: false });
    drop(a);
    let b = Inspector::roster(managed(2), "Same name".into(), "");
    assert!(tx.send(Ok(doc())).is_err() && b.owner_panel.as_ref().unwrap().doc.is_none());
    let mut native = NativeKey { project: Uuid::from_u128(2), endpoint: "test".into(), durable_id: Some(Uuid::from_u128(3)),
        workspace_id: "workspace".into(), server_incarnation: "instance".into(), agent_id: "pane".into(), tab_id: "tab".into(), occupancy_id: None };
    let legacy = Panel::new(&Owner::Native(native.clone()), ""); assert!(legacy.target.is_none());
    native.occupancy_id = Some(Uuid::from_u128(4));
    let exact = Panel::new(&Owner::Native(native), "");
    assert!(matches!(exact.target, Some((p, OwnerKey::Native { agent_id, occupancy_id })) if p == Uuid::from_u128(2) && agent_id == "pane" && occupancy_id == Uuid::from_u128(4)));
}

#[test]
fn unchanged_and_busy_preserve_the_reading_position_until_the_scope_changes() {
    let mut i = Inspector::roster(managed(1), "Alpha".into(), "");
    i.owner_panel.as_mut().unwrap().finish(Ok(live_doc("one", "edit target")), false);
    i.load(&[], None);
    let scope = i.owner_panel.as_ref().unwrap().doc.as_ref().unwrap().live_scope.clone();
    let conditional = |unchanged| OwnerDocument { live_scope: scope.clone(), live_unchanged: unchanged, ..doc() };
    i.scroll = 13;
    i.focus = 2;
    i.find = Some(find::Find::default());
    i.find_paste("selected");
    let original_bytes = i.entries[0].text.as_ptr();
    assert!(matches!(i.owner_panel.as_ref().unwrap().next_read(), Operation::ReadSince { session_id, stamp, epoch }
        if session_id == "session-A" && stamp == "one" && epoch == Uuid::from_u128(123)));
    i.owner_panel.as_mut().unwrap().finish(Ok(conditional(true)), false);
    i.load(&[], None);
    let verified = i.runtime.sampled_at_ms.unwrap();
    for result in [Err(anyhow::anyhow!("socket interrupted")), Ok(conditional(false))] {
        i.owner_panel.as_mut().unwrap().finish(result, false);
        i.load(&[], None);
        assert_eq!(i.runtime.sampled_at_ms, Some(verified));
        let p = i.owner_panel.as_ref().unwrap();
        assert!(p.status().contains(&format!("Read-only · last verified {verified}")));
        assert!(p.refresh_at.is_some() && p.action_allowed(Action::Select(1)) && !p.action_allowed(Action::Add));
        assert_eq!((i.entries[0].text.as_ptr(), i.scroll, i.focus), (original_bytes, 13, 2));
        assert!(i.find.is_some());
    }
    i.owner_panel.as_mut().unwrap().finish(Ok(conditional(true)), false);
    i.load(&[], None);
    assert!(i.owner_panel.as_ref().unwrap().action_allowed(Action::Add));
    assert_eq!(i.entries[0].text.as_ptr(), original_bytes);
    let mut next = live_doc("two", "new target");
    next.live.as_mut().unwrap().snapshot.entries[0].raw = Some("new scope only".into());
    next.live_scope.as_mut().unwrap().epoch = Uuid::from_u128(124); // session ID reused
    i.owner_panel.as_mut().unwrap().finish(Ok(next), false);
    i.load(&[], None);
    assert!(i.find.is_none());
    assert_eq!(i.copy_text(false), "new scope only");
    i.owner_panel.as_mut().unwrap().finish(Err(OwnerFailure::Denied.into()), false);
    i.load(&[], None);
    assert_eq!(i.runtime.basis, Some(UNKNOWN));
    assert!(i.entries.is_empty() && i.runtime.sampled_at_ms.is_none() && i.usage.capacity().is_none());
    assert!(matches!(i.owner_panel.as_ref().unwrap().next_read(), Operation::Read));
}

#[test]
fn independent_category_edits_merge_but_same_category_changes_require_consent() {
    let mut p = Panel::new(&managed(1), "");
    p.finish(Ok(live_doc("v1", "original")), false);
    p.act(Action::Add); p.paste("still unsaved");
    p.finish(Ok(live_doc("v2", "original")), false); // another category changed
    p.act(Action::Save);
    assert!(matches!(p.save_change(), Some(Operation::SaveLive { stamp, .. }) if stamp == "v2"));
    assert!(!p.conflict_open());
    p.finish(Ok(live_doc("v3", "concurrent changes")), false);
    p.act(Action::Save);
    assert!(p.editing() && p.conflict_open() && !p.action_allowed(Action::Save));
    assert_eq!(p.editor.as_ref().unwrap().input.text, "still unsaved");
    p.finish(Ok(live_doc("v4", "second concurrent edit")), false);
    p.act(Action::Overwrite); // consent to v3 cannot overwrite v4
    assert!(p.conflict_open() && p.focus == Some(Action::DiscardConflict));
    p.act(Action::DiscardConflict);
    assert!(p.mode == Mode::Read && p.editor.as_ref().unwrap().input.text == "second concurrent edit");
}

#[test]
fn replacement_target_with_same_name_and_text_cannot_be_overwritten() {
    let mut p = Panel::new(&managed(1), "");
    p.finish(Ok(live_doc("v1", "original")), false);
    p.act(Action::Edit); p.paste("mine");
    let mut replacement = live_doc("v2", "original");
    replacement.live.as_mut().unwrap().edit_guards[0].fence = "new-incarnation".into();
    p.finish(Ok(replacement), false);
    p.act(Action::Save);
    assert!(p.draft_blocked && !p.conflict_open() && !p.action_allowed(Action::Overwrite));
    assert!(p.editor.as_ref().unwrap().input.text.contains("mine"));
}

#[test]
fn save_during_live_refresh_waits_for_result_and_does_not_write_after_failed_read() {
    let mut p = Panel::new(&managed(1), "");
    p.finish(Ok(live_doc("v1", "old")), false);
    p.act(Action::Edit); p.paste("mine");
    let (tx, reply) = mpsc::sync_channel(1);
    p.pending = Some(Pending { write: false, reply });
    p.act(Action::Save);
    assert!(matches!(p.resolution, Resolution::Reading { .. }) && !p.writing());
    tx.send(Err(OwnerFailure::Unavailable.into())).unwrap();
    p.poll();
    p.finish(Ok(live_doc("v2", "agent's revision")), false);
    assert!(p.editing() && p.pending.is_none() && !p.conflict_open());
    p.act(Action::Save);
    assert!(p.conflict_open() && p.editor.as_ref().unwrap().input.text.contains("mine"));
}

#[test]
fn withheld_is_present_and_a_partial_replacement_never_reaches_the_reader() {
    let mut i = Inspector::roster(managed(1), "Alpha".into(), "");
    let mut full = live_doc("v1", "editable only");
    full.live.as_mut().unwrap().snapshot.entries[0].raw = None;
    i.owner_panel.as_mut().unwrap().finish(Ok(full), false);
    i.load(&[], None);
    assert_eq!(i.entries.len(), 1);
    assert!(!i.entries[0].available && i.category_rows[1].visible);
    let mut partial = live_doc("v2", "new editable target");
    partial.live.as_mut().unwrap().snapshot.entries[0].truncated = true;
    i.owner_panel.as_mut().unwrap().finish(Ok(partial), false);
    i.load(&[], None);
    assert!(!i.entries[0].available && i.runtime.basis == Some("Read-only · last verified"));
    let p = i.owner_panel.as_ref().unwrap();
    assert_eq!(p.live().unwrap().entries[0].text, "editable only");
    assert!(!p.action_allowed(Action::Edit));
}

#[test]
fn mismatched_save_session_clears_both_draft_and_loaded_content() {
    let mut i = Inspector::roster(managed(1), "Alpha".into(), "");
    i.owner_panel.as_mut().unwrap().finish(Ok(live_doc("v1", "original")), false);
    i.load(&[], None);
    let p = i.owner_panel.as_mut().unwrap();
    p.act(Action::Add); p.paste("unsaved");
    let mut next = live_doc("v2", "do not display");
    next.live_scope.as_mut().unwrap().session_id = "B".into();
    next.live.as_mut().unwrap().session_id = "B".into();
    p.finish(Ok(next), true);
    i.load(&[], None);
    assert!(i.entries.is_empty() && i.owner_panel.as_ref().unwrap().editor.is_none());
}
