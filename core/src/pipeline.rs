//! Jobs: the workers that run them, what each kind does, and the scheduler
//! that checks channels and sends posts on time.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};

use crate::model::*;
use crate::{brain, captions, faces, ffmpeg, posters, whisper, youtube, ytdlp, Library};

pub fn worker(lib: Arc<Library>) {
    loop {
        match lib.claim_job() {
            Some(job) => {
                let id = job.id.clone();
                log::info!("job {} {} {} start", id, job.kind, job.ref_id);
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run(&lib, &job))).unwrap_or_else(|_| Err("job panicked".into()));
                if let Err(e) = &result {
                    log::warn!("job {id} failed: {e}");
                }
                lib.finish_job(&id, result);
            }
            None => std::thread::sleep(Duration::from_millis(500)),
        }
    }
}

/// Every 30 s: channels past their interval, and confirmed posts whose time came.
pub fn scheduler(lib: Arc<Library>) {
    std::thread::sleep(Duration::from_secs(5));
    loop {
        let now = chrono::Utc::now();
        for c in lib.all::<Channel>("channels").into_iter().filter(|c| c.enabled) {
            let due = c.last_check.as_deref().and_then(|t| chrono::DateTime::parse_from_rfc3339(t).ok()).map(|t| now.signed_duration_since(t).num_minutes() >= c.interval_h.max(1) * 60).unwrap_or(true);
            if due {
                lib.enqueue("check_channel", &c.id, &c.name, json!({}));
            }
        }
        for p in lib.all::<Post>("posts") {
            if p.status == "confirmed" && post_due(&p) {
                lib.enqueue("publish", &p.id, &p.title, json!({}));
            }
        }
        std::thread::sleep(Duration::from_secs(30));
    }
}

fn run(lib: &Library, job: &Job) -> Result<Value, String> {
    match job.kind.as_str() {
        "download" => download(lib, job),
        "transcribe" => transcribe(lib, job),
        "detect" => detect(lib, job),
        "polish" => polish(lib, job),
        "punchline" => punchline(lib, job),
        "music" => music(lib, job),
        "loudness" => loudness(lib, job),
        "render" => render(lib, job),
        "stamp_logo" => stamp_logo(lib, job),
        "publish" => publish(lib, job),
        "check_channel" => check_channel(lib, job),
        "poster" => poster(lib, job),
        "endcards" => endcards(lib, job),
        "waiting_video" => waiting_video(lib, job),
        k => Err(format!("unknown job kind {k}")),
    }
}

fn source(lib: &Library, id: &str) -> Result<Source, String> {
    lib.get::<Source>("sources", id).ok_or_else(|| "source is gone".to_string())
}

/// The brain picks the cover from nine numbered frames of the cut; the choice is kept on the
/// candidate so the other formats reuse it. Falls back to one second in.
fn pick_cover(lib: &Library, job: &Job, s: &Settings, c: &Candidate, video: &Path, tmp: &Path, g: (i64, i64, i64, i64, f64, f64, f64)) -> f64 {
    let fallback = c.start + 1.0;
    lib.job_progress(&job.id, 0.97, "choosing the cover");
    // An older render job of the same reel may be asking already: wait for its answer instead of asking twice.
    let older = lib.all::<Job>("jobs").into_iter().any(|j| j.kind == "render" && j.ref_id == c.id && j.status == "running" && j.created_at < job.created_at);
    if older {
        for _ in 0..90 {
            std::thread::sleep(Duration::from_secs(2));
            if let Some(t) = lib.get::<Candidate>("candidates", &c.id).and_then(|cc| cc.cover_t) {
                return t;
            }
            if !lib.all::<Job>("jobs").into_iter().any(|j| j.kind == "render" && j.ref_id == c.id && j.status == "running" && j.created_at < job.created_at) {
                break;
            }
        }
    }
    let (sw, sh, w, h, cx, cy, cz) = g;
    let need_title = c.cover_title.trim().is_empty();
    let picked = (|| -> Result<(f64, Option<String>), String> {
        lib.job_progress(&job.id, 0.97, "finding steady frames for the cover");
        let still = faces::cover_times(&lib.data_dir, video, &c.crop, c.start, c.end, 9).map_err(|e| log::warn!("steady frames for {}: {e}; sharpest instead", c.id)).ok();
        let (sheet, times) = ffmpeg::cover_sheet(video, c.start, c.end, tmp, sw, sh, w, h, cx, cy, cz, still)?;
        let t: Option<Transcript> = lib.get("transcripts", &c.source_id);
        let spoken = t.as_ref().map(|t| t.segments.iter().filter(|g| g.end > c.start && g.start < c.end).map(|g| g.text.as_str()).collect::<Vec<_>>().join(" ")).unwrap_or_default();
        let language = t.as_ref().map(|t| t.language.clone()).unwrap_or_default();
        let text = brain::ask(s, &brain::cover_prompt(&sheet, &c.title, &spoken, &language, need_title), Duration::from_secs(180), |pid| lib.register_child(&job.id, pid))?;
        // The sheet stays beside the reel so the choice can be checked.
        if let Some(parent) = tmp.parent() {
            let _ = std::fs::rename(&sheet, parent.join("cover-sheet.jpg"));
        }
        let n = brain::parse_frame(&text).ok_or_else(|| format!("no frame in: {}", text.chars().take(120).collect::<String>()))?;
        Ok((times[n - 1], if need_title { brain::parse_cover_title(&text) } else { None }))
    })();
    let _ = std::fs::remove_dir_all(tmp);
    match picked {
        Ok((t, line)) => {
            if let Some(mut cc) = lib.get::<Candidate>("candidates", &c.id) {
                cc.cover_t = Some(t);
                if let (Some(l), true) = (line, cc.cover_title.trim().is_empty()) {
                    cc.cover_title = l;
                }
                lib.save_candidate(&mut cc);
            }
            t
        }
        Err(e) => {
            log::warn!("cover pick for {}: {e}", c.id);
            fallback
        }
    }
}

/// The reel's caption template by name (else the library default), its caption position, and
/// the title look borrowed from the title template.
pub fn reel_style(s: &Settings, c: &Candidate) -> CaptionStyle {
    let mut style = c.style.as_deref().and_then(|name| s.caption_templates.iter().find(|t| t.name == name).cloned()).unwrap_or(s.caption_style.clone());
    if let Some(p) = c.caption_pct {
        style.position_pct = p.clamp(4, 70);
    }
    if let Some(h) = c.hook_style.as_deref().and_then(|name| s.caption_templates.iter().find(|t| t.name == name)) {
        style.hook_font = h.hook_font.clone();
        style.hook_size = h.hook_size;
        style.hook_color = h.hook_color.clone();
        style.hook_boxed = h.hook_boxed;
        style.hook_box_color = h.hook_box_color.clone();
        style.hook_uppercase = h.hook_uppercase;
        style.hook_bold = h.hook_bold;
        style.hook_italic = h.hook_italic;
        style.hook_pct = h.hook_pct;
        style.hook_seconds = h.hook_seconds;
        style.hook = h.hook;
    }
    style
}

/// What goes into a reel's file besides the cut: the teaser, the end card, the logo. "clean" gets
/// none of it (nor captions or title): the bare cut for reuse elsewhere.
pub struct Plan {
    pub start: f64,
    pub end: f64,
    /// (start, end, transition) of the punchline teaser.
    pub intro: Option<(f64, f64, String)>,
    pub card: Option<(PathBuf, f64)>,
    /// (image, x, y, size, opacity, over the end card too)
    pub logo: Option<(PathBuf, f64, f64, f64, f64, bool)>,
    /// Seconds the music plays on after the reel when there is no end card to play under.
    pub tail: f64,
}

impl Plan {
    pub fn seconds(&self) -> f64 {
        ffmpeg::total_seconds(self.start, self.end, self.intro.as_ref().map(|(a, b, t)| (*a, *b, t.as_str())), self.card.as_ref().map(|c| c.1).unwrap_or(0.0)) + self.tail
    }
}

