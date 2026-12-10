//! A delivery or wait can occur under a later prompt. Join it to the original
//! root's actual assistant tool-call entry, never to the currently visible turn.
use super::{EntryKind, Journal, Report, Result, Stamp};
use crate::types::{SubagentStatus as Status, TaskSubagent as Row};
use serde::Deserialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{collections::HashMap, fs::OpenOptions, io::{BufRead, BufReader, Read, Seek, SeekFrom}, os::unix::fs::{MetadataExt, OpenOptionsExt}, path::Path};

fn bounded(text: &str, max: usize) -> String {
    text[..text.floor_char_boundary(max.min(text.len()))].to_owned()
}

fn status(v: &Value) -> Status {
    match v.as_str() {
        Some("running") => Status::Running,
        Some("completed") => Status::Completed,
        Some("failed") => Status::Failed,
        Some("aborted" | "cancelled") => Status::Aborted,
        _ => Status::Unknown,
    }
}

#[derive(Default, Debug, Clone)]
pub(super) struct Evidence {
    calls: Vec<String>,
    call: Option<String>,
    rows: Vec<Row>,
    updates: Vec<(String, Status, Option<String>)>,
}

impl Evidence {
    pub(super) fn parse(entry: &Value) -> Option<Box<Self>> {
        let mut e = Self::default();
        let m = if entry["type"] == "custom_message" { entry } else if entry["type"] == "message" { &entry["message"] } else { return None };
        match m["role"].as_str() {
            Some("assistant") => {
                if let Some(parts) = m["content"].as_array() {
                    for p in parts {
                        if p["type"] == "toolCall" && matches!(p["name"].as_str(), Some("task" | "eval"))
                            && let Some(id) = p["id"].as_str().filter(|s| !s.is_empty()) { e.calls.push(id.into()); }
                    }
                }
            }
            Some("toolResult") if m["toolName"] == "task" => {
                e.call = m["toolCallId"].as_str().map(str::to_owned);
                for (field, settled) in [("progress", false), ("results", true)] {
                    let Some(values) = m["details"][field].as_array() else { continue };
                    for v in values {
                        let (Some(id), Some(agent)) = (v["id"].as_str(), v["agent"].as_str()) else { continue };
                        let task = v["assignment"].as_str().or_else(|| v["task"].as_str()).unwrap_or("");
                        let state = if !settled { status(&v["status"]) } else if v["aborted"] == true { Status::Aborted }
                            else { match v["exitCode"].as_i64() { Some(0) if !v["error"].is_string() => Status::Completed, Some(_) => Status::Failed, None => Status::Unknown } };
                        let result = settled.then(|| ["output","error","abortReason","stderr"].into_iter()
                            .filter_map(|key| v[key].as_str()).find(|s| !s.is_empty()).map(|s| bounded(s, 16 * 1024))).flatten();
                        let row = Row { id: id.into(), agent: agent.into(), task: bounded(task, 32 * 1024), status: state, result };
                        if row.valid_evidence() { e.rows.push(row); }
                    }
                }
            }
            Some("toolResult") if m["toolName"] == "wait" && m["details"]["op"] == "wait" && m["isError"] != true => {
                for job in m["details"]["jobs"].as_array().into_iter().flatten() {
                    // Follow-up messages start distinct jobs for the same
                    // agent. Never credit a later job to the original spawn.
                    if job["type"] == "task" && job["id"] == job["agentUrlId"] && let Some(id) = job["id"].as_str() {
                        e.updates.push((id.into(), status(&job["status"]), job["resultText"].as_str().map(|s| bounded(s, 16 * 1024))));
                    }
                }
            }
            Some("toolResult") if m["toolName"] == "eval" => {
                // 18.22.1 emits these from wait(handles), not from spawn. A
                // handle from an earlier prompt may be waited on in this cell.
                for cell in m["details"]["cells"].as_array().into_iter().flatten() {
                    for v in cell["statusEvents"].as_array().into_iter().flatten() {
                        if v["op"] == "agent" && let Some(id) = v["id"].as_str() {
                            e.updates.push((id.into(), status(&v["status"]), None));
                        }
                    }
                }
            }
            _ if m["customType"] == "async-result" && m["attribution"] == "agent" => {
                if let Some(jobs) = m["details"]["jobs"].as_array() {
                    for job in jobs {
                        if job["type"] != "task" || job["jobId"] != job["agentId"] { continue; }
                        let Some(id) = job["agentId"].as_str() else { continue };
                        // Only a single-job delivery's text is attributable to
                        // one child. Never parse/split model-controlled prose.
                        let text = if jobs.len() == 1 { m["content"].as_str().or_else(|| m["content"].as_array()?.iter().find(|p| p["type"] == "text")?["text"].as_str()) } else { None };
                        e.updates.push((id.into(), status(&job["status"]), text.map(|s| bounded(s, 16 * 1024))));
                    }
                }
            }
            _ => {}
        }
        (!e.calls.is_empty() || !e.rows.is_empty() || !e.updates.is_empty()).then(|| Box::new(e))
    }
}

