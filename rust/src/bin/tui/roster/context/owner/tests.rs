use super::*;
use herdr_trackr::inspection::owner::{Exclusion, LiveEntry, Note, OwnerOrigin};
use herdr_trackr::inspection::{ContextCategory, ContextEntry, ContextWindow, owner::{LiveScope, LoadedSnapshot}};
use working::Command;

fn notebook() -> Target { Target::Live("context_notes".into()) }
fn operation(p: &Panel) -> Option<Operation> { p.form.as_ref()?.operation(p.editor.as_ref()) }

fn managed(id: u128) -> Owner { Owner::Managed(Uuid::from_u128(11), Uuid::from_u128(id)) }
fn doc() -> OwnerDocument {
    OwnerDocument { revision: 6, policy_revision: 4, notes: vec![Note { id: Uuid::from_u128(9), text: "same".into() }],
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
        local_sources: vec![],
    };
    let edit_guards = entries.iter().map(|e| e.id.as_str()).chain(["add"]).map(|id|
        herdr_trackr::inspection::owner::EditGuard { id: id.into(), fence: "active-notebook".into(), category_stamp: text.into() }).collect();
    OwnerDocument { live: Some(LiveContext::from_projection("session-A".into(), stamp.into(), snapshot, entries, edit_guards, vec![])),
        live_scope: Some(LiveScope { session_id: "session-A".into(), epoch: Uuid::from_u128(123) }), ..doc() }
}

#[test]
fn unbound_host_notebook_is_readable_but_click_does_not_open_a_live_write() {
    let raw = "\nα e\u{301}  \r\n";
    let mut d = live_doc("read:legacy", raw);
    d.live.as_mut().unwrap().edit_guards.clear();
    let mut v = Inspector::roster(managed(1),"A".into(),"http://127.0.0.1:1");
    v.owner_panel.as_mut().unwrap().finish(Ok(d),false);
    v.load(&[],None);
    let i = v.entries.iter().position(|e| e.text == raw).unwrap();
    v.expanded[v.entries[i].group] = true;
    v.rebuild_at(Some(Node::Entry(i)),None);
    assert!(v.selection_source().contains("read-only"));
    let mut c = Clipboard::Memory(String::new());
    v.key(key(KeyCode::Char('c')), &mut c);
    assert_eq!(c.paste().unwrap().as_bytes(),raw.as_bytes());
    assert!(!v.owner_point(i,1));
    assert!(!v.owner_panel.as_ref().unwrap().preset_available(PresetTarget::Session));
    assert!(!v.owner_panel.as_ref().unwrap().paper_active());
}

#[test]
fn busy_session_can_read_its_replies_without_a_snapshot_or_edit_target() {
    let mut view = Inspector::roster(managed(1), "Alpha".into(), "");
    let key = NativeKey { project: Uuid::from_u128(11), endpoint: "host".into(), durable_id: Some(Uuid::from_u128(1)),
        workspace_id: "workspace".into(), server_incarnation: "server".into(), agent_id: "pane".into(),
        tab_id: "tab".into(), occupancy_id: Some(Uuid::from_u128(2)) };
    let tasks: [Task; 1] = serde_json::from_value(serde_json::json!([{
        "id":Uuid::from_u128(3),"project_id":key.project,"title":"Observed","task_kind":"standard",
        "status":"done","execution_state":"succeeded","execution_output":"Earlier published answer",
        "native_source":{"endpoint":"host","workspace_durable_id":key.durable_id,"occupancy_id":key.occupancy_id,
            "session_id":"session-A","prompt_id":"prompt","session_file":"/session","agent_id":"pane",
            "tab_id":"tab","agent_name":"Alpha","activity":"idle"}
    }])).unwrap();
    let mut busy = doc();
    busy.live_scope = live_doc("one", "").live_scope;
    view.owner_panel.as_mut().unwrap().finish(Ok(busy), false);
    view.load(&tasks, None);
    view.sync_public_sources(&tasks, Some(&key));
    let row = view.rows.iter().position(|n| *n == Node::Category(6)).unwrap();
    view.select_tree_row(row);
    view.sync_public_sources(&tasks, Some(&key));
    assert_eq!(view.public_sources[0].body(6), Some("Earlier published answer"));
    assert!(view.owner_target().is_none() && view.runtime.owner_epoch.is_none());
    assert!(!view.owner_command_allowed(Command::Delete));
    assert!(view.copy_text(false).is_empty());
    view.scroll = 4;
    let mut between = doc();
    between.live_scope = live_doc("one", "").live_scope;
    for sample in [observed_doc("in flight"), between] {
        view.owner_panel.as_mut().unwrap().finish(Ok(sample), false);
        view.load(&tasks, None);
        view.sync_public_sources(&tasks, Some(&key));
        assert_eq!(view.rows[view.row], Node::Category(6));
        assert_eq!(view.scroll, 4);
        assert_eq!(view.public_sources[0].body(6), Some("Earlier published answer"));
    }
    view.sync_public_sources(&tasks, None);
    assert!(view.public_sources.is_empty() && !view.rows.contains(&Node::Category(6)));
}

fn template_doc(future: bool, source: &str) -> OwnerDocument {
    use herdr_trackr::inspection::owner::LocalSource;
    let mut d = live_doc("before", "");
    let live = d.live.as_mut().unwrap();
    if future {
        live.snapshot = LoadedSnapshot::default();
        live.edit_guards.clear();
    } else {
        live.snapshot.entries.push(ContextEntry { category: "system".into(), label: "Protected system block 1".into(),
            raw: None, estimate: Some(2524), timestamp_ms: None, tool: None, truncated: false });
        live.snapshot.local_sources.push(LocalSource { kind: LocalSourceKind::BundledTemplate, id: "a".repeat(64),
            category: "system".into(), label: "system-prompt.md".into(), raw: "Bundled reference only".into() });
    }
    live.request_inputs = Some(serde_json::from_value(serde_json::json!({
        "revision": if future { "future:before" } else { "idle:before" }, "rows":[
            {"id":"b".repeat(64),"category":"instructions","kind":"text","effect":"original","label":"system-prompt.md","text":source},
            {"id":"c".repeat(64),"category":"system","kind":"text","effect":"original","label":"system-prompt.md","text":source}
        ]
    })).unwrap());
    d
}

#[test]
fn template_click_saves_the_displayed_request_id_in_both_views_even_while_busy() {
    use ratatui::{Terminal, backend::TestBackend};
    let source = format!("{{{{#if hasTools}}}}\r\n\t猫ABC\n{}", "Prefer the verified source.\n".repeat(500));
    let expected = source.replacen("ABC", "A!BC", 1);
    let id = "c".repeat(64);
    for tab in [0, 1] {
        for (future, chronological, snapshot) in [(false,false,true), (false,false,false), (true,false,false), (true,true,false)] {
            let d = template_doc(future, &source);
            let mut after = d.clone();
            let mut v = Inspector::roster(managed(1), "A".into(), "private");
            let mut c = Clipboard::Memory(String::new());
            v.owner_panel.as_mut().unwrap().finish(Ok(d), false);
            v.load(&[], None);
            assert!(matches!(v.owner_target(), Some(Target::Request(_, key)) if key == id));
            let panel = v.owner_panel.as_ref().unwrap();
            if future {
                assert!(panel.status().contains("future requests") && panel.connection().contains("Busy"));
                assert!(panel.pin_preset(PresetTarget::Session).is_none() && panel.pin_preset(PresetTarget::Root).is_none());
                assert!(!panel.paper_allowed(&Target::Add, Command::Write));
                assert!(!v.rows.iter().any(|&n| v.owner_tree.target(n) == Some(&Target::Session)));
            }
            if chronological {
                v.set_tree_view(true);
                assert!(matches!(v.owner_target(), Some(Target::Request(_, key)) if key == id));
            } else {
                let row = v.rows.iter().position(|&node| if snapshot { node == Node::Category(0) } else {
                    v.owner_tree.target(node) == Some(&Target::RequestGroup) && v.input_category(node) == Some("system")
                }).unwrap();
                v.select_tree_row(row);
                assert_eq!(v.copy_text(false), if snapshot { "" } else { source.as_str() });
            }
            v.activate(Hit::Tab(tab), &mut c);
            let mut term = Terminal::new(TestBackend::new(120, 25)).unwrap();
            let draw = |v: &mut Inspector, t: &mut Terminal<TestBackend>| {
                v.hits.clear();
                t.draw(|f| { let area = f.area(); v.draw_viewer(f, &mut Scene::default(), area, [0; 4]); }).unwrap();
            };
            let press = |column,row| MouseEvent { kind: MouseEventKind::Down(MouseButton::Left), column, row, modifiers: KeyModifiers::NONE };
            draw(&mut v, &mut term);
            let area = v.paper.area;
            let (x, y) = (area.y..area.bottom()).find_map(|y| (area.x..area.right())
                .find(|&x| term.backend().buffer()[(x,y)].symbol() == "B").map(|x| (x, y))).unwrap();
            v.mouse(press(x, y), &mut c);
            assert!(v.read_only_tip.is_none());
            v.paste("!");
            draw(&mut v, &mut term);
            assert!(v.can_save_text() && v.can_save_all());
            let save = v.hits.iter().find(|(_,h)| *h == Hit::Action(InspectorAction::SaveText)).unwrap().0;
            v.mouse(press(save.x+1, save.y), &mut c);
            let panel = v.owner_panel.as_mut().unwrap();
            let sent = panel.submitted.as_ref().unwrap();
            assert!(sent.expected_scope == after.live_scope && sent.expected_revision.is_none());
            let Operation::EditRequestInput { session_id, stamp, request_edit } = &sent.action else { panic!() };
            assert_eq!(session_id, "session-A");
            assert_eq!(stamp, "before");
            assert!(request_edit.id == id && request_edit.action == RequestAction::Replace);
            assert_eq!(request_edit.revision, if future { "future:before" } else { "idle:before" });
            assert_eq!(request_edit.text.as_deref(), Some(expected.as_str()));
            let live = after.live.as_mut().unwrap();
            live.stamp = "after".into();
            let inputs = live.request_inputs.as_mut().unwrap();
            inputs.revision = if future { "future:after" } else { "idle:after" }.into();
            inputs.rows[1].text = Some(expected.clone());
            inputs.rows[1].effect = RequestEffect::Replaced;
            panel.pending = None;
            panel.finish(Ok(after), true);
            assert!(panel.feedback().contains("verified") && panel.edit_count() == 0);
            v.load(&[], None);
            assert_eq!(v.copy_text(false), expected);
            assert_eq!(v.chronological, chronological);
            assert!(matches!(v.owner_target(), Some(Target::Request(_, key)) if key == id));
        }
    }
}