/// `music`: the reel has a background track (see `reel_music`).
pub fn plan(s: &Settings, c: &Candidate, src_duration: Option<f64>, format: &str, music: bool) -> Plan {
    let dur = src_duration.unwrap_or(f64::MAX);
    let (start, end) = ((c.start - 0.25).max(0.0), (c.end + 0.35).min(dur));
    let clean = format == "clean";
    let (w, h, _) = ffmpeg::format_spec(format);
    let intro = match (c.punch_start, c.punch_end) {
        (Some(a), Some(b)) if !clean && c.intro_on.unwrap_or(s.intro) && b - a >= 0.8 => {
            let tr = c.transition.clone().unwrap_or_else(|| s.transition.clone());
            // The transition overlaps the teaser's last moments: it runs on past the punchline for that
            // long, so the crossfade never fades out its last word (whisper's word ends are tight too).
            let tail = 0.2 + ffmpeg::transition(&tr).1;
            Some(((a - 0.15).max(0.0), (b + tail).min(dur), tr))
        }
        _ => None,
    };
    let card = (!clean && c.end_card_on.unwrap_or(s.end_card.enabled)).then(|| s.end_card.paths[ffmpeg::aspect_key(w, h)].as_str().map(PathBuf::from)).flatten().filter(|p| p.exists()).map(|p| (p, s.end_card.seconds.clamp(0.5, 10.0)));
    let l = &s.logo;
    let logo_on = c.logo["on"].as_bool().unwrap_or(l.enabled);
    let logo = (!clean && logo_on && !l.path.is_empty() && Path::new(&l.path).exists()).then(|| (PathBuf::from(&l.path), c.logo["x"].as_f64().unwrap_or(l.x), c.logo["y"].as_f64().unwrap_or(l.y), l.size, l.opacity, l.on_end_card));
    let tail = if !clean && music && card.is_none() { s.music_tail.clamp(0.0, 10.0) } else { 0.0 };
    Plan { start, end, intro, card, logo, tail }
}

/// `{format}-cover.jpg` for a reel: the chosen frame (else one second in), the reel's crop,
/// and the styled title burned in. Cheap, so it can be redone when a title changes.
pub fn make_cover(lib: &Library, c: &Candidate, format: &str) -> Result<PathBuf, String> {
    let s = lib.settings();
    let src = source(lib, &c.source_id)?;
    let video = PathBuf::from(src.video_path.clone().ok_or("no video")?);
    let (w, h, extra) = ffmpeg::format_spec(format);
    let (sw, sh) = (src.meta["width"].as_i64().unwrap_or(1920), src.meta["height"].as_i64().unwrap_or(1080));
    let (cy, cz) = (c.crop["y"].as_f64().unwrap_or(0.5), c.crop["z"].as_f64().unwrap_or(1.0));
    let dir = PathBuf::from(&src.folder).join(slug(&c.title));
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let language = lib.get::<Transcript>("transcripts", &src.id).map(|t| t.language).unwrap_or_default();
    let title = [c.cover_title.as_str(), c.hook.as_str(), c.title.as_str()].into_iter().find(|t| !t.trim().is_empty()).unwrap_or("");
    let ass = dir.join(format!("{format}-cover.ass"));
    std::fs::write(&ass, captions::cover(&reel_style(&s, c), w, h, extra, &language, title, &s.channel_name)).map_err(|e| e.to_string())?;
    let out = dir.join(format!("{format}-cover.jpg"));
    let t = c.cover_t.unwrap_or(c.start + 1.0);
    ffmpeg::cover(&video, t, &out, sw, sh, w, h, faces::x_at(&c.crop, t), cy, cz, Some(&ass), Some(&lib.data_dir))?;
    Ok(out)
}

/// A job's copy of the lecture is as old as the job: what the person changed meanwhile (the import
/// popup sets template and language while it downloads) is taken from the row as it is now.
fn fresh(lib: &Library, src: &mut Source) {
    if let Some(now) = lib.get::<Source>("sources", &src.id) {
        (src.template_id, src.title, src.auto_approve_score, src.auto_detect, src.lang_override) = (now.template_id, now.title, now.auto_approve_score, now.auto_detect, now.lang_override);
    }
}

/// Every save from a worker: never over what the person changed meanwhile.
fn save(lib: &Library, src: &mut Source) {
    fresh(lib, src);
    lib.save_source(src);
}

fn set_stage(lib: &Library, src: &mut Source, stage: &str, error: Option<String>) {
    src.stage = stage.into();
    src.error = error;
    save(lib, src);
}

fn fail(lib: &Library, id: &str, e: String) -> Result<Value, String> {
    if let Ok(mut src) = source(lib, id) {
        set_stage(lib, &mut src, "failed", Some(e.clone()));
    }
    Err(e)
}

fn download(lib: &Library, job: &Job) -> Result<Value, String> {
    let mut src = source(lib, &job.ref_id)?;
    std::fs::create_dir_all(&src.folder).map_err(|e| e.to_string())?;
    let dir = PathBuf::from(&src.folder);
    // `keep`: fetch the stream again but leave transcript, reels and edits alone.
    let keep = job.args["keep"].as_bool().unwrap_or(false);
    let stage_before = src.stage.clone();
    let prev = dir.join("source.prev.mp4");
    if keep {
        let _ = std::fs::rename(dir.join("source.mp4"), &prev);
    } else {
        set_stage(lib, &mut src, "downloading", None);
    }
    let res: Result<(), String> = (|| {
        if let Some(p) = src.path.clone() {
            // A local file is used where it lies (often a large file on an external disk): no copy.
            // The player reads it through media:// ranges; an odd container gets a preview below.
            let video = PathBuf::from(&p);
            if !video.exists() {
                return Err(format!("{p} is not there (disk unplugged?)"));
            }
            let thumb = dir.join("thumb.jpg");
            let _ = ffmpeg::thumbnail(&video, &thumb);
            src.video_path = Some(video.display().to_string());
            src.thumb_path = Some(thumb.display().to_string()).filter(|_| thumb.exists());
        } else {
            let url = src.url.clone().unwrap();
            lib.job_progress(&job.id, 0.0, "reading metadata");
            let info = ytdlp::info(&url)?;
            // Before the title below: it is the one field this save means to change.
            fresh(lib, &mut src);
            // Downloading again keeps a title renamed by hand.
            if !keep {
                src.title = info["title"].as_str().unwrap_or(&src.title).to_string();
            }
            src.channel = info["channel"].as_str().or(info["uploader"].as_str()).map(String::from);
            src.duration = info["duration"].as_f64();
            if src.lang_override.is_none() {
                src.language = info["language"].as_str().map(|l| l[..2.min(l.len())].to_string());
            }
            src.meta = json!({ "uploadDate": info["upload_date"], "description": info["description"].as_str().map(|d| d.chars().take(2000).collect::<String>()), "chapters": info["chapters"], "viewCount": info["view_count"], "id": info["id"] });
            lib.save_source(&mut src);
            let lang = src.lang_override.clone().or(src.language.clone());
            let jid = job.id.clone();
            let d = ytdlp::download(&url, &dir, lang.as_deref(), |p, msg| lib.job_progress(&jid, p, msg), |pid| lib.register_child(&job.id, pid))?;
            src.video_path = Some(d.video.display().to_string());
            src.thumb_path = d.thumb.map(|p| p.display().to_string());
            src.captions_path = d.captions.map(|p| p.display().to_string());
        }
        let video = PathBuf::from(src.video_path.as_ref().unwrap());
        let probe = ffmpeg::probe(&video)?;
        src.duration = Some(probe.duration);
        src.meta["width"] = json!(probe.width);
        src.meta["height"] = json!(probe.height);
        src.meta["hasAudio"] = json!(probe.has_audio);
        src.meta["fps"] = json!(probe.fps);
        src.meta["vcodec"] = json!(probe.vcodec);
        src.meta["kbps"] = json!(probe.kbps);
        // How loud the speaker is: background music is set against it.
        lib.job_progress(&job.id, 0.99, "measuring loudness");
        src.meta["lufs"] = json!(ffmpeg::lufs(&video));
        // Changes whenever the file is rewritten, so the in-app player reloads instead of keeping the old one.
        src.meta["fileAt"] = json!(now());
        // The file must be a real video: a size, a length, something to hear when expected.
        let mut issues: Vec<String> = Vec::new();
        if probe.width < 640 || probe.height < 360 {
            issues.push(format!("only {}×{}", probe.width, probe.height));
        }
        if probe.duration < 1.0 {
            issues.push("no length".into());
        }
        if !probe.has_audio {
            issues.push("no audio".into());
        }
        src.meta["issues"] = json!(issues);
        // The in-app player wants H.264/AAC at 1080p or less; anything else gets a preview copy.
        let preview = dir.join("preview.mp4");
        let _ = std::fs::remove_file(&preview);
        src.preview_path = None;
        let playable = video.extension().and_then(|e| e.to_str()).is_some_and(|e| matches!(e.to_ascii_lowercase().as_str(), "mp4" | "m4v" | "mov"));
        if !playable || probe.vcodec != "h264" || probe.width.max(probe.height) > 1920 || (probe.has_audio && probe.acodec != "aac") {
            let jid = job.id.clone();
            ffmpeg::proxy(&video, &preview, probe.duration, |p, m| lib.job_progress(&jid, p, &format!("preview copy {m}")))?;
            src.preview_path = Some(preview.display().to_string());
        }
        Ok(())
    })();
    if keep {
        match &res {
            Ok(()) => {
                let _ = std::fs::remove_file(&prev);
                src.stage = stage_before;
                save(lib, &mut src);
                // Every ticked reel is rendered from the new file, files from the old one included.
                let n = lib.dispatch("render", json!({ "sourceId": src.id })).ok().and_then(|v| v.as_array().map(|a| a.len())).unwrap_or(0);
                return Ok(json!({ "message": format!("{}p {} · edits kept · {n} reels rendering again", src.meta["height"], src.meta["vcodec"].as_str().unwrap_or("")) }));
            }
            Err(e) => {
                let _ = std::fs::rename(&prev, dir.join("source.mp4"));
                return Err(e.clone());
            }
        }
    }
    if let Err(mut e) = res {
        // A 403 on a video that lists fine is YouTube moving on from an old yt-dlp.
        if e.contains("403") {
            e.push_str(" — YouTube changed something; update yt-dlp (`brew upgrade yt-dlp`) and run again");
        }
        return fail(lib, &job.ref_id, e);
    }
    set_stage(lib, &mut src, "downloaded", None);
    lib.enqueue("transcribe", &src.id, &src.title, json!({}));
    Ok(json!({ "message": "downloaded" }))
}

