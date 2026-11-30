//! `cuttar-core`: the library behind the desktop app, the CLI and the MCP.
//! One write entry point, [`Library::dispatch`], shared by all three.

pub mod applog;
pub mod brain;
pub mod captions;
pub mod db;
pub mod faces;
pub mod ffmpeg;
pub mod mcp;
pub mod model;
pub mod pipeline;
pub mod posters;
pub mod tools;
pub mod whisper;
pub mod youtube;
pub mod ytdlp;

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use parking_lot::Mutex;
use serde::de::DeserializeOwned;
use serde::Serialize;
use serde_json::{json, Value};

use db::Db;
use model::*;

pub type Notify = Box<dyn Fn() + Send + Sync>;

pub const BUNDLE_ID: &str = "com.cuttar.desktop";

/// `CUTTAR_DATA_DIR`, else ~/Library/Application Support/com.cuttar.desktop[.dev].
pub fn default_data_dir(dev: bool) -> PathBuf {
    if let Ok(d) = std::env::var("CUTTAR_DATA_DIR") {
        return PathBuf::from(d);
    }
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".into());
    PathBuf::from(home).join("Library/Application Support").join(if dev { format!("{BUNDLE_ID}.dev") } else { BUNDLE_ID.to_string() })
}

/// `CUTTAR_PORT`, else 47251 (prod) / 47252 (dev). Fixed, so `claude mcp add` stays valid.
pub fn default_port(dev: bool) -> u16 {
    std::env::var("CUTTAR_PORT").ok().and_then(|p| p.parse().ok()).unwrap_or(if dev { 47252 } else { 47251 })
}

pub struct Library {
    pub db: Mutex<Db>,
    pub data_dir: PathBuf,
    pub mcp: OnceLock<Arc<mcp::McpServer>>,
    notify: Mutex<Option<Notify>>,
    cancel: Mutex<HashSet<String>>,
    children: Mutex<HashMap<String, u32>>,
    active: Mutex<Vec<String>>,
    /// Set by `shutdown`: no job is claimed any more; the process exits once the active ones finish.
    draining: std::sync::atomic::AtomicBool,
    paused: std::sync::atomic::AtomicBool,
    /// What each recent action changed, newest last, for `undo`.
    undo: Mutex<Vec<(String, Vec<db::Change>)>>,
    /// What undo took back, for `redo`; any new change clears it.
    redo: Mutex<Vec<(String, Vec<db::Change>)>>,
}

impl Library {
    /// Open the library, restart what was mid-flight, start the workers and
    /// the scheduler. `port` is where the MCP/HTTP server listens; None = none.
    pub fn open(data_dir: &Path, port: Option<u16>) -> Result<Arc<Library>, String> {
        std::fs::create_dir_all(data_dir).map_err(|e| e.to_string())?;
        // The app launches with cwd "/". Children (claude, uv, whisper) scan their cwd, which from "/"
        // reaches Downloads, Photos, Music and network volumes and makes macOS ask for each.
        let _ = std::env::set_current_dir(data_dir);
        let db = Db::open(&data_dir.join("cuttar.sqlite")).map_err(|e| e.to_string())?;
        let lib = Arc::new(Library {
            db: Mutex::new(db),
            data_dir: data_dir.to_path_buf(),
            mcp: OnceLock::new(),
            notify: Mutex::new(None),
            cancel: Mutex::new(HashSet::new()),
            children: Mutex::new(HashMap::new()),
            active: Mutex::new(Vec::new()),
            draining: std::sync::atomic::AtomicBool::new(false),
            paused: std::sync::atomic::AtomicBool::new(false),
            undo: Mutex::new(Vec::new()),
            redo: Mutex::new(Vec::new()),
        });
        std::fs::create_dir_all(lib.out_dir()).map_err(|e| e.to_string())?;
        posters::qr_script(data_dir);
        ffmpeg::install_fonts(&data_dir.join("fonts"));
        // Lectures and tracks from before loudness was measured get measured once.
        let unmeasured = lib.all::<Source>("sources").iter().any(|x| x.meta.get("lufs").is_none() && x.video_path.is_some()) || lib.all::<Track>("tracks").iter().any(|t| t.status == "ready" && t.lufs.is_none());
        if unmeasured {
            lib.enqueue("loudness", "library", "Measuring loudness", json!({}));
        }
        // A job that was running when the app quit goes back to the queue.
        for mut j in lib.all::<Job>("jobs") {
            if j.status == "running" {
                j.status = "queued".into();
                j.message = "restarted".into();
                lib.put("jobs", &j.id.clone(), &j.created_at.clone(), &j);
            }
        }
        if let Some(p) = port {
            let s = mcp::McpServer::spawn(lib.clone(), p)?;
            let _ = lib.mcp.set(s);
        }
        let n = lib.settings().parallel_jobs.clamp(1, 4);
        for i in 0..n {
            let w = lib.clone();
            std::thread::Builder::new().name(format!("cuttar-worker-{i}")).spawn(move || pipeline::worker(w)).map_err(|e| e.to_string())?;
        }
        let s = lib.clone();
        std::thread::Builder::new().name("cuttar-scheduler".into()).spawn(move || pipeline::scheduler(s)).map_err(|e| e.to_string())?;
        lib.migrate_targets();
        lib.paused.store(lib.settings().queue_paused, std::sync::atomic::Ordering::SeqCst);
        Ok(lib)
    }

    pub fn on_change(&self, f: Notify) {
        *self.notify.lock() = Some(f);
    }

    pub fn changed(&self) {
        if let Some(f) = self.notify.lock().as_ref() {
            f();
        }
    }

    pub fn settings(&self) -> Settings {
        let mut st = self.db.lock().settings();
        if st.templates_version < model::TEMPLATES_VERSION {
            let have: Vec<String> = st.caption_templates.iter().map(|t| t.name.clone()).collect();
            st.caption_templates.extend(model::caption_templates().into_iter().filter(|t| model::TEMPLATES_V2.contains(&t.name.as_str()) && !have.contains(&t.name)));
            st.templates_version = model::TEMPLATES_VERSION;
            let _ = self.db.lock().save_settings(&st);
        }
        // Libraries from before the target length kept a 40 s limit: the limit follows the target.
        if st.max_reel_s < st.target_reel_s {
            st.max_reel_s = st.target_reel_s * 3 / 2;
        }
        // Templates saved before the title fields existed carry the plain defaults;
        // an untouched built-in takes its title look from the current definition.
        let plain = CaptionStyle::default();
        for t in st.caption_templates.iter_mut() {
            let untouched = t.hook_color == plain.hook_color && t.hook_box_color == plain.hook_box_color && t.hook_size == plain.hook_size && t.hook_font == plain.hook_font && !t.hook_uppercase && !t.hook_italic && t.hook_boxed == plain.hook_boxed;
            if let Some(b) = untouched.then(|| model::caption_templates().into_iter().find(|b| b.name == t.name)).flatten() {
                t.hook_font = b.hook_font;
                t.hook_size = b.hook_size;
                t.hook_color = b.hook_color;
                t.hook_boxed = b.hook_boxed;
                t.hook_box_color = b.hook_box_color;
                t.hook_uppercase = b.hook_uppercase;
                t.hook_bold = b.hook_bold;
                t.hook_italic = b.hook_italic;
                t.hook_pct = b.hook_pct;
            }
        }
        // The default names a template: it takes that template's current values, never a stale copy.
        if let Some(t) = st.caption_templates.iter().find(|t| t.name == st.caption_style.name) {
            st.caption_style = t.clone();
        }
        st
    }

    /// Hold the workers (claim nothing new) without touching settings: an app update drains this
    /// way, and releases the hold when the update fails. Returns how many jobs are still running.
    pub fn hold_jobs(&self, hold: bool) -> usize {
        self.draining.store(hold, std::sync::atomic::Ordering::SeqCst);
        self.active.lock().len()
    }

    pub fn out_dir(&self) -> PathBuf {
        PathBuf::from(self.settings().out_dir)
    }

    // ---- records ----

    pub fn get<T: DeserializeOwned>(&self, table: &str, id: &str) -> Option<T> {
        self.db.lock().get(table, id).ok().flatten()
    }

    pub fn all<T: DeserializeOwned>(&self, table: &str) -> Vec<T> {
        self.db.lock().all(table).unwrap_or_default()
    }

    pub fn put<T: Serialize>(&self, table: &str, id: &str, ord: &str, v: &T) {
        if let Err(e) = self.db.lock().put(table, id, ord, v) {
            log::error!("put {table}/{id}: {e}");
        }
    }

    pub fn save_source(&self, s: &mut Source) {
        s.updated_at = now();
        self.put("sources", &s.id.clone(), &s.added_at.clone(), s);
        self.changed();
    }

    pub fn save_candidate(&self, c: &mut Candidate) {
        c.updated_at = now();
        self.put("candidates", &c.id.clone(), &format!("{}-{:08.2}", c.source_id, c.start), c);
        self.changed();
    }

    pub fn save_post(&self, p: &mut Post) {
        p.updated_at = now();
        self.put("posts", &p.id.clone(), &p.scheduled_at.clone(), p);
        self.changed();
    }

    pub fn save_target(&self, t: &mut Target) {
        if t.created_at.is_empty() {
            t.created_at = now();
        }
        self.put("targets", &t.id.clone(), &t.created_at.clone(), t);
        self.changed();
    }

    /// Enabled targets, oldest first.
    pub fn targets(&self) -> Vec<Target> {
        self.all::<Target>("targets").into_iter().filter(|t| t.enabled).collect()
    }

    /// The target a post goes to: its own and no other (a removed target fails the post, it never
    /// moves to another account). Only an old post without a target id takes the first of its kind.
    pub fn target_for(&self, p: &Post) -> Option<Target> {
        if !p.target_id.is_empty() {
            return self.get::<Target>("targets", &p.target_id);
        }
        self.targets().into_iter().find(|t| t.kind == p.channel)
    }

    /// Queue a confirmed post once it is due (`pipeline::post_due`); the scheduler queues the rest at their time.
    fn publish_when_due(&self, p: &Post) -> Value {
        if pipeline::post_due(p) {
            json!(self.enqueue("publish", &p.id, &p.title, json!({})))
        } else {
            json!(true)
        }
    }

    /// The YouTube login of a target, with the shared OAuth client.
    pub fn youtube_auth(&self, t: &Target) -> YoutubeAuth {
        let base = self.settings().youtube;
        YoutubeAuth { refresh_token: t.refresh_token.clone(), channel_title: t.channel_title.clone(), privacy: t.privacy.clone(), category_id: t.category_id.clone(), title_suffix: t.title_suffix.clone(), description_footer: t.description_footer.clone(), ..base }
    }

    /// One-time: the single YouTube login in settings becomes the first target; posts get its id.
    fn migrate_targets(&self) {
        if !self.all::<Target>("targets").is_empty() {
            return;
        }
        let s = self.settings();
        if s.youtube.refresh_token.is_empty() {
            return;
        }
        let hours = s.cadence["youtube"].as_array().map(|h| h.iter().filter_map(|v| v.as_i64()).collect()).unwrap_or_default();
        let mut t = Target { id: new_id("t"), kind: "youtube".into(), name: if s.youtube.channel_title.is_empty() { "YouTube".into() } else { s.youtube.channel_title.clone() }, hours, refresh_token: s.youtube.refresh_token.clone(), channel_title: s.youtube.channel_title.clone(), privacy: s.youtube.privacy.clone(), category_id: s.youtube.category_id.clone(), title_suffix: s.youtube.title_suffix.clone(), description_footer: s.youtube.description_footer.clone(), ..Default::default() };
        self.save_target(&mut t);
        // Posts without a target, or pointing at one that no longer exists, go to this one.
        let known: Vec<String> = self.all::<Target>("targets").into_iter().map(|t| t.id).collect();
        for mut p in self.all::<Post>("posts").into_iter().filter(|p| p.channel == "youtube" && (p.target_id.is_empty() || !known.contains(&p.target_id))) {
            p.target_id = t.id.clone();
            self.save_post(&mut p);
        }
    }