#[test]
fn read_only_click_shows_a_temporary_nonmodal_message_and_preserves_copy() {
    use ratatui::{Terminal, backend::TestBackend};
    let mut v = Inspector::roster(managed(1), "A".into(), "");
    v.owner_panel.as_mut().unwrap().finish(Ok(live_doc("idle", "private notebook")), false);
    v.load(&[], None);
    let mut c = Clipboard::Memory(String::new());
    let mut term = Terminal::new(TestBackend::new(120, 25)).unwrap();
    let mut draw = |v: &mut Inspector, pixels| {
        term.draw(|f| {
            let area = f.area();
            v.draw_viewer(f, &mut Scene::default(), area, [0; 4]);
            let mut popup = Scene::default();
            popup.reset(pixels);
            v.draw_dialog(f, &mut popup);
            if pixels && !popup.clip.is_empty() { assert!(popup.native_overlay && !popup.native_text.is_empty()); }
        }).unwrap();
        term.backend().buffer().content.iter().map(|cell| cell.symbol()).collect::<String>()
    };
    for tab in [0, 1] {
        v.set_tab(tab);
        assert!(draw(&mut v, false).contains("Loaded from selected root"));
        let area = v.paper.area;
        for kind in [MouseEventKind::Down(MouseButton::Left), MouseEventKind::Up(MouseButton::Left)] {
            v.mouse(MouseEvent { kind, column: area.x + 1, row: area.y + u16::from(tab == 0), modifiers: KeyModifiers::NONE }, &mut c);
        }
        assert!(draw(&mut v, true).contains("This context is read only."));
        assert!(!v.can_save_text() && !v.working.active);
        v.read_only_tip.as_mut().unwrap().1 -= READ_ONLY_HOLD + READ_ONLY_FADE;
        assert!(v.animation_active());
        assert!(!draw(&mut v, false).contains("This context is read only."));
        v.key(key(KeyCode::Char('c')), &mut c);
        assert_eq!(c.paste().unwrap(), "Loaded from selected root");
    }
}

#[test]
fn a_receipt_or_an_unbound_template_never_opens_an_editor() {
    use ratatui::{Terminal, backend::TestBackend};
    for tab in [0, 1] {
        let mut v = Inspector::roster(managed(1), "A".into(), "private");
        let mut c = Clipboard::Memory(String::new());
        v.owner_panel.as_mut().unwrap().finish(Ok(template_doc(false, "previous input")), false);
        v.load(&[], None);
        v.owner_panel.as_mut().unwrap().finish(Ok(observed_doc("busy")), false);
        v.load(&[], None);
        let row = v.rows.iter().position(|n| *n == Node::Category(0)).unwrap();
        v.select_tree_row(row);
        v.set_tab(tab);
        let mut term = Terminal::new(TestBackend::new(120, 25)).unwrap();
        let draw = |v: &mut Inspector, t: &mut Terminal<TestBackend>| {
            v.hits.clear();
            t.draw(|f| { let area = f.area(); v.draw_viewer(f, &mut Scene::default(), area, [0; 4]); }).unwrap();
        };
        draw(&mut v, &mut term);
        let area = v.paper.area;
        for y in area.y..area.bottom() {
            for kind in [MouseEventKind::Down(MouseButton::Left), MouseEventKind::Up(MouseButton::Left)] {
                v.mouse(MouseEvent { kind, column: area.x + 1, row: y, modifiers: KeyModifiers::NONE }, &mut c);
            }
        }
        let panel = v.owner_panel.as_ref().unwrap();
        assert!(panel.observing() && !panel.paper_active() && panel.edit_count() == 0 && panel.pending.is_none());
        assert!(!v.can_save_all() && !v.can_save_text());
    }
}

#[test]
fn private_source_leaves_keep_identity_and_raw_selection_without_becoming_task_content() {
    use herdr_trackr::inspection::owner::LocalSource;
    use ratatui::{Terminal, backend::TestBackend};
    let raw = "alpha  \r\n\tβ\r\n";
    let file = |key: &str, raw: &str| LocalSource {
        kind: LocalSourceKind::CurrentFile, id: key.repeat(64), category: "instructions".into(),
        label: "same name".into(), raw: raw.into(),
    };
    let template = || LocalSource {
        kind: LocalSourceKind::BundledTemplate, id: "c".repeat(64), category: "system".into(),
        label: "same name".into(), raw: "template, not a prompt".into(),
    };
    let sample = |v: &mut Inspector, stamp: &str, sources| {
        let mut doc = live_doc(stamp, "guarded notebook, not a file");
        doc.live.as_mut().unwrap().snapshot.local_sources = sources;
        v.owner_panel.as_mut().unwrap().finish(Ok(doc), false);
        v.load(&[], None);
    };
    let choose = |v: &mut Inspector, node, c: &mut Clipboard| {
        let row = v.rows.iter().position(|&r| r == node).unwrap();
        v.activate(Hit::Row(row), c);
    };
    let mut v = Inspector::roster(managed(1), "A".into(), "");
    let mut c = Clipboard::Memory(String::new());
    sample(&mut v, "v1", vec![file("a", raw), file("b", raw), template()]);
    choose(&mut v, Node::Category(1), &mut c);
    v.key(key(KeyCode::Char('c')), &mut c);
    assert_eq!(c.paste().unwrap(), "Loaded from selected root"); // not concatenated with on-disk sources
    assert!(v.selection_source().starts_with("Assembled OMP context"));
    choose(&mut v, Node::Entry(2), &mut c);
    assert_eq!(v.selection_label(), "Current file: same name");
    assert!(v.selection_source().starts_with("Current file at sample time"));
    v.key(key(KeyCode::Char('c')), &mut c);
    assert_eq!(c.paste().unwrap().as_bytes(), raw.as_bytes());
    for code in [KeyCode::Char('e'), KeyCode::F(4)] {
        v.key(key(code), &mut c);
        assert!(!v.working.active && !v.working.has_snapshot());
        if v.owner_panel.as_ref().unwrap().paper_active() { v.key(key(KeyCode::Esc), &mut c); }
    }

    let mut term = Terminal::new(TestBackend::new(120, 24)).unwrap();
    let mut draw = |v: &mut Inspector| {
        v.hits.clear();
        term.draw(|f| { let area = f.area(); v.draw_viewer(f, &mut Scene::default(), area, [0; 4]); }).unwrap();
    };
    draw(&mut v);
    let at = v.paper.area;
    for (kind, x) in [(MouseEventKind::Down(MouseButton::Left), at.x),
                      (MouseEventKind::Drag(MouseButton::Left), at.x + 5)] {
        v.mouse(MouseEvent { kind, column: x, row: at.y, modifiers: KeyModifiers::NONE }, &mut c);
    }
    let copy_range = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
    v.key(copy_range, &mut c);
    assert_eq!(c.paste().unwrap(), "alpha");
    sample(&mut v, "v2", vec![file("b", raw), template(), file("a", raw)]);
    assert_eq!(v.rows[v.row], Node::Entry(1));
    draw(&mut v);
    v.key(copy_range, &mut c);
    assert_eq!(c.paste().unwrap(), "alpha"); // same source and bytes, new row
    sample(&mut v, "v3", vec![file("b", ""), file("a", raw), template()]);
    v.key(key(KeyCode::Char('c')), &mut c);
    assert_eq!(v.notice, "Copied");
    assert!(c.paste().unwrap().is_empty()); // a known zero-byte file, not missing
    v.owner_panel.as_mut().unwrap().finish(Err(OwnerFailure::Unavailable.into()), false);
    v.load(&[], None);
    assert_eq!(v.selection_label(), "Last verified file: same name");
    assert!(v.selection_source().contains("not current"));

    v.set_tree_view(true);
    sample(&mut v, "v4", vec![file("a", ""), template()]);
    assert_eq!(v.rows[v.row], Node::Category(1)); // withdrawn file never replaced by same label/bytes
    v.set_tree_view(true);
    choose(&mut v, Node::Entry(2), &mut c);
    assert_eq!(v.selection_label(), "Bundled template reference: same name");
    assert_eq!(v.selection_source(), "Bundled template reference (not assembled context)");
    v.key(key(KeyCode::Char('c')), &mut c);
    assert_eq!(c.paste().unwrap(), "template, not a prompt");
    v.key(key(KeyCode::F(3)), &mut c);
    assert!(v.page == Page::Live && !v.working.has_snapshot());
    assert_eq!(v.copy_text(false), "template, not a prompt");
    let mut v = Inspector::new(managed(1), "A".into());
    let task: Task = serde_json::from_value(serde_json::json!({
        "id": Uuid::from_u128(2), "project_id": Uuid::from_u128(11), "agent_id": Uuid::from_u128(1),
        "title": "Public title", "description": "Public request",
        "task_kind": "standard", "status": "doing", "execution_state": "running"
    })).unwrap();
    v.load(&[task], None);
    assert_eq!(v.selection_source(), "Historical public task snapshot (not live OMP context)");
    assert_eq!(v.copy_text(false), "Public request");
    v.open_work(working::Command::Browse);
    assert!(v.working.has_snapshot());
    assert!(v.entries.iter().all(|e| e.local_source().is_none()));
}
fn key(code: KeyCode) -> KeyEvent { KeyEvent::new(code, KeyModifiers::NONE) }