fn transcribe(lib: &Library, job: &Job) -> Result<Value, String> {
    let mut src = source(lib, &job.ref_id)?;
    let video = PathBuf::from(src.video_path.clone().ok_or("no video yet")?);
    let s = lib.settings();
    set_stage(lib, &mut src, "transcribing", None);
    // The override wins; otherwise YouTube's declared language is a better prior
    // than whisper's 30-second guess (a Dutch lecture opening with Qur'an comes out "ar").
    // A local file has no declared language: its `language` is only whisper's last guess, so
    // never a prior; whisper listens to the middle of the lecture instead.
    let mut lang = src.lang_override.clone().or_else(|| src.language.clone().filter(|l| l.len() == 2 && src.url.is_some()));
    let res: Result<Transcript, String> = (|| {
        let use_captions = matches!(src.transcript_source.as_str(), "captions" | "both");
        let captions = if use_captions {
            src.captions_path.clone().or_else(|| src.url.as_ref().and_then(|u| ytdlp::fetch_auto_captions(u, Path::new(&src.folder), lang.as_deref().or(src.language.as_deref()).unwrap_or("nl")).map(|p| p.display().to_string())))
        } else {
            None
        };
        if src.transcript_source == "captions" {
            let path = captions.ok_or("YouTube has no captions for this video; switch to whisper")?;
            let vtt = std::fs::read_to_string(&path).map_err(|e| e.to_string())?;
            let segments = ytdlp::vtt_to_segments(&vtt);
            if segments.is_empty() {
                return Err("the caption file is empty".into());
            }
            let language = lang.clone().or(src.language.clone()).unwrap_or_else(|| Path::new(&path).file_name().unwrap().to_string_lossy().split('.').nth(1).unwrap_or("").chars().take(2).collect());
            return Ok(Transcript { source_id: src.id.clone(), engine: "captions".into(), language, segments, created_at: now() });
        }
        let jid = job.id.clone();
        if lang.is_none() {
            lib.job_progress(&jid, 0.0, "listening for the language");
            lang = whisper::detect_language(&video, Path::new(&src.folder), &s.whisper_model, src.duration.unwrap_or(0.0), |pid| lib.register_child(&jid, pid));
            if lib.cancelled(&jid) {
                return Err("cancelled".into());
            }
            if let Some(l) = &lang {
                lib.job_log(&jid, &format!("language from the middle of the lecture: {l}"));
                // Shown (and overridable) while the transcript is still running.
                if let Some(mut now) = lib.get::<Source>("sources", &src.id) {
                    now.language = Some(l.clone());
                    lib.save_source(&mut now);
                }
            }
        }
        let attempt = |model: &str| whisper::transcribe(&video, Path::new(&src.folder), model, lang.as_deref(), &s.glossary, src.duration.unwrap_or(0.0), |p, m| lib.job_progress(&jid, p, &format!("{model} · {m}")), |pid| lib.register_child(&jid, pid));
        let t = match attempt(&s.whisper_model) {
            Ok(t) => t,
            Err(e) if whisper::is_oom(&e) && !s.whisper_fallback.is_empty() => {
                lib.job_log(&job.id, &format!("{e} — retrying with {}", s.whisper_fallback));
                attempt(&s.whisper_fallback)?
            }
            Err(e) => return Err(e),
        };
        if t.segments.is_empty() {
            return Err("whisper heard nothing".into());
        }
        Ok(Transcript { source_id: src.id.clone(), engine: format!("whisper {}", s.whisper_model.rsplit('/').next().unwrap_or("")), language: lang.clone().unwrap_or(t.language), segments: t.segments, created_at: now() })
    })();
    let t = match res {
        Ok(t) => t,
        Err(e) => return fail(lib, &job.ref_id, e),
    };
    let text: String = t.segments.iter().map(|s| s.text.as_str()).collect::<Vec<_>>().join(" ");
    lib.put("transcripts", &src.id, &now(), &t);
    let _ = lib.db.lock().fts_put(&src.id, &text);
    let _ = std::fs::write(Path::new(&src.folder).join("transcript.srt"), captions::srt(&t.segments, 0.0, f64::MAX));
    src.language = Some(t.language.clone());
    set_stage(lib, &mut src, "transcribed", None);
    if s.polish_captions {
        lib.enqueue("polish", &src.id, &src.title, json!({ "thenDetect": src.auto_detect }));
    } else if src.auto_detect {
        lib.enqueue("detect", &src.id, &src.title, json!({}));
    }
    Ok(json!({ "message": format!("{} segments · {}", t.segments.len(), t.language) }))
}

fn detect(lib: &Library, job: &Job) -> Result<Value, String> {
    let mut src = source(lib, &job.ref_id)?;
    let t: Transcript = lib.get("transcripts", &src.id).ok_or("transcribe first")?;
    let s = lib.settings();
    set_stage(lib, &mut src, "detecting", None);
    let mut drafts = Vec::new();
    let chunks = brain::chunks(&t.segments);
    for (n, (a, b)) in chunks.iter().enumerate() {
        lib.job_progress(&job.id, n as f64 / chunks.len() as f64, &format!("{} reading part {} of {}", s.brain, n + 1, chunks.len()));
        let prompt = brain::prompt(&t.segments[*a..*b], *a, &src.title, &t.language, &s);
        let text = match brain::ask(&s, &prompt, Duration::from_secs(15 * 60), |pid| lib.register_child(&job.id, pid)) {
            Ok(t) => t,
            Err(e) => return fail(lib, &src.id, e),
        };
        match brain::parse_drafts(&text) {
            Ok(d) => drafts.extend(d),
            Err(e) => {
                lib.job_log(&job.id, &format!("{e}: {}", text.chars().take(400).collect::<String>()));
                return fail(lib, &src.id, e);
            }
        }
    }
    let cands = brain::to_candidates(drafts, &t.segments, &src.id, s.max_reel_s as f64);
    // Replace the previous run's untouched candidates; keep approved and edited ones.
    let _ = lib.db.lock().delete_where::<Candidate>("candidates", |c| c.source_id == src.id && !c.approved && !c.discarded && c.created_at == c.updated_at);
    let mut n = 0;
    for mut c in cands {
        if c.score < s.min_score {
            continue;
        }
        // Before the delete below could take the template away; put (not save_candidate) keeps it "untouched".
        lib.take_look(&mut c);
        // The score as it is now: a template picked while the brain ran brings its own.
        let approve_at = lib.get::<Source>("sources", &src.id).map_or(src.auto_approve_score, |x| x.auto_approve_score);
        if approve_at > 0 && c.score >= approve_at {
            c.approved = true;
        }
        lib.put("candidates", &c.id, &format!("{}-{:08.2}", c.source_id, c.start), &c);
        n += 1;
        if c.approved {
            for f in crate::reel_formats(&s, &c) {
                lib.enqueue("render", &c.id, &format!("{} · {f}", c.title), json!({ "format": f }));
            }
        }
    }
    set_stage(lib, &mut src, "review", None);
    Ok(json!({ "message": format!("{n} candidates") }))
}

