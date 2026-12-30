//! One page for reading, caret placement and editing. Headings and inter-entry gaps
//! are presentation, never editable bytes. A category click identifies the exact entry.
use super::*;
use working::editor::Projection;
use std::time::{Duration, Instant};

struct Section { index: usize, start: usize, logical: usize, heading: Projection, projection: Projection }
type PaperKey = (Node, usize, Option<u16>, i64, Option<(usize,u64)>);
#[derive(Default)]
pub(in super::super) struct Paper {
    sections: Vec<Section>,
    key: Option<PaperKey>,
    measure: Option<(PaperKey, usize, usize)>,
    rows: usize,
    widest: usize,
    pub(in super::super) area: Rect,
    pub(super) rails: scrollbar::Rails,
    pub(in super::super) follow: bool,
    pub(in super::super) restore: Option<Mark>,
    drag: Option<usize>,
    click: Option<(Instant,usize,u16,u16)>,
    read_selection: Option<(usize,usize,usize)>,
}
impl Paper {
    // The caller matched the private source identity within the same owner scope. The raw
    // selection is a range in its original bytes: retain it only for byte-identical text.
    pub(in super::super) fn rebind_source_leaf(&mut self, old: usize, new: usize, before: &str, after: &str) -> bool {
        let Some((node, 1, ..)) = &mut self.key else { return false };
        let [section] = self.sections.as_mut_slice() else { return false };
        if *node != Node::Entry(old) || section.index != old || before != after { return false; }
        *node = Node::Entry(new);
        section.index = new;
        if let Some((i, _, _)) = &mut self.read_selection { *i = new; }
        self.drag = None;
        self.click = None;
        self.measure = None;
        true
    }

    pub(in super::super) fn local_scroll(&self, index: usize, scroll: usize) -> usize {
        self.sections.iter().find(|s| s.index == index).map_or(0, |s| scroll.saturating_sub(s.start))
    }

    pub(in super::super) fn clear_content(&mut self) {
        self.key = None; self.measure = None; self.sections.clear(); self.drag = None;
        self.click = None; self.read_selection = None;
    }
    fn section(&self, row: usize) -> Option<(&Section, usize)> {
        let i = self.sections.partition_point(|s| s.start <= row).checked_sub(1)?;
        let s=&self.sections[i]; let local=row-s.start;
        (local < s.projection.height()).then_some((s,local))
    }
    pub(super) fn lines(&self) -> usize {
        self.sections.last().map_or(0, |s| s.logical + s.projection.logical_count())
    }
}
impl Inspector {
    pub(in super::super) fn reading_mark(&self) -> Option<Mark> {
        if self.paper.key.is_some() {
            let (s, local) = self.paper.section(self.scroll)?;
            Some(Mark::Entry(s.index, s.projection.hit(local, self.horizontal)))
        } else {
            self.document.mark(self.scroll, self.horizontal).map(|(line, byte)| Mark::Line(line, byte))
        }
    }

    pub(super) fn restore_mark(&mut self) {
        let pos = match self.paper.restore.take() {
            Some(Mark::Entry(index, pos)) => self.paper.sections.iter().find(|s| s.index == index).map(|s| {
                let (row, col) = s.projection.position(pos);
                (s.start + row, col)
            }),
            Some(Mark::Line(line, byte)) => self.document.position(line, byte),
            None => None,
        };
        if let Some((row, col)) = pos {
            self.scroll = row;
            self.horizontal = if self.working.nowrap { col } else { 0 };
        }
    }
    fn layout_paper(&mut self, key: PaperKey) {
        let (node, tab, width, revision, version) = key;
        let same_page = self.paper.key.is_some_and(|old| (old.0,old.1,old.2,old.3)==(node,tab,width,revision));
        if self.paper.key!=Some(key) {
            if self.paper.key.is_none_or(|k| (k.0,k.1)!=(node,self.tab)) { self.paper.click=None; self.paper.drag=None; self.paper.read_selection=None; }
            let formatted=self.tab==0;
            self.paper.rows=0; self.paper.widest=0;
            let mut count=0;
            let mut logical = 0;
            for (index,e) in self.entries.iter().enumerate().filter(|(i,e)|node.contains(*i,e,&self.grouping)) {
                let gap = usize::from(count > 0);
                self.paper.rows += gap;
                logical += gap;
                if self.paper.sections.len()==count {
                    self.paper.sections.push(Section{index,start:0,logical:0,heading:Projection::default(),projection:Projection::default()});
                }
                let s=&mut self.paper.sections[count];
                let columns = width.map_or(usize::MAX, |w| usize::from(w.max(1)));
                if formatted {
                    if !same_page || s.index != index { s.heading.build(&e.label, columns, false, None); }
                    self.paper.rows += s.heading.height();
                    self.paper.widest = self.paper.widest.max(s.heading.widest());
                    logical += s.heading.logical_count();
                }
                let was_editing=self.paper.key.and_then(|k| k.4).is_some_and(|(i,_)| i==index);
                let editing=version.is_some_and(|(i,_)| i==index);
                if !same_page || s.index!=index || was_editing || editing {
                    let src = self.owner_tree.draft(self.owner_panel.as_ref(), index)
                        .unwrap_or_else(|| self.working.paper_text(index,&e.text));
                    s.projection.build(src, columns, formatted, None);
                }
                s.index=index; s.start=self.paper.rows;
                s.logical = logical;
                logical += s.projection.logical_count();
                self.paper.rows+=s.projection.height(); self.paper.widest=self.paper.widest.max(s.projection.widest());
                count+=1;
            }
            self.paper.sections.truncate(count); self.paper.key=Some(key);
        }
    }