#[test]
fn preset_requests_use_the_dialogs_exact_bound_root_without_policy_or_snapshot_data() {
    let mut panel = Panel::new(&managed(1), "private");
    assert!(panel.pin_preset(PresetTarget::Session).is_none());
    panel.finish(Ok(live_doc("v1", "secret notes")), false);
    let guard = panel.pin_preset(PresetTarget::Session).unwrap();
    let envelope = panel.preset_envelope(&guard, PresetCommand::Save("Alpha".into())).unwrap();
    assert_eq!(envelope.project_id, Uuid::from_u128(11));
    assert_eq!(envelope.owner, OwnerKey::Managed { agent_id: Uuid::from_u128(1) });
    assert_eq!(envelope.expected_revision, panel.revision());
    assert!(envelope.expected_scope.is_none()); // Full-session wire contract is unchanged.
    assert!(matches!(envelope.action, Operation::SavePreset { name, session_id, stamp }
        if name == "Alpha" && session_id == "session-A" && stamp == "v1"));

    let rejects = |p: &Panel| assert!(p.preset_envelope(&guard, PresetCommand::Load("Alpha".into())).is_err());
    let mut other = Panel::new(&managed(2), "private");
    other.finish(Ok(live_doc("v1", "different agent")), false);
    rejects(&other);
    let mut policy_changed = live_doc("v1", "secret notes");
    policy_changed.revision += 1;
    panel.finish(Ok(policy_changed), false);
    rejects(&panel);
    panel.finish(Ok(live_doc("v2", "newer")), false);
    rejects(&panel);
    let mut restarted = live_doc("v1", "reused identifiers");
    restarted.live_scope.as_mut().unwrap().epoch = Uuid::from_u128(456);
    panel.finish(Ok(restarted), false);
    rejects(&panel);
    panel.stale = true;
    assert!(panel.pin_preset(PresetTarget::Session).is_none());
    panel.finish(Ok(live_doc("", "no stamp")), false);
    assert!(panel.pin_preset(PresetTarget::Session).is_none());
    panel.api.clear();
    panel.finish(Ok(live_doc("v1", "no private reader")), false);
    assert!(panel.pin_preset(PresetTarget::Session).is_none());
}

#[test]
fn category_requests_pin_revision_scope_destination_and_separate_listing() {
    use herdr_trackr::inspection::owner::{CategoryDestination, authored::Category};
    let mut panel = Panel::new(&managed(1), "private");
    let id = Uuid::from_u128(90);
    let mut doc = live_doc("v1", "unchanged conversation");
    doc.authored.categories.push(Category { id, parent_id: None, name: "Branch".into() });
    let scope = doc.live_scope.clone();
    panel.finish(Ok(doc), false);
    assert!(panel.pin_preset(PresetTarget::Category(Uuid::from_u128(91))).is_none());
    for target in [PresetTarget::Root, PresetTarget::Category(id)] {
        let guard = panel.pin_preset(target).unwrap();
        let listing = panel.preset_envelope(&guard, PresetCommand::List).unwrap();
        assert!(matches!(listing.action, Operation::ListCategoryPresets));
        assert!(listing.expected_revision.is_none() && listing.expected_scope.is_none());
        let load = panel.preset_envelope(&guard, PresetCommand::Load("A".into())).unwrap();
        assert!(load.expected_scope == scope && load.expected_revision == Some(6));
        let Operation::LoadCategoryPreset { name, destination, session_id, stamp } = load.action else { panic!("wrong operation") };
        assert!(name == "A" && session_id == "session-A" && stamp == "v1");
        assert!(match (target,destination) {
            (PresetTarget::Root,CategoryDestination::Root) => true,
            (PresetTarget::Category(a),CategoryDestination::Category { id: b }) => a == b,
            _ => false,
        });
        let result = panel.preset_envelope(&guard, PresetCommand::Save("B".into()));
        if target == PresetTarget::Root { assert!(result.is_err()); }
        else {
            let save = result.unwrap();
            assert!(save.expected_scope == scope && save.expected_revision == Some(6));
            assert!(matches!(save.action, Operation::SaveCategoryPreset { name, category_id, session_id, stamp }
                if category_id == id && name == "B" && session_id == "session-A" && stamp == "v1"));
        }
    }
    let guard = panel.pin_preset(PresetTarget::Category(id)).unwrap();
    panel.finish(Ok(live_doc("v1", "unchanged conversation")), false);
    assert!(panel.preset_envelope(&guard, PresetCommand::Load("A".into())).is_err());
}

#[test]
fn only_exact_authored_selection_arms_category_dialog_and_cannot_retarget() {
    use herdr_trackr::inspection::owner::authored::Category;
    let (first, second) = (Uuid::from_u128(60), Uuid::from_u128(61));
    let mut doc = live_doc("v1", "ordinary row");
    doc.authored.categories = [first, second].map(|id| Category { id, parent_id: None, name: "Same".into() }).into();
    let mut i = Inspector::roster(managed(1), "Alpha".into(), "private");
    i.owner_panel.as_mut().unwrap().finish(Ok(doc), false);
    i.load(&[], None);
    let root = i.rows.iter().position(|&n| i.owner_tree.target(n) == Some(&Target::Root)).unwrap();
    i.select_tree_row(root);
    assert!(i.preset_target(true).is_none());
    assert_eq!(i.preset_target(false), Some(PresetTarget::Root));
    let Node::Category(g) = i.rows[root] else { panic!() };
    i.expanded[g] = true;
    i.rebuild();
    let mut index = None;
    for row in 0..i.rows.len() {
        i.select_tree_row(row);
        match i.owner_tree.target(i.rows[row]) {
            Some(Target::Category(id)) => { assert_eq!(i.preset_target(true), Some(PresetTarget::Category(*id))); if *id == first {index = Some(row);} }
            Some(Target::Root | Target::Session) => (),
            _ => assert!(i.preset_target(true).is_none() && i.preset_target(false).is_none()),
        }
    }
    i.select_tree_row(index.unwrap());
    let mut tty = ratatui::Terminal::new(ratatui::backend::TestBackend::new(120, 42)).unwrap();
    tty.draw(|f| i.draw(f, &mut Scene::default())).unwrap();
    i.open_preset(true);
    tty.draw(|f| i.draw_dialog(f, &mut Scene::default())).unwrap();
    let screen: String = tty.backend().buffer().content.iter().map(|c| c.symbol()).collect();
    assert!(screen.contains("Save Category Preset") && screen.contains("Category: Authored context / Same"));
    let row = i.rows.iter().position(|&n| i.owner_tree.target(n) == Some(&Target::Category(second))).unwrap();
    i.select_tree_row(row);
    i.preset_action(crate::tui::project_files::PickAction::Open);
    assert!(i.preset.is_none() && i.notice.contains("no automatic retry"));
    let panel = i.owner_panel.as_ref().unwrap();
    assert!(panel.stale && panel.pending.as_ref().is_some_and(|p| !p.write));
}

#[test]
fn disappeared_category_does_not_arm_the_session_fallback() {
    let mut i = Inspector::roster(managed(1), "Alpha".into(), "private");
    let id = Uuid::from_u128(88);
    let mut d = live_doc("v1", "ordinary");
    d.authored.categories.push(herdr_trackr::inspection::owner::authored::Category { id, parent_id: None, name: "A".into() });
    i.owner_panel.as_mut().unwrap().finish(Ok(d), false);
    i.owner_panel.as_mut().unwrap().select_after = Some(Target::Category(id));
    i.load(&[], None);
    assert_eq!(i.preset_target(true), Some(PresetTarget::Category(id)));
    let mut newer = live_doc("v2", "ordinary");
    newer.revision += 1;
    i.owner_panel.as_mut().unwrap().finish(Ok(newer), false);
    i.load(&[], None);
    assert!(i.preset_target(true).is_none() && i.preset_target(false).is_none());
}

#[test]
fn preset_footer_navigation_matches_pointer_geometry_and_save_is_modal() {
    use InspectorAction::{CopyRaw, LoadPreset, SavePreset};
    for (width, height) in [(160, 46), (64, 18)] {
        let mut i = Inspector::roster(managed(1), "Alpha".into(), "private");
        i.owner_panel.as_mut().unwrap().finish(Ok(live_doc("v1", "notebook")), false);
        i.load(&[], None);
        let session = i.grouping.session.unwrap();
        i.rebuild_at(Some(Node::Category(session)), None);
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
    // The separate inspector page is gone. Open the independent notebook
    // target in the main paper without treating the loaded row as writable.
    i.owner_panel.as_mut().unwrap().paper_command(notebook(),Command::Edit);
    terminal.draw(|f| i.draw(f, &mut Scene::default())).unwrap();
    let buf = terminal.backend().buffer();
    let screen: String = (0..buf.area.height).flat_map(|y| (0..buf.area.width).map(move |x| buf[(x,y)].symbol())).collect();
    for label in ["Edit live text", "current notebook", "Save", "Cancel"] {
        assert!(screen.contains(label), "{label}");
    }
    let p = i.owner_panel.as_ref().unwrap();
    assert_eq!(p.revision(), Some(6)); assert_eq!(p.applied_revision(), Some(3));
    assert!(i.page == Page::Live && p.editing());
}

#[test]
fn conflict_retains_unsaved_text_but_denial_clears_private_contents() {
    let mut p = Panel::new(&managed(1), ""); let mut c = Clipboard::Memory(String::new());
    p.finish(Ok(live_doc("v1", "original")), false);
    p.paper_command(Target::Add,Command::Edit); p.paste("new note");
    assert!(!p.can_leave()); assert!(p.action_allowed(Action::Save));
    p.finish(Err(OwnerFailure::Conflict.into()), true);
    assert_eq!(p.editor.as_ref().unwrap().input.text, "new note");
    assert!(!p.action_allowed(Action::Save));
    assert_eq!(p.doc.as_ref().unwrap().notes[0].text, "same");
    p.paper_key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL), &mut c);
    p.paper_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL), &mut c);
    assert_eq!(c.paste().unwrap(), "new note");
    p.finish(Err(OwnerFailure::Denied.into()), true);
    assert!(p.doc.is_none() && p.editor.is_none() && !p.paper_allowed(&Target::Add,Command::New));
}

