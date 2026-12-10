use super::*;
use ratatui::{Terminal, backend::TestBackend};

fn task(id: u128, owner: u128, request: &str, state: &str) -> Task {
    serde_json::from_value(serde_json::json!({"id":Uuid::from_u128(id), "project_id":Uuid::nil(),
        "title":format!("Task {id}"), "task_kind":"standard", "model":"provider/test", "agent_id":Uuid::from_u128(owner),
        "description":request, "status":"todo", "execution_state":state})).unwrap()
}
fn ctl(ch: char) -> KeyEvent { KeyEvent::new(KeyCode::Char(ch), KeyModifiers::CONTROL) }
fn key(view: &mut Inspector, code: KeyCode, c: &mut Clipboard) { view.key(KeyEvent::from(code), c); }
fn query(v: &mut Inspector, s: &str, c: &mut Clipboard) {
    v.key(ctl('f'), c); v.paste(s);
}
fn state(v: &Inspector) -> (usize,usize) { let f = v.find.as_ref().unwrap(); (f.current, f.total) }

#[test]
fn empty_agent_exposes_neither_placeholder_categories_nor_a_neighbors_text() {
    let foreign = [task(31,2,"hidden sentinel", "idle")];
    let mut view = Inspector::new(Owner::Managed(Uuid::nil(),Uuid::from_u128(1)), "empty".into());
    let mut clipboard = Clipboard::Memory(String::new());
    view.load(&foreign,None);
    query(&mut view,"System Prompt",&mut clipboard);
    assert_eq!(state(&view),(0,0));
    query(&mut view,"sentinel",&mut clipboard);
    assert_eq!(state(&view),(0,0));
}

#[test]
fn unicode_matches_remain_original_nonoverlapping_byte_ranges() {
    let source = "🌿 İbis i\u{307}bis · Σςσ · ÉéÉ";
    for (q, expected) in [("i\u{307}b", vec!["İb", "i\u{307}b"]), ("σ", vec!["Σ", "ς", "σ"]), ("éé", vec!["Éé"])] {
        let result = Needle::new(q).ranges(source);
        assert_eq!(result.into_iter().map(|r| &source[r]).collect::<Vec<_>>(), expected);
    }
    assert_eq!(Needle::new("ababac").ranges("ababababac"), [4..10]);
}