/// Centre the crop on the speaker, once per reel and again when a trim leaves the range it was found
/// for. A crop placed by hand (it has `y`) is left alone; on a failure the crop stays as it is.
fn frame_speaker(lib: &Library, job: &Job, c: Candidate, video: &Path, pl: &Plan) -> Candidate {
    let (a, b) = pl.intro.as_ref().map_or((pl.start, pl.end), |(i0, i1, _)| (pl.start.min(*i0), pl.end.max(*i1)));
    let r = &c.crop["range"];
    let covered = r[0].as_f64().is_some_and(|x| x <= a + 0.01) && r[1].as_f64().is_some_and(|x| x >= b - 0.01);
    if !c.crop["y"].is_null() || covered {
        return c;
    }
    lib.job_progress(&job.id, 0.0, "finding the speaker");
    match faces::detect(&lib.data_dir, video, a, b) {
        Ok(crop) => {
            let mut cc = lib.get::<Candidate>("candidates", &c.id).unwrap_or(c);
            cc.crop = crop;
            lib.save_candidate(&mut cc);
            cc
        }
        Err(e) => {
            lib.job_log(&job.id, &format!("speaker framing: {e}"));
            c
        }
    }
}

fn render(lib: &Library, job: &Job) -> Result<Value, String> {
    let c: Candidate = lib.get("candidates", &job.ref_id).ok_or("candidate is gone")?;
    let src = source(lib, &c.source_id)?;
    let t: Transcript = lib.get("transcripts", &src.id).ok_or("no transcript")?;
    let s = lib.settings();
    let format = job.args["format"].as_str().unwrap_or("shorts").to_string();
    let video = PathBuf::from(src.video_path.clone().ok_or("no video")?);
    let (w, h, extra) = ffmpeg::format_spec(&format);
    let (sw, sh) = (src.meta["width"].as_i64().unwrap_or(1920), src.meta["height"].as_i64().unwrap_or(1080));
    let dir = PathBuf::from(&src.folder).join(slug(&c.title));
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let out = dir.join(format!("{format}.mp4"));
    // The clean cut stays bare: no music either.
    let track = if format == "clean" { None } else { reel_music(lib, &s, &c) };
    let track_path = track.as_ref().and_then(|t| t.path.clone()).map(PathBuf::from);
    let pl = plan(&s, &c, src.duration, &format, track.is_some());
    let (start, end) = (pl.start, pl.end);
    let c = frame_speaker(lib, job, c, &video, &pl);
    let shots = faces::stored(&c.crop);
    let clean = format == "clean";
    // A logo that is on but whose file moved must not render quietly without it.
    if !clean && pl.logo.is_none() && c.logo["on"].as_bool().unwrap_or(s.logo.enabled) && !s.logo.path.is_empty() {
        return Err(format!("the logo file is gone ({}); choose it again in Settings", s.logo.path));
    }
    let style = reel_style(&s, &c);
    // One caption language: the translation when one is chosen and this reel has it, else the spoken words.
    // The language decides font and size (RTL scripts), so it must match what is actually drawn.
    let use_translation = !s.translate_to.is_empty() && s.translate_to != t.language && c.translation.iter().any(|l| !l.text.trim().is_empty());
    let caption_language = if use_translation { s.translate_to.as_str() } else { t.language.as_str() };
    let no_caps = c.captions_on == Some(false);
    let hook_text = if c.title_on == Some(false) { "" } else { c.hook.as_str() };
    // The title shows in the first seconds of the file: over the teaser when there is one.
    let write_ass = |name: &str, a: f64, b: f64, hook: &str| -> Result<PathBuf, String> {
        let p = dir.join(name);
        std::fs::write(&p, captions::build(&captions::CaptionSpec { segments: if no_caps { &[] } else { &t.segments }, translation: if no_caps { &[] } else { &c.translation }, clip_start: a, clip_end: b, width: w, height: h, extra_bottom: extra, style: &style, language: caption_language, hook, watermark: &s.channel_name, use_translation, hook_bottom: false })).map_err(|e| e.to_string())?;
        Ok(p)
    };
    let ass = if clean { None } else { Some(write_ass(&format!("{format}.ass"), start, end, if pl.intro.is_some() { "" } else { hook_text })?) };
    let intro_ass = match &pl.intro {
        Some((a, b, _)) => Some(write_ass(&format!("{format}-intro.ass"), *a, *b, hook_text)?),
        None => None,
    };
    let mut r = Render { id: new_id("r"), candidate_id: c.id.clone(), source_id: src.id.clone(), format: format.clone(), path: out.display().to_string(), status: "rendering".into(), created_at: now(), ..Default::default() };
    lib.put("renders", &r.id, &r.created_at, &r);
    let jid = job.id.clone();
    let end_card = pl.card.as_ref().map(|(p, s)| (p.as_path(), *s));
    let has_audio = src.meta["hasAudio"].as_bool().unwrap_or_else(|| ffmpeg::probe(&video).map(|p| p.has_audio).unwrap_or(true));
    let intro = pl.intro.as_ref().map(|(a, b, tr)| ffmpeg::Intro { start: *a, end: *b, ass: intro_ass.as_deref(), transition: tr });
    let logo = pl.logo.as_ref().map(|(p, x, y, size, opacity, on_card)| ffmpeg::LogoSpec { path: p, x: *x, y: *y, size: *size, opacity: *opacity, on_card: *on_card });
    // The level is against the speech: the lecture's and the track's measured loudness set the gain.
    let music = track_path.as_deref().map(|p| (p, ffmpeg::music_gain(c.music_volume.unwrap_or(s.music_volume), src.meta["lufs"].as_f64(), track.as_ref().and_then(|t| t.lufs))));
    let res = ffmpeg::render(
        &ffmpeg::RenderSpec { src: &video, start, end, out: &out, width: w, height: h, src_w: sw, src_h: sh, crop_x: c.crop["x"].as_f64().unwrap_or(0.5), crop_y: c.crop["y"].as_f64().unwrap_or(0.5), crop_z: c.crop["z"].as_f64().unwrap_or(1.0), crop_shots: &shots, ass: ass.as_deref(), intro, logo, end_card, music, tail: pl.tail, music_on_card: s.end_card.music, loudness: c.loudness.unwrap_or(s.loudness), has_audio, fps: src.meta["fps"].as_f64().unwrap_or(30.0), quality: &s.render_quality },
        |p, m| lib.job_progress(&jid, p, m),
        |pid| lib.register_child(&jid, pid),
    );
    match res {
        Ok(()) => {
            let (cx, cy, cz) = (c.crop["x"].as_f64().unwrap_or(0.5), c.crop["y"].as_f64().unwrap_or(0.5), c.crop["z"].as_f64().unwrap_or(1.0));
            let mut c = c.clone();
            if c.cover_t.is_none() && !clean {
                let t = pick_cover(lib, job, &s, &c, &video, &dir.join(format!(".cover-{format}")), (sw, sh, w, h, cx, cy, cz));
                // The pick may have written the cover line too.
                c = lib.get::<Candidate>("candidates", &c.id).unwrap_or(c);
                c.cover_t = Some(t);
            }
            // The clean cut has no cover of its own: it is raw material.
            let cover = (!clean).then(|| match make_cover(lib, &c, &format) {
                Ok(p) => p,
                Err(e) => {
                    log::warn!("cover for {}: {e}", c.id);
                    dir.join(format!("{format}-cover.jpg"))
                }
            });
            let srt = dir.join("captions.srt");
            let _ = std::fs::write(&srt, captions::srt(&t.segments, start, end));
            let _ = std::fs::write(dir.join("caption.txt"), format!("{}\n\n{}\n{}", c.title, c.caption, c.hashtags.iter().map(|h| format!("#{h}")).collect::<Vec<_>>().join(" ")));
            r.status = "done".into();
            r.cover_path = cover.filter(|p| p.exists()).map(|p| p.display().to_string());
            r.srt_path = Some(srt.display().to_string());
            // Measure what came out; a shortfall is kept on the render, and in the job log.
            match ffmpeg::probe(&out) {
                Ok(pr) => {
                    let want = pl.seconds();
                    let issues = ffmpeg::quality_issues(&pr, w, h, want, has_audio);
                    r.info = ffmpeg::info_json(&pr, &out);
                    r.info["issues"] = json!(issues);
                    lib.job_log(&job.id, &format!("{}×{} · {:.0} fps · {} · {} kbps · {:.1} s{}", pr.width, pr.height, pr.fps, pr.vcodec, pr.kbps, pr.duration, if issues.is_empty() { String::new() } else { format!(" · CHECK: {}", issues.join(", ")) }));
                }
                Err(e) => {
                    r.info = json!({ "issues": [format!("unreadable: {e}")] });
                }
            }
            // Older renders of the same reel+format are replaced; posts still waiting on one take the new file.
            // ponytail: a render an upload is reading right now stays (its worker saves its own copy of the post); the next render of this reel removes it.
            let posts: Vec<Post> = lib.all("posts");
            let in_use = |id: &String| posts.iter().any(|p| p.status == "posting" && p.render_id.as_ref() == Some(id));
            let old: Vec<String> = lib.all::<Render>("renders").into_iter().filter(|o| o.candidate_id == c.id && o.format == format && o.id != r.id && !in_use(&o.id)).map(|o| o.id).collect();
            for mut p in posts {
                if p.status != "posted" && p.render_id.as_ref().is_some_and(|id| old.contains(id)) {
                    p.render_id = Some(r.id.clone());
                    lib.save_post(&mut p);
                }
            }
            let _ = lib.db.lock().delete_where::<Render>("renders", |o| old.contains(&o.id));
            lib.put("renders", &r.id, &r.created_at, &r);
            // A post waiting for a manual upload keeps its text beside the new file (a new title is a new folder).
            for mut p in lib.all::<Post>("posts").into_iter().filter(|p| p.status == "ready" && p.render_id.as_ref() == Some(&r.id)) {
                if let Err(e) = handoff_caption(lib, &p) {
                    lib.job_log(&job.id, &format!("caption for post {}: {e}", p.id));
                    p.status = "failed".into();
                    p.error = Some(e);
                    lib.save_post(&mut p);
                }
            }
            if src.auto_schedule {
                autofill(lib, 14);
            }
            lib.changed();
            Ok(json!({ "message": out.display().to_string() }))
        }
        Err(e) => {
            r.status = "failed".into();
            r.error = Some(e.clone());
            lib.put("renders", &r.id, &r.created_at, &r);
            lib.changed();
            Err(e)
        }
    }
}