#[test]
fn duplicates_never_determine_which_session_or_note_to_change() {
    let mut p = Panel::new(&managed(1), ""); let mut c = Clipboard::Memory(String::new());
    p.finish(Ok(doc()), false);
    assert!(!p.paper_allowed(&notebook(),Command::Edit) && !p.paper_allowed(&Target::Add,Command::Edit));
    p.paper_command(Target::Add,Command::Edit); p.paper_command(notebook(),Command::Edit); p.paste("not a policy note");
    assert!(p.mode == Mode::Read && p.editor.is_none());
    p.paper_command(Target::Note(Uuid::from_u128(9)),Command::Delete);
    assert!(matches!(operation(&p), Some(Operation::Remove { id }) if id == Uuid::from_u128(9)));
    p.paper_key(key(KeyCode::Esc), &mut c);
    p.paper_command(Target::Origin("branch-B".into(),"first".into()),Command::Delete);
    assert!(p.mode == Mode::Stored && p.pending.is_none());
    assert!(matches!(operation(&p), Some(Operation::Exclude { session_id, origin_id }) if session_id == "branch-B" && origin_id == "first"));
    assert!(!p.paper_allowed(&Target::Note(Uuid::from_u128(9)),Command::Delete));
    p.paper_key(key(KeyCode::Esc), &mut c);
    p.paper_command(Target::Exclusion("branch-C".into(),"second".into()),Command::Edit);
    assert!(matches!(operation(&p), Some(Operation::Restore { session_id, origin_id }) if session_id == "branch-C" && origin_id == "second"));
    p.paper_key(key(KeyCode::Esc), &mut c);
    let mut next = doc(); next.origins[0].origin_id.clear(); p.finish(Ok(next), false);
    assert!(!p.paper_allowed(&Target::Origin("branch-A".into(),String::new()),Command::Delete));
}

#[test]
fn n_edit_and_delete_capture_live_baselines_instead_of_policy_revision_or_row() {
    let mut p = Panel::new(&managed(1), ""); let mut c = Clipboard::Memory(String::new());
    p.finish(Ok(live_doc("v1", "old")), false);
    p.paper_command(Target::Note(Uuid::from_u128(9)),Command::New);
    p.paper_key(key(KeyCode::Char('l')), &mut c); p.paste("new");
    assert!(matches!(p.save_change(), Some(Operation::SaveLive { session_id, stamp, id: None, text: Some(text) })
        if session_id == "session-A" && stamp == "v1" && text == "new"));
    assert!(!p.message.contains("Applied"));
    p.finish(Ok(live_doc("v2", "old\n\nnew")), true);
    assert!(p.message.contains("Applied") && p.take_selection() == Some(Target::Add));
    assert_eq!(p.live().unwrap().entries[0].text, "old\n\nnew");

    p.paper_command(notebook(),Command::Edit);
    assert!(!p.action_allowed(Action::Save)); // Unchanged notebook.
    p.paper_key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL), &mut c); p.paste("replacement");
    p.doc.as_mut().unwrap().live.as_mut().unwrap().stamp = "newer-sample".into();
    assert!(matches!(p.save_change(), Some(Operation::SaveLive { session_id, stamp, id: Some(id), text: Some(text) })
        if session_id == "session-A" && stamp == "v2" && id == "context_notes" && text == "replacement"));
    p.finish(Ok(live_doc("v3", "replacement")), true);
    p.paper_command(notebook(),Command::Delete);
    p.doc.as_mut().unwrap().live = None;
    assert!(p.action_allowed(Action::Confirm));
    assert!(matches!(&p.mode,Mode::RemoveLive(t) if matches!(t.change(None), Operation::SaveLive { session_id, stamp, id: Some(id), text: None }
        if session_id == "session-A" && stamp == "v3" && id == "context_notes")));
    p.finish(Err(OwnerFailure::Unavailable.into()), true);
    assert!(!p.action_allowed(Action::Confirm)); // No retry or conversion to policy removal.
}

#[test]
fn add_without_destination_receipt_never_selects_an_unattested_last_row() {
    let mut p = Panel::new(&managed(1), "");
    p.finish(Ok(live_doc("v1", "old")), false);
    p.paper_command(Target::Add,Command::Edit); p.paste("new");
    let mut next = live_doc("v2", "old");
    next.live.as_mut().unwrap().entries.push(LiveEntry {
        id: "message_tip".into(), label: "Operator context message".into(), text: "new".into(),
    });
    p.finish(Ok(next), true);
    assert_eq!(p.take_selection(),Some(Target::Add));
}

#[test]
fn busy_lost_ack_and_unverified_readback_retain_draft_without_resending() {
    for response in [Err(OwnerFailure::Unavailable.into()), Err(OwnerFailure::Unknown.into()),
        Err(anyhow::anyhow!("interrupted")), Ok(doc()), Ok(live_doc("v1", "original"))] {
        let mut p = Panel::new(&managed(1), "");
        p.finish(Ok(live_doc("v1", "original")), false);
        p.paper_command(Target::Add,Command::Edit); p.paste("unsaved");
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
    for (result, can_draft) in [(Err(anyhow::anyhow!("socket interrupted")), false), (Ok(conditional(false)), true)] {
        i.owner_panel.as_mut().unwrap().finish(result, false);
        i.load(&[], None);
        assert_eq!(i.runtime.sampled_at_ms, Some(verified));
        let p = i.owner_panel.as_ref().unwrap();
        assert!(p.status().contains(&format!("Read-only · last verified {verified}")));
        assert!(p.refresh_at.is_some());
        assert_eq!(p.paper_allowed(&Target::Add,Command::Edit), can_draft);
        assert_eq!((i.entries[0].text.as_ptr(), i.scroll, i.focus), (original_bytes, 13, 2));
        assert!(i.find.is_some());
    }
    i.owner_panel.as_mut().unwrap().finish(Ok(conditional(true)), false);
    i.load(&[], None);
    assert!(i.owner_panel.as_ref().unwrap().paper_allowed(&Target::Add,Command::Edit));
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
    p.paper_command(Target::Add,Command::Edit); p.paste("still unsaved");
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
    assert!(p.mode == Mode::Read && p.editor.is_none() && p.live().unwrap().entries[0].text == "second concurrent edit");
}

#[test]
fn replacement_target_with_same_name_and_text_cannot_be_overwritten() {
    let mut p = Panel::new(&managed(1), "");
    p.finish(Ok(live_doc("v1", "original")), false);
    p.paper_command(notebook(),Command::Edit); p.paste("mine");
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
    p.paper_command(notebook(),Command::Edit); p.paste("mine");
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
    assert!(i.entries.iter().filter(|e| e.group == 1).count() == 1);
    assert!(!i.entries[0].available && i.category_rows[1].visible);
    let mut partial = live_doc("v2", "new editable target");
    partial.live.as_mut().unwrap().snapshot.entries[0].truncated = true;
    i.owner_panel.as_mut().unwrap().finish(Ok(partial), false);
    i.load(&[], None);
    assert!(!i.entries[0].available && i.runtime.basis == Some("Read-only · last verified"));
    let p = i.owner_panel.as_ref().unwrap();
    assert_eq!(p.live().unwrap().entries[0].text, "editable only");
    assert!(!p.paper_allowed(&notebook(),Command::Edit));
}

#[test]
fn mismatched_save_session_clears_both_draft_and_loaded_content() {
    let mut i = Inspector::roster(managed(1), "Alpha".into(), "");
    i.owner_panel.as_mut().unwrap().finish(Ok(live_doc("v1", "original")), false);
    i.load(&[], None);
    let p = i.owner_panel.as_mut().unwrap();
    p.paper_command(Target::Add,Command::Edit); p.paste("unsaved");
    let mut next = live_doc("v2", "do not display");
    next.live_scope.as_mut().unwrap().session_id = "B".into();
    next.live.as_mut().unwrap().session_id = "B".into();
    p.finish(Ok(next), true);
    i.load(&[], None);
    assert!(i.entries.is_empty() && i.owner_panel.as_ref().unwrap().editor.is_none());
}

#[test]
fn effect_only_edit_survives_blur_and_can_be_reverted() {
    use herdr_trackr::inspection::owner::authored::Entry;
    let id = Uuid::from_u128(71);
    let mut d = doc();
    d.authored.entries.push(Entry { id, parent_id: None, name: "Greeting".into(), text: "Hello".into(), effect: Effect::Reference });
    let mut panel = Panel::new(&managed(1), "");
    panel.finish(Ok(d), false);
    let mut c = Clipboard::Memory(String::new());
    panel.paper_point(Target::Entry(id), 1);
    panel.inline_origin(0, 0);
    panel.paper_key(key(KeyCode::F(4)), &mut c);
    assert!(panel.can_discard_text() && panel.park_inline());
    assert_eq!(panel.edit_count(), 1);
    panel.paper_point(Target::Entry(id), 0);
    panel.inline_origin(0, 0);
    assert!(matches!(operation(&panel), Some(Operation::Author { change: Change::EditEntry {
        effect: Effect::NextRequest, text, .. } }) if text == "Hello"));
    panel.paper_key(key(KeyCode::F(4)), &mut c);
    assert_eq!(panel.edit_count(), 0);
}

#[test]
fn generated_alternative_is_independent_and_selects_only_the_new_id_from_its_receipt() {
    use herdr_trackr::inspection::owner::authored::Entry;
    let first = Uuid::from_u128(71);
    let second = Uuid::from_u128(72);
    let entry = |id| Entry { id, parent_id: None, name: "Same".into(), text: "instruction\nβ".into(), effect: Effect::NextRequest };
    let mut p = Panel::new(&managed(1), "");
    let mut d = doc();
    d.authored.entries.push(entry(first));
    p.finish(Ok(d.clone()),false);
    let mut c = Clipboard::Memory(String::new());
    p.paper_point(Target::Generated,2);
    assert!(!p.paper_active());
    p.paper_command(Target::Generated,Command::Edit);
    assert!(!p.paper_active());
    p.paper_command(Target::Generated,Command::New);
    p.paper_key(key(KeyCode::Char('e')),&mut c);
    p.paste("Same");
    p.paper_key(key(KeyCode::Tab),&mut c);
    p.paste("instruction\nβ");
    p.paper_key(key(KeyCode::F(4)),&mut c);
    assert!(matches!(operation(&p), Some(Operation::Author { change: Change::CreateEntry { parent_id: None, name, text, effect:Effect::NextRequest } }) if name == "Same" && text == "instruction\nβ"));
    assert_eq!(p.form.as_ref().unwrap().revision,6);
    d.authored.entries.insert(0,entry(second));
    d.revision += 1; d.policy_revision = d.revision;
    p.finish(Ok(d),true);
    assert!(!p.paper_active() && p.take_selection() == Some(Target::Entry(second)));
}

#[test]
fn built_in_category_edit_changes_only_the_display_name_and_keeps_the_row() {
    let mut v = Inspector::roster(managed(1), "A".into(), "");
    let mut d = live_doc("idle", "notebook");
    d.category_names.insert("instructions".into(), "Project context".into());
    v.owner_panel.as_mut().unwrap().finish(Ok(d.clone()), false);
    v.load(&[], None);
    let group = runtime::group("instructions").unwrap();
    let node = Node::Category(group);
    v.rebuild_at(Some(node), None);
    let mut clipboard = Clipboard::Memory(String::new());
    assert_eq!(v.selection_label(), "Project context");
    assert!(v.owner_command_allowed(Command::New));
    assert!(v.owner_command_allowed(Command::Edit));
    assert!(!v.owner_command_allowed(Command::Delete));
    assert!(!v.owner_command_allowed(Command::Move));
    assert!(!v.owner_command_allowed(Command::NewSubcategory));

    v.open_work(Command::New);
    v.key(key(KeyCode::Char('c')), &mut clipboard);
    v.owner_panel.as_mut().unwrap().paste("New sibling");
    assert!(matches!(operation(v.owner_panel.as_ref().unwrap()),
        Some(Operation::Author { change: Change::CreateCategory { parent_id: None, name } }) if name == "New sibling"));
    v.key(key(KeyCode::Esc), &mut clipboard);

    v.activate(Hit::Work(Command::Edit), &mut clipboard);
    let p = v.owner_panel.as_ref().unwrap();
    let form = p.form.as_ref().unwrap();
    assert_eq!(form.target, Target::BuiltinCategory("instructions"));
    assert!(form.intent == Intent::Rename && p.editor.is_none());
    assert_eq!(form.name.as_ref().unwrap().input.text, "Project context");
    assert_eq!(form.revision, d.revision);
    assert!(form.scope == d.live_scope);
    assert!(!p.action_allowed(Action::Save));
    v.key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL), &mut clipboard);
    v.owner_panel.as_mut().unwrap().paste("Local instructions");
    let p = v.owner_panel.as_mut().unwrap();
    assert!(p.action_allowed(Action::Save));
    assert!(matches!(operation(p), Some(Operation::RenameBuiltinCategory { category, name })
        if category == "instructions" && name == "Local instructions"));

    d.revision += 1;
    let mut wrong = d.clone();
    wrong.category_names.insert("skills".into(), "Local instructions".into());
    let receipt = |doc: &OwnerDocument| p.form.as_ref().unwrap().receipt(p.doc.as_ref().unwrap(), doc, None);
    assert_eq!(receipt(&wrong), None);
    d.category_names.insert("instructions".into(), "Local instructions".into());
    wrong = d.clone();
    wrong.policy_revision += 1;
    assert_eq!(receipt(&wrong), None);
    p.finish(Ok(d), true);
    assert_eq!(p.select_after, Some(Target::BuiltinCategory("instructions")));
    assert_eq!(p.feedback(), "Display name saved · no provider change.");
    assert!(!p.paper_active());

    v.load(&[], None);
    assert_eq!(v.rows[v.row], node);
    assert_eq!(v.selection_label(), "Local instructions");
    assert_eq!(v.grouping.id(group), "instructions");
    assert_eq!(v.runtime.estimates[group], Some(7));
    assert_eq!(v.copy_text(false), "Loaded from selected root");
    assert!(!v.owner_tree.is_private(Some(node)));
}