    pub(super) fn paper_viewport(&mut self, area: Rect) -> scrollbar::Viewport {
        let Some(&node) = self.rows.get(self.row) else {
            self.paper.clear_content();
            return scrollbar::Viewport::new(area, 0, 0, !self.working.nowrap);
        };
        let (revision, version) = self.working.paper_version();
        let wrap = !self.working.nowrap;
        let mut key = (node, self.tab, wrap.then_some(area.width), revision, version);
        let old = self.paper.key;
        let anchor = self.paper.section(self.scroll).map(|(s,r)| (s.index, s.projection.hit(r, 0)));
        let (_, columns, rows) = match self.paper.measure {
            Some(m) if m.0 == key => m,
            _ => {
                self.layout_paper(key);
                *self.paper.measure.insert((key, self.paper.widest, self.paper.rows))
            }
        };
        let viewport = scrollbar::Viewport::new(area, columns, rows, wrap);
        key.2 = wrap.then_some(viewport.text.width);
        self.layout_paper(key);
        if old.is_some_and(|k| k.0 == node && k.1 == self.tab && k.2 != key.2)
            && let Some((index, pos)) = anchor
            && let Some(s) = self.paper.sections.iter().find(|s| s.index == index)
        {
            self.scroll = s.start + s.projection.position(pos).0;
        }
        viewport
    }

    pub(super) fn draw_paper(&mut self, f: &mut Frame, scene: &mut Scene, area: Rect, gutter: Option<Rect>) {
        let height=usize::from(area.height); let width=usize::from(area.width);
        self.max_scroll=self.paper.rows.saturating_sub(height);
        self.max_horizontal=if self.working.nowrap {self.paper.widest.saturating_sub(width)} else {0};
        let pose=self.working.paper_pose();
        let caret=pose.and_then(|(i,pos,_)| self.paper.sections.iter().find(|s|s.index==i).map(|s|{
            let (row,col)=s.projection.position(pos); (s.start+row,col)
        }));
        let follow = std::mem::take(&mut self.paper.follow);
        let focused = self.working.paper_focused();
        let (row, col) = caret.unwrap_or_default();
        if follow && focused { self.horizontal=self.horizontal.clamp(col.saturating_sub(width.saturating_sub(1)),col); }
        self.horizontal=self.horizontal.min(self.max_horizontal);
        let cursor = crate::tui::menu::editor_viewport(f.buffer_mut(), area, self.paper.rows,
            (row,col.saturating_sub(self.horizontal)), focused, &mut self.scroll, follow,
            Style::default().fg(FG).bg(PAPER), |row| {
                let Some((s,local))=self.paper.section(row) else {
                    let next = self.paper.sections.partition_point(|s| s.start <= row);
                    if self.tab == 0 && let Some(s) = self.paper.sections.get(next)
                        && let Some(local) = row.checked_sub(s.start - s.heading.height())
                    {
                        let mut line = s.heading.slice(local, &self.entries[s.index].label, None, self.horizontal, width);
                        for span in &mut line.spans { span.style = span.style.fg(LILAC); }
                        return line;
                    }
                    return ratatui::text::Line::default();
                };
                let sel=pose.filter(|p|p.0==s.index).and_then(|p|p.2).or_else(||
                    self.paper.read_selection.filter(|p| p.0==s.index).map(|(_,a,b)|(a.min(b),a.max(b))));
                let src = self.owner_tree.draft(self.owner_panel.as_ref(), s.index)
                    .unwrap_or_else(|| self.working.paper_text(s.index,&self.entries[s.index].text));
                s.projection.slice(local,src,sel,self.horizontal,width)
            });
        if let Some(g)=gutter {
            for y in 0..height.min(self.paper.rows.saturating_sub(self.scroll)) {
                let Some((s, local)) = self.paper.section(self.scroll + y) else { continue; };
                let Some(line) = s.projection.line_start(local) else { continue; };
                line_number(f, g, area.y + y as u16, s.logical + line);
            }
        }
        if focused { scene.native_text = area; }
        if let Some(pos)=cursor && caret.is_some() && (self.horizontal..=self.horizontal+width).contains(&col) {
            f.set_cursor_position(pos);
        }
    }