/// The logo onto a finished render that lacks it, without rendering the reel again: one pass over the
/// file, sound copied. Skipped when the file has it already or the reel should not carry it.
fn stamp_logo(lib: &Library, job: &Job) -> Result<Value, String> {
    let c: Candidate = lib.get("candidates", &job.ref_id).ok_or("candidate is gone")?;
    let src = source(lib, &c.source_id)?;
    let s = lib.settings();
    let format = job.args["format"].as_str().unwrap_or("shorts").to_string();
    let r = lib.all::<Render>("renders").into_iter().find(|r| r.candidate_id == c.id && r.format == format && r.status == "done").ok_or("render it first")?;
    let file = PathBuf::from(&r.path);
    let track = reel_music(lib, &s, &c);
    let pl = plan(&s, &c, src.duration, &format, track.is_some());
    let Some((path, x, y, size, opacity, on_card)) = pl.logo.as_ref() else {
        return Ok(json!({ "message": "no logo on this reel (off, or the logo file is gone)" }));
    };
    let l = ffmpeg::LogoSpec { path, x: *x, y: *y, size: *size, opacity: *opacity, on_card: *on_card };
    let reel_s = pl.seconds() - pl.card.as_ref().map(|c| c.1).unwrap_or(0.0);
    if ffmpeg::has_logo(&file, &l, reel_s / 2.0)? {
        return Ok(json!({ "message": "has the logo already" }));
    }
    // Stops where the end card starts unless it stays on the card.
    let until = (pl.card.is_some() && !on_card).then_some(reel_s);
    let tmp = file.with_extension("stamp.mp4");
    let jid = job.id.clone();
    ffmpeg::stamp_logo(&file, &tmp, &l, until, &s.render_quality, |p, m| lib.job_progress(&jid, p, m)).inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp);
    })?;
    std::fs::rename(&tmp, &file).map_err(|e| e.to_string())?;
    lib.changed();
    Ok(json!({ "message": format!("logo on {}", file.display()) }))
}

/// What YouTube gets for a post: title (with the target's suffix), description (caption + the link
/// back to the moment in the full lecture) and tags (the caption's hashtags).
pub fn youtube_text(lib: &Library, p: &Post, auth: &crate::model::YoutubeAuth) -> (String, String, Vec<String>) {
    let title = format!("{}{}", p.title.chars().take(95).collect::<String>(), auth.title_suffix);
    let tags: Vec<String> = p.caption.split_whitespace().filter_map(|w| w.strip_prefix('#')).map(String::from).collect();
    let moment = p.candidate_id.as_ref().and_then(|id| lib.get::<Candidate>("candidates", id)).and_then(|c| lib.get::<Source>("sources", &c.source_id)?.url.and_then(|u| youtube::moment_link(&u, c.start)));
    let description = match moment {
        Some(l) => format!("{}\n\nFull lecture: {l}", p.caption),
        None => p.caption.clone(),
    };
    (title, description, tags)
}

/// The file a post sends: its reel's render, or its poster's story export.
fn post_file(lib: &Library, p: &Post) -> Result<String, String> {
    match (&p.render_id, &p.poster_id) {
        (Some(r), _) => lib.get::<Render>("renders", r).map(|r| r.path).ok_or_else(|| "the render is gone".into()),
        (None, Some(po)) => lib.get::<Poster>("posters", po).and_then(|p| p.outputs["story"].as_str().map(String::from)).ok_or_else(|| "export the poster first".into()),
        _ => Err("nothing to post: render the reel first".into()),
    }
}

/// The title and caption of a by-hand post as a text file beside its file, one per post
/// (`caption-<kind>-<post>.txt`), so two posts of one reel never share a file.
pub fn handoff_caption(lib: &Library, p: &Post) -> Result<PathBuf, String> {
    let file = Path::new(&post_file(lib, p)?).with_file_name(format!("caption-{}-{}.txt", p.channel, p.id.chars().rev().take(6).collect::<String>().chars().rev().collect::<String>()));
    std::fs::write(&file, format!("{}\n\n{}", p.title, p.caption)).map_err(|e| format!("caption file: {e}"))?;
    Ok(file)
}