#[test]
fn built_in_names_and_rename_drafts_do_not_survive_scope_change_or_revocation() {
    let mut v = Inspector::roster(managed(1), "A".into(), "");
    let mut d = live_doc("idle", "notebook");
    d.category_names.insert("instructions".into(), "Private display name".into());
    v.owner_panel.as_mut().unwrap().finish(Ok(d.clone()), false);
    v.load(&[], None);
    let group = runtime::group("instructions").unwrap();
    v.rebuild_at(Some(Node::Category(group)), None);
    v.open_work(Command::Edit);
    assert!(v.owner_panel.as_ref().unwrap().paper_active());

    let mut next = live_doc("same name, different epoch", "new notebook");
    next.live_scope.as_mut().unwrap().epoch = Uuid::from_u128(124);
    v.owner_panel.as_mut().unwrap().finish(Ok(next), false);
    v.load(&[], None);
    assert!(!v.owner_panel.as_ref().unwrap().paper_active());
    assert_eq!(v.grouping.label(group), "Instruction Files");

    v.owner_panel.as_mut().unwrap().finish(Ok(d), false);
    v.load(&[], None);
    assert_eq!(v.grouping.label(group), "Private display name");
    v.owner_panel.as_mut().unwrap().finish(Err(OwnerFailure::Denied.into()), false);
    v.load(&[], None);
    assert_eq!(v.grouping.label(group), "Instruction Files");
    assert!(!v.owner_command_allowed(Command::Edit));
}

#[test]
fn focused_reference_field_requires_explicit_view_and_pinned_owner_readback() {
    use herdr_trackr::inspection::owner::authored::Entry;
    use ratatui::{Terminal, backend::TestBackend};
    let raw = r#" { "name":"sample", "description" : "old", "parameters":{"type":"object","properties":{"p":{"type":"string","description":"old"}}} } "#;
    let id = Uuid::from_u128(41);
    let mut d = live_doc("v1", "not a descriptor");
    d.authored.entries.push(Entry { id, parent_id: None, name: "reference".into(), text: raw.into(), effect: Effect::Reference });
    let mut v = Inspector::roster(managed(1), "A".into(), "");
    v.owner_panel.as_mut().unwrap().finish(Ok(d.clone()), false);
    v.load(&[], None);
    let i = v.entries.iter().position(|e| e.text == raw).unwrap();
    v.expanded[v.entries[i].group] = true;
    v.rebuild_at(Some(Node::Entry(i)), None);
    let mut term = Terminal::new(TestBackend::new(110,32)).unwrap();
    let mut draw = |v: &mut Inspector| {
        v.hits.clear();
        term.draw(|f| { let area = f.area(); v.draw_viewer(f, &mut Scene::default(), area, [0;4]); }).unwrap();
    };
    let mut c = Clipboard::Memory(String::new());
    v.set_tab(0);
    draw(&mut v);
    assert!(v.hits.iter().any(|(_,h)| *h == Hit::ReferenceDocs));
    assert!(!v.hits.iter().any(|(_,h)| matches!(h, Hit::ToolFold(_) | Hit::ToolField(_))));
    v.key(key(KeyCode::Char('t')), &mut c);
    draw(&mut v);
    let mut found = false;
    // Navigation changes focus only, then Enter acts on exactly the pointed field.
    for _ in 0..v.hits.len()+1 {
        v.key(key(KeyCode::Tab), &mut c);
        if v.focus == viewer::FIELD_FOCUS {
            v.key(key(KeyCode::Enter), &mut c);
            found = true;
            break;
        }
        assert!(!v.owner_panel.as_ref().unwrap().paper_active());
    }
    assert!(found && v.owner_panel.as_ref().unwrap().paper_active());
    v.key(key(KeyCode::Esc), &mut c);
    draw(&mut v);
    // Use the pointer on each real field hit until we reach the nested description.
    let slots: Vec<_> = v.hits.iter().filter_map(|(r,h)| matches!(h, Hit::ToolField(_)).then_some(*r)).collect();
    for r in slots {
        v.mouse(MouseEvent { kind:MouseEventKind::Down(MouseButton::Left), column:r.x, row:r.y, modifiers:KeyModifiers::NONE }, &mut c);
        let panel = v.owner_panel.as_ref().unwrap();
        if panel.form.as_ref().and_then(|f| f.field.as_ref()).is_some_and(|f| f.label == "/parameters/properties/p/description") { break; }
        v.key(key(KeyCode::Esc), &mut c);
    }
    let p = v.owner_panel.as_mut().unwrap();
    assert_eq!(p.editor.as_ref().unwrap().input.text,"old");
    p.paper_key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL), &mut c);
    p.paste("new β");
    assert!(p.action_allowed(Action::Save));
    let expected = raw.replace(r#""description":"old""#, r#""description":"new β""#);
    assert!(matches!(operation(p), Some(Operation::Author { change: Change::EditEntry { id: target, text, effect:Effect::Reference } }) if target == id && text == expected));
    let mut receipt = d.clone(); receipt.revision += 1;
    receipt.authored.entries[0].text.clone_from(&expected);
    assert_eq!(p.form.as_ref().unwrap().receipt(&d,&receipt,p.editor.as_ref()), Some(Target::Entry(id)));
    receipt.authored.entries[0].text.push(' ');
    assert!(p.form.as_ref().unwrap().receipt(&d,&receipt,p.editor.as_ref()).is_none());
    // A new revision with identical source must not re-arm this form.
    d.revision += 1;
    p.finish(Ok(d),false);
    assert!(p.paper_active() && !p.action_allowed(Action::Save));
}

#[test]
fn stale_or_unknown_durable_save_keeps_copyable_bytes_but_never_rearms_the_write() {
    for lost_ack in [false,true] {
        let mut p = Panel::new(&managed(1), "");
        let mut d = doc(); let id = d.notes[0].id;
        p.finish(Ok(d.clone()),false);
        p.paper_point(Target::Note(id),1);
        p.paste("insert");
        let draft = "sinsertame";
        assert_eq!(p.editor.as_ref().unwrap().input.text,draft);
        if lost_ack { p.finish(Err(OwnerFailure::Unknown.into()),true); }
        else { d.revision += 1; }
        p.finish(Ok(d),false);
        assert!(p.paper_active() && !p.action_allowed(Action::Save));
        let mut c = Clipboard::Memory(String::new());
        for control in ['a','c','s'] {
            p.paper_key(KeyEvent::new(KeyCode::Char(control), KeyModifiers::CONTROL),&mut c);
        }
        assert_eq!(c.paste().unwrap(),draft);
        assert!(p.pending.is_none() && p.form.as_ref().unwrap().revision == 6);
    }
}