    pub fn save_poster(&self, p: &mut Poster) {
        p.updated_at = now();
        self.put("posters", &p.id.clone(), &p.created_at.clone(), p);
        self.changed();
    }

    /// A new reel takes its lecture's template, else the ticked "copy settings" keys from the reel
    /// they were set on, if it still exists.
    pub fn take_look(&self, c: &mut Candidate) {
        if let Some(tpl) = self.get::<Source>("sources", &c.source_id).and_then(|s| s.template_id).and_then(|t| self.get::<Template>("templates", &t)) {
            copy_look(&tpl.reel, c, LOOK_KEYS);
            return;
        }
        let st = self.settings();
        if let Some(from) = st.look_from.as_deref().and_then(|id| self.get::<Candidate>("candidates", id)) {
            copy_look(&from, c, &st.look_keys);
        }
    }

    pub fn save_settings(&self, s: &Settings) {
        let _ = self.db.lock().save_settings(s);
        self.changed();
    }

    // ---- jobs ----

    /// Queue a job unless the same kind+ref is already queued or running.
    pub fn enqueue(&self, kind: &str, ref_id: &str, label: &str, args: Value) -> String {
        // A job being cancelled is no longer the one asked for: the new one queues behind it (claim_job).
        let going = self.cancel.lock().clone();
        if let Some(j) = self.all::<Job>("jobs").into_iter().find(|j| j.kind == kind && j.ref_id == ref_id && matches!(j.status.as_str(), "queued" | "running") && j.args == args && !going.contains(&j.id)) {
            return j.id;
        }
        let j = Job { id: new_id("j"), kind: kind.into(), ref_id: ref_id.into(), label: label.into(), status: "queued".into(), args, created_at: now(), ..Default::default() };
        self.put("jobs", &j.id, &j.created_at, &j);
        self.changed();
        j.id
    }

    /// The oldest queued job this worker may take: one transcript at a time
    /// (the GPU), everything else in parallel. ponytail: a single lock, a scan.
    pub fn claim_job(&self) -> Option<Job> {
        if self.draining.load(std::sync::atomic::Ordering::SeqCst) || self.paused.load(std::sync::atomic::Ordering::SeqCst) {
            return None;
        }
        let db = self.db.lock();
        let jobs: Vec<Job> = db.all("jobs").unwrap_or_default();
        let transcribing = jobs.iter().any(|j| j.status == "running" && j.kind == "transcribe");
        // Never two jobs on the same output: a job waits while one with the same kind, reel and args still runs.
        let busy = |q: &Job| jobs.iter().any(|r| r.status == "running" && r.kind == q.kind && r.ref_id == q.ref_id && r.args == q.args);
        let mut j = jobs.iter().find(|j| j.status == "queued" && !(transcribing && j.kind == "transcribe") && !busy(j))?.clone();
        j.status = "running".into();
        j.started_at = Some(now());
        let _ = db.put("jobs", &j.id, &j.created_at, &j);
        drop(db);
        self.active.lock().push(j.id.clone());
        self.changed();
        Some(j)
    }

    pub fn finish_job(&self, id: &str, result: Result<Value, String>) {
        if let Some(mut j) = self.get::<Job>("jobs", id) {
            let cancelled = self.cancel.lock().remove(id);
            match result {
                Ok(v) => {
                    j.status = "done".into();
                    j.progress = 1.0;
                    if let Some(m) = v["message"].as_str() {
                        j.message = m.into();
                    }
                }
                Err(e) if cancelled => {
                    j.status = "cancelled".into();
                    j.message = "cancelled".into();
                    let _ = e;
                }
                Err(e) => {
                    j.status = "failed".into();
                    j.message = e;
                }
            }
            j.finished_at = Some(now());
            self.put("jobs", &j.id.clone(), &j.created_at.clone(), &j);
        }
        self.children.lock().remove(id);
        self.active.lock().retain(|a| a != id);
        self.changed();
    }

    pub fn job_progress(&self, id: &str, p: f64, msg: &str) {
        if let Some(mut j) = self.get::<Job>("jobs", id) {
            j.progress = p;
            j.message = msg.into();
            self.put("jobs", &j.id.clone(), &j.created_at.clone(), &j);
            self.changed();
        }
    }

    pub fn job_log(&self, id: &str, line: &str) {
        if let Some(mut j) = self.get::<Job>("jobs", id) {
            j.log.push_str(line);
            j.log.push('\n');
            if j.log.len() > 12_000 {
                j.log = j.log[j.log.len() - 12_000..].to_string();
            }
            self.put("jobs", &j.id.clone(), &j.created_at.clone(), &j);
        }
        log::info!("[{id}] {line}");
    }

    pub fn register_child(&self, job_id: &str, pid: u32) {
        self.children.lock().insert(job_id.to_string(), pid);
    }

    pub fn cancelled(&self, job_id: &str) -> bool {
        self.cancel.lock().contains(job_id)
    }

    fn cancel_job(&self, id: &str) {
        self.cancel.lock().insert(id.to_string());
        if let Some(pid) = self.children.lock().get(id).copied() {
            let _ = std::process::Command::new("kill").args(["-TERM", &pid.to_string()]).status();
        }
        if let Some(mut j) = self.get::<Job>("jobs", id) {
            if j.status == "queued" {
                j.status = "cancelled".into();
                j.finished_at = Some(now());
                self.put("jobs", &j.id.clone(), &j.created_at.clone(), &j);
                self.cancel.lock().remove(id);
                self.changed();
            }
        }
    }

    // ---- the shared surface ----

    pub fn snapshot(&self) -> Value {
        let s = self.settings();
        let mut jobs: Vec<Job> = self.all("jobs");
        if jobs.len() > 300 {
            jobs = jobs.split_off(jobs.len() - 300);
        }
        json!({
            "sources": self.all::<Source>("sources"),
            "channels": self.all::<Channel>("channels"),
            "targets": self.all::<Target>("targets"),
            "inbox": self.all::<InboxItem>("inbox"),
            "candidates": self.all::<Candidate>("candidates"),
            "renders": self.all::<Render>("renders"),
            "posts": self.all::<Post>("posts"),
            "posters": self.all::<Poster>("posters"),
            "tracks": self.all::<Track>("tracks"),
            "templates": self.all::<Template>("templates"),
            "jobs": jobs,
            "undo": self.undo.lock().last().map(|(a, _)| a.clone()),
            "redo": self.redo.lock().last().map(|(a, _)| a.clone()),
            "settings": s,
            "tools": tools::detect(&s.claude_bin),
            "mcp": self.mcp.get().map(|m| json!({ "url": m.url(), "token": m.token })),
            "paths": { "dataDir": self.data_dir, "outDir": s.out_dir, "log": self.data_dir.join("cuttar.log") },
        })
    }

    pub fn add_source(&self, a: &Value) -> Result<Source, String> {
        let s = self.settings();
        let url = a["url"].as_str().map(|u| u.trim().to_string()).filter(|u| !u.is_empty());
        let path = a["path"].as_str().map(|p| p.trim().to_string()).filter(|p| !p.is_empty());
        let (kind, title, meta) = if let Some(u) = &url {
            if !u.starts_with("http") {
                return Err("That is not a URL".into());
            }
            if let Some(existing) = self.all::<Source>("sources").into_iter().find(|s| s.url.as_deref() == Some(u)) {
                return Err(format!("Already in the library: {}", existing.title));
            }
            (if a["channelId"].is_string() { "channel" } else { "youtube" }, u.clone(), Value::Null)
        } else if let Some(p) = &path {
            if !Path::new(p).exists() {
                return Err(format!("No such file: {p}"));
            }
            ("file", Path::new(p).file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default(), Value::Null)
        } else {
            return Err("url or path required".into());
        };
        let id = new_id("s");
        let mut src = Source {
            id: id.clone(),
            kind: kind.into(),
            url,
            path,
            title: a["title"].as_str().map(String::from).unwrap_or(title),
            channel_id: a["channelId"].as_str().map(String::from),
            lang_override: a["language"].as_str().filter(|l| !l.is_empty() && *l != "auto").map(String::from),
            stage: "added".into(),
            transcript_source: a["transcriptSource"].as_str().unwrap_or("whisper").into(),
            auto_detect: a["autoDetect"].as_bool().unwrap_or(s.auto_detect),
            auto_approve_score: a["autoApproveScore"].as_i64().unwrap_or(s.auto_approve_score),
            auto_schedule: a["autoSchedule"].as_bool().unwrap_or(false),
            // Missing: the default template; null or "": none.
            template_id: if a.get("templateId").is_some() { a["templateId"].as_str().filter(|t| !t.is_empty()).map(String::from) } else { s.default_template.clone() }.filter(|t| self.get::<Template>("templates", t).is_some()),
            meta,
            added_at: now(),
            ..Default::default()
        };
        if let (Some(tpl), None) = (src.template_id.as_deref().and_then(|t| self.get::<Template>("templates", t)), a["autoApproveScore"].as_i64()) {
            src.auto_approve_score = tpl.auto_approve_score;
        }
        src.folder = self.out_dir().join(format!("{}-{}", slug(&src.title), &id[2..8])).display().to_string();
        self.save_source(&mut src);
        self.enqueue("download", &id, &src.title, json!({}));
        Ok(src)
    }

    /// Every write goes through here. Each action's row changes are journalled so `undo` can put
    /// them back; files written, jobs queued and posts sent are not undone.
    pub fn dispatch(&self, action: &str, a: Value) -> Result<Value, String> {
        if action == "undo" || action == "redo" {
            let (from, to) = if action == "undo" { (&self.undo, &self.redo) } else { (&self.redo, &self.undo) };
            let Some((what, changes)) = from.lock().pop() else { return Err(format!("Nothing to {action}")) };
            let db = self.db.lock();
            let back = changes.iter().rev().map(|c| db.swap(c)).collect::<rusqlite::Result<Vec<_>>>().map_err(|e| e.to_string())?;
            drop(db);
            to.lock().push((what.clone(), back));
            self.changed();
            return Ok(json!({ "action": what, "left": from.lock().len() }));
        }
        let outer = db::journal_begin();
        let out = self.act(action, a);
        if outer {
            let changes = db::journal_end();
            if !changes.is_empty() {
                self.redo.lock().clear();
                let mut u = self.undo.lock();
                u.push((action.to_string(), changes));
                // ponytail: 100 steps in memory, gone on restart; persist it if that ever matters.
                if u.len() > 100 {
                    u.remove(0);
                }
            }
        }
        out
    }