fn publish(lib: &Library, job: &Job) -> Result<Value, String> {
    let mut p: Post = lib.get("posts", &job.ref_id).ok_or("post is gone")?;
    if p.status == "posted" {
        return Ok(json!({ "message": "already posted" }));
    }
    p.status = "posting".into();
    lib.save_post(&mut p);
    // Ok((where it went, by hand)): by hand = the file and caption are ready, the upload is the user's.
    let res: Result<(String, bool), String> = (|| {
        let path = post_file(lib, &p)?;
        let target = lib.target_for(&p).ok_or_else(|| format!("no {} target (Settings › Post to)", p.channel))?;
        match target.kind.as_str() {
            "youtube" => {
                let auth = lib.youtube_auth(&target);
                if auth.refresh_token.is_empty() {
                    return Err(format!("{} is not connected (Settings › Post to)", target.name));
                }
                let publish_at = chrono::DateTime::parse_from_rfc3339(&p.scheduled_at).ok().filter(|t| *t > chrono::Utc::now() + chrono::Duration::minutes(2)).map(|t| t.to_rfc3339());
                let jid = job.id.clone();
                let (title, description, tags) = youtube_text(lib, &p, &auth);
                let id = youtube::upload(&auth, &youtube::Upload { path: Path::new(&path), title: &title, description: &description, tags: &tags, category_id: &auth.category_id, privacy: &auth.privacy, publish_at: publish_at.as_deref() }, |pr, m| lib.job_progress(&jid, pr, m))?;
                // The chosen cover becomes the thumbnail; a refusal is logged, the post still counts.
                if let Some(cover) = p.render_id.as_ref().and_then(|r| lib.get::<Render>("renders", r)).and_then(|r| r.cover_path).filter(|c| Path::new(c).exists()) {
                    lib.job_progress(&jid, 0.98, "thumbnail");
                    if let Err(e) = youtube::set_thumbnail(&auth, &id, Path::new(&cover)) {
                        log::warn!("thumbnail for {id}: {e}");
                        lib.job_progress(&jid, 0.99, &format!("posted, thumbnail not set: {e}"));
                    }
                }
                Ok((id, false))
            }
            "folder" => {
                // The file, its cover and the caption land in the drop folder under the post's title.
                let dir = PathBuf::from(&target.path);
                if target.path.is_empty() {
                    return Err(format!("{} has no folder set", target.name));
                }
                std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
                let base = slug(&p.title);
                let ext = Path::new(&path).extension().and_then(|e| e.to_str()).unwrap_or("mp4");
                let dst = dir.join(format!("{base}.{ext}"));
                std::fs::copy(&path, &dst).map_err(|e| format!("copy: {e}"))?;
                if let Some(cover) = p.render_id.as_ref().and_then(|r| lib.get::<Render>("renders", r)).and_then(|r| r.cover_path) {
                    let _ = std::fs::copy(&cover, dir.join(format!("{base}-cover.jpg")));
                }
                let _ = std::fs::write(dir.join(format!("{base}.txt")), format!("{}\n\n{}", p.title, p.caption));
                Ok((dst.display().to_string(), false))
            }
            // ponytail: TikTok and Meta need approved developer apps; until then the post turns "ready":
            // the file with this post's own title and caption beside it, and the user uploads it.
            "instagram" | "tiktok" | "facebook" => {
                if !Path::new(&path).exists() {
                    return Err(format!("The file is gone: {path}. Render the reel again."));
                }
                handoff_caption(lib, &p)?;
                Ok((path, true))
            }
            other => Err(format!("{other} is not a kind of target Cuttar posts to.")),
        }
    })();
    match res {
        Ok((path, true)) => {
            p.status = "ready".into();
            p.error = None;
            lib.save_post(&mut p);
            Ok(json!({ "message": format!("ready to upload by hand: {path}") }))
        }
        Ok((provider_id, false)) => {
            p.status = "posted".into();
            p.provider_id = Some(provider_id.clone());
            p.error = None;
            lib.save_post(&mut p);
            Ok(json!({ "message": provider_id }))
        }
        Err(e) => {
            p.status = "failed".into();
            p.error = Some(e.clone());
            lib.save_post(&mut p);
            Err(e)
        }
    }
}

fn check_channel(lib: &Library, job: &Job) -> Result<Value, String> {
    let mut c: Channel = lib.get("channels", &job.ref_id).ok_or("channel is gone")?;
    let videos = match ytdlp::channel_videos(&c.url, 30) {
        Ok(v) => v,
        Err(e) => {
            c.last_error = Some(e.clone());
            c.last_check = Some(now());
            lib.put("channels", &c.id, &now(), &c);
            lib.changed();
            return Err(e);
        }
    };
    let known: Vec<InboxItem> = lib.all::<InboxItem>("inbox").into_iter().filter(|i| i.channel_id == c.id).collect();
    let re = (!c.title_regex.trim().is_empty()).then(|| regex::RegexBuilder::new(&c.title_regex).case_insensitive(true).build().ok()).flatten();
    let mut new = 0;
    for v in videos {
        if known.iter().any(|k| k.video_id == v.id) {
            continue;
        }
        let below = v.duration.map(|d| d < c.min_len_s as f64).unwrap_or(false);
        let filtered = re.as_ref().map(|r| !r.is_match(&v.title)).unwrap_or(false);
        let too_old = !c.since.is_empty() && v.uploaded_at.as_deref().map(|u| u < c.since.as_str()).unwrap_or(false);
        let status = if below { "below_min" } else if filtered { "filtered" } else if too_old { "skipped" } else { "new" };
        let mut item = InboxItem { id: new_id("in"), channel_id: c.id.clone(), video_id: v.id, url: v.url, title: v.title, duration: v.duration, uploaded_at: v.uploaded_at, status: status.into(), source_id: None, found_at: now() };
        if status == "new" && c.auto_process {
            if let Ok(src) = lib.add_source(&json!({ "url": item.url, "title": item.title, "channelId": c.id, "autoApproveScore": c.auto_approve_score, "autoSchedule": c.auto_schedule })) {
                item.status = "processed".into();
                item.source_id = Some(src.id);
            }
        }
        if status == "new" {
            new += 1;
        }
        lib.put("inbox", &item.id, &item.found_at, &item);
    }
    c.last_check = Some(now());
    c.last_error = None;
    if c.name == c.url {
        if let Some(first) = known.first() {
            let _ = first;
        }
    }
    lib.put("channels", &c.id, &now(), &c);
    lib.changed();
    Ok(json!({ "message": format!("{new} new") }))
}

fn poster(lib: &Library, job: &Job) -> Result<Value, String> {
    let mut p: Poster = lib.get("posters", &job.ref_id).ok_or("poster is gone")?;
    p.status = "generating".into();
    lib.save_poster(&mut p);
    lib.job_progress(&job.id, 0.05, "Claude + Higgsfield are drawing 3 variants");
    let res = posters::generate(lib, &p, |pid| lib.register_child(&job.id, pid));
    let (files, palettes) = match res {
        Ok(v) => v,
        Err(e) => {
            p.status = "failed".into();
            p.error = Some(e.clone());
            lib.save_poster(&mut p);
            return Err(e);
        }
    };
    let link = p.fields["qrLink"].as_str().map(String::from).unwrap_or_else(|| lib.settings().whatsapp_link);
    let mut variants = Vec::new();
    for f in files {
        lib.job_progress(&job.id, 0.8, "pasting the QR code");
        let path = if link.is_empty() {
            f.display().to_string()
        } else {
            match posters::add_qr(&lib.data_dir, &f, &link) {
                Ok(q) => {
                    p.qr_ok = true;
                    q.display().to_string()
                }
                Err(e) => {
                    lib.job_log(&job.id, &format!("QR failed on {}: {e}", f.display()));
                    f.display().to_string()
                }
            }
        };
        variants.push(path);
    }
    p.variants = variants;
    p.fields["palettes"] = json!(palettes);
    p.status = "variants".into();
    p.error = None;
    lib.save_poster(&mut p);
    let _ = std::process::Command::new("open").arg(&p.folder).spawn();
    Ok(json!({ "message": format!("{} variants", p.variants.len()) }))
}

fn waiting_video(lib: &Library, job: &Job) -> Result<Value, String> {
    let mut p: Poster = lib.get("posters", &job.ref_id).ok_or("poster is gone")?;
    let a = &job.args;
    let start_at = a["startAt"].as_str().and_then(|t| chrono::DateTime::parse_from_rfc3339(t).ok()).map(|t| t.with_timezone(&chrono::Utc));
    let lines: Vec<String> = a["lines"].as_array().map(|l| l.iter().filter_map(|v| v.as_str().map(String::from)).collect()).filter(|l: &Vec<String>| !l.is_empty()).unwrap_or_else(|| {
        vec!["Begint zo".into(), p.title.clone(), p.fields["date"].as_str().unwrap_or("").to_string(), p.fields["programme"].as_str().unwrap_or("").to_string()].into_iter().filter(|l| !l.is_empty()).collect()
    });
    let args = posters::WaitingArgs { start_at, lines, loop_s: a["loopS"].as_i64().unwrap_or(600), countdown: a["countdown"].as_bool().unwrap_or(true) };
    let font = lib.settings().caption_style.font;
    let jid = job.id.clone();
    let outputs = posters::waiting_video(&p, &args, &font, |pr, m| lib.job_progress(&jid, pr, m))?;
    if !p.outputs.is_object() {
        p.outputs = json!({});
    }
    crate::merge(&mut p.outputs, &outputs);
    lib.save_poster(&mut p);
    Ok(json!({ "message": "waiting videos rendered" }))
}

/// Put approved, rendered, unscheduled reels on the calendar: one per channel
/// per day at the channel's cadence hours, starting tomorrow. Returns how many.
/// YouTube takes publishAt, so a confirmed YouTube post uploads right away; every other target waits for its time.
pub fn post_due(p: &Post) -> bool {
    p.channel == "youtube" || chrono::DateTime::parse_from_rfc3339(&p.scheduled_at).map(|t| t <= chrono::Utc::now()).unwrap_or(false)
}