    pub(in super::super) fn locate_line(&self, query: &str) -> Option<(usize, usize)> {
        if self.paper.key.is_none() { return self.document.locate_line(query); }
        let line = query.parse::<usize>().ok()?.checked_sub(1)?;
        for s in &self.paper.sections {
            if line < s.logical {
                let (rows, lines) = if self.tab == 0 { (s.heading.height(), s.heading.logical_count()) } else { (0, 0) };
                let first = s.logical - lines;
                let start = s.start - rows;
                return Some((if line < first { start.saturating_sub(first - line) }
                    else { start + s.heading.line_row(line - first) }, 0));
            }
            if line < s.logical + s.projection.logical_count() {
                return Some((s.start + s.projection.line_row(line - s.logical), 0));
            }
        }
        None
    }

    pub(in super::super) fn copy_read_selection(&self, clipboard: &mut Clipboard) -> Option<Result<(),String>> {
        let (i,anchor,end)=self.paper.read_selection?;
        let (a,b)=(anchor.min(end),anchor.max(end));
        if a == b { return None; }
        let entry=self.entries.get(i)?;
        if !entry.available || entry.truncated || self.paper.key?.0!=*self.rows.get(self.row)? {return None;}
        let value=self.reader_text(i);
        let mut chars=value.char_indices();
        let first=chars.nth(a).map_or(value.len(),|p|p.0);
        let end=chars.nth(b-a-1).map_or(value.len(),|p|p.0);
        Some(clipboard.copy(&value[first..end]))
    }
    pub(in super::super) fn paper_move(&mut self, k: KeyEvent) -> bool {
        if self.tab == 2 && self.working.inline() && self.working.is_focused(working::Action::Editor) {
            let page = usize::from(self.paper.area.height.max(1));
            self.scroll = match k.code {
                KeyCode::PageUp => self.scroll.saturating_sub(page),
                KeyCode::PageDown => self.scroll.saturating_add(page).min(self.max_scroll),
                KeyCode::Home => 0,
                KeyCode::End => self.max_scroll,
                _ => return false,
            };
            return true;
        }
        if self.paper.key.is_none() || !self.working.paper_focused() || self.tab==2 {return false;}
        let delta=match k.code {
            KeyCode::Up|KeyCode::Down=>1,
            KeyCode::PageUp|KeyCode::PageDown=>usize::from(self.paper.area.height.saturating_sub(1).max(1)),
            _=>return false,
        };
        // Several key events can arrive before the next draw. Move through
        // the current draft, not row offsets cached before an edit or toggle.
        let mut key = self.paper.key.unwrap();
        (key.3, key.4) = self.working.paper_version();
        key.1 = self.tab;
        key.2 = (!self.working.nowrap).then_some(self.paper.area.width);
        self.layout_paper(key);
        let Some((index,caret,_))=self.working.paper_pose() else {return false;};
        let Some(section)=self.paper.sections.iter().find(|s|s.index==index) else {return false;};
        let p=&section.projection;
        let (row,col)=p.position(caret);
        let next=if matches!(k.code,KeyCode::Up|KeyCode::PageUp){row.saturating_sub(delta)}else{(row+delta).min(p.height()-1)};
        let pos=p.hit(next,col);
        if let Some(input)=self.working.paper_input(){
            let anchor=k.modifiers.contains(KeyModifiers::SHIFT).then_some(input.text_position().1.unwrap_or(caret));
            input.place_text_position(pos,anchor); self.paper.follow=true;
        }
        true
    }
    pub(in super::super) fn paper_mouse(&mut self,m:MouseEvent)->bool {
        if self.working.modal() || (self.working.active && !self.working.inline()) {return false;}
        let left=MouseButton::Left;
        if m.kind == MouseEventKind::Up(left) { self.paper.drag = None; }
        if self.paper.rails.mouse(m,&mut self.horizontal,&mut self.scroll) { self.paper.follow = false; return true; }
        let a=self.paper.area;
        if !view::contains(a,m.column,m.row) {return false;}
        let click = m.kind == MouseEventKind::Down(left) && m.modifiers.is_empty();
        if self.paper.key.is_none() {
            if !click || self.hit_at(m.column, m.row) != Some(Hit::Body) { return false; }
            let row = self.scroll + usize::from(m.row-a.y);
            if self.page == Page::Live && self.document_point(row, usize::from(m.column-a.x)) {
                self.focus = 2;
                self.notice.clear();
                return true;
            }
            if row < self.document.height() { self.show_read_only(m); }
            return false;
        }
        match m.kind {
            MouseEventKind::ScrollLeft|MouseEventKind::ScrollRight => {self.pan(m.kind==MouseEventKind::ScrollRight);return true;}
            MouseEventKind::ScrollUp|MouseEventKind::ScrollDown => {self.scroll=if m.kind==MouseEventKind::ScrollDown {(self.scroll+3).min(self.max_scroll)} else {self.scroll.saturating_sub(3)};return true;}
            MouseEventKind::Down(MouseButton::Left)|MouseEventKind::Drag(MouseButton::Left)=>{}, _=>return false,
        }
        let Some((s,row))=self.paper.section(self.scroll+usize::from(m.row-a.y)) else {
            if self.working.inline() && m.kind == MouseEventKind::Down(left) { self.working.blur(); }
            return true;
        };
        let index=s.index; let pos=s.projection.hit(row,self.horizontal+usize::from(m.column-a.x)); let bounds=s.projection.bounds(row);
        let dragging=m.kind==MouseEventKind::Drag(left);
        if dragging && self.paper.drag!=Some(index) {return true;}
        let now=Instant::now();
        let line=!dragging && self.tab==1 && self.paper.click.is_some_and(|(t,i,x,y)|i==index && x==m.column && y==m.row && now.duration_since(t)<Duration::from_millis(500));
        if self.page == Page::Live && click && self.owner_point(index, pos) {
            self.focus = 2;
            return true;
        }
        if self.page != Page::History || self.runtime.basis.is_some() || self.return_view.is_some() {
            if click { self.show_read_only(m); }
            self.focus=2;
            let anchor = self.paper.read_selection.filter(|p| p.0 == index && (dragging || m.modifiers.contains(KeyModifiers::SHIFT)))
                .map_or(pos, |(_,anchor,_)| anchor);
            self.paper.read_selection=Some(if line {(index,bounds.0,bounds.1)} else {(index,anchor,pos)});
            if !dragging {
                self.paper.drag = Some(index);
                self.paper.click=(!line).then_some((now,index,m.column,m.row));
            }
            return true;
        }
        if self.working.paper_entry()!=Some(index) {
            if dragging || self.working.active && !self.working.leave_inline() {return true;}
            self.working.resume_snapshot(index, self.tab);
            if !self.working.inline() {
                self.working.launch(working::Command::Write,Some(self.grouping.id(self.entries[index].group)),Some(index),Some(&self.entries),self.tab);
            }
        }
        let Some(input)=self.working.paper_input() else {
            if click { self.show_read_only(m); }
            return true;
        };
        if line {input.place_text_position(bounds.1,Some(bounds.0));self.paper.click=None;self.paper.drag=None;}
        else {
            let (caret,anchor)=input.text_position(); let extend=dragging || m.modifiers.contains(KeyModifiers::SHIFT);
            input.place_text_position(pos,Some(if extend {anchor.unwrap_or(caret)} else {pos}));
            if !dragging {self.paper.click=Some((now,index,m.column,m.row)); self.paper.drag=Some(index);}
        }
        self.focus=2; true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::{backend::TestBackend, Terminal};

    #[test]
    fn clicking_between_sibling_entries_keeps_both_edits_visible_until_discard() {
        let mut v = Inspector::new(Owner::Managed(Uuid::nil(), Uuid::nil()), "owner".into());
        v.task_id = Some(Uuid::nil());
        for label in ["Task title", "Task request"] {
            v.entries.push(Entry { group: 5, label: label.into(), text: "original".into(), tool: None,
                formatted: None, estimate: None, available: true, truncated: false, timestamp_ms: None });
        }
        v.rebuild();
        v.row = v.rows.iter().position(|n| *n == Node::Category(5)).unwrap();
        v.set_tab(1);
        let mut term = Terminal::new(TestBackend::new(140, 48)).unwrap();
        let mut draw = |v: &mut Inspector| { term.draw(|f| v.draw(f, &mut Scene::default())).unwrap(); };
        draw(&mut v);
        let area = v.paper.area;
        let click = |row| MouseEvent { kind: MouseEventKind::Down(MouseButton::Left), column: area.x,
            row: area.y + row, modifiers: KeyModifiers::NONE };
        let mut clip = Clipboard::Memory(String::new());
        for (index, text) in ["first\n", "second\n"].into_iter().enumerate() {
            let row = v.paper.sections[index].start;
            v.mouse(click(row as u16), &mut clip);
            v.paste(text);
            draw(&mut v);
        }
        assert_eq!(v.copy_text(false).as_ref(), "first\noriginal\n\nsecond\noriginal");
        let gap = v.paper.sections[1].start - 1;
        v.mouse(click(gap as u16), &mut clip);
        v.paste("ignored");
        assert!(!v.working.paper_focused());
        assert_eq!(v.working.paper_text(1, ""), "second\noriginal");
        v.mouse(click(0), &mut clip);
        assert!(v.working.can_save_text());
        v.working.save_text();
        v.working.discard_all();
        draw(&mut v);
        assert_eq!(v.copy_text(false).as_ref(), "first\noriginal\n\noriginal");
        assert_eq!(v.paper.sections[1].projection.logical_count(), 1);
        assert!(v.entries.iter().all(|e| e.text == "original"));
    }

    #[test]
    fn click_edits_the_pictured_entry_without_replacing_the_category_page() {
        let mut v=Inspector::new(Owner::Managed(Uuid::nil(),Uuid::nil()),"SYNTHETIC".into());
        v.task_id=Some(Uuid::nil());
        let long=format!("{}猫 tail", "0123456789".repeat(30));
        for (label,src) in [("Task title","unchanged sibling"),("Task request",long.as_str())] {
            v.entries.push(Entry{group:5,label:label.into(),text:src.into(),tool:None,formatted:None,estimate:None,available:true,truncated:false,timestamp_ms:None});
        }
        v.rebuild();v.row=v.rows.iter().position(|n|*n==Node::Category(5)).unwrap();
        let mut term=Terminal::new(TestBackend::new(140,48)).unwrap();
        let mut draw=|v:&mut Inspector| {term.draw(|f|v.draw(f,&mut Scene::default())).unwrap();};
        let mut clip=Clipboard::Memory(String::new());
        let click=|kind,x,y|MouseEvent{kind,column:x,row:y,modifiers:KeyModifiers::NONE};
        let down=MouseEventKind::Down(MouseButton::Left);
        for tab in [0,1] {
            v.set_tab(tab);draw(&mut v);
            let before=v.paper.area; let title=v.paper.sections[0].start as u16;
            v.mouse(click(down,before.x+1,before.y+title),&mut clip);draw(&mut v);
            assert_eq!(v.paper.area,before);assert_eq!(v.paper.sections.len(),2);
            assert_eq!(v.working.paper_pose(),Some((0,1,None)));
            v.key(KeyEvent::from(KeyCode::Esc),&mut clip);
        }
        draw(&mut v);
        v.key(KeyEvent::from(KeyCode::F(8)), &mut clip);
        draw(&mut v);
        let rail=v.paper.rails.horizontal.area();
        v.mouse(click(down,rail.x+1,rail.y),&mut clip);
        v.mouse(click(MouseEventKind::Drag(MouseButton::Left),rail.right()-2,rail.y),&mut clip);
        v.mouse(click(MouseEventKind::Up(MouseButton::Left),rail.right()-2,rail.y),&mut clip);
        draw(&mut v);assert_eq!(v.horizontal,v.max_horizontal);assert!(v.horizontal>100);
        let at=(v.paper.area.x+2,v.paper.area.y+v.paper.sections[1].start as u16);
        v.mouse(click(down,at.0,at.1),&mut clip);draw(&mut v);
        v.mouse(click(down,at.0,at.1),&mut clip);
        v.key(KeyEvent::new(KeyCode::Char('c'),KeyModifiers::CONTROL),&mut clip);
        assert_eq!(clip.paste().unwrap(),long);
        v.paste("replacement");v.key(KeyEvent::new(KeyCode::Char('s'),KeyModifiers::CONTROL),&mut clip);
        v.key(KeyEvent::from(KeyCode::Esc),&mut clip);draw(&mut v);
        assert_eq!(v.working.paper_text(1,&v.entries[1].text),"replacement");
        assert_eq!(v.entries[1].text,long);
        assert_eq!(v.working.paper_text(0,&v.entries[0].text),"unchanged sibling");
    }
}

#[cfg(test)]
mod wrap_tests {
    use super::*;
    use ratatui::{backend::TestBackend, Terminal};