#[test]
fn nested_destinations_and_cascading_removal_are_id_scoped() {
    use herdr_trackr::inspection::owner::authored::Category;
    let (a,b,child) = (Uuid::from_u128(1),Uuid::from_u128(2),Uuid::from_u128(3));
    let cat = |id,parent_id| Category { id,parent_id,name:"Same".into() };
    let mut d = doc();
    d.authored.categories = vec![cat(a,None),cat(child,Some(a)),cat(b,None)];
    let mut p = Panel::new(&managed(1),"");
    p.finish(Ok(d),false);
    p.paper_command(Target::Category(a),Command::Delete);
    assert!(p.category_dialog());
    assert!(matches!(operation(&p),Some(Operation::Author { change: Change::DeleteSubtree { id } }) if id == a));
    let old = p.document().unwrap();
    let mut next = old.clone();
    next.revision += 1;
    next.authored.categories.remove(0);
    assert!(p.form.as_ref().unwrap().receipt(old,&next,None).is_none());
    next.authored.categories.remove(0);
    assert_eq!(p.form.as_ref().unwrap().receipt(old,&next,None),Some(Target::Root));
    p.act(Action::Cancel);
    p.paper_command(Target::Category(a),Command::Move);
    assert_eq!(p.form.as_ref().unwrap().destinations.iter().map(|p| p.0).collect::<Vec<_>>(),vec![None,Some(b)]);
    let mut c = Clipboard::Memory(String::new());
    p.paper_key(key(KeyCode::Down),&mut c);
    assert!(matches!(operation(&p), Some(Operation::Author { change:Change::Move { id,parent_id:Some(to) } }) if id == a && to == b));
    p.paper_key(key(KeyCode::Esc),&mut c);
    p.paper_command(Target::Category(child),Command::NewSubcategory);
    p.paste("Grandchild");
    assert!(matches!(operation(&p), Some(Operation::Author { change:Change::CreateCategory { parent_id:Some(to),name } }) if name == "Grandchild" && to == child));
}

#[test]
fn initial_paper_press_starts_a_grapheme_drag_and_multiline_replacement_is_undoable() {
    use ratatui::{Terminal,backend::TestBackend};
    let mut p = Panel::new(&managed(1),"");
    let raw = "αe\u{301}界xy\nsecond";
    p.finish(Ok(live_doc("first",raw)),false);
    // The second displayed cell starts the e+mark grapheme after a two-byte α.
    let mut rows = super::super::working::editor::Projection::default();
    rows.build(raw,72,false,None);
    p.paper_point(notebook(),rows.hit(0,1));
    let mut term = Terminal::new(TestBackend::new(72,22)).unwrap();
    let mut scene = Scene::default();
    term.draw(|f| { let area = f.area(); p.draw_paper(f,&mut scene,area); }).unwrap();
    let viewport = scene.native_text;
    assert!(!viewport.is_empty());
    for kind in [MouseEventKind::Drag(MouseButton::Left),MouseEventKind::Up(MouseButton::Left)] {
        p.paper_mouse(MouseEvent { kind,column:viewport.x+4,row:viewport.y,modifiers:KeyModifiers::NONE });
    }
    let mut c = Clipboard::Memory(String::new());
    p.paper_key(KeyEvent::new(KeyCode::Char('c'),KeyModifiers::CONTROL),&mut c);
    assert_eq!(c.paste().unwrap(),"e\u{301}界");
    p.paste("a\nb");
    assert_eq!(p.editor.as_ref().unwrap().input.text,"αa\nbxy\nsecond");
    p.paper_key(KeyEvent::new(KeyCode::Char('z'),KeyModifiers::CONTROL),&mut c);
    assert_eq!(p.editor.as_ref().unwrap().input.text,raw);
}

#[test]
fn deleting_a_sampled_category_never_removes_just_its_last_writable_message() {
    let mut view = Inspector::roster(managed(1),"Press".into(),"http://127.0.0.1:1");
    let mut doc = live_doc("one","one");
    let live = doc.live.as_mut().unwrap();
    live.snapshot.categories[0].id = "system_context".into();
    let entry = &mut live.snapshot.entries[0];
    entry.category = "system_context".into();
    entry.raw = Some("one".into());
    live.leaf_bindings.push(herdr_trackr::inspection::owner::LeafBinding { entry_index: 0, target_id:"context_notes".into() });
    let group = Node::Category(runtime::group("system_context").unwrap());
    view.owner_panel.as_mut().unwrap().finish(Ok(doc.clone()),false);
    view.load(&[],None);
    view.rebuild_at(Some(group),None);
    assert!(view.owner_command_allowed(Command::Delete));
    view.open_work(Command::Delete);
    let p = view.owner_panel.as_mut().unwrap();
    assert!(matches!(&p.mode, Mode::RemoveLive(t) if t.id.as_deref()==Some("context_notes")));
    p.act(Action::Cancel);
    let live = doc.live.as_mut().unwrap();
    live.stamp = "two".into();
    live.snapshot.entries.push(live.snapshot.entries[0].clone());
    p.finish(Ok(doc),false);
    view.load(&[],None);
    view.rebuild_at(Some(group),None);
    assert!(!view.owner_command_allowed(Command::Delete));
}

fn instruction_inputs() -> OwnerDocument {
    let mut doc = live_doc("sample", "");
    doc.live.as_mut().unwrap().request_inputs = Some(serde_json::from_value(serde_json::json!({
        "revision":"before","rows":[
            {"id":"alpha","category":"instructions","kind":"text","effect":"original","label":"AGENTS.md","text":"**撰** proof"},
            {"id":"beta","category":"instructions","kind":"text","effect":"original","label":"AGENTS.md","text":"**撰** proof"}
        ]
    })).unwrap());
    doc
}

fn greeting_doc(stamp: &str) -> OwnerDocument {
    use herdr_trackr::inspection::owner::authored::Entry;
    let mut d = live_doc(stamp, "notebook");
    d.authored.entries.push(Entry { id: Uuid::from_u128(71), parent_id: None, name: "Greeting".into(),
        text: "Hello".into(), effect: Effect::Reference });
    d
}

fn inline_greeting(t: &mut ratatui::Terminal<ratatui::backend::TestBackend>, c: &mut Clipboard) -> Inspector {
    let mut v = Inspector::roster(managed(1), "A".repeat(100), "");
    v.owner_panel.as_mut().unwrap().finish(Ok(greeting_doc("before")), false);
    v.load(&[], None);
    let i = v.entries.iter().position(|e| e.text == "Hello").unwrap();
    v.expanded[v.entries[i].group] = true;
    v.rebuild_at(Some(Node::Entry(i)), None);
    t.draw(|f| v.draw(f, &mut Scene::default())).unwrap();
    let area = v.paper.area;
    let (column, row) = (area.y..area.bottom()).find_map(|y| (area.x..area.right()).find(|&x|
        t.backend().buffer()[(x,y)].symbol() == "H").map(|x| (x,y))).unwrap();
    v.mouse(MouseEvent { kind: MouseEventKind::Down(MouseButton::Left), column, row, modifiers: KeyModifiers::NONE }, c);
    v.key(key(KeyCode::Char('!')), c);
    t.draw(|f| v.draw(f, &mut Scene::default())).unwrap();
    v
}

#[test]
fn inline_tab_choice_survives_same_scope_refresh_with_the_draft() {
    use ratatui::{Terminal, backend::TestBackend};
    for tab in [2, 0] {
        let mut t = Terminal::new(TestBackend::new(110, 24)).unwrap();
        let mut c = Clipboard::Memory(String::new());
        let mut v = inline_greeting(&mut t, &mut c);
        if tab == 2 {
            let r = v.hits.iter().find(|(_,h)| *h == Hit::Tab(2)).unwrap().0;
            v.mouse(MouseEvent { kind: MouseEventKind::Down(MouseButton::Left), column: r.x, row: r.y,
                modifiers: KeyModifiers::NONE }, &mut c);
        } else {
            v.key(key(KeyCode::F(5)), &mut c);
        }
        t.draw(|f| v.draw(f, &mut Scene::default())).unwrap();
        assert_eq!(v.tab, tab);
        v.owner_panel.as_mut().unwrap().finish(Ok(greeting_doc("after")), false);
        v.load(&[], None);
        t.draw(|f| v.draw(f, &mut Scene::default())).unwrap();
        assert_eq!(v.tab, tab);
        assert_eq!(v.owner_target(), Some(Target::Entry(Uuid::from_u128(71))));
        let p = v.owner_panel.as_ref().unwrap();
        assert!(p.inline());
        assert_eq!(p.editor.as_ref().unwrap().input.text, "!Hello");
    }
}

#[test]
fn inline_metadata_keys_scroll_the_reader_without_editing_the_draft() {
    use ratatui::{Terminal, backend::TestBackend};
    let mut t = Terminal::new(TestBackend::new(110, 24)).unwrap();
    let mut c = Clipboard::Memory(String::new());
    let mut v = inline_greeting(&mut t, &mut c);
    v.key(key(KeyCode::F(7)), &mut c);
    t.draw(|f| v.draw(f, &mut Scene::default())).unwrap();
    assert_eq!(v.tab, 2);
    assert!(v.max_scroll > 0);
    let page = usize::from(v.paper.area.height).min(v.max_scroll);
    for (code, expected) in [(KeyCode::PageDown, page), (KeyCode::PageUp, 0), (KeyCode::End, v.max_scroll),
        (KeyCode::Home, 0), (KeyCode::Down, 1), (KeyCode::Up, 0)] {
        v.key(key(code), &mut c);
        t.draw(|f| v.draw(f, &mut Scene::default())).unwrap();
        assert_eq!(v.scroll, expected, "{code:?}");
    }
    v.key(key(KeyCode::F(8)), &mut c);
    t.draw(|f| v.draw(f, &mut Scene::default())).unwrap();
    v.key(KeyEvent::new(KeyCode::Right, KeyModifiers::ALT), &mut c);
    assert!(v.horizontal > 0);
    v.key(KeyEvent::new(KeyCode::Left, KeyModifiers::ALT), &mut c);
    assert_eq!(v.horizontal, 0);
    v.key(key(KeyCode::Backspace), &mut c);
    v.key(key(KeyCode::Char('x')), &mut c);
    v.paste("ignored");
    assert_eq!(v.owner_panel.as_ref().unwrap().editor.as_ref().unwrap().input.text, "!Hello");
    v.key(key(KeyCode::F(6)), &mut c);
    v.key(key(KeyCode::Char('?')), &mut c);
    assert_eq!(v.owner_panel.as_ref().unwrap().editor.as_ref().unwrap().input.text, "!?Hello");
}

