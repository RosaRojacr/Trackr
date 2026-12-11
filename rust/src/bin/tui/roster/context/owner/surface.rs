use super::*;
use crate::tui::{menu::ButtonState, roster::roster_button};
use paper::Control;

impl Panel {
    /// Only the right-hand paper changes; the owner, tree and selection remain visible.
    pub(in super::super) fn draw_paper(&mut self, f: &mut Frame, scene: &mut Scene, area: Rect) {
        self.hits.clear();
        self.controls.clear();
        let area = panel(f, scene, area, PAPER, view::MENU_SELECTED_BORDER);
        let [head, effect, body, status, footer] = Layout::vertical([
            Constraint::Length(1), Constraint::Length(1), Constraint::Min(1),
            Constraint::Length(1), Constraint::Length(if area.height > 12 { 3 } else { 1 }),
        ]).areas(area);
        let intent = self.form.as_ref().map(|form| form.intent);
        let (caption, description) = match (&self.mode, intent) {
            (Mode::Edit(t), _) if t.id.is_none() => ("Add live text", "Append to the current OMP context · not a policy note"),
            (Mode::Edit(t), _) if t.id.as_deref() == Some("message_tip") =>
                ("Replace active tip · operator user message", "New sibling branch; the original message and any signature are preserved."),
            (Mode::Edit(_), _) => ("Edit live text", "Changes the current OMP context"),
            (Mode::RemoveLive(t), _) if t.id.as_deref() == Some("message_tip") =>
                ("Remove active tip?", "Moves the active branch; the original message is retained."),
            (Mode::RemoveLive(_), _) => ("Remove live entry?", "Changes the current OMP context"),
            (Mode::Request(d), _) => match d.action {
                RequestAction::Replace if d.image => ("Replace request image", "Enter a local PNG, JPEG, GIF or WebP path. Only its bytes go to the selected owner."),
                RequestAction::Replace => ("Replace request input", "Changes only this source in future requests, not its historical record."),
                RequestAction::Exclude => ("Exclude request input?", "Omit the selected source from future requests. No tool is replayed."),
                RequestAction::Restore if d.expired => ("Discard expired request edit?", "The source grant expired. Only the pending override will be cleared."),
                RequestAction::Restore => ("Restore request input?", "Use the original source on future requests. No history changes."),
            },
            (_, Some(Intent::Choose)) => ("New owner content", "Choose what to create and where it takes effect"),
            (_, Some(Intent::Category)) => ("New category", "Organizes owner content only · not sent to the provider"),
            (_, Some(Intent::Entry)) => ("New entry", "Named authored content · choose its effect below"),
            (_, Some(Intent::Rename)) if self.form.as_ref().is_some_and(|form| matches!(form.target, Target::BuiltinCategory(_))) =>
                ("Rename built-in category", "Display name only · context and provider requests are unchanged"),
            (_, Some(Intent::Rename)) => ("Rename", "Changes only the name · no provider effect"),
            (_, Some(Intent::Body)) => ("Edit authored entry", "Change the body or its future-request effect"),
            (_, Some(Intent::ToolField)) => ("Edit tool field", "Private reference only · no changes to the registered tool"),
            (_, Some(Intent::Note)) => ("New policy note", "Adds an independent instruction for an eligible future request"),
            (_, Some(Intent::PolicyBody)) => ("Edit policy note", "Changes a future-request instruction · not live OMP text"),
            (_, Some(Intent::Move)) => ("Move · choose destination", "Organizes owner content only · Enter confirms"),
            (_, Some(Intent::Delete)) => ("Remove selected owner content?", "No cascade · removal of an opted-in body changes future policy"),
            (_, Some(Intent::Exclude)) => ("Exclude this origin?", "Future policy only · current message is not edited"),
            (_, Some(Intent::Restore)) => ("Restore this origin?", "Removes the future-policy exclusion · no history rewritten"),
            _ => return,
        };
        let description = if matches!(self.mode, Mode::Edit(_)) && self.locked() {
            "Draft only until a fresh idle OMP sample verifies the target"
        } else { description };
        menu_text(f,scene,head,caption,LILAC,PAPER);
        text(f,effect,description,FG,PAPER);
        let interactive = !self.writing() && !self.conflict_open();
        let editable = interactive && !self.paper_locked();
        let parent = self.form.as_ref().and_then(|f| f.parent);
        match intent {
            Some(Intent::Choose) => {
                let add_live = interactive && self.guarded_live("add",false).is_some();
                let live_label = if add_live && self.locked() { "L  Draft live text · verify when idle" } else { "L  Live text · append to OMP" };
                for (i,(label,ctl)) in [
                    ("C  Category · organize only", Control::Choice(Intent::Category)),
                    ("E  Entry · reference or next request", Control::Choice(Intent::Entry)),
                    ("P  Policy note · next request", Control::Choice(Intent::Note)),
                    (live_label, Control::Live),
                ].into_iter().take(body.height.into()).enumerate() {
                    let enabled = if ctl == Control::Live { add_live } else { editable };
                    let r = Rect::new(body.x,body.y+i as u16,body.width,1);
                    menu_text(f,scene,r,label,if enabled { FG } else { LINE_NUMBER },PAPER);
                    if enabled { self.controls.push((r,ctl)); }
                }
            }
            Some(Intent::Move) => {
                let form = self.form.as_ref().unwrap();
                let first = (form.index+1).saturating_sub(usize::from(body.height));
                for (i,(_,label)) in form.destinations.iter().enumerate().skip(first).take(body.height.into()) {
                    let r = Rect::new(body.x,body.y+(i-first) as u16,body.width,1);
                    let bg = if i == form.index { ACTIVE } else { PAPER };
                    f.render_widget(Block::default().style(Style::default().bg(bg)),r);
                    menu_text(f,scene,r,label,FG,bg);
                    if editable { self.controls.push((r,Control::Destination(i))); }
                }
            }
            Some(Intent::Delete | Intent::Exclude | Intent::Restore) | None if self.editor.is_none() => {
                let identity = match (&self.mode, self.form.as_ref().map(|f| &f.target)) {
                    (Mode::RemoveLive(t), _) => format!("Session: {}\nLive target: {}",t.session_id,t.id.as_deref().unwrap_or("")),
                    (Mode::Request(d), _) => format!("Request source: {}\nSession: {}", d.label, d.scope.session_id),
                    (_,Some(Target::Origin(s,o) | Target::Exclusion(s,o))) => format!("Session: {s}\nOrigin: {o}"),
                    (_,Some(Target::Category(id) | Target::Entry(id) | Target::Note(id))) => format!("Stable owner ID: {id}"),
                    _ => String::new(),
                };
                f.render_widget(Paragraph::new(identity).wrap(ratatui::widgets::Wrap { trim:false }).style(Style::default().fg(FG).bg(PAPER)),body);
            }
            _ => {
                let name = self.form.as_ref().is_some_and(|f| f.name.is_some());
                let effect_choice = matches!(intent,Some(Intent::Entry | Intent::Body));
                let placement = matches!(intent, Some(Intent::Category | Intent::Entry));
                let [dest,label,name_rect,choice,body_label,body_rect] = Layout::vertical([
                    Constraint::Length(u16::from(placement)), Constraint::Length(u16::from(name)),
                    Constraint::Length(u16::from(name)), Constraint::Length(u16::from(effect_choice)),
                    Constraint::Length(u16::from(self.editor.is_some())), Constraint::Min(0),
                ]).areas(body);
                if placement {
                    if let Some(c) = parent.and_then(|id| self.doc.as_ref()?.authored.categories.iter().find(|c| c.id == id)) {
                        text(f,dest,&format!("Destination: {} · {}",c.name,c.id),LINE_NUMBER,PAPER);
                    } else { text(f,dest,"Destination: Root",LINE_NUMBER,PAPER); }
                }
                let name_focus = self.name_focus();
                if let Some(n) = self.form.as_mut().and_then(|f| f.name.as_mut()) {
                    text(f,label,"Name",if name_focus { LILAC } else { LINE_NUMBER },PAPER);
                    n.draw(f,scene,name_rect,false,editable && name_focus,true);
                    self.controls.push((name_rect,Control::Name));
                }
                if effect_choice {
                    let next = self.form.as_ref().is_some_and(|f| f.effect == Effect::NextRequest);
                    menu_text(f,scene,choice,if next { "F4  Effect: Next request · adds instruction" } else { "F4  Effect: Reference · not sent" },
                        if editable { LILAC } else { LINE_NUMBER },PAPER);
                    if editable { self.controls.push((choice,Control::Effect)); }
                }
                if let Some(ed) = self.editor.as_mut() {
                    let field = self.form.as_ref().and_then(|form| form.field.as_ref());
                    let [raw,formatted] = Layout::horizontal([Constraint::Fill(1),Constraint::Length(if field.is_some() { 0 } else { body_label.width / 2 })]).areas(body_label);
                    let image_path = matches!(&self.mode, Mode::Request(d) if d.image);
                    for (rect,label,ctl,selected) in [(raw,field.map_or(if image_path { "Local replacement image path" } else { "Body · Raw (F6)" }, |f| f.label.as_str()),Control::Raw,!self.formatted),
                        (formatted,"Formatted (F5)",Control::Formatted,self.formatted)] {
                        if rect.is_empty() || image_path && ctl == Control::Formatted { continue; }
                        text(f,rect,label,if selected && !name_focus { LILAC } else { LINE_NUMBER },PAPER);
                        self.controls.push((rect,ctl));
                    }
                    ed.draw(f,scene,body_rect,self.formatted,editable && !name_focus,true);
                    self.controls.push((body_rect,Control::Body));
                }
            }
        }
        let message = if self.writing() { "Saving · awaiting selected owner's readback…" }
            else if !self.message.is_empty() { &self.message } else { self.hint() };
        text(f,status,message,LILAC,PAPER);
        let confirm = matches!(self.mode,Mode::RemoveLive(_)) || matches!(&self.mode,Mode::Request(d) if d.action != RequestAction::Replace)
            || matches!(intent,Some(Intent::Delete | Intent::Exclude | Intent::Restore | Intent::Move));
        let rename = intent == Some(Intent::Body);
        let save = intent != Some(Intent::Choose);
        let slots = Layout::horizontal(std::iter::repeat_n(Constraint::Fill(1),usize::from(save)+usize::from(rename)+1)).split(footer);
        let mut slots = slots.iter().copied();
        if save {
            let r = slots.next().unwrap();
            let (caption,action) = if confirm { ("Confirm",Action::Confirm) } else { ("Save",Action::Save) };
            if roster_button(f,scene,r,caption,None,view::Target::Edit,ButtonState::new(false,false),self.action_allowed(action),None) {
                self.hits.push((r,action));
            }
        }
        if rename {
            let r = slots.next().unwrap();
            if roster_button(f,scene,r,"Rename (F2)",None,view::Target::Edit,ButtonState::new(false,false),editable,None) {
                self.controls.push((r,Control::Rename));
            }
        }
        let r = slots.next().unwrap();
        if roster_button(f,scene,r,"Cancel",None,view::Target::Cancel,ButtonState::new(false,false),self.action_allowed(Action::Cancel),None) {
            self.hits.push((r,Action::Cancel));
        }
    }

    pub(in super::super) fn draw_conflict(&mut self, f: &mut Frame, scene: &mut Scene, pointer: Option<(u16, u16)>) {
        const QUESTION: &str = "The edits you've made conflict with recent edits the agent has made to its own context.";
        const BUTTONS: [(&str, Action); 2] = [
            ("Overwrite", Action::Overwrite),
            ("Discard", Action::DiscardConflict),
        ];
        self.hits.clear();
        let (panel, slots) = view::decision_dialog(f, scene, "Conflicting edits", IconKind::Edit,
            QUESTION, BUTTONS.map(|(label, _)| label), |i, rect| {
                let action = BUTTONS[i].1;
                (self.focus == Some(action), pointer.is_some_and(|(x, y)| view::contains(rect, x, y)),
                    self.action_allowed(action))
            });
        scene.native_overlay = true;
        scene.native_captions = panel.inner(Margin::new(1, 1));
        for ((_, action), rect) in BUTTONS.into_iter().zip(slots) {
            if !rect.is_empty() && self.action_allowed(action) { self.hits.push((rect, action)); }
        }
    }
}