#[derive(Deserialize)]
struct Frame { call: String, witness: String, row: Row }

#[derive(Default)]
pub(super) struct Live {
    stamp: Option<Stamp>,
    offset: u64,
    frames: HashMap<String, Vec<(String, Row)>>,
}

impl Live {
    pub(super) fn refresh(&mut self, state: &Path, report: &Report, session: &str) -> Result<()> {
        let digest = Sha256::new().chain_update(report.key.path.as_os_str().as_encoded_bytes()).chain_update([0]).chain_update(session).chain_update([0]).chain_update(&report.pane).finalize();
        let mut path = state.as_os_str().to_owned();
        path.push(format!(".children-{digest:x}"));
        let mut file = match OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(&path) {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => { *self = Self::default(); return Ok(()); }
            Err(e) => return Err(format!("Native child evidence unavailable: {e}")),
        };
        let meta = file.metadata().map_err(|e| e.to_string())?;
        if !meta.is_file() || meta.uid() != unsafe { libc::geteuid() } || meta.nlink() != 1 || meta.mode() & 0o077 != 0 { return Err("Native child evidence is not a private file".into()); }
        if meta.len() > 8 * 1024 * 1024 { return Err("Native child evidence exceeds its 8 MiB session cap".into()); }
        let stamp = Stamp::from(&meta);
        if self.stamp.as_ref() == Some(&stamp) { return Ok(()); }
        if self.stamp.as_ref().is_none_or(|old| old.device != stamp.device || old.inode != stamp.inode || old.length >= stamp.length) { self.frames.clear(); self.offset = 0; }
        file.seek(SeekFrom::Start(self.offset)).map_err(|e| e.to_string())?;
        let mut reader = BufReader::new(file.take(stamp.length - self.offset));
        let mut buf = Vec::new();
        loop {
            buf.clear();
            let bytes = (&mut reader).take(512 * 1024 + 1).read_until(b'\n', &mut buf).map_err(|e| e.to_string())?;
            if bytes > 512 * 1024 { return Err("Native child evidence record exceeds 512 KiB".into()); }
            if buf.last() != Some(&b'\n') { break; }
            let f: Frame = serde_json::from_slice(&buf).map_err(|e| format!("Invalid native child receipt: {e}"))?;
            if !f.row.valid_evidence() || f.call.is_empty() || f.witness.is_empty() { return Err("Invalid native child evidence identity".into()); }
            let rows = self.frames.entry(f.witness).or_default();
            if let Some(existing) = rows.iter_mut().find(|(call,r)| call == &f.call && r.id == f.row.id) { existing.1 = f.row; } else { rows.push((f.call, f.row)); }
            self.offset += bytes as u64;
        }
        self.stamp = Some(stamp);
        Ok(())
    }
}