    #[test]
    fn wrap_keeps_source_lines_selection_and_dirty_input_across_mouse_and_keyboard() {
        let mut v = Inspector::new(Owner::Managed(Uuid::nil(), Uuid::nil()), "owner".into());
        let raw = format!("  `literal` **raw** {}  \r\n\tTARGET", "猫".repeat(28));
        v.task_id = Some(Uuid::nil());
        v.entries.push(Entry {
            group: 5, tool: None, label: "Task request".into(), estimate: None, text: raw.clone(), formatted: None,
            available: true, truncated: false, timestamp_ms: None,
        });
        v.rows = vec![Node::Entry(0)];
        v.row = 0;
        let mut terminal = Terminal::new(TestBackend::new(42, 12)).unwrap();
        let draw = |v: &mut Inspector, term: &mut Terminal<TestBackend>| {
            v.hits.clear();
            term.draw(|f| {
                let mut scene = Scene::default();
                v.viewer_toolbar(f, &mut scene, Rect::new(0, 0, 42, 1));
                v.draw_reader(f, &mut scene, Rect::new(0, 1, 28, 11));
            }).unwrap();
        };
        draw(&mut v, &mut terminal);
        let area = v.paper.area;
        let target = v.locate_line("2").unwrap().0;
        assert!(target >= 2);
        let buffer = terminal.backend().buffer();
        let gutter = |row: usize| (0..area.x).map(|x| buffer[(x, area.y + row as u16)].symbol()).collect::<String>();
        assert_eq!(gutter(0).trim(), "1");
        for row in 1..target { assert!(gutter(row).trim().is_empty()); }
        assert_eq!(gutter(target).trim(), "2");
        let first: String = (area.x..area.right()).map(|x| buffer[(x,area.y)].symbol()).collect();
        assert!(first.starts_with("  `literal` **raw** "));
        assert!(v.paper.rails.horizontal.area().is_empty());
        let down = |x,y| MouseEvent { kind: MouseEventKind::Down(MouseButton::Left), column: x, row: y, modifiers: KeyModifiers::NONE };
        let mut clipboard = Clipboard::Memory(String::new());
        v.mouse(down(area.x+3, area.y), &mut clipboard);
        v.paste("é");
        v.working.paper_input().unwrap().place_text_position(9, Some(2));
        let pose = v.working.paper_pose();
        let dirty = v.working.paper_text(0, &raw).to_owned();
        assert_ne!(dirty, raw);
        draw(&mut v, &mut terminal);
        let wrap = v.hits.iter().find(|(_, hit)| *hit == Hit::Wrap).unwrap().0;
        v.mouse(down(wrap.x, wrap.y), &mut clipboard);
        draw(&mut v, &mut terminal);
        assert_eq!(v.working.paper_pose(), pose);
        assert!(!v.paper.rails.horizontal.area().is_empty());
        assert_eq!(v.locate_line("2").unwrap().0, 1);
        v.key(KeyEvent::from(KeyCode::F(8)), &mut clipboard);
        draw(&mut v, &mut terminal);
        assert!(v.paper.rails.horizontal.area().is_empty());
        assert_eq!(v.working.paper_pose(), pose);
        assert_eq!(v.copy_text(false).as_ref(), dirty);
        assert_eq!(v.entries[0].text, raw);
    }
}