#[test]
fn live_find_steps_each_occurrence_across_tasks_without_moving_the_source() {
    let tasks = [task(10,1,"original", "running"), task(11,1,"left café café right", "idle"), task(12,2,"café", "idle")];
    let mut v = Inspector::new(Owner::Managed(Uuid::nil(),Uuid::from_u128(1)), "Agent".into());
    v.load(&tasks,None);
    let row = v.row;
    let mut c = Clipboard::Memory("untouched".into());
    key(&mut v, KeyCode::Char('f'), &mut c);
    assert!(v.find.is_none());
    v.key(ctl('f'), &mut c); v.load(&tasks,None);
    key(&mut v, KeyCode::Char('C'), &mut c); v.paste("AFÉ");
    assert_eq!(state(&v), (0,2));
    let mut tty = Terminal::new(TestBackend::new(70,9)).unwrap();
    tty.draw(|f| { let area=f.area(); v.draw_find(f,&mut Scene::default(),area); }).unwrap();
    let frame = tty.backend().buffer();
    let rows: Vec<String> = (0..9).map(|y| (0..70).map(|x| frame[(x,y)].symbol()).collect()).collect();
    assert!(rows.iter().any(|s| s.contains("⌕ Find: CAFÉ")));
    assert!(rows.iter().any(|s| s.contains("< 1/2 >")));
    assert!(rows.iter().any(|s| s.contains("Task 11 / User Messages / Task request")));
    assert!(rows.iter().any(|s| s.contains("left café café right")));
    key(&mut v, KeyCode::Right, &mut c);
    assert!(v.find.as_ref().unwrap().cursor == Cursor::Steps);
    assert_eq!(state(&v), (0,2)); // Navigation does not advance the result.
    key(&mut v, KeyCode::Left, &mut c);
    assert!(v.find.as_ref().unwrap().cursor == Cursor::Query);
    assert_eq!(state(&v), (0,2));
    let button = v.hits.iter().find(|(_,h)| *h == Hit::FindStep(true)).unwrap().0;
    v.mouse(MouseEvent { kind: MouseEventKind::Down(MouseButton::Left), modifiers: KeyModifiers::NONE, column:button.x, row:button.y },&mut c);
    assert_eq!(state(&v), (1,2));
    key(&mut v,KeyCode::Enter,&mut c); assert_eq!(state(&v), (0,2));
    v.key(KeyEvent::new(KeyCode::Enter,KeyModifiers::SHIFT), &mut c); assert_eq!(state(&v), (1,2));
    v.key(KeyEvent::new(KeyCode::Left,KeyModifiers::SHIFT), &mut c); assert_eq!(state(&v), (0,2));
    key(&mut v, KeyCode::Char('>'), &mut c); assert_eq!(state(&v), (1,2));
    // Clicking the passage must not activate the paper/editor behind it.
    v.mouse(MouseEvent { kind: MouseEventKind::Down(MouseButton::Left), modifiers: KeyModifiers::NONE, column:5, row:4 }, &mut c);
    assert_eq!(state(&v), (1,2));
    query(&mut v,"no result",&mut c); assert_eq!(state(&v), (0,0));
    query(&mut v,"Task request",&mut c); assert_eq!(state(&v), (0,2));
    query(&mut v,"System Prompt",&mut c); assert_eq!(state(&v), (0,0));
    key(&mut v,KeyCode::Esc,&mut c);
    assert!(v.find.is_none()); assert_eq!(v.row,row); assert_eq!(v.task_id, Some(tasks[0].id));
    assert_eq!(v.copy_text(false), "original"); assert!(matches!(c, Clipboard::Memory(s) if s == "untouched"));
}

#[test]
fn reassignment_and_pinned_selection_never_reveal_a_neighbors_bytes() {
    let mut tasks = [task(1,1,"needle", "running"), task(2,1,"needle", "idle"),task(3,2,"needle", "idle")];
    let mut v = Inspector::new(Owner::Managed(Uuid::nil(),Uuid::from_u128(1)),"owner".into());
    let mut c=Clipboard::Memory(String::new());
    v.load(&tasks,None); query(&mut v,"needle",&mut c); v.load(&tasks,None); assert_eq!(state(&v),(0,2));
    tasks[1].description=Some("edited".into()); v.load(&tasks,None); assert_eq!(state(&v),(0,1));
    query(&mut v,"edited",&mut c); assert_eq!(state(&v),(0,1));
    tasks[1].agent_id = Some(Uuid::from_u128(2)); v.load(&tasks,None); assert_eq!(state(&v),(0,0));
    let mut pinned=Inspector::new(Owner::pinned(&tasks[2]),"pinned".into());
    pinned.load(&tasks,None); query(&mut pinned,"needle",&mut c); pinned.load(&tasks,None);
    assert_eq!(state(&pinned),(0,1));
    tasks[2].agent_id = Some(Uuid::from_u128(1)); pinned.load(&tasks,None);
    assert!(pinned.find.is_none()); assert!(pinned.task_id.is_none());
}

#[test]
fn authorized_projection_never_falls_back_or_searches_withheld_entries() {
    let tasks = [task(1,1,"fallback", "running"), task(2,1,"sibling", "idle")];
    let mut v = Inspector::new(Owner::Managed(Uuid::nil(),Uuid::from_u128(1)), "agent".into());
    v.task_id = Some(tasks[0].id); v.runtime.basis = Some("OMP runtime sample");
    v.tools.push("scoped tool".into());
    for (available,label,value) in [(true,"scoped label","disclosed twice twice"),(false,"withheld label","withheld bytes")] {
        v.entries.push(Entry { group:9, label:label.into(), tool:Some(0), text:value.into(), available,
            truncated:true, estimate:None, formatted:None,timestamp_ms:None });
    }
    let mut c=Clipboard::Memory(String::new());
    v.key(ctl('f'), &mut c); v.refresh_find(&tasks);
    for (q,n) in [("fallback",0),("sibling",0),("withheld",0),("scoped tool",1),("scoped label",1),("twice",2)] {
        query(&mut v,q,&mut c); assert_eq!(state(&v),(0,n),"{q}");
    }
    v.runtime.basis=Some("Unavailable"); v.find.as_mut().unwrap().invalidate(); v.refresh_find(&tasks);
    assert_eq!(state(&v),(0,0));
}