pub fn autofill(lib: &Library, days: i64) -> usize {
    let s = lib.settings();
    let posts: Vec<Post> = lib.all("posts");
    let renders: Vec<Render> = lib.all::<Render>("renders").into_iter().filter(|r| r.status == "done").collect();
    let mut n = 0;
    let _ = &s;
    for target in lib.targets() {
        if target.hours.is_empty() || (target.kind == "youtube" && target.refresh_token.is_empty()) {
            continue;
        }
        let channel = target.kind.clone();
        let fmt = if target.format.is_empty() { crate::default_format(&channel).to_string() } else { target.format.clone() };
        let cands: Vec<Candidate> = lib.all("candidates");
        let wants = |cid: &str| cands.iter().find(|c| c.id == cid).map(|c| c.approved && !c.discarded && (c.targets.is_empty() || c.targets.contains(&target.id))).unwrap_or(false);
        let mut ready: Vec<&Render> = renders.iter().filter(|r| r.format == fmt && wants(&r.candidate_id) && !posts.iter().any(|p| p.target_id == target.id && p.candidate_id.as_deref() == Some(&r.candidate_id))).collect();
        ready.sort_by(|a, b| a.created_at.cmp(&b.created_at));
        let hours: Vec<i64> = target.hours.clone();
        let mut slots = Vec::new();
        for d in 1..=days {
            for h in &hours {
                let t = chrono::Local::now().date_naive() + chrono::Duration::days(d);
                if let Some(dt) = t.and_hms_opt(*h as u32, 0, 0).and_then(|n| n.and_local_timezone(chrono::Local).single()) {
                    let at = dt.with_timezone(&chrono::Utc).to_rfc3339();
                    if !posts.iter().any(|p| p.target_id == target.id && p.scheduled_at[..13] == at[..13]) {
                        slots.push(at);
                    }
                }
            }
        }
        for (r, at) in ready.iter().zip(slots) {
            let Some(c) = lib.get::<Candidate>("candidates", &r.candidate_id) else { continue };
            let src = lib.get::<Source>("sources", &c.source_id);
            let mut p = Post { id: new_id("p"), render_id: Some(r.id.clone()), candidate_id: Some(c.id.clone()), poster_id: None, channel: channel.clone(), target_id: target.id.clone(), scheduled_at: at, status: if target.auto_schedule { "confirmed".into() } else { "planned".into() }, title: c.title.clone(), caption: format!("{}\n{}", c.caption, c.hashtags.iter().map(|h| format!("#{h}")).collect::<Vec<_>>().join(" ")), created_at: now(), ..Default::default() };
            if let Some(src) = src {
                p.caption = p.caption.replace("{source_url}", src.url.as_deref().unwrap_or(""));
            }
            lib.save_post(&mut p);
            n += 1;
        }
    }
    n
}

/// Three closing cards (9:16, 4:5, 16:9) in the poster's style, then sized exactly.
fn endcards(lib: &Library, job: &Job) -> Result<Value, String> {
    let mut p: Poster = lib.get("posters", &job.ref_id).ok_or("poster is gone")?;
    lib.job_progress(&job.id, 0.05, "Claude + Higgsfield are drawing the end cards");
    let files = posters::generate_end_cards(lib, &p, |pid| lib.register_child(&job.id, pid))?;
    lib.job_progress(&job.id, 0.85, "sizing");
    let dir = PathBuf::from(&p.folder);
    let mut out = json!({});
    for (key, w, h) in [("9x16", 1080, 1920), ("4x5", 1080, 1350), ("16x9", 1920, 1080)] {
        let Some(src) = files.get(key) else { continue };
        let dst = dir.join(format!("endcard-{key}.png"));
        ffmpeg::poster_pad(src, &dst, w, h)?;
        out[format!("endcard-{key}")] = json!(dst);
    }
    if out.as_object().map(|o| o.is_empty()).unwrap_or(true) {
        return Err("no end cards came back".into());
    }
    if !p.outputs.is_object() {
        p.outputs = json!({});
    }
    crate::merge(&mut p.outputs, &out);
    lib.save_poster(&mut p);
    Ok(json!({ "message": format!("{} end cards", out.as_object().map(|o| o.len()).unwrap_or(0)) }))
}

/// Word-for-word corrections of clear transcript errors by the brain; keeps timings.
fn polish(lib: &Library, job: &Job) -> Result<Value, String> {
    let src = source(lib, &job.ref_id)?;
    let mut t: Transcript = lib.get("transcripts", &src.id).ok_or("transcribe first")?;
    let s = lib.settings();
    let chunks = brain::chunks(&t.segments);
    let mut fixes = Vec::new();
    for (n, (a, b)) in chunks.iter().enumerate() {
        lib.job_progress(&job.id, n as f64 / chunks.len() as f64, &format!("{} proofreading part {} of {}", s.brain, n + 1, chunks.len()));
        let prompt = brain::polish_prompt(&t.segments[*a..*b], *a, &t.language);
        let text = brain::ask(&s, &prompt, Duration::from_secs(10 * 60), |pid| lib.register_child(&job.id, pid))?;
        match brain::parse_fixes(&text) {
            Ok(f) => fixes.extend(f),
            Err(e) => lib.job_log(&job.id, &format!("{e}: {}", text.chars().take(300).collect::<String>())),
        }
    }
    let total_words: usize = t.segments.iter().map(|g| g.text.split_whitespace().count()).sum();
    let changed: usize = fixes.iter().map(|f| f.from.split_whitespace().count()).sum();
    // Faithfulness guard: more than 5% of the words touched is not proofreading any more.
    if total_words > 0 && changed * 20 > total_words {
        lib.job_log(&job.id, &format!("{changed} of {total_words} words would change; keeping the transcript as heard"));
        fixes.clear();
    }
    let applied = brain::apply_fixes(&mut t.segments, &fixes);
    if applied > 0 {
        let text: String = t.segments.iter().map(|g| g.text.as_str()).collect::<Vec<_>>().join(" ");
        lib.put("transcripts", &src.id, &now(), &t);
        let _ = lib.db.lock().fts_put(&src.id, &text);
        let _ = std::fs::write(Path::new(&src.folder).join("transcript.srt"), captions::srt(&t.segments, 0.0, f64::MAX));
        for f in &fixes {
            lib.job_log(&job.id, &format!("#{} {} → {}", f.seg, f.from, f.to));
        }
        lib.changed();
    }
    if job.args["thenDetect"].as_bool().unwrap_or(false) {
        lib.enqueue("detect", &src.id, &src.title, json!({}));
    }
    Ok(json!({ "message": format!("{applied} fixes in {total_words} words") }))
}

/// The teaser line of one reel, asked of the brain.
fn punchline(lib: &Library, job: &Job) -> Result<Value, String> {
    let c: Candidate = lib.get("candidates", &job.ref_id).ok_or("candidate is gone")?;
    let t: Transcript = lib.get("transcripts", &c.source_id).ok_or("no transcript")?;
    let s = lib.settings();
    let first = t.segments.iter().position(|g| g.end > c.start).ok_or("no lines in the reel")?;
    let last = t.segments.iter().rposition(|g| g.start < c.end).unwrap_or(first).max(first);
    lib.job_progress(&job.id, 0.1, &format!("{} is reading the reel", s.brain));
    let text = brain::ask(&s, &brain::punch_prompt(&t.segments[first..=last], first, &t.language), Duration::from_secs(180), |pid| lib.register_child(&job.id, pid))?;
    let v = brain::first_json(&text, '{').ok_or_else(|| format!("no JSON in: {}", text.chars().take(160).collect::<String>()))?;
    let seg = v["punch_seg"].as_u64().map(|n| n as usize).filter(|n| (first..=last).contains(n)).ok_or("the punchline is not in the reel")?;
    let quote = v["punchline"].as_str().unwrap_or("").trim().to_string();
    let (a, b) = brain::punch_times(&t.segments, seg, &quote, c.start, c.end).ok_or("the punchline is too short")?;
    let mut c = lib.get::<Candidate>("candidates", &c.id).ok_or("candidate is gone")?;
    c.punch_start = Some(a);
    c.punch_end = Some(b);
    c.punchline = quote.clone();
    lib.save_candidate(&mut c);
    Ok(json!({ "message": quote }))
}