    fn act(&self, action: &str, a: Value) -> Result<Value, String> {
        let s = |k: &str| a[k].as_str().map(str::to_string);
        let id = || s("id").ok_or_else(|| "id required".to_string());
        let out = match action {
            "snapshot" => self.snapshot(),
            "source" => {
                let id = id()?;
                let src: Source = self.get("sources", &id).ok_or("no such source")?;
                let transcript: Option<Transcript> = self.get("transcripts", &id);
                let candidates: Vec<Candidate> = self.all::<Candidate>("candidates").into_iter().filter(|c| c.source_id == id).collect();
                let renders: Vec<Render> = self.all::<Render>("renders").into_iter().filter(|r| r.source_id == id).collect();
                json!({ "source": src, "transcript": transcript, "candidates": candidates, "renders": renders })
            }
            "add_source" => json!(self.add_source(&a)?),
            "remove_source" => {
                // A lecture out of the library: its reels, renders and transcript, and its queued jobs.
                // `files: true` also deletes its folder, only when that sits inside the output folder.
                // Refused while one of its reels can still be posted.
                let id = id()?;
                let src: Source = self.get("sources", &id).ok_or("no such source")?;
                let reel_ids: Vec<String> = self.all::<Candidate>("candidates").into_iter().filter(|c| c.source_id == id).map(|c| c.id).collect();
                // A planned post whose time passed without a confirm never goes out: it goes with the lecture.
                // Parsed: a scheduledAt with an offset does not sort as text.
                let past = |at: &str| chrono::DateTime::parse_from_rfc3339(at).is_ok_and(|t| t < chrono::Utc::now());
                let (dead, live): (Vec<Post>, Vec<Post>) = self.all::<Post>("posts").into_iter().filter(|p| p.candidate_id.as_ref().is_some_and(|c| reel_ids.contains(c)) && matches!(p.status.as_str(), "planned" | "confirmed" | "posting")).partition(|p| p.status == "planned" && past(&p.scheduled_at));
                if !live.is_empty() {
                    return Err(format!("{} of its reels are still scheduled; unschedule them first", live.len()));
                }
                for p in &dead {
                    let _ = self.db.lock().delete("posts", &p.id);
                }
                for j in self.all::<Job>("jobs").into_iter().filter(|j| (j.ref_id == id || reel_ids.contains(&j.ref_id)) && matches!(j.status.as_str(), "queued" | "running")) {
                    self.cancel_job(&j.id);
                }
                let mut deleted = false;
                if a["files"].as_bool().unwrap_or(false) {
                    let root = PathBuf::from(self.settings().out_dir);
                    let dir = PathBuf::from(&src.folder);
                    if !src.folder.is_empty() && dir != root && dir.starts_with(&root) && dir.is_dir() {
                        // Only what we made: an imported original inside the folder stays.
                        match src.path.as_deref().map(Path::new).filter(|o| o.starts_with(&dir)) {
                            Some(orig) => {
                                for e in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
                                    let p = e.path();
                                    if !orig.starts_with(&p) {
                                        let _ = if p.is_dir() { std::fs::remove_dir_all(&p) } else { std::fs::remove_file(&p) };
                                    }
                                }
                                deleted = true;
                            }
                            None => deleted = std::fs::remove_dir_all(&dir).is_ok(),
                        }
                    }
                }
                let db = self.db.lock();
                let _ = db.delete("sources", &id);
                let _ = db.delete("transcripts", &id);
                let _ = db.delete_where::<Candidate>("candidates", |c| c.source_id == id);
                let _ = db.delete_where::<Render>("renders", |r| r.source_id == id);
                let _ = db.conn.execute("DELETE FROM transcripts_fts WHERE source_id=?1", rusqlite::params![id]);
                drop(db);
                self.changed();
                json!({ "removed": true, "filesDeleted": deleted })
            }
            "run" => {
                let id = id()?;
                let src: Source = self.get("sources", &id).ok_or("no such source")?;
                let stage = s("stage").unwrap_or_else(|| match src.stage.as_str() {
                    "added" | "failed" if src.video_path.is_none() => "download".into(),
                    "downloaded" => "transcribe".into(),
                    _ => "detect".into(),
                });
                json!(self.enqueue(&stage, &id, &src.title, json!({})))
            }
            "pick_cover" => {
                // Forget the chosen frame and render the reel's formats again: the next render picks afresh.
                let id = id()?;
                let mut c: Candidate = self.get("candidates", &id).ok_or("no such reel")?;
                c.cover_t = None;
                self.save_candidate(&mut c);
                self.dispatch("render", json!({ "candidateIds": [id] }))?
            }
            "verify_renders" => {
                // Measure finished renders again (sourceId, candidateIds, or all): fills info + issues.
                let mut ids: Vec<String> = a["candidateIds"].as_array().map(|x| x.iter().filter_map(|v| v.as_str().map(String::from)).collect()).unwrap_or_default();
                if let Some(sid) = s("sourceId") {
                    ids.extend(self.all::<Candidate>("candidates").into_iter().filter(|c| c.source_id == sid).map(|c| c.id));
                }
                let all = ids.is_empty();
                let st = self.settings();
                let mut n = 0;
                let mut flagged = 0;
                for mut r in self.all::<Render>("renders").into_iter().filter(|r| r.status == "done" && (all || ids.contains(&r.candidate_id))) {
                    let Some(c) = self.get::<Candidate>("candidates", &r.candidate_id) else { continue };
                    let (w, h, _) = ffmpeg::format_spec(&r.format);
                    let src = self.get::<Source>("sources", &r.source_id);
                    let want_audio = src.as_ref().map(|s| s.meta["hasAudio"].as_bool().unwrap_or(true)).unwrap_or(true);
                    let want = pipeline::plan(&st, &c, src.as_ref().and_then(|s| s.duration), &r.format, r.format != "clean" && pipeline::reel_music(self, &st, &c).is_some()).seconds();
                    match ffmpeg::probe(Path::new(&r.path)) {
                        Ok(pr) => {
                            let issues = ffmpeg::quality_issues(&pr, w, h, want, want_audio);
                            if !issues.is_empty() {
                                flagged += 1;
                            }
                            r.info = ffmpeg::info_json(&pr, Path::new(&r.path));
                            r.info["issues"] = json!(issues);
                        }
                        Err(e) => {
                            flagged += 1;
                            r.info = json!({ "issues": [format!("unreadable: {e}")] });
                        }
                    }
                    self.put("renders", &r.id.clone(), &r.created_at.clone(), &r);
                    n += 1;
                }
                // Sources too: the facts a download would have stored.
                let mut sources = 0;
                for mut src in self.all::<Source>("sources").into_iter().filter(|x| x.video_path.is_some() && (all || s("sourceId").as_deref() == Some(x.id.as_str()))) {
                    if let Ok(pr) = ffmpeg::probe(Path::new(src.video_path.as_ref().unwrap())) {
                        src.meta["width"] = json!(pr.width);
                        src.meta["height"] = json!(pr.height);
                        src.meta["fps"] = json!(pr.fps);
                        src.meta["vcodec"] = json!(pr.vcodec);
                        src.meta["kbps"] = json!(pr.kbps);
                        src.meta["hasAudio"] = json!(pr.has_audio);
                        let mut issues: Vec<String> = Vec::new();
                        if pr.width < 640 || pr.height < 360 {
                            issues.push(format!("only {}×{}", pr.width, pr.height));
                        }
                        if pr.duration < 1.0 {
                            issues.push("no length".into());
                        }
                        if !pr.has_audio {
                            issues.push("no audio".into());
                        }
                        src.meta["issues"] = json!(issues);
                        self.save_source(&mut src);
                        sources += 1;
                    }
                }
                self.changed();
                json!({ "checked": n, "flagged": flagged, "sources": sources })
            }
            "covers" => {
                // Cover images again for every finished render of these reels (title or frame changed). No re-encode.
                let mut ids: Vec<String> = a["candidateIds"].as_array().map(|x| x.iter().filter_map(|v| v.as_str().map(String::from)).collect()).unwrap_or_default();
                if let Some(sid) = s("sourceId") {
                    ids.extend(self.all::<Candidate>("candidates").into_iter().filter(|c| c.source_id == sid).map(|c| c.id));
                }
                let mut n = 0;
                for r in self.all::<Render>("renders").into_iter().filter(|r| r.status == "done" && r.format != "clean" && ids.contains(&r.candidate_id)) {
                    let Some(c) = self.get::<Candidate>("candidates", &r.candidate_id) else { continue };
                    match pipeline::make_cover(self, &c, &r.format) {
                        Ok(p) => {
                            let mut r = r;
                            r.cover_path = Some(p.display().to_string());
                            self.put("renders", &r.id.clone(), &r.created_at.clone(), &r);
                            n += 1;
                        }
                        Err(e) => log::warn!("cover {} {}: {e}", c.id, r.format),
                    }
                }
                self.changed();
                json!(n)
            }
            "redownload" => {
                // The best stream again; transcript, reels and edits stay.
                let id = id()?;
                let src: Source = self.get("sources", &id).ok_or("no such source")?;
                if src.url.is_none() && src.path.is_none() {
                    return Err("nothing to fetch again".into());
                }
                json!(self.enqueue("download", &id, &src.title, json!({ "keep": true })))
            }
            "edit_segment" => {
                // A corrected line of the transcript. Same word count keeps every timing;
                // otherwise the new words share the line's span evenly.
                let id = id()?;
                let idx = a["index"].as_u64().ok_or("index required")? as usize;
                let text = s("text").ok_or("text required")?.trim().to_string();
                let mut t: Transcript = self.get("transcripts", &id).ok_or("no transcript")?;
                let seg = t.segments.get_mut(idx).ok_or("no such line")?;
                let new_words: Vec<&str> = text.split_whitespace().collect();
                if new_words.is_empty() {
                    return Err("a line cannot be empty".into());
                }
                if seg.words.len() == new_words.len() {
                    for (w, nw) in seg.words.iter_mut().zip(new_words.iter()) {
                        w.w = nw.to_string();
                    }
                } else {
                    let (a0, b0) = (seg.start, seg.end);
                    let n = new_words.len() as f64;
                    seg.words = new_words.iter().enumerate().map(|(i, w)| Word { w: w.to_string(), s: a0 + (b0 - a0) * i as f64 / n, e: a0 + (b0 - a0) * (i as f64 + 1.0) / n }).collect();
                }
                seg.text = text;
                let full: String = t.segments.iter().map(|g| g.text.as_str()).collect::<Vec<_>>().join(" ");
                self.put("transcripts", &id, &now(), &t);
                let _ = self.db.lock().fts_put(&id, &full);
                if let Some(src) = self.get::<Source>("sources", &id) {
                    let _ = std::fs::write(Path::new(&src.folder).join("transcript.srt"), captions::srt(&t.segments, 0.0, f64::MAX));
                }
                self.changed();
                json!(t.segments[idx])
            }
            "edit_word" => {
                // One word of a line, timing untouched. `word` is its index within the line.
                let id = id()?;
                let idx = a["index"].as_u64().ok_or("index required")? as usize;
                let wi = a["word"].as_u64().ok_or("word required")? as usize;
                // Several words are fine ("Allah SWT"): they share the old word's time span evenly. Empty drops the word.
                let new: Vec<String> = s("text").unwrap_or_default().split_whitespace().map(String::from).collect();
                let mut t: Transcript = self.get("transcripts", &id).ok_or("no transcript")?;
                let seg = t.segments.get_mut(idx).ok_or("no such line")?;
                let mut tokens: Vec<String> = seg.text.split_whitespace().map(String::from).collect();
                if seg.words.is_empty() {
                    if wi >= tokens.len() {
                        return Err("no such word".into());
                    }
                    tokens.splice(wi..wi + 1, new);
                } else {
                    let old = seg.words.get(wi).ok_or("no such word")?.clone();
                    let n = new.len() as f64;
                    let timed: Vec<Word> = new.iter().enumerate().map(|(i, w)| Word { w: w.clone(), s: old.s + (old.e - old.s) * i as f64 / n, e: old.s + (old.e - old.s) * (i + 1) as f64 / n }).collect();
                    seg.words.splice(wi..wi + 1, timed);
                    tokens = seg.words.iter().map(|w| w.w.clone()).collect();
                }
                seg.text = tokens.join(" ");
                let full: String = t.segments.iter().map(|g| g.text.as_str()).collect::<Vec<_>>().join(" ");
                self.put("transcripts", &id, &now(), &t);
                let _ = self.db.lock().fts_put(&id, &full);
                if let Some(src) = self.get::<Source>("sources", &id) {
                    let _ = std::fs::write(Path::new(&src.folder).join("transcript.srt"), captions::srt(&t.segments, 0.0, f64::MAX));
                }
                self.changed();
                json!(t.segments[idx])
            }
            "polish" => {
                let id = id()?;
                let src: Source = self.get("sources", &id).ok_or("no such source")?;
                json!(self.enqueue("polish", &id, &src.title, json!({ "thenDetect": a["thenDetect"].as_bool().unwrap_or(false) })))
            }
            "set_language" => {
                let id = id()?;
                let mut src: Source = self.get("sources", &id).ok_or("no such source")?;
                let lang = s("language").unwrap_or_default();
                src.lang_override = if lang.is_empty() || lang == "auto" { None } else { Some(lang) };
                self.save_source(&mut src);
                if a["retranscribe"].as_bool().unwrap_or(true) && src.video_path.is_some() {
                    // A transcript already running heard the old language: stop it, or enqueue would reuse it.
                    for j in self.all::<Job>("jobs").into_iter().filter(|j| j.kind == "transcribe" && j.ref_id == id && j.status == "running") {
                        self.cancel_job(&j.id);
                    }
                    self.enqueue("transcribe", &id, &src.title, json!({}));
                }
                json!(src)
            }
            "update_source" => {
                let id = id()?;
                let mut src: Source = self.get("sources", &id).ok_or("no such source")?;
                let mut v = serde_json::to_value(&src).unwrap();
                merge(&mut v, &a["patch"]);
                src = serde_json::from_value(v).map_err(|e| e.to_string())?;
                self.save_source(&mut src);
                json!(src)
            }
            "update_candidate" => {
                let id = id()?;
                let mut c: Candidate = self.get("candidates", &id).ok_or("no such candidate")?;
                let mut v = serde_json::to_value(&c).unwrap();
                merge(&mut v, &a["patch"]);
                c = serde_json::from_value(v).map_err(|e| e.to_string())?;
                if c.end - c.start > self.settings().max_reel_s as f64 + 0.05 {
                    return Err(format!("A reel is at most {} s", self.settings().max_reel_s));
                }
                self.save_candidate(&mut c);
                json!(c)
            }
            "apply_look" => {
                // Copy this reel's adjustments onto the others: keys = style, hookStyle, captionPct, crop, formats;
                // scope = source (same lecture) | approved | library.
                let id = id()?;
                let from: Candidate = self.get("candidates", &id).ok_or("no such candidate")?;
                let keys: Vec<String> = a["keys"].as_array().map(|k| k.iter().filter_map(|v| v.as_str().map(String::from)).collect()).unwrap_or_else(|| vec!["style".into(), "hookStyle".into(), "captionPct".into()]);
                let scope = s("scope").unwrap_or_else(|| "source".into());
                // forNew: new reels without a template take these keys from this reel from now on.
                if a["forNew"].as_bool().unwrap_or(false) {
                    let mut st = self.settings();
                    (st.look_keys, st.look_from) = (keys.clone(), Some(from.id.clone()));
                    self.save_settings(&st);
                }
                let mut changed = Vec::new();
                for mut c in self.all::<Candidate>("candidates") {
                    if c.id == from.id || c.discarded {
                        continue;
                    }
                    let in_scope = match scope.as_str() {
                        "approved" => c.approved,
                        "library" => true,
                        _ => c.source_id == from.source_id,
                    };
                    if !in_scope {
                        continue;
                    }
                    copy_look(&from, &mut c, &keys);
                    self.save_candidate(&mut c);
                    changed.push(c.id);
                }
                // The reels changed: the UI offers to render those again.
                json!(changed)
            }
            "save_template" => {
                // This reel's look and targets under a name; the same name replaces that template.
                let c: Candidate = self.get("candidates", &id()?).ok_or("no such candidate")?;
                let name = s("name").map(|n| n.trim().to_string()).filter(|n| !n.is_empty()).ok_or("name required")?;
                let src = self.get::<Source>("sources", &c.source_id);
                let old = self.all::<Template>("templates").into_iter().find(|t| t.name == name);
                let mut reel = Candidate::default();
                copy_look(&c, &mut reel, LOOK_KEYS);
                let tpl = Template {
                    id: old.as_ref().map(|t| t.id.clone()).unwrap_or_else(|| new_id("tp")),
                    name,
                    reel,
                    // Replacing one keeps its threshold unless a new one is given.
                    auto_approve_score: a["autoApproveScore"].as_i64().or(old.as_ref().map(|t| t.auto_approve_score)).or(src.map(|s| s.auto_approve_score)).unwrap_or(0),
                    created_at: old.as_ref().map(|t| t.created_at.clone()).unwrap_or_else(now),
                };
                self.put("templates", &tpl.id.clone(), &tpl.created_at.clone(), &tpl);
                // A new threshold reaches the lectures that still had the template's old one; a lecture set by hand keeps its own.
                let was = old.map(|t| t.auto_approve_score);
                for mut src in self.all::<Source>("sources").into_iter().filter(|s| s.template_id.as_deref() == Some(tpl.id.as_str()) && Some(s.auto_approve_score) == was && s.auto_approve_score != tpl.auto_approve_score) {
                    src.auto_approve_score = tpl.auto_approve_score;
                    self.save_source(&mut src);
                }
                self.changed();
                json!(tpl)
            }
            "update_template" => {
                let id = id()?;
                let mut tpl: Template = self.get("templates", &id).ok_or("no such template")?;
                let was = tpl.auto_approve_score;
                let mut v = serde_json::to_value(&tpl).unwrap();
                merge(&mut v, &a["patch"]);
                // id and createdAt are the row's key and order: never patched.
                let (keep_id, keep_at) = (tpl.id.clone(), tpl.created_at.clone());
                tpl = serde_json::from_value(v).map_err(|e| e.to_string())?;
                (tpl.id, tpl.created_at) = (keep_id, keep_at);
                // The name is how "save as template" finds the one to replace: one of each.
                tpl.name = tpl.name.trim().to_string();
                if tpl.name.is_empty() {
                    return Err("A template needs a name".into());
                }
                if self.all::<Template>("templates").iter().any(|t| t.id != id && t.name == tpl.name) {
                    return Err(format!("There is already a template called {}", tpl.name));
                }
                self.put("templates", &id, &tpl.created_at.clone(), &tpl);
                // Lectures on this template approve by it: a new threshold reaches them too, unless theirs was set by hand.
                for mut src in self.all::<Source>("sources").into_iter().filter(|s| s.template_id.as_deref() == Some(id.as_str()) && s.auto_approve_score == was && s.auto_approve_score != tpl.auto_approve_score) {
                    src.auto_approve_score = tpl.auto_approve_score;
                    self.save_source(&mut src);
                }
                self.changed();
                json!(tpl)
            }
            "delete_template" => {
                let id = id()?;
                let _ = self.db.lock().delete("templates", &id);
                let mut st = self.settings();
                if st.default_template.as_deref() == Some(id.as_str()) {
                    st.default_template = None;
                    self.save_settings(&st);
                }
                for mut src in self.all::<Source>("sources").into_iter().filter(|s| s.template_id.as_deref() == Some(id.as_str())) {
                    // Its approval threshold goes with it.
                    (src.template_id, src.auto_approve_score) = (None, 0);
                    self.save_source(&mut src);
                }
                self.changed();
                json!(id)
            }
            "set_source_template" => {
                // The lecture's template: new reels take it, and its approval threshold comes or (with null) goes.
                // apply (default true) also puts it on the reels the lecture has; returns their ids, the UI
                // renders the ones with files again. null: the reels keep what they have.
                let id = id()?;
                let mut src: Source = self.get("sources", &id).ok_or("no such source")?;
                let tpl = match a["templateId"].as_str().filter(|t| !t.is_empty()) {
                    Some(t) => Some(self.get::<Template>("templates", t).ok_or("no such template")?),
                    None => None,
                };
                // A lecture kept on its template keeps its own threshold; a change of template sets it, none clears it.
                if src.template_id != tpl.as_ref().map(|t| t.id.clone()) {
                    src.auto_approve_score = tpl.as_ref().map_or(0, |t| t.auto_approve_score);
                }
                src.template_id = tpl.as_ref().map(|t| t.id.clone());
                self.save_source(&mut src);
                let mut changed = Vec::new();
                if let Some(t) = tpl.as_ref().filter(|_| a["apply"].as_bool().unwrap_or(true)) {
                    for mut c in self.all::<Candidate>("candidates").into_iter().filter(|c| c.source_id == id && !c.discarded) {
                        copy_look(&t.reel, &mut c, LOOK_KEYS);
                        self.save_candidate(&mut c);
                        changed.push(c.id);
                    }
                }
                json!(changed)
            }
            "approve" => {
                let ids: Vec<String> = a["ids"].as_array().map(|x| x.iter().filter_map(|v| v.as_str().map(String::from)).collect()).unwrap_or_else(|| s("id").into_iter().collect());
                let approved = a["approved"].as_bool().unwrap_or(true);
                for id in &ids {
                    if let Some(mut c) = self.get::<Candidate>("candidates", id) {
                        c.approved = approved;
                        c.discarded = false;
                        self.save_candidate(&mut c);
                    }
                }
                json!(ids.len())
            }
            "approve_above" => {
                let sid = s("sourceId").ok_or("sourceId required")?;
                let min = a["score"].as_i64().unwrap_or(8);
                let mut n = 0;
                for mut c in self.all::<Candidate>("candidates").into_iter().filter(|c| c.source_id == sid && c.score >= min && !c.discarded) {
                    c.approved = true;
                    self.save_candidate(&mut c);
                    n += 1;
                }
                json!(n)
            }
            "discard" => {
                let id = id()?;
                let mut c: Candidate = self.get("candidates", &id).ok_or("no such candidate")?;
                c.discarded = !c.discarded;
                c.approved = false;
                self.save_candidate(&mut c);
                json!(c)
            }
            "add_candidate" => {
                let sid = s("sourceId").ok_or("sourceId required")?;
                let (start, end) = (a["start"].as_f64().ok_or("start")?, a["end"].as_f64().ok_or("end")?);
                let mut c = Candidate { id: new_id("c"), source_id: sid, start, end: end.min(start + self.settings().max_reel_s as f64), category: "statement".into(), score: 7, title: s("title").unwrap_or_else(|| "Handpicked".into()), crop: json!({ "x": 0.5 }), created_at: now(), ..Default::default() };
                self.take_look(&mut c);
                self.save_candidate(&mut c);
                json!(c)
            }
            "render" => {
                let st = self.settings();
                let mut ids: Vec<String> = a["candidateIds"].as_array().map(|x| x.iter().filter_map(|v| v.as_str().map(String::from)).collect()).unwrap_or_default();
                if let Some(sid) = s("sourceId") {
                    ids.extend(self.all::<Candidate>("candidates").into_iter().filter(|c| c.source_id == sid && c.approved && !c.discarded).map(|c| c.id));
                }
                let formats_arg: Option<Vec<String>> = a["formats"].as_array().map(|x| x.iter().filter_map(|v| v.as_str().map(String::from)).collect());
                let mut jobs = Vec::new();
                for cid in ids {
                    let Some(c) = self.get::<Candidate>("candidates", &cid) else { continue };
                    let formats = formats_arg.clone().unwrap_or_else(|| reel_formats(&st, &c));
                    for f in formats {
                        // Rendering again supersedes a running render of the same file (a queued one reads the
                        // reel when it starts, so it stays as it is).
                        let args = json!({ "format": f });
                        for j in self.all::<Job>("jobs").into_iter().filter(|j| j.kind == "render" && j.ref_id == cid && j.status == "running" && j.args == args) {
                            self.cancel_job(&j.id);
                        }
                        jobs.push(self.enqueue("render", &cid, &format!("{} · {f}", c.title), args));
                    }
                }
                json!(jobs)
            }
            "stamp_logo" => {
                // The logo onto finished files that lack it, without rendering again (see pipeline::stamp_logo).
                let mut ids: Vec<String> = a["candidateIds"].as_array().map(|x| x.iter().filter_map(|v| v.as_str().map(String::from)).collect()).unwrap_or_default();
                if let Some(sid) = s("sourceId") {
                    ids.extend(self.all::<Candidate>("candidates").into_iter().filter(|c| c.source_id == sid && !c.discarded).map(|c| c.id));
                }
                let mut jobs = Vec::new();
                for r in self.all::<Render>("renders").into_iter().filter(|r| r.status == "done" && r.format != "clean" && ids.contains(&r.candidate_id)) {
                    let title = self.get::<Candidate>("candidates", &r.candidate_id).map(|c| c.title).unwrap_or_default();
                    jobs.push(self.enqueue("stamp_logo", &r.candidate_id, &format!("{title} · {} · logo", r.format), json!({ "format": r.format })));
                }
                json!(jobs)
            }
            "clear_reels" => {
                // Start a lecture's reels over: its reels, their jobs, render records and reel folders go;
                // the video and the transcript stay. Refused while a post points at one of them.
                let sid = s("sourceId").ok_or("sourceId required")?;
                let src: Source = self.get("sources", &sid).ok_or("no such source")?;
                let cands: Vec<Candidate> = self.all::<Candidate>("candidates").into_iter().filter(|c| c.source_id == sid).collect();
                let ids: Vec<String> = cands.iter().map(|c| c.id.clone()).collect();
                if self.all::<Post>("posts").iter().any(|p| p.candidate_id.as_ref().is_some_and(|c| ids.contains(c)) && p.status != "failed") {
                    return Err("some of these reels are scheduled or posted; unschedule them first".into());
                }
                for j in self.all::<Job>("jobs").into_iter().filter(|j| ids.contains(&j.ref_id) && matches!(j.status.as_str(), "queued" | "running")) {
                    self.cancel_job(&j.id);
                }
                let root = PathBuf::from(&src.folder);
                let mut dirs = 0;
                // The folder by the current title, and the ones the renders were written to (a title may have changed).
                let mut folders: Vec<PathBuf> = cands.iter().map(|c| root.join(slug(&c.title))).collect();
                folders.extend(self.all::<Render>("renders").into_iter().filter(|r| ids.contains(&r.candidate_id)).filter_map(|r| Path::new(&r.path).parent().map(Path::to_path_buf)));
                folders.sort();
                folders.dedup();
                for dir in folders {
                    // Only a reel folder inside the lecture's folder, never the folder itself.
                    if dir != root && dir.starts_with(&root) && dir.is_dir() && std::fs::remove_dir_all(&dir).is_ok() {
                        dirs += 1;
                    }
                }
                let renders = self.db.lock().delete_where::<Render>("renders", |r| ids.contains(&r.candidate_id)).unwrap_or(0);
                let reels = self.db.lock().delete_where::<Candidate>("candidates", |c| c.source_id == sid).unwrap_or(0);
                self.changed();
                json!({ "reels": reels, "renders": renders, "folders": dirs })
            }
            "punchline" => {
                // The brain picks the teaser line of a reel that has none (or picks again).
                let id = id()?;
                let c: Candidate = self.get("candidates", &id).ok_or("no such reel")?;
                json!(self.enqueue("punchline", &id, &format!("{} · punchline", c.title), json!({})))
            }
            "add_music" => {
                // A YouTube video or playlist of background tracks: listed now, fetched by a job.
                let url = s("url").map(|u| u.trim().to_string()).filter(|u| !u.is_empty()).ok_or("url required")?;
                let (list_title, videos) = ytdlp::expand(&url)?;
                let mut n = 0;
                for v in videos {
                    if let Some(mut old) = self.get::<Track>("tracks", &v.id) {
                        // Adding the link again retries what failed before.
                        if old.status == "failed" {
                            old.status = "listed".into();
                            self.put("tracks", &old.id.clone(), &format!("{}-{}", old.list_url, old.added_at), &old);
                        }
                        continue;
                    }
                    let t = Track { id: v.id.clone(), url: v.url, title: v.title, duration: v.duration, list_url: url.clone(), list_title: list_title.clone(), status: "listed".into(), added_at: now(), ..Default::default() };
                    self.put("tracks", &t.id, &format!("{}-{}", t.list_url, t.added_at), &t);
                    n += 1;
                }
                self.enqueue("music", "music", "Background music", json!({}));
                self.changed();
                json!({ "added": n, "title": list_title })
            }
            "remove_music" => {
                // One track (id) or every track added with one link (listUrl); their files go too.
                let (id, list) = (s("id"), s("listUrl"));
                let gone: Vec<Track> = self.all::<Track>("tracks").into_iter().filter(|t| id.as_deref() == Some(t.id.as_str()) || list.as_deref() == Some(t.list_url.as_str())).collect();
                for t in &gone {
                    if let Some(p) = &t.path {
                        let _ = std::fs::remove_file(p);
                    }
                    let _ = self.db.lock().delete("tracks", &t.id);
                }
                self.changed();
                json!(gone.len())
            }
            "choose_file" => {
                // The macOS open panel; null when cancelled. kind "image" limits it to pictures.
                let kind = if s("kind").as_deref() == Some("image") { " of type {\"public.image\"}" } else { "" };
                let prompt = s("prompt").unwrap_or_else(|| "Choose a file".into()).replace('"', "'");
                let out = std::process::Command::new("osascript").args(["-e", &format!("POSIX path of (choose file with prompt \"{prompt}\"{kind})")]).output().map_err(|e| e.to_string())?;
                let p = String::from_utf8_lossy(&out.stdout).trim().to_string();
                if p.is_empty() { Value::Null } else { json!(p) }
            }
            "end_card_image" => {
                // Any picture as the end card, in the three shapes: centred on `background` (#RRGGBB), or
                // padded on its own blur when that is empty. Without `path` the last picture is remade
                // (a new colour); `seconds` sets the length.
                let mut st = self.settings();
                let path = s("path").unwrap_or_else(|| st.end_card.image.clone());
                if path.is_empty() {
                    return Err("choose an image first".into());
                }
                let background = a["background"].as_str().map(String::from).unwrap_or_else(|| st.end_card.background.clone());
                let dir = self.data_dir.join("endcards");
                std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
                let stamp = chrono::Utc::now().timestamp_millis();
                let mut paths = json!({});
                for (key, w, h) in [("9x16", 1080, 1920), ("4x5", 1080, 1350), ("16x9", 1920, 1080)] {
                    let dst = dir.join(format!("endcard-{key}-{stamp}.png"));
                    if background.is_empty() {
                        ffmpeg::poster_pad(Path::new(&path), &dst, w, h)?;
                    } else {
                        ffmpeg::card_on_color(Path::new(&path), &dst, w, h, &background)?;
                    }
                    paths[key] = json!(dst);
                }
                // The set it replaces, when it was ours.
                let fresh: Vec<&str> = paths.as_object().into_iter().flat_map(|o| o.values()).filter_map(|p| p.as_str()).collect();
                for old in st.end_card.paths.as_object().into_iter().flat_map(|o| o.values()).filter_map(|p| p.as_str()) {
                    if Path::new(old).starts_with(&dir) && !fresh.contains(&old) {
                        let _ = std::fs::remove_file(old);
                    }
                }
                if let Some(sec) = a["seconds"].as_f64() {
                    st.end_card.seconds = sec.clamp(0.5, 10.0);
                }
                st.end_card.image = path;
                st.end_card.background = background;
                st.end_card.paths = paths;
                st.end_card.poster_id = None;
                st.end_card.enabled = true;
                self.save_settings(&st);
                json!(st.end_card)
            }
            "jobs" => json!(self.all::<Job>("jobs")),
            "cancel_job" => {
                self.cancel_job(&id()?);
                json!(true)
            }
            "retry_job" => {
                let id = id()?;
                let j: Job = self.get("jobs", &id).ok_or("no such job")?;
                json!(self.enqueue(&j.kind, &j.ref_id, &j.label, j.args.clone()))
            }
            "remove_job" => {
                // Drops one job, failed or not. A live one is cancelled first.
                let id = id()?;
                if let Some(j) = self.get::<Job>("jobs", &id) {
                    if matches!(j.status.as_str(), "running" | "queued") {
                        self.cancel_job(&id);
                    }
                }
                let _ = self.db.lock().delete("jobs", &id);
                self.changed();
                json!(true)
            }
            "pause_queue" => {
                // paused = true: no new jobs start (running ones finish); false: carry on. Survives a restart.
                let p = a["paused"].as_bool().unwrap_or(true);
                self.paused.store(p, std::sync::atomic::Ordering::SeqCst);
                let mut st = self.settings();
                st.queue_paused = p;
                self.save_settings(&st);
                json!(p)
            }
            "cancel_jobs" => {
                // Stop everything queued or running (optionally one kind, e.g. render), to change settings and queue again.
                let kind = s("kind");
                let ids: Vec<String> = self.all::<Job>("jobs").into_iter().filter(|j| matches!(j.status.as_str(), "queued" | "running") && kind.as_deref().map_or(true, |k| j.kind == k)).map(|j| j.id).collect();
                for id in &ids {
                    self.cancel_job(id);
                }
                self.changed();
                json!(ids.len())
            }
            "clear_jobs" => {
                let n = self.db.lock().delete_where::<Job>("jobs", |j| matches!(j.status.as_str(), "done" | "cancelled" | "failed")).unwrap_or(0);
                self.changed();
                json!(n)
            }
            "add_channel" => {
                let url = s("url").ok_or("url required")?;
                let mut c = Channel { id: new_id("ch"), url: url.clone(), name: s("name").unwrap_or(url), interval_h: a["intervalH"].as_i64().unwrap_or(6), min_len_s: a["minLenS"].as_i64().unwrap_or(600), title_regex: s("titleRegex").unwrap_or_default(), since: s("since").unwrap_or_default(), auto_process: a["autoProcess"].as_bool().unwrap_or(true), auto_approve_score: a["autoApproveScore"].as_i64().unwrap_or(0), auto_schedule: false, enabled: true, ..Default::default() };
                let mut v = serde_json::to_value(&c).unwrap();
                merge(&mut v, &a);
                v["id"] = json!(c.id);
                c = serde_json::from_value(v).map_err(|e| e.to_string())?;
                self.put("channels", &c.id, &now(), &c);
                self.enqueue("check_channel", &c.id, &c.name, json!({}));
                self.changed();
                json!(c)
            }
            "update_channel" => {
                let id = id()?;
                let mut c: Channel = self.get("channels", &id).ok_or("no such channel")?;
                let mut v = serde_json::to_value(&c).unwrap();
                merge(&mut v, &a["patch"]);
                c = serde_json::from_value(v).map_err(|e| e.to_string())?;
                self.put("channels", &c.id, &now(), &c);
                self.changed();
                json!(c)
            }
            "remove_channel" => {
                let id = id()?;
                let db = self.db.lock();
                let _ = db.delete("channels", &id);
                let _ = db.delete_where::<InboxItem>("inbox", |i| i.channel_id == id);
                drop(db);
                self.changed();
                json!(true)
            }
            "check_channel" => {
                let ids: Vec<Channel> = match s("id") {
                    Some(id) => self.get::<Channel>("channels", &id).into_iter().collect(),
                    None => self.all("channels"),
                };
                json!(ids.iter().map(|c| self.enqueue("check_channel", &c.id, &c.name, json!({}))).collect::<Vec<_>>())
            }
            "process_inbox" => {
                let id = id()?;
                let mut item: InboxItem = self.get("inbox", &id).ok_or("no such inbox item")?;
                let ch: Option<Channel> = self.get("channels", &item.channel_id);
                let src = self.add_source(&json!({ "url": item.url, "title": item.title, "channelId": item.channel_id, "autoApproveScore": ch.as_ref().map(|c| c.auto_approve_score).unwrap_or(0), "autoSchedule": ch.as_ref().map(|c| c.auto_schedule).unwrap_or(false) }))?;
                item.status = "processed".into();
                item.source_id = Some(src.id.clone());
                self.put("inbox", &item.id, &item.found_at, &item);
                self.changed();
                json!(src)
            }
            "skip_inbox" => {
                let id = id()?;
                let mut item: InboxItem = self.get("inbox", &id).ok_or("no such inbox item")?;
                item.status = "skipped".into();
                self.put("inbox", &item.id, &item.found_at, &item);
                self.changed();
                json!(item)
            }
            "schedule" => {
                // targetId picks the target; channel alone means the first enabled target of that kind.
                let target = match s("targetId") {
                    Some(id) => self.get::<Target>("targets", &id).ok_or("no such target")?,
                    None => {
                        let kind = s("channel").ok_or("targetId or channel required")?;
                        self.targets().into_iter().find(|t| t.kind == kind).ok_or_else(|| format!("no {kind} target yet (Settings › Post to)"))?
                    }
                };
                let channel = target.kind.clone();
                let fmt = if target.format.is_empty() { default_format(&channel).to_string() } else { target.format.clone() };
                let at = s("at").ok_or("at required")?;
                let cand = s("candidateId").and_then(|c| self.get::<Candidate>("candidates", &c));
                let render_id = s("renderId").or_else(|| cand.as_ref().and_then(|c| self.all::<Render>("renders").into_iter().find(|r| r.candidate_id == c.id && r.status == "done" && r.format == fmt).map(|r| r.id)));
                let src = cand.as_ref().and_then(|c| self.get::<Source>("sources", &c.source_id));
                let mut p = Post {
                    id: new_id("p"),
                    render_id,
                    candidate_id: cand.as_ref().map(|c| c.id.clone()),
                    poster_id: s("posterId"),
                    channel,
                    target_id: target.id.clone(),
                    scheduled_at: at,
                    status: if a["confirmed"].as_bool().unwrap_or(false) { "confirmed" } else { "planned" }.into(),
                    title: s("title").or_else(|| cand.as_ref().map(|c| c.title.clone())).unwrap_or_default(),
                    caption: s("caption").or_else(|| cand.as_ref().map(|c| format!("{}\n{}", c.caption, c.hashtags.iter().map(|h| format!("#{h}")).collect::<Vec<_>>().join(" ")))).unwrap_or_default(),
                    created_at: now(),
                    ..Default::default()
                };
                if let Some(src) = src {
                    p.caption = p.caption.replace("{source_url}", src.url.as_deref().unwrap_or(""));
                }
                self.save_post(&mut p);
                if p.status == "confirmed" {
                    self.publish_when_due(&p);
                }
                json!(p)
            }
            "update_post" => {
                let id = id()?;
                let old: Post = self.get("posts", &id).ok_or("no such post")?;
                if old.status == "posting" {
                    return Err("This post is uploading now. Change it after the upload.".into());
                }
                let mut v = serde_json::to_value(&old).unwrap();
                merge(&mut v, &a["patch"]);
                let mut p: Post = serde_json::from_value(v).map_err(|e| e.to_string())?;
                if let (true, Some(video)) = (old.channel == "youtube", old.provider_id.as_deref()) {
                    // Already on YouTube: the video is what counts, so a change goes there first.
                    // ponytail: undo puts the row back, not the video; the next edit sends both again.
                    if p.target_id != old.target_id {
                        return Err("This post is on YouTube already. Its target is fixed.".into());
                    }
                    if (&p.title, &p.caption, &p.scheduled_at) != (&old.title, &old.caption, &old.scheduled_at) {
                        let soon = chrono::Utc::now() + chrono::Duration::minutes(2);
                        let time = |t: &str| chrono::DateTime::parse_from_rfc3339(t).map_err(|_| "not a time".to_string());
                        let publish_at = if p.scheduled_at == old.scheduled_at {
                            None
                        } else if time(&old.scheduled_at)? <= soon {
                            return Err("This video is live. Its time is fixed.".into());
                        } else if time(&p.scheduled_at)? <= soon {
                            return Err("Pick a time ahead, or set the video to Public.".into());
                        } else {
                            Some(time(&p.scheduled_at)?.to_rfc3339())
                        };
                        let target = self.target_for(&p).ok_or("The target of this post is gone.")?;
                        let auth = self.youtube_auth(&target);
                        let (title, description, tags) = pipeline::youtube_text(self, &p, &auth);
                        youtube::update_video(&auth, video, &title, &description, &tags, publish_at.as_deref())?;
                    }
                } else if p.target_id != old.target_id {
                    if matches!(old.status.as_str(), "ready" | "posted") {
                        return Err("This post went out already. Its target is fixed.".into());
                    }
                    // Another target: its kind, and the reel's file in that target's format.
                    let t: Target = self.get("targets", &p.target_id).ok_or("no such target")?;
                    let fmt = if t.format.is_empty() { default_format(&t.kind).to_string() } else { t.format.clone() };
                    p.channel = t.kind;
                    if let Some(cid) = &p.candidate_id {
                        p.render_id = self.all::<Render>("renders").into_iter().find(|r| &r.candidate_id == cid && r.status == "done" && r.format == fmt).map(|r| r.id);
                    }
                }
                if p.status == "ready" {
                    // The text waiting beside the file is this post's: an edit reaches it.
                    pipeline::handoff_caption(self, &p)?;
                }
                self.save_post(&mut p);
                json!(p)
            }
            "mark_posted" => {
                // A post the user uploaded by hand (Instagram, TikTok, Facebook) is done.
                let mut p: Post = self.get("posts", &id()?).ok_or("no such post")?;
                if p.status != "ready" {
                    return Err("Only a post that is ready to upload can be marked posted.".into());
                }
                p.status = "posted".into();
                p.error = None;
                self.save_post(&mut p);
                json!(p)
            }
            "confirm" | "publish_now" => {
                let id = id()?;
                let mut p: Post = self.get("posts", &id).ok_or("no such post")?;
                if action == "publish_now" {
                    p.scheduled_at = now();
                }
                p.status = "confirmed".into();
                p.error = None;
                self.save_post(&mut p);
                self.publish_when_due(&p)
            }
            "set_thumbnail" => {
                // Send the reel's cover as the thumbnail of a posted YouTube video. id = post id.
                let id = id()?;
                let p: Post = self.get("posts", &id).ok_or("no such post")?;
                let video = p.provider_id.clone().ok_or("not posted yet")?;
                let target = self.target_for(&p).ok_or("no target")?;
                let cover = p.render_id.as_ref().and_then(|r| self.get::<Render>("renders", r)).and_then(|r| r.cover_path).ok_or("no cover for this post")?;
                youtube::set_thumbnail(&self.youtube_auth(&target), &video, Path::new(&cover))?;
                json!({ "video": video, "cover": cover })
            }
            "set_privacy" => {
                // Change privacy on a posted YouTube video: id = post id, privacy = public | unlisted | private.
                let id = id()?;
                let p: Post = self.get("posts", &id).ok_or("no such post")?;
                let video = p.provider_id.clone().ok_or("not posted yet")?;
                let target = self.target_for(&p).ok_or("no target")?;
                if target.kind != "youtube" {
                    return Err("only YouTube posts".into());
                }
                let privacy = s("privacy").unwrap_or_else(|| "public".into());
                youtube::set_privacy(&self.youtube_auth(&target), &video, &privacy)?;
                json!({ "video": video, "privacy": privacy })
            }
            // Several actions as one undo step: {"actions": [{"action", "args"}, …]}.
            "batch" => {
                let list = a["actions"].as_array().ok_or("actions required")?;
                let out = list.iter().map(|x| self.act(x["action"].as_str().unwrap_or(""), x["args"].clone())).collect::<Result<Vec<_>, _>>()?;
                json!(out)
            }
            "unschedule" => {
                let id = id()?;
                let _ = self.db.lock().delete("posts", &id);
                self.changed();
                json!(true)
            }
            "autofill" => json!(pipeline::autofill(self, a["days"].as_i64().unwrap_or(7))),
            "create_poster" => {
                let mut p = Poster { id: new_id("po"), template: s("template").unwrap_or_else(|| "weekly-tafsir".into()), title: s("title").unwrap_or_else(|| "Poster".into()), fields: a["fields"].clone(), status: "draft".into(), created_at: now(), ..Default::default() };
                if !p.fields.is_object() {
                    p.fields = json!({});
                }
                p.folder = self.out_dir().join("posters").join(format!("{}-{}", slug(&format!("{} {}", p.title, p.fields["date"].as_str().unwrap_or(""))), &p.id[3..9])).display().to_string();
                std::fs::create_dir_all(&p.folder).map_err(|e| e.to_string())?;
                self.save_poster(&mut p);
                json!(p)
            }
            "update_poster" => {
                let id = id()?;
                let mut p: Poster = self.get("posters", &id).ok_or("no such poster")?;
                let mut v = serde_json::to_value(&p).unwrap();
                merge(&mut v, &a["patch"]);
                p = serde_json::from_value(v).map_err(|e| e.to_string())?;
                self.save_poster(&mut p);
                json!(p)
            }
            "remove_poster" => {
                let _ = self.db.lock().delete("posters", &id()?);
                self.changed();
                json!(true)
            }
            "generate_poster" => {
                let id = id()?;
                let p: Poster = self.get("posters", &id).ok_or("no such poster")?;
                json!(self.enqueue("poster", &id, &p.title, json!({})))
            }
            "add_variant" => {
                let id = id()?;
                let mut p: Poster = self.get("posters", &id).ok_or("no such poster")?;
                let path = s("path").ok_or("path required")?;
                if !Path::new(&path).exists() {
                    return Err("no such file".into());
                }
                let qr = self.settings().whatsapp_link;
                let link = p.fields["qrLink"].as_str().map(String::from).unwrap_or(qr);
                let final_path = if link.is_empty() {
                    path.clone()
                } else {
                    match posters::add_qr(&self.data_dir, Path::new(&path), &link) {
                        Ok(q) => {
                            p.qr_ok = true;
                            q.display().to_string()
                        }
                        Err(e) => {
                            log::warn!("QR paste failed on {path}: {e}");
                            path
                        }
                    }
                };
                p.variants.push(final_path);
                self.save_poster(&mut p);
                json!(p)
            }
            "choose_variant" => {
                let id = id()?;
                let mut p: Poster = self.get("posters", &id).ok_or("no such poster")?;
                p.chosen = s("path");
                p.status = "chosen".into();
                self.save_poster(&mut p);
                json!(p)
            }
            "export_poster" => {
                let id = id()?;
                let mut p: Poster = self.get("posters", &id).ok_or("no such poster")?;
                let outputs = posters::export(&p, &self.settings())?;
                if !p.outputs.is_object() {
                    p.outputs = json!({});
                }
                merge(&mut p.outputs, &outputs);
                p.status = "exported".into();
                self.save_poster(&mut p);
                if let Some(pal) = s("palette") {
                    let mut st = self.settings();
                    st.poster_history.push(pal);
                    self.save_settings(&st);
                }
                json!(p)
            }
            "end_cards" => {
                let id = id()?;
                let p: Poster = self.get("posters", &id).ok_or("no such poster")?;
                json!(self.enqueue("endcards", &id, &format!("{} · end cards", p.title), json!({})))
            }
            "use_end_cards" => {
                // From a poster's outputs (or explicit paths) into settings, and turn the card on.
                let mut st = self.settings();
                let paths = if let Some(id) = s("id") {
                    let p: Poster = self.get("posters", &id).ok_or("no such poster")?;
                    st.end_card.poster_id = Some(id);
                    json!({ "9x16": p.outputs["endcard-9x16"], "4x5": p.outputs["endcard-4x5"], "16x9": p.outputs["endcard-16x9"] })
                } else {
                    a["paths"].clone()
                };
                st.end_card.paths = paths;
                // Poster cards (or given paths): no chosen picture to remake in a new colour.
                st.end_card.image = String::new();
                st.end_card.background = String::new();
                st.end_card.enabled = a["enabled"].as_bool().unwrap_or(true);
                if let Some(sec) = a["seconds"].as_f64() {
                    st.end_card.seconds = sec;
                }
                self.save_settings(&st);
                json!(st.end_card)
            }
            "waiting_video" => {
                let id = id()?;
                let p: Poster = self.get("posters", &id).ok_or("no such poster")?;
                json!(self.enqueue("waiting_video", &id, &format!("{} · waiting video", p.title), a.clone()))
            }
            "settings" => {
                let mut st = self.settings();
                if a["patch"].is_object() {
                    let mut patch = a["patch"].clone();
                    // Keep our own copy of the logo: the original may be moved or deleted after choosing it.
                    if let Some(p) = patch["logo"]["path"].as_str().filter(|p| !p.is_empty() && !Path::new(p).starts_with(&self.data_dir)) {
                        let dir = self.data_dir.join("logo");
                        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
                        let name = Path::new(p).file_name().ok_or("not a file")?.to_string_lossy();
                        let dst = dir.join(format!("{}-{name}", chrono::Utc::now().timestamp_millis()));
                        std::fs::copy(p, &dst).map_err(|e| format!("copying the logo: {e}"))?;
                        patch["logo"]["path"] = json!(dst);
                    }
                    let mut v = serde_json::to_value(&st).unwrap();
                    merge(&mut v, &patch);
                    st = serde_json::from_value(v).map_err(|e| e.to_string())?;
                    if st.caption_templates.is_empty() {
                        st.caption_templates = model::caption_templates();
                    }
                    self.save_settings(&st);
                    // The workers read their own switch: a patch of queuePaused moves it too, or the queue
                    // says "running" and nothing starts.
                    self.paused.store(st.queue_paused, std::sync::atomic::Ordering::SeqCst);
                    let _ = std::fs::create_dir_all(&st.out_dir);
                }
                json!(st)
            }
            "tools" => json!(tools::detect(&self.settings().claude_bin)),
            "install_whisper" => json!(tools::install_whisper()?),
            "add_target" => {
                let kind = s("kind").unwrap_or_else(|| "youtube".into());
                let mut t = Target { id: new_id("t"), kind: kind.clone(), name: s("name").unwrap_or_else(|| match kind.as_str() { "youtube" => "YouTube".into(), "instagram" => "Instagram".into(), "tiktok" => "TikTok".into(), "facebook" => "Facebook".into(), _ => "Folder".into() }), path: s("path").unwrap_or_default(), hours: a["hours"].as_array().map(|h| h.iter().filter_map(|v| v.as_i64()).collect()).unwrap_or_default(), ..Default::default() };
                if kind != "youtube" && kind != "folder" {
                    t.title_suffix = String::new();
                }
                self.save_target(&mut t);
                json!(t)
            }
            "update_target" => {
                let id = id()?;
                let mut t: Target = self.get("targets", &id).ok_or("no such target")?;
                let mut v = serde_json::to_value(&t).unwrap();
                merge(&mut v, &a["patch"]);
                t = serde_json::from_value(v).map_err(|e| e.to_string())?;
                self.save_target(&mut t);
                json!(t)
            }
            "remove_target" => {
                let id = id()?;
                let _ = self.db.lock().delete("targets", &id);
                self.changed();
                json!(true)
            }
            "target_connect" => {
                // YouTube: the browser opens, the login lands on this target.
                let id = id()?;
                let mut t: Target = self.get("targets", &id).ok_or("no such target")?;
                let auth = youtube::connect(&self.youtube_auth(&t))?;
                t.refresh_token = auth.refresh_token;
                t.channel_title = auth.channel_title.clone();
                if t.name.is_empty() || t.name == "YouTube" {
                    t.name = auth.channel_title;
                }
                self.save_target(&mut t);
                json!(t)
            }
            "target_disconnect" => {
                let id = id()?;
                let mut t: Target = self.get("targets", &id).ok_or("no such target")?;
                t.refresh_token.clear();
                t.channel_title.clear();
                self.save_target(&mut t);
                json!(t)
            }
            "youtube_connect" => {
                // Kept for the CLI: connects the first YouTube target, creating one if needed.
                let mut t = self.all::<Target>("targets").into_iter().find(|t| t.kind == "youtube").unwrap_or_else(|| Target { id: new_id("t"), kind: "youtube".into(), name: "YouTube".into(), ..Default::default() });
                let auth = youtube::connect(&self.youtube_auth(&t))?;
                t.refresh_token = auth.refresh_token;
                t.channel_title = auth.channel_title.clone();
                if t.name == "YouTube" {
                    t.name = auth.channel_title;
                }
                self.save_target(&mut t);
                json!(t)
            }
            "youtube_disconnect" => {
                for mut t in self.all::<Target>("targets").into_iter().filter(|t| t.kind == "youtube") {
                    t.refresh_token.clear();
                    t.channel_title.clear();
                    self.save_target(&mut t);
                }
                json!(true)
            }
            "shutdown" => {
                // Drain: claim nothing new, let the active jobs finish, then exit. Queued jobs resume at the next start.
                self.draining.store(true, std::sync::atomic::Ordering::SeqCst);
                let active = self.active.lock().len();
                log::info!("shutdown requested: draining {active} active jobs");
                let lib_active = std::sync::Arc::new(Mutex::new(()));
                let _ = lib_active;
                let wait = a["waitSeconds"].as_u64().unwrap_or(1800);
                let me: &'static Library = unsafe { &*(self as *const Library) }; // the process exits from this thread; the Library outlives it
                std::thread::spawn(move || {
                    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(wait);
                    while !me.active.lock().is_empty() && std::time::Instant::now() < deadline {
                        std::thread::sleep(std::time::Duration::from_millis(500));
                    }
                    log::info!("shutdown: exiting");
                    std::process::exit(0);
                });
                json!({ "draining": true, "active": active })
            }
            "mcp" => json!(self.mcp.get().map(|m| json!({ "url": m.url(), "token": m.token }))),
            "paths" => json!({ "dataDir": self.data_dir, "outDir": self.out_dir(), "log": self.data_dir.join("cuttar.log") }),
            "open" => {
                let p = s("path").ok_or("path required")?;
                let mut cmd = std::process::Command::new("open");
                if a["reveal"].as_bool().unwrap_or(false) {
                    cmd.arg("-R");
                }
                let _ = cmd.arg(&p).spawn();
                json!(true)
            }
            "search" => {
                let q = s("query").unwrap_or_default();
                let ids = self.db.lock().fts_search(&q).unwrap_or_default();
                json!(ids)
            }
            _ => return Err(format!("unknown action {action}")),
        };
        Ok(out)
    }
}