#[test]
fn inline_click_uses_the_pictured_grant_and_toolbar_preserves_the_native_draft() {
    use ratatui::{Terminal, backend::TestBackend};
    for tab in [0,1] {
        let mut v = Inspector::roster(managed(1),"Press".into(),"http://127.0.0.1:1");
        v.owner_panel.as_mut().unwrap().finish(Ok(instruction_inputs()),false);
        v.load(&[],None);
        let mut c = Clipboard::Memory(String::new());
        let mut t = Terminal::new(TestBackend::new(154,42)).unwrap();
        let draw = |v:&mut Inspector,t:&mut Terminal<TestBackend>| {
            t.draw(|f| v.draw(f,&mut Scene::default())).unwrap();
        };
        let press = |x,y| MouseEvent { kind:MouseEventKind::Down(MouseButton::Left), column:x, row:y,modifiers:KeyModifiers::NONE };
        let at = v.rows.iter().position(|&n| matches!(v.owner_tree.target(n), Some(Target::Request(_,id)) if id=="beta")).unwrap();
        v.activate(Hit::Row(at),&mut c);
        v.set_tab(tab);
        draw(&mut v,&mut t);
        let area = v.paper.area;
        let (x,y) = (area.y..area.bottom()).find_map(|y| (area.x..area.right()).find(|&x|
            t.backend().buffer()[(x,y)].symbol()=="p").map(|x|(x,y))).unwrap();
        let discard_hit = Hit::Action(InspectorAction::DiscardText);
        let clean = |v:&Inspector| !v.hits.iter().any(|(_, h)| *h == discard_hit);
        assert!(clean(&v));
        v.mouse(press(x,y),&mut c);
        draw(&mut v,&mut t);
        assert!(clean(&v));
        v.key(key(KeyCode::Char('!')),&mut c);
        v.key(key(KeyCode::Backspace),&mut c);
        draw(&mut v,&mut t);
        assert!(clean(&v));
        v.key(key(KeyCode::Char('!')),&mut c);
        draw(&mut v,&mut t);
        let panel = v.owner_panel.as_ref().unwrap();
        assert!(matches!(&panel.mode, Mode::Request(d) if d.id=="beta" && d.scope.epoch==Uuid::from_u128(123)));
        assert_eq!(panel.editor.as_ref().unwrap().input.text,"**撰** !proof");
        let slot = |v:&Inspector,h| v.hits.iter().find(|(_,a)| *a==h).unwrap().0;
        let save = slot(&v,Hit::Action(InspectorAction::SaveText));
        let discard = slot(&v,discard_hit);
        assert_eq!(slot(&v,Hit::Wrap).right(),discard.x);
        assert_eq!(discard.right(),save.x);
        if tab == 0 {
            let raw = slot(&v,Hit::Tab(1));
            v.mouse(press(raw.x+1,raw.y),&mut c);
        } else {
            v.key(key(KeyCode::F(5)),&mut c);
        }
        v.key(key(KeyCode::F(8)),&mut c);
        assert_eq!(v.tab,1-tab);
        assert!(v.working.nowrap);
        assert_eq!(v.owner_panel.as_ref().unwrap().editor.as_ref().unwrap().input.text,"**撰** !proof");
        v.key(key(KeyCode::BackTab),&mut c);
        assert_eq!(v.focus,InspectorAction::SaveText.focus());
        v.key(key(KeyCode::Left),&mut c);
        assert_eq!(v.focus,InspectorAction::DiscardText.focus());
        if tab == 0 { v.key(key(KeyCode::Enter),&mut c); }
        else { v.mouse(press(discard.x+1,discard.y),&mut c); }
        draw(&mut v,&mut t);
        assert!(clean(&v));
        assert!(v.owner_panel.as_ref().unwrap().editor.is_none());
        assert_eq!(v.copy_text(false),"**撰** proof");
    }
}

#[test]
fn blur_keeps_distinct_input_edits_without_writing_and_each_discard_is_scoped() {
    use ratatui::{Terminal, backend::TestBackend};
    let mut v = Inspector::roster(managed(1), "Print".into(), "private");
    v.owner_panel.as_mut().unwrap().finish(Ok(instruction_inputs()), false);
    v.load(&[], None);
    let mut c = Clipboard::Memory(String::new());
    let mut t = Terminal::new(TestBackend::new(180, 52)).unwrap();
    let draw = |v: &mut Inspector, t: &mut Terminal<TestBackend>| {
        t.draw(|f| v.draw(f, &mut Scene::default())).unwrap();
    };
    let click = |v: &mut Inspector, c: &mut Clipboard, hit: Hit| {
        let rect = v.hits.iter().find(|(_,h)| *h == hit).unwrap().0;
        v.mouse(MouseEvent { kind: MouseEventKind::Down(MouseButton::Left), column: rect.x+1,
            row: rect.y, modifiers: KeyModifiers::NONE }, c);
    };
    let [a, b] = ["alpha", "beta"].map(|id| v.rows.iter().position(|&n|
        matches!(v.owner_tree.target(n), Some(Target::Request(_,s)) if s == id)).unwrap());
    v.set_tab(1);
    for (i, next, prefix) in [(a,b,"First "), (b,a,"Second ")] {
        let Node::Entry(index) = v.rows[i] else { panic!() };
        assert!(v.owner_point(index, 0));
        v.focus = 2;
        v.paste(prefix);
        draw(&mut v,&mut t);
        click(&mut v,&mut c,Hit::Row(next));
        assert_eq!(v.row, next);
        assert!(v.owner_panel.as_ref().unwrap().pending.is_none());
    }
    assert_eq!(v.copy_text(false), "First **撰** proof");
    assert!(matches!(v.key(key(KeyCode::Esc), &mut c), Exit::Stay));
    draw(&mut v,&mut t);
    assert!(v.can_save_text() && v.can_save_all() && v.can_discard_all());
    click(&mut v,&mut c,Hit::Action(InspectorAction::DiscardText));
    assert_eq!(v.copy_text(false), "**撰** proof");
    assert!(!v.can_save_text() && v.can_discard_all());
    click(&mut v,&mut c,Hit::Row(b));
    assert_eq!(v.copy_text(false), "Second **撰** proof");
    let Node::Entry(index) = v.rows[b] else { panic!() };
    assert!(v.owner_point(index, 7));
    v.focus = 2;
    v.paste("updated ");
    assert_eq!(v.owner_panel.as_ref().unwrap().editor.as_ref().unwrap().input.text, "Second updated **撰** proof");
    draw(&mut v,&mut t);
    click(&mut v,&mut c,Hit::Action(InspectorAction::DiscardAll));
    assert_eq!(v.copy_text(false), "**撰** proof");
    let panel = v.owner_panel.as_ref().unwrap();
    assert!(panel.pending.is_none() && !panel.paper_active() && !v.can_save_all() && !v.can_discard_all());
}

#[test]
fn only_verified_sibling_receipts_advance_parked_request_grants() {
    let mut after = instruction_inputs();
    let live = after.live.as_mut().unwrap();
    live.stamp = "new-stamp".into();
    let inputs = live.request_inputs.as_mut().unwrap();
    inputs.revision = "new-revision".into();
    inputs.rows[0].text = Some("saved alpha".into());
    inputs.rows[0].effect = RequestEffect::Replaced;
    let target = Target::Request(Uuid::from_u128(123), "beta".into());
    for (write, changed) in [(true,false), (true,true), (false,false)] {
        let mut panel = Panel::new(&managed(1), "private");
        panel.finish(Ok(instruction_inputs()), false);
        panel.paper_point(target.clone(), 0);
        panel.inline_origin(0,0);
        panel.paste("beta draft ");
        assert!(panel.park_inline());
        let mut next = after.clone();
        if changed {
            next.live.as_mut().unwrap().request_inputs.as_mut().unwrap().rows[1].text = Some("external edit".into());
        }
        assert_eq!(panel.reconcile_drafts(&next,write,true), !write || changed);
        panel.doc = Some(next);
        if write && !changed {
            assert!(panel.can_save_parked(&target));
            assert!(panel.resume_draft(&target));
            assert!(matches!(&panel.mode, Mode::Request(d) if d.id == "beta" && d.revision == "new-revision" && d.stamp == "new-stamp"));
        } else {
            assert!(panel.parked_text(&target).is_none() && !panel.can_save_all());
        }
    }
}

#[test]
fn changing_owner_epoch_drops_parked_edits_and_never_retargets_equal_text() {
    let mut panel = Panel::new(&managed(1), "private");
    panel.finish(Ok(live_doc("v1","original")),false);
    panel.paper_point(notebook(),0);
    panel.inline_origin(0,0);
    panel.paste("unsaved ");
    assert!(panel.park_inline());
    let mut next = live_doc("v2","original");
    next.live_scope.as_mut().unwrap().epoch = Uuid::from_u128(444);
    panel.finish(Ok(next),false);
    assert!(panel.parked_text(&notebook()).is_none());
    assert!(!panel.can_save_all() && panel.pending.is_none());
}

#[test]
fn request_category_delete_pins_all_ids_and_stops_on_changed_neighbors() {
    let mut v = Inspector::roster(managed(1),"Press".into(),"http://127.0.0.1:1");
    v.owner_panel.as_mut().unwrap().finish(Ok(instruction_inputs()),false);
    v.load(&[],None);
    let mut c = Clipboard::Memory(String::new());
    let group = v.rows.iter().position(|&n| v.owner_tree.target(n)==Some(&Target::RequestGroup)).unwrap();
    v.activate(Hit::Row(group),&mut c);
    v.key(key(KeyCode::Delete),&mut c);
    assert!(v.owner_panel.as_ref().unwrap().category_dialog());
    v.key(key(KeyCode::Esc),&mut c);
    assert!(!v.owner_panel.as_ref().unwrap().paper_active());
    v.activate(Hit::Work(Command::Delete),&mut c);
    let p = v.owner_panel.as_mut().unwrap();
    assert!(p.category_dialog() && p.pending.is_none());
    let Mode::Request(d) = &p.mode else { panic!() };
    let id = d.id.clone();
    let mut next = instruction_inputs();
    let live = next.live.as_mut().unwrap();
    live.stamp = "next".into();
    let inputs = live.request_inputs.as_mut().unwrap();
    inputs.revision = "after".into();
    let changed = inputs.rows.iter_mut().find(|r| r.id == id).unwrap();
    changed.effect = RequestEffect::Excluded;
    changed.text = None;
    let mut concurrent = next.clone();
    concurrent.live.as_mut().unwrap().request_inputs.as_mut().unwrap().rows.iter_mut()
        .find(|r| r.id != id).unwrap().id = "substitute".into();
    assert!(p.advance_removal(&concurrent).is_err());
    assert!(p.advance_removal(&next).unwrap());
    assert!(matches!(&p.mode,Mode::Request(d) if d.id!=id && d.current(&next)));
}