/// For each prompt choose only its latest selected descendant's ancestry.
/// This also prevents projection of sibling evidence for historical prompts.
pub(super) fn project<'a>(journal: &'a Journal, live: &Live) -> HashMap<&'a str, Vec<Row>> {
    let entries = &journal.entries;
    if !entries.iter().filter_map(|e| e.children.as_deref()).any(|e| !e.calls.is_empty()) { return HashMap::new(); }
    let mut by_id = HashMap::new();
    let mut parents = Vec::with_capacity(entries.len());
    let mut roots: Vec<Option<usize>> = Vec::with_capacity(entries.len());
    let mut resets: Vec<Option<usize>> = Vec::with_capacity(entries.len());
    let mut leaves = Vec::with_capacity(entries.len());
    let mut calls: HashMap<&str, Option<usize>> = HashMap::new();
    for (i,e) in entries.iter().enumerate() {
        let parent = e.parent.as_deref().and_then(|p| by_id.get(p).copied());
        parents.push(parent);
        let boundary = matches!(&e.kind, EntryKind::Reset | EntryKind::PrivatePrompt);
        roots.push(match &e.kind { EntryKind::Prompt(p) if !p.steering => Some(i), _ if boundary => None, _ => parent.and_then(|p:usize| roots[p]) });
        resets.push(if boundary { Some(i) } else { parent.and_then(|p| resets[p]) });
        leaves.push(i);
        for id in e.children.iter().flat_map(|data| &data.calls) {
            calls.entry(id.as_str()).and_modify(|old| *old = None).or_insert(Some(i));
        }
        by_id.insert(e.id.as_str(), i);
    }
    // Preorder subtree intervals make per-frame ancestry checks constant
    // time even when a long-lived child settles thousands of entries later.
    let mut sizes = vec![1usize; entries.len()];
    for (i,p) in parents.iter().enumerate().rev() {
        if let Some(p) = *p {
            if entries[leaves[i]].selects_leaf { leaves[p] = leaves[p].max(leaves[i]); }
            let size = sizes[i];
            sizes[p] += size;
        }
    }
    let mut next = vec![0; entries.len() + 1];
    let mut start = Vec::with_capacity(entries.len());
    for (i, parent) in parents.iter().enumerate() {
        let p = parent.unwrap_or(entries.len());
        let at = next[p];
        next[p] += sizes[i];
        next[i] = at + 1;
        start.push(at);
    }
    let ancestor = |a: usize, i: usize| (start[a]..start[a] + sizes[a]).contains(&start[i]);
    let mut origins: HashMap<&str, Vec<(usize,usize,usize)>> = HashMap::new();
    let mut rows: HashMap<&str, Vec<Row>> = HashMap::new();
    for (i,e) in entries.iter().enumerate() {
        let stored = e.children.iter().flat_map(|data| data.call.as_deref().into_iter().flat_map(|call| data.rows.iter().map(move |r|(call,r))));
        let frames = live.frames.get(&e.id).into_iter().flatten().map(|(call,row)|(call.as_str(),row));
        for (call, row) in stored.chain(frames) {
            let Some(&Some(source)) = calls.get(call) else { continue };
            let Some(root) = roots[source] else { continue };
            if resets[source] != resets[i] || !ancestor(source, i) || !ancestor(i, leaves[root]) { continue; }
            let list = rows.entry(&entries[root].id).or_default();
            let sources = origins.entry(row.id.as_str()).or_default();
            if let Some(&(_, original, n)) = sources.iter().find(|(owner,_,_)| *owner == root) {
                if original == source && list[n].agent == row.agent {
                    let prev = &mut list[n];
                    if row.status != Status::Unknown && !(row.status == Status::Running && matches!(prev.status, Status::Completed | Status::Failed | Status::Aborted)) { prev.status = row.status; }
                    if !row.task.is_empty() { prev.task.clone_from(&row.task); }
                    if row.result.is_some() { prev.result.clone_from(&row.result); }
                }
            } else {
                sources.push((root, source, list.len()));
                list.push(row.clone());
            }
        }
        for (id, state, text) in e.children.iter().flat_map(|data| &data.updates) {
            let Some(sources) = origins.get(id.as_str()) else { continue };
            let mut eligible = sources.iter().filter(|(root,source,_)| resets[*source] == resets[i] && ancestor(*source, i) && ancestor(i, leaves[*root]));
            let Some(&(root, _, n)) = eligible.next() else { continue };
            if eligible.next().is_some() { continue; } // ID reused on this ancestry: no unambiguous delivery.
            let row = &mut rows.get_mut(entries[root].id.as_str()).unwrap()[n];
            if *state != Status::Unknown { row.status = *state; }
            if row.result.is_none() { row.result.clone_from(text); }
        }
    }
    rows
}