#[test]
fn scoped_source_label_and_bytes_never_enter_find_or_a_public_working_copy() {
    let mut v = Inspector::new(Owner::Managed(Uuid::nil(), Uuid::nil()), "Owner".into());
    v.page = Page::Live;
    v.runtime.basis = Some("Live OMP context");
    v.runtime.owner_epoch = Some(Uuid::nil());
    v.replace_contents(None, vec![], vec![], vec![herdr_trackr::inspection::owner::LocalSource {
        id: "1".repeat(64), kind: LocalSourceKind::CurrentFile, category: "skills".into(),
        label: "private skill name".into(), raw: "private source body".into(),
    }]);
    let mut clipboard = Clipboard::Memory(String::new());
    for needle in ["private skill name", "private source body"] {
        query(&mut v, needle, &mut clipboard);
        v.refresh_find(&[]);
        assert_eq!(state(&v), (0, 0));
    }
    v.working.launch(working::Command::Write, Some("skills"), Some(0), Some(&v.entries), 1);
    assert!(!v.working.active && !v.working.has_snapshot());
}

#[test]
fn find_never_dispatches_search_text_into_the_unsaved_editor() {
    let tasks = [task(1,1,"replace this", "running"),task(2,1,"different task", "idle")];
    let mut v=Inspector::new(Owner::Managed(Uuid::nil(),Uuid::from_u128(1)),"owner".into());
    let mut c=Clipboard::Memory(String::new()); v.load(&tasks,None);
    v.open_work(working::Command::Write); assert!(v.working.inline());
    v.key(ctl('a'),&mut c); v.paste("unsaved text");
    let pos=v.working.paper_pose(); let original=v.entries[1].text.clone();
    v.key(ctl('f'),&mut c); v.load(&tasks,None); v.paste("different task"); assert_eq!(state(&v),(0,1));
    query(&mut v,"unsaved text",&mut c); assert_eq!(state(&v),(0,1));
    query(&mut v,&tasks[0].id.to_string(),&mut c); assert_eq!(state(&v),(0,1));
    query(&mut v,"replace this",&mut c); assert_eq!(state(&v),(0,0));
    key(&mut v,KeyCode::Esc,&mut c);
    assert!(v.working.inline()); assert_eq!(v.working.paper_pose(),pos);
    assert_eq!(v.working.paper_text(1,&original),"unsaved text"); assert_eq!(v.entries[1].text,"replace this");
}

#[test]
fn collapsed_custom_subcategory_is_a_source_even_when_its_row_is_absent() {
    let tasks = [task(1,1,"text", "idle")];
    let mut v=Inspector::new(Owner::pinned(&tasks[0]),"pinned".into());
    let mut c=Clipboard::Memory(String::new()); v.load(&tasks,None);
    v.working.launch(working::Command::NewSubcategory, Some("user"), None, Some(&v.entries), 1);
    Terminal::new(TestBackend::new(80,24)).unwrap()
        .draw(|f| v.draw_dialog(f,&mut Scene::default())).unwrap();
    v.paste("Compiler compiler"); key(&mut v, KeyCode::Enter, &mut c); v.sync_grouping();
    v.expanded.fill(false); v.rebuild(); assert!(!v.rows.iter().any(|r| matches!(r, Node::Category(g) if v.grouping.label(*g) == "Compiler compiler")));
    query(&mut v,"compiler",&mut c); v.load(&tasks,None);
    assert_eq!(state(&v),(0,2));
    let find=v.find.as_ref().unwrap(); let (field,_) = find.active().unwrap();
    assert_eq!(field.source.breadcrumb(&v,&find.public), "Task 1 / User Messages / Compiler compiler");
}