fn observed_doc(raw: &str) -> OwnerDocument {
    let observation = serde_json::from_value(serde_json::json!({
        "session_id":"session-A", "request_inputs":{"revision":"source-revision","rows":[
            {"id":"a","kind":"text","category":"messages","label":"Body","effect":"original","text":raw},
            {"id":"b","kind":"json","category":"tools","label":"Schema","effect":"original","text":"{\"z\":2,\"a\":1}"},
            {"id":"c","kind":"image","category":"messages","label":"Attachment","effect":"original",
                "media":{"mime":"image/gif","data":"R0lGODlhAQABAAAAACw="}},
            {"id":"d","kind":"invariant","category":"tools","label":"Protected","effect":"protected","reason":"Content withheld"}
        ],"receipt":{"id":"receipt-1","sha256":"b".repeat(64),"bindings":[
            {"row":"a","path":"/messages/0/content/0/text"},{"row":"b","path":"/tools/0"},
            {"row":"c","path":"/messages/0/content/1"},{"row":"d","path":"/protected"}
        ]}}
    })).unwrap();
    OwnerDocument { request_observation: Some(observation),
        live_scope: Some(LiveScope { session_id:"session-A".into(), epoch:Uuid::from_u128(123) }), ..doc() }
}

#[test]
fn in_flight_inputs_are_reachable_typed_read_only_leaves_not_a_live_or_aggregate_body() {
    use ratatui::{Terminal,backend::TestBackend};
    let raw = "\n exact\tβ  \r\n";
    let mut v = Inspector::roster(managed(1), "A".into(), "");
    v.owner_panel.as_mut().unwrap().finish(Ok(live_doc("idle", "old target")), false);
    v.load(&[], None);
    let verified = v.runtime.sampled_at_ms;
    let selection = v.selection_label().to_owned();
    v.owner_panel.as_mut().unwrap().finish(Ok(observed_doc(raw)), false);
    v.load(&[], None);
    let p = v.owner_panel.as_ref().unwrap();
    assert!(p.status().contains("context last verified"));
    assert!(p.pin_preset(PresetTarget::Session).is_none() && matches!(p.next_read(), Operation::ReadSince { .. }));
    assert_eq!(v.runtime.sampled_at_ms, verified);
    assert_eq!(v.usage.capacity(), Some(12345));
    assert_eq!(v.selection_label(), selection);
    assert_eq!(v.copy_text(false), "Loaded from selected root");
    let mut c = Clipboard::Memory("unchanged".into());
    let root = v.rows.iter().position(|&n| v.owner_tree.target(n) == Some(&Target::RequestRoot)).unwrap();
    v.activate(Hit::Row(root), &mut c);
    v.key(key(KeyCode::Char('c')), &mut c);
    assert_eq!(c.paste().unwrap(), "unchanged");
    let mut term = Terminal::new(TestBackend::new(140, 35)).unwrap();
    let mut draw = |v: &mut Inspector| {
        v.hits.clear();
        term.draw(|f| { let area = f.area(); v.draw_viewer(f, &mut Scene::default(), area, [0;4]); }).unwrap();
        term.backend().buffer().content.iter().map(|cell| cell.symbol()).collect::<String>()
    };
    assert!(draw(&mut v).contains("This index is not the request body."));
    v.navigate_branch(true);
    for group in ["messages","tools"] {
        let at = v.rows.iter().position(|&n| matches!(n, Node::Category(g) if v.grouping.label(g) == group)).unwrap();
        v.activate(Hit::Disclosure(at), &mut c);
    }
    for (id,kind) in [("a","text"),("b","json"),("c","image"),("d","invariant")] {
        let at = v.rows.iter().position(|&n| matches!(v.owner_tree.target(n), Some(Target::Request(_,r)) if r == id)).unwrap();
        v.activate(Hit::Row(at), &mut c);
        assert_eq!(v.selection_source(), IN_FLIGHT);
        let Node::Entry(i) = v.rows[at] else { panic!("missing request leaf") };
        assert!(!v.owner_point(i,0));
        v.key(key(KeyCode::Char('e')), &mut c);
        let p = v.owner_panel.as_ref().unwrap();
        assert_eq!(p.feedback(), OBSERVED_READ_ONLY);
        assert!(p.editor.is_none() && !p.paper_active() && !v.working.active && p.pending.is_none());
        v.activate(Hit::Tab(2), &mut c);
        let meta = draw(&mut v);
        for value in [kind,"receipt-1","source-revision","Wire path","Local SHA256","session-A","no provider acknowledgement"] {
            assert!(meta.contains(value), "missing {value} on row {id}");
        }
        v.activate(Hit::Tab(1), &mut c);
        match id {
            "a" => assert_eq!(v.copy_text(false).as_bytes(), raw.as_bytes()),
            "b" => assert_eq!(v.copy_text(false), "{\"z\":2,\"a\":1}"),
            "c" => assert!(draw(&mut v).contains("47 49 46 38 39 61")),
            _ => assert!(v.copy_text(false).is_empty() && draw(&mut v).contains("Content withheld")),
        }
    }
    // Equal re-attestations preserve navigation; unlike idle reads they never establish a write cursor.
    v.owner_panel.as_mut().unwrap().finish(Ok(observed_doc(raw)), false);
    v.load(&[], None);
    assert!(matches!(v.owner_target(), Some(Target::Request(_, id)) if id == "d"));
    v.key(key(KeyCode::F(3)), &mut c);
    assert!(v.page == Page::Live && v.owner_panel.as_ref().unwrap().observing());
}

#[test]
fn busy_context_retains_authored_drafts_and_separately_fences_native_edits() {
    use herdr_trackr::inspection::owner::authored::Category;
    let mut p = Panel::new(&managed(1), "");
    let mut clipboard = Clipboard::Memory(String::new());
    let idle = live_doc("idle", "original");
    let busy = observed_doc("wire body");
    p.finish(Ok(idle), false);
    p.paper_command(Target::Generated, Command::New);
    p.paper_key(key(KeyCode::Char('c')), &mut clipboard);
    p.paste("While ");
    p.finish(Ok(busy.clone()), false);
    p.paste("working");
    assert!(p.action_allowed(Action::Save));
    assert!(matches!(operation(&p), Some(Operation::Author { change: Change::CreateCategory { parent_id: None, name } }) if name == "While working"));
    let category = Uuid::from_u128(32);
    let mut saved = busy.clone();
    saved.request_observation = None; // mutation replies never include the read-only observation
    saved.authored.categories.push(Category { id: category, parent_id: None, name: "While working".into() });
    saved.revision += 1;
    p.finish(Ok(saved.clone()), true);
    assert_eq!(p.take_selection(), Some(Target::Category(category)));
    saved.request_observation = busy.request_observation;
    p.finish(Ok(saved), false);
    p.paper_command(Target::Category(category), Command::Edit);
    p.paper_key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL), &mut clipboard);
    p.paste("Renamed while working");
    assert!(p.action_allowed(Action::Save));
    assert!(matches!(operation(&p), Some(Operation::Author { change: Change::Rename { id, name } }) if id == category && name == "Renamed while working"));
    p.paper_key(key(KeyCode::Esc), &mut clipboard);
    assert!(!p.paper_allowed(&notebook(), Command::Delete));
    p.paper_command(notebook(), Command::Edit);
    p.paper_key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL), &mut clipboard);
    p.paste("draft while working");
    p.act(Action::Save);
    assert!(p.stale && p.pending.is_none());
    assert_eq!(p.editor.as_ref().unwrap().input.text, "draft while working");
}

#[test]
fn observation_is_dropped_on_revocation_failed_refresh_epoch_change_or_unmatched_read() {
    let mut v = Inspector::roster(managed(1), "A".into(), "");
    let apply = |v: &mut Inspector, d| {
        v.owner_panel.as_mut().unwrap().finish(d, false);
        v.load(&[], None);
    };
    apply(&mut v, Ok(observed_doc("private first")));
    v.find = Some(find::Find::default());
    apply(&mut v, Ok(observed_doc("private second"))); // same scope and receipt identifiers, changed content
    assert!(v.find.is_none() && v.entries.iter().all(|e| e.text != "private first"));
    assert!(v.entries.iter().any(|e| e.text == "private second"));
    let mut new_root = observed_doc("private third");
    new_root.live_scope.as_mut().unwrap().epoch = Uuid::from_u128(124);
    apply(&mut v, Ok(new_root));
    assert!(v.entries.iter().all(|e| e.text != "private second"));
    apply(&mut v, Err(OwnerFailure::Unavailable.into()));
    assert!(!v.owner_panel.as_ref().unwrap().observing() && v.entries.iter().all(|e| e.text != "private third"));
    assert!(v.runtime.owner_epoch.is_none() && v.runtime.basis == Some(UNKNOWN));
    for invalid in 0..5 {
        let mut d = observed_doc("must not survive");
        match invalid {
            0 => d.live_scope = None,
            1 => d.live_unchanged = true,
            2 => d.request_observation.as_mut().unwrap().request_inputs.receipt = None,
            3 => d.request_observation.as_mut().unwrap().session_id = "wrong root".into(),
            _ => d.live = live_doc("idle", "bad mixed response").live,
        }
        apply(&mut v, Ok(d));
        assert!(v.owner_panel.as_ref().unwrap().document().is_none() && v.entries.is_empty());
    }
}