/// The files a reel renders to: its own formats (else the library's) and always the clean cut.
pub fn reel_formats(st: &Settings, c: &Candidate) -> Vec<String> {
    let mut f = if c.formats.is_empty() { st.formats.clone() } else { c.formats.clone() };
    if !f.iter().any(|x| x == "clean") {
        f.push("clean".into());
    }
    f
}

/// The render format a channel takes by default.
pub fn default_format(channel: &str) -> &'static str {
    match channel {
        "tiktok" => "tiktok",
        "instagram" | "facebook" => "reels",
        _ => "shorts",
    }
}

/// Shallow merge of `patch` into `base` (objects only, top level).
pub fn merge(base: &mut Value, patch: &Value) {
    if let (Some(b), Some(p)) = (base.as_object_mut(), patch.as_object()) {
        for (k, v) in p {
            if v.is_object() && b.get(k).map(|x| x.is_object()).unwrap_or(false) {
                merge(b.get_mut(k).unwrap(), v);
            } else {
                b.insert(k.clone(), v.clone());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remove_with_expired_posts() {
        let dir = tempfile::tempdir().unwrap();
        let lib = Library::open(dir.path(), None).unwrap();
        lib.save_settings(&Settings { out_dir: dir.path().join("out").display().to_string(), parallel_jobs: 1, ..Default::default() });
        let sid = lib.dispatch("add_source", json!({ "url": "https://www.youtube.com/watch?v=a" })).unwrap()["id"].as_str().unwrap().to_string();
        let cid = lib.dispatch("add_candidate", json!({ "sourceId": sid, "start": 0.0, "end": 30.0 })).unwrap()["id"].as_str().unwrap().to_string();
        let post = |id: &str, at: &str| lib.put("posts", id, at, &Post { id: id.into(), candidate_id: Some(cid.clone()), status: "planned".into(), scheduled_at: at.into(), ..Default::default() });
        // Planned ahead: it can still go out, so the lecture stays.
        post("p-ahead", "2999-01-01T00:00:00.000Z");
        assert!(lib.dispatch("remove_source", json!({ "id": sid })).is_err());
        // Planned in the past and never confirmed: it goes with the lecture.
        lib.put("posts", "p-ahead", "", &Post { id: "p-ahead".into(), candidate_id: Some(cid.clone()), status: "posted".into(), ..Default::default() });
        post("p-old", "2020-01-01T00:00:00.000Z");
        lib.dispatch("remove_source", json!({ "id": sid })).unwrap();
        assert!(lib.get::<Post>("posts", "p-old").is_none() && lib.get::<Post>("posts", "p-ahead").is_some());
    }

    #[test]
    fn templates() {
        let dir = tempfile::tempdir().unwrap();
        let lib = Library::open(dir.path(), None).unwrap();
        lib.save_settings(&Settings { out_dir: dir.path().join("out").display().to_string(), parallel_jobs: 1, ..Default::default() });
        let a = lib.dispatch("add_source", json!({ "url": "https://www.youtube.com/watch?v=a" })).unwrap()["id"].as_str().unwrap().to_string();
        let c = lib.dispatch("add_candidate", json!({ "sourceId": a, "start": 0.0, "end": 30.0 })).unwrap()["id"].as_str().unwrap().to_string();
        lib.dispatch("update_candidate", json!({ "id": c, "patch": { "style": "Punch", "music": "none", "targets": ["none"], "title": "kept" } })).unwrap();
        let tpl = lib.dispatch("save_template", json!({ "id": c, "name": "Tafsir", "autoApproveScore": 8 })).unwrap()["id"].as_str().unwrap().to_string();
        // Names stay unique: saving under one replaces it, renaming onto one is refused.
        let other = lib.dispatch("save_template", json!({ "id": c, "name": "Other" })).unwrap()["id"].as_str().unwrap().to_string();
        assert!(lib.dispatch("update_template", json!({ "id": other, "patch": { "name": " Tafsir " } })).is_err());
        // id and createdAt are the key: a patch cannot move them.
        assert_eq!(lib.dispatch("update_template", json!({ "id": other, "patch": { "id": "x", "name": "Renamed" } })).unwrap()["id"], other.as_str());
        assert_eq!(lib.dispatch("save_template", json!({ "id": c, "name": "Tafsir", "autoApproveScore": 8 })).unwrap()["id"], tpl.as_str());
        // The default template rides on a new lecture: its reels take the look and post nowhere.
        lib.dispatch("settings", json!({ "patch": { "defaultTemplate": tpl } })).unwrap();
        let src: Source = serde_json::from_value(lib.dispatch("add_source", json!({ "url": "https://www.youtube.com/watch?v=b" })).unwrap()).unwrap();
        assert_eq!((src.template_id.as_deref(), src.auto_approve_score), (Some(tpl.as_str()), 8));
        let n: Candidate = serde_json::from_value(lib.dispatch("add_candidate", json!({ "sourceId": src.id, "start": 0.0, "end": 30.0 })).unwrap()).unwrap();
        assert_eq!((n.style.as_deref(), n.music.as_deref(), n.targets.clone(), n.title.as_str()), (Some("Punch"), Some("none"), vec!["none".to_string()], "Handpicked"));
        // Saved again without a score: the template keeps 8. A new score reaches its lectures.
        assert_eq!(lib.dispatch("save_template", json!({ "id": c, "name": "Tafsir" })).unwrap()["autoApproveScore"], 8);
        lib.dispatch("update_template", json!({ "id": tpl, "patch": { "autoApproveScore": 6 } })).unwrap();
        assert_eq!(lib.get::<Source>("sources", &src.id).unwrap().auto_approve_score, 6);
        // Set on an existing lecture: its reels change now.
        let first: Candidate = lib.get("candidates", &c).unwrap();
        lib.dispatch("update_candidate", json!({ "id": c, "patch": { "style": null, "targets": [] } })).unwrap();
        assert_eq!(lib.dispatch("set_source_template", json!({ "id": a, "templateId": tpl })).unwrap().as_array().unwrap().len(), 1);
        assert_eq!(lib.get::<Candidate>("candidates", &c).unwrap().style, first.style);
        // A lecture's own threshold stays when its template changes score.
        lib.dispatch("update_source", json!({ "id": src.id, "patch": { "autoApproveScore": 9 } })).unwrap();
        lib.dispatch("update_template", json!({ "id": tpl, "patch": { "autoApproveScore": 7 } })).unwrap();
        assert_eq!(lib.get::<Source>("sources", &src.id).unwrap().auto_approve_score, 9);
        // apply: false is for new reels only: the reels the lecture has keep theirs.
        lib.dispatch("update_candidate", json!({ "id": c, "patch": { "style": "Mine" } })).unwrap();
        assert_eq!(lib.dispatch("set_source_template", json!({ "id": a, "templateId": other, "apply": false })).unwrap().as_array().unwrap().len(), 0);
        assert_eq!(lib.get::<Candidate>("candidates", &c).unwrap().style.as_deref(), Some("Mine"));
        // No template: auto-approve goes with it.
        lib.dispatch("set_source_template", json!({ "id": src.id, "templateId": null })).unwrap();
        assert_eq!(lib.get::<Source>("sources", &src.id).unwrap().auto_approve_score, 0);
        // Copying settings changes the other reels only; new reels follow when forNew says so.
        lib.dispatch("apply_look", json!({ "id": c, "keys": ["style"] })).unwrap();
        assert!(lib.settings().look_from.is_none());
        lib.dispatch("apply_look", json!({ "id": c, "keys": ["style"], "forNew": true })).unwrap();
        assert_eq!(lib.settings().look_from.as_deref(), Some(c.as_str()));
        // Gone: nothing points at it any more, and it approves nothing.
        lib.dispatch("set_source_template", json!({ "id": a, "templateId": tpl })).unwrap();
        lib.dispatch("delete_template", json!({ "id": tpl })).unwrap();
        let gone: Source = lib.get("sources", &a).unwrap();
        assert!(lib.settings().default_template.is_none() && gone.template_id.is_none() && gone.auto_approve_score == 0);
    }

    #[test]
    fn confirm_waits_for_the_post_time_and_a_removed_target_gets_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let lib = Library::open(dir.path(), None).unwrap();
        let folder = lib.dispatch("add_target", json!({ "kind": "folder" })).unwrap()["id"].as_str().unwrap().to_string();
        let other = lib.dispatch("add_target", json!({ "kind": "folder" })).unwrap()["id"].as_str().unwrap().to_string();
        let publishing = |lib: &Library| lib.all::<Job>("jobs").into_iter().filter(|j| j.kind == "publish").count();
        let next_week = (chrono::Utc::now() + chrono::Duration::days(7)).to_rfc3339();
        let post = lib.dispatch("schedule", json!({ "targetId": folder, "at": next_week, "title": "x" })).unwrap()["id"].as_str().unwrap().to_string();
        // A folder post dated next week is confirmed now and copied then.
        lib.dispatch("confirm", json!({ "id": post })).unwrap();
        assert_eq!(lib.get::<Post>("posts", &post).unwrap().status, "confirmed");
        assert_eq!(publishing(&lib), 0);
        lib.dispatch("publish_now", json!({ "id": post })).unwrap();
        assert_eq!(publishing(&lib), 1);
        // Its target removed: the post has no target, the other folder is not taken.
        lib.dispatch("remove_target", json!({ "id": folder })).unwrap();
        assert!(lib.get::<Target>("targets", &other).is_some());
        assert!(lib.target_for(&lib.get::<Post>("posts", &post).unwrap()).is_none());
    }

    #[test]
    fn add_source_and_candidates_flow() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("out");
        let lib = Library::open(dir.path(), None).unwrap();
        lib.save_settings(&Settings { out_dir: out.display().to_string(), parallel_jobs: 1, ..Default::default() });
        let src = lib.dispatch("add_source", json!({ "url": "https://www.youtube.com/watch?v=abc", "language": "nl" })).unwrap();
        let id = src["id"].as_str().unwrap().to_string();
        assert!(lib.dispatch("add_source", json!({ "url": "https://www.youtube.com/watch?v=abc" })).is_err());
        let jobs = lib.all::<Job>("jobs");
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].kind, "download");
        let c = lib.dispatch("add_candidate", json!({ "sourceId": id, "start": 10.0, "end": 200.0, "title": "x" })).unwrap();
        assert_eq!(c["end"].as_f64().unwrap(), 100.0);
        let cid = c["id"].as_str().unwrap();
        assert!(lib.dispatch("update_candidate", json!({ "id": cid, "patch": { "end": 120.0 } })).is_err());
        lib.dispatch("approve", json!({ "ids": [cid] })).unwrap();
        // Shorts, Reels, TikTok and always the clean cut.
        let jobs = lib.dispatch("render", json!({ "sourceId": id })).unwrap();
        assert_eq!(jobs.as_array().unwrap().len(), 4);
        let snap = lib.snapshot();
        assert_eq!(snap["candidates"].as_array().unwrap().len(), 1);
        assert_eq!(snap["sources"][0]["langOverride"], "nl");
        // Undo walks back: the render queued no undoable rows, so the approve goes first, then the add.
        assert_eq!(snap["undo"], "approve");
        lib.dispatch("undo", json!({})).unwrap();
        assert_eq!(lib.get::<Candidate>("candidates", cid).unwrap().approved, false);
        lib.dispatch("undo", json!({})).unwrap();
        assert!(lib.get::<Candidate>("candidates", cid).is_none());
        // Redo brings both back in order; a new change then drops what was left to redo.
        lib.dispatch("redo", json!({})).unwrap();
        assert!(lib.get::<Candidate>("candidates", cid).is_some());
        lib.dispatch("redo", json!({})).unwrap();
        assert!(lib.get::<Candidate>("candidates", cid).unwrap().approved);
        lib.dispatch("undo", json!({})).unwrap();
        lib.dispatch("approve", json!({ "ids": [cid], "approved": false })).unwrap();
        assert!(lib.dispatch("redo", json!({})).is_err());
        // A new reel takes the ticked "copy settings" keys from the template reel; "None" travels with the template.
        lib.dispatch("update_candidate", json!({ "id": cid, "patch": { "style": "Punch", "titleOn": false, "captionPct": 40 } })).unwrap();
        lib.dispatch("settings", json!({ "patch": { "lookKeys": ["style", "hookStyle"], "lookFrom": cid } })).unwrap();
        let n: Candidate = serde_json::from_value(lib.dispatch("add_candidate", json!({ "sourceId": id, "start": 300.0, "end": 330.0 })).unwrap()).unwrap();
        assert_eq!((n.style.as_deref(), n.title_on, n.caption_pct), (Some("Punch"), Some(false), None));
        // Rendering again supersedes a running render of the same file; the new job waits until the old one is gone.
        let first = lib.dispatch("render", json!({ "candidateIds": [cid], "formats": ["clean"] })).unwrap()[0].as_str().unwrap().to_string();
        let mut claimed = Vec::new();
        while let Some(j) = lib.claim_job() { claimed.push(j.id); }
        assert!(claimed.contains(&first));
        let second = lib.dispatch("render", json!({ "candidateIds": [cid], "formats": ["clean"] })).unwrap()[0].as_str().unwrap().to_string();
        assert_ne!(first, second);
        assert!(lib.claim_job().is_none());
        lib.finish_job(&first, Err("killed".into()));
        assert_eq!(lib.get::<Job>("jobs", &first).unwrap().status, "cancelled");
        assert_eq!(lib.claim_job().map(|j| j.id), Some(second));
        // A batch is one undo step.
        let n = lib.all::<Candidate>("candidates").len();
        let add = json!({ "action": "add_candidate", "args": { "sourceId": id, "start": 400.0, "end": 420.0 } });
        lib.dispatch("batch", json!({ "actions": [add, add] })).unwrap();
        assert_eq!(lib.all::<Candidate>("candidates").len(), n + 2);
        lib.dispatch("undo", json!({})).unwrap();
        assert_eq!(lib.all::<Candidate>("candidates").len(), n);
        let mut v = json!({ "a": 1, "o": { "x": 1, "y": 2 } });
        merge(&mut v, &json!({ "o": { "y": 3 }, "b": 2 }));
        assert_eq!(v, json!({ "a": 1, "b": 2, "o": { "x": 1, "y": 3 } }));
    }
}