/// Fetches the audio of every background track not on disk yet, one at a time from the table, so
/// links added meanwhile are picked up and tracks removed meanwhile stay removed.
fn music(lib: &Library, job: &Job) -> Result<Value, String> {
    let dir = lib.data_dir.join("music");
    let (mut ok, mut failed) = (0, 0);
    let mut tried: Vec<String> = Vec::new();
    loop {
        let todo: Vec<Track> = lib.all::<Track>("tracks").into_iter().filter(|t| !tried.contains(&t.id) && t.status != "failed" && !(t.status == "ready" && t.path.as_ref().map(|p| Path::new(p).exists()).unwrap_or(false))).collect();
        let Some(mut t) = todo.first().cloned() else { break };
        tried.push(t.id.clone());
        lib.job_progress(&job.id, tried.len() as f64 / (tried.len() + todo.len()) as f64, &format!("{} of {} · {}", tried.len(), tried.len() + todo.len() - 1, t.title));
        // YouTube hands out the odd 403 on a first try; a second one usually goes through.
        let res = ytdlp::audio(&t.url, &t.id, &dir).or_else(|_| {
            std::thread::sleep(Duration::from_secs(3));
            ytdlp::audio(&t.url, &t.id, &dir)
        });
        // Removed while it downloaded: drop the file, keep it gone.
        let Some(now) = lib.get::<Track>("tracks", &t.id) else {
            if let Ok(p) = res {
                let _ = std::fs::remove_file(p);
            }
            continue;
        };
        t = now;
        match res {
            Ok(p) => {
                let lufs = ffmpeg::lufs_with(&p, |pid| lib.register_child(&job.id, pid));
                // Removed while it was measured: same as removed while it downloaded.
                let Some(now) = lib.get::<Track>("tracks", &t.id) else {
                    let _ = std::fs::remove_file(&p);
                    continue;
                };
                t = now;
                t.lufs = lufs;
                t.path = Some(p.display().to_string());
                t.status = "ready".into();
                t.error = None;
                ok += 1;
            }
            Err(e) => {
                t.status = "failed".into();
                t.error = Some(e);
                failed += 1;
            }
        }
        lib.put("tracks", &t.id.clone(), &format!("{}-{}", t.list_url, t.added_at), &t);
        lib.changed();
    }
    Ok(json!({ "message": format!("{ok} tracks ready{}", if failed > 0 { format!(", {failed} failed") } else { String::new() }) }))
}

/// The reel's background track: its own pick, a stable random one (same reel, same track), or none.
pub fn reel_music(lib: &Library, s: &Settings, c: &Candidate) -> Option<Track> {
    let choice = c.music.clone().unwrap_or_else(|| s.music.clone());
    let mut ready: Vec<Track> = lib.all::<Track>("tracks").into_iter().filter(|t| t.status == "ready" && t.path.as_ref().map(|p| Path::new(p).exists()).unwrap_or(false)).collect();
    ready.sort_by(|a, b| a.id.cmp(&b.id));
    let t = match choice.as_str() {
        "none" | "" => None,
        "random" => (!ready.is_empty()).then(|| ready[c.id.bytes().fold(0usize, |h, b| h.wrapping_mul(31).wrapping_add(b as usize)) % ready.len()].clone()),
        id => ready.into_iter().find(|t| t.id == id),
    };
    t
}

/// Measures what has no loudness yet: lectures (for the music level) and tracks.
fn loudness(lib: &Library, job: &Job) -> Result<Value, String> {
    let mut n = 0;
    for mut src in lib.all::<Source>("sources").into_iter().filter(|x| x.meta.get("lufs").is_none() && x.video_path.as_ref().is_some_and(|p| Path::new(p).exists())) {
        if lib.cancelled(&job.id) {
            return Err("cancelled".into());
        }
        lib.job_progress(&job.id, 0.1, &format!("measuring {}", src.title));
        let v = ffmpeg::lufs_with(Path::new(src.video_path.as_ref().unwrap()), |pid| lib.register_child(&job.id, pid));
        // Re-read: the lecture may have changed while it was measured.
        if let Some(mut now) = lib.get::<Source>("sources", &src.id) {
            now.meta["lufs"] = json!(v);
            src = now;
            lib.save_source(&mut src);
            n += 1;
        }
    }
    for t in lib.all::<Track>("tracks").into_iter().filter(|t| t.status == "ready" && t.lufs.is_none()) {
        let Some(p) = t.path.clone().filter(|p| Path::new(p).exists()) else { continue };
        if lib.cancelled(&job.id) {
            return Err("cancelled".into());
        }
        let v = ffmpeg::lufs_with(Path::new(&p), |pid| lib.register_child(&job.id, pid));
        if let Some(mut now) = lib.get::<Track>("tracks", &t.id) {
            now.lufs = v;
            lib.put("tracks", &now.id.clone(), &format!("{}-{}", now.list_url, now.added_at), &now);
            n += 1;
        }
    }
    lib.changed();
    Ok(json!({ "message": format!("{n} measured") }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_by_hand_post_turns_ready_and_follows_its_target() {
        let dir = tempfile::tempdir().unwrap();
        let lib = Library::open(dir.path(), None).unwrap();
        let file = |name: &str| { let p = dir.path().join(name); std::fs::write(&p, b"x").unwrap(); p.display().to_string() };
        for (id, format) in [("r-reels", "reels"), ("r-tiktok", "tiktok")] {
            lib.put("renders", id, id, &Render { id: id.into(), candidate_id: "c1".into(), format: format.into(), status: "done".into(), path: file(&format!("{format}.mp4")), ..Default::default() });
        }
        lib.put("candidates", "c1", "c1", &Candidate { id: "c1".into(), title: "Sabr".into(), ..Default::default() });
        let target = |kind: &str| lib.dispatch("add_target", json!({ "kind": kind })).unwrap()["id"].as_str().unwrap().to_string();
        let (insta, tiktok) = (target("instagram"), target("tiktok"));
        let post = lib.dispatch("schedule", json!({ "candidateId": "c1", "targetId": insta, "at": now() })).unwrap()["id"].as_str().unwrap().to_string();
        assert_eq!(lib.get::<Post>("posts", &post).unwrap().render_id.as_deref(), Some("r-reels"));
        // Moved to TikTok: its kind and the TikTok file come along.
        lib.dispatch("update_post", json!({ "id": post, "patch": { "targetId": tiktok, "caption": "Patience #sabr" } })).unwrap();
        let p: Post = lib.get("posts", &post).unwrap();
        assert_eq!((p.channel.as_str(), p.render_id.as_deref()), ("tiktok", Some("r-tiktok")));
        // At its time: no upload exists, so the post is ready with its own caption beside the file.
        publish(&lib, &Job { id: "j1".into(), ref_id: post.clone(), ..Default::default() }).unwrap();
        assert_eq!(lib.get::<Post>("posts", &post).unwrap().status, "ready");
        let text = || std::fs::read_to_string(handoff_caption(&lib, &lib.get::<Post>("posts", &post).unwrap()).unwrap()).unwrap();
        assert!(text().contains("Patience #sabr"));
        // Ready: an edit reaches the waiting text, the target is fixed.
        lib.dispatch("update_post", json!({ "id": post, "patch": { "caption": "Shukr" } })).unwrap();
        assert!(std::fs::read_to_string(dir.path().join(format!("caption-tiktok-{}.txt", &post[post.len() - 6..]))).unwrap().contains("Shukr"));
        assert!(lib.dispatch("update_post", json!({ "id": post, "patch": { "targetId": insta } })).is_err());
        lib.dispatch("mark_posted", json!({ "id": post })).unwrap();
        assert!(lib.dispatch("mark_posted", json!({ "id": post })).is_err());
        // A file that is gone, or a kind nobody posts to, is a failure and never "ready".
        let again = lib.dispatch("schedule", json!({ "candidateId": "c1", "targetId": insta, "at": now() })).unwrap()["id"].as_str().unwrap().to_string();
        std::fs::remove_file(dir.path().join("reels.mp4")).unwrap();
        assert!(publish(&lib, &Job { id: "j2".into(), ref_id: again.clone(), ..Default::default() }).is_err());
        assert_eq!(lib.get::<Post>("posts", &again).unwrap().status, "failed");
        assert_eq!(lib.get::<Post>("posts", &post).unwrap().status, "posted");
    }
}
