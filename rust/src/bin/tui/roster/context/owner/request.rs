use super::*;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use herdr_trackr::task_images::read_local_image;
use std::fmt::Write as _;

#[derive(PartialEq)]
pub(super) struct RequestDraft {
    pub(super) scope: LiveScope,
    pub(super) stamp: String,
    revision: String,
    pub(super) id: String,
    pub(super) label: String,
    pub(super) action: RequestAction,
    pub(super) image: bool,
    pub(super) expired: bool,
}
impl RequestDraft {
    pub(super) fn current(&self, doc: &OwnerDocument) -> bool {
        doc.connected == Some(true) && doc.live_scope.as_ref() == Some(&self.scope) && doc.live.as_ref().is_some_and(|live|
            live.session_id == self.scope.session_id && live.stamp == self.stamp && live.request_inputs.as_ref().is_some_and(|inputs|
                inputs.revision == self.revision && inputs.row(&self.id).is_some_and(|r| r.permits(self.action))))
    }
}
pub(in super::super) fn kind_label(kind: RequestKind) -> &'static str {
    match kind { RequestKind::Text => "text", RequestKind::Json => "json", RequestKind::Image => "image", RequestKind::Invariant => "invariant" }
}
impl Panel {
    /// Read-only presentation. Mutation paths below deliberately require the idle sample.
    pub(in super::super) fn request_inputs(&self) -> Option<&herdr_trackr::inspection::owner::RequestInputs> {
        if self.stale { return None; }
        let doc = self.document()?;
        doc.live.as_ref().and_then(|l| l.request_inputs.as_ref())
            .or_else(|| doc.request_observation.as_ref().map(|o| &o.request_inputs))
    }
    pub(in super::super) fn request_row(&self, id: &str) -> Option<&RequestRow> {
        self.request_inputs()?.row(id)
    }
    pub(super) fn can_request(&self, target: &Target, action: RequestAction) -> bool {
        let Target::Request(epoch,id) = target else { return false };
        self.preset_sample().is_some_and(|(_,_,current,live)| *epoch == current && live.request_inputs.as_ref().and_then(|i| i.row(id)).is_some_and(|r| r.permits(action)))
    }
    pub(in super::super) fn can_restore(&self, target: &Target) -> bool { self.can_request(target,RequestAction::Restore) }
    pub(in super::super) fn restore_request(&mut self, target: &Target) { self.begin_request(target,RequestAction::Restore); }
    pub(super) fn begin_request(&mut self, target: &Target, action: RequestAction) {
        let Target::Request(_,id) = target else { return };
        if self.observing() { self.message = OBSERVED_READ_ONLY.into(); return; }
        if !self.can_request(target,action) { self.message = "No current grant for this request action.".into(); return; }
        let Some((live,scope)) = self.doc.as_ref().and_then(|d| d.live.as_ref().zip(d.live_scope.as_ref())) else { return };
        let Some(inputs) = &live.request_inputs else { return };
        let Some(row) = inputs.row(id) else { return };
        let image = row.kind == RequestKind::Image;
        self.mode = Mode::Request(RequestDraft { scope:scope.clone(), stamp:live.stamp.clone(), revision:inputs.revision.clone(),
            id:id.clone(), label:row.label.clone(), action, image, expired:row.expired });
        self.editor = (action == RequestAction::Replace).then(|| Editor::new(Uuid::nil(),row.text.as_deref(), if image { 4096 } else { MAX_REQUEST_TEXT }));
        self.form = None;
        self.formatted = false;
        self.message.clear(); self.hits.clear(); self.controls.clear();
    }
    pub(super) fn submit_request(&mut self) {
        let Mode::Request(draft) = &self.mode else { return };
        let mut edit = RequestEdit { revision:draft.revision.clone(), id:draft.id.clone(), action:draft.action, text:None, media:None };
        if draft.action == RequestAction::Replace {
            let Some(input) = self.editor.as_ref().map(|e| &e.input.text) else { return };
            if draft.image {
                // Deliberate local import only on explicit Save. Never give the peer a path/URL to open.
                match read_local_image(input, MAX_REQUEST_MEDIA, MAX_REQUEST_MEDIA) {
                    Ok((bytes,mime)) => edit.media = Some(Media { mime:mime.into(), data:STANDARD.encode(bytes) }),
                    Err(_) => { self.message = "Choose one supported local image (at most 1 MiB). No change sent.".into(); return; }
                }
            } else { edit.text = Some(input.clone()); }
        }
        if !self.live().and_then(|l| l.request_inputs.as_ref()).is_some_and(|inputs| edit.allowed(inputs)) {
            self.message = "Source unchanged or no longer editable. Nothing sent.".into(); return;
        }
        self.request(Operation::EditRequestInput { session_id:draft.scope.session_id.clone(), stamp:draft.stamp.clone(), request_edit:edit });
    }