/// Copy `keys` of one reel's adjustments onto another (apply_look and every new reel).
/// Every key `copy_look` knows: what a template carries.
pub const LOOK_KEYS: &[&str] = &["style", "hookStyle", "captionPct", "crop", "formats", "intro", "logo", "endCard", "music", "loudness", "targets"];

pub fn copy_look<K: AsRef<str>>(from: &Candidate, c: &mut Candidate, keys: &[K]) {
    for k in keys {
        match k.as_ref() {
            // The template dropdowns hold "None" too: the on/off travels with the template.
            "style" => (c.style, c.captions_on) = (from.style.clone(), from.captions_on),
            "hookStyle" => (c.hook_style, c.title_on) = (from.hook_style.clone(), from.title_on),
            "captionPct" => c.caption_pct = from.caption_pct,
            "captionsOn" => c.captions_on = from.captions_on,
            "titleOn" => c.title_on = from.title_on,
            "crop" => c.crop = from.crop.clone(),
            "formats" => c.formats = from.formats.clone(),
            "intro" => {
                c.intro_on = from.intro_on;
                c.transition = from.transition.clone();
            }
            "logo" => c.logo = from.logo.clone(),
            "endCard" => c.end_card_on = from.end_card_on,
            "music" => {
                c.music = from.music.clone();
                c.music_volume = from.music_volume;
            }
            "loudness" => c.loudness = from.loudness,
            "targets" => c.targets = from.targets.clone(),
            _ => {}
        }
    }
}