    /// One decoded selection per stamped sample. Terminal output consists only of color cells / hex digits.
    pub(in super::super) fn draw_request_media(&mut self, f: &mut Frame, rect: Rect, id: &str, raw: bool, scroll: &mut usize) -> Option<usize> {
        if self.preview.as_ref().is_none_or(|p| p.id != id) {
            let media = self.request_row(id)?.media.as_ref()?;
            let bytes = media.bytes()?;
            let raster = (media.mime == "image/png").then(|| Raster::decode(&bytes)).flatten();
            self.preview = Some(Preview { id:id.to_owned(), mime:media.mime.clone(), bytes, raster });
        }
        let preview = self.preview.as_ref()?;
        let [header,body] = Layout::vertical([Constraint::Length(1),Constraint::Min(0)]).areas(rect);
        let status = if raw { "exact bytes" } else if preview.raster.is_some() { "pixel preview" } else { "preview unavailable · exact bytes" };
        text(f,header,&format!("{} · {} bytes · {status}",preview.mime,preview.bytes.len()),LILAC,PAPER);
        if !raw && let Some(image) = &preview.raster { image.draw(f,body); *scroll=0; return Some(0); }
        let per_line = usize::from(body.width.saturating_sub(8) / 3).clamp(1,32);
        let max = preview.bytes.len().div_ceil(per_line).saturating_sub(usize::from(body.height));
        *scroll = (*scroll).min(max);
        let mut line = String::with_capacity(8+3*per_line);
        for (y,chunk) in preview.bytes.chunks(per_line).skip(*scroll).take(body.height.into()).enumerate() {
            line.clear(); let _=write!(line,"{:06x}: ",(*scroll+y)*per_line);
            for b in chunk { let _=write!(line,"{b:02x} "); }
            f.buffer_mut().set_stringn(body.x,body.y+y as u16,&line,usize::from(body.width),Style::default().fg(FG).bg(PAPER));
        }
        Some(max)
    }
}
pub(super) struct Preview { id:String, mime:String, bytes:Vec<u8>, raster:Option<Raster> }
struct Raster { width:usize, height:usize, rgba:Vec<u8> }

// libpng's versioned simplified read ABI, png.h PNG_IMAGE_VERSION 1. Memory input only;
// no subprocess, filesystem reference, text chunk, terminal escape or metadata is rendered.
#[repr(C)]
struct PngImage {
    opaque:*mut libc::c_void, version:u32, width:u32, height:u32, format:u32, flags:u32,
    colormap_entries:u32, warning_or_error:u32, message:[u8;64],
}
#[link(name="png16")]
unsafe extern "C" {
    fn png_image_begin_read_from_memory(image:*mut PngImage, data:*const libc::c_void, size:usize) -> libc::c_int;
    fn png_image_finish_read(image:*mut PngImage, bg:*const libc::c_void, out:*mut libc::c_void, stride:i32, map:*mut libc::c_void) -> libc::c_int;
    fn png_image_free(image:*mut PngImage);
}
impl Drop for PngImage { fn drop(&mut self) { unsafe { png_image_free(self); } } }
impl Raster {
    fn decode(bytes:&[u8]) -> Option<Self> {
        // Check IHDR before letting the library allocate a pixel buffer. RGBA <= 16 MiB.
        let width=u32::from_be_bytes(bytes.get(16..20)?.try_into().ok()?);
        let height=u32::from_be_bytes(bytes.get(20..24)?.try_into().ok()?);
        let pixels=width.checked_mul(height)?;
        if bytes.get(12..16)? != b"IHDR" || pixels==0 || pixels>4*1024*1024 || width>8192 || height>8192 { return None; }
        let mut img:PngImage = unsafe { std::mem::zeroed() };
        img.version=1;
        if unsafe { png_image_begin_read_from_memory(&mut img,bytes.as_ptr().cast(),bytes.len()) } == 0 || img.width!=width || img.height!=height { return None; }
        img.format=3; // PNG_FORMAT_RGBA, one u8 per channel, tightly packed rows
        let mut rgba=vec![0;pixels as usize*4];
        if unsafe { png_image_finish_read(&mut img,std::ptr::null(),rgba.as_mut_ptr().cast(),0,std::ptr::null_mut()) } == 0 { return None; }
        Some(Self { width:width as usize,height:height as usize,rgba })
    }
    fn draw(&self,f:&mut Frame,body:Rect) {
        if body.is_empty() { return; }
        let w=usize::from(body.width); let h=usize::from(body.height)*2;
        let cols=w.min((h*self.width/self.height).max(1));
        let dots=h.min((w*self.height/self.width).max(1));
        let left=body.x+(body.width-cols as u16)/2;
        let top=body.y+(body.height-dots.div_ceil(2) as u16)/2;
        let color=|x,y| {
            let i:usize=(y*self.height/dots*self.width+x*self.width/cols)*4;
            let rgb=&self.rgba[i..i+4]; let a=u16::from(rgb[3]);
            let blend=|c:u8,b:u16| ((u16::from(c)*a+b*(255-a))/255) as u8;
            Color::Rgb(blend(rgb[0],21),blend(rgb[1],19),blend(rgb[2],26))
        };
        for y in (0..dots).step_by(2) { for x in 0..cols {
            f.buffer_mut()[(left+x as u16,top+(y/2) as u16)].set_symbol("▀").set_fg(color(x,y)).set_bg(if y+1<dots {color(x,y+1)} else {PAPER});
        } }
    }
}
