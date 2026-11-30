# Cuttar

Native macOS app that turns long Islamic lectures into reels and posts them, and
makes the weekly lesson poster plus its "starting soon" video. Rust core + Tauri,
patterned on `~/Development/membox` (dispatch core, loopback MCP, dev/prod
identities, local installer). Plan and decisions: `docs/PLAN.md`. Design canvas
(all screens): https://claude.ai/artifact/1ENrW18nVFDjWmiXPfhsnp

## Layout

```
core/      cuttar-core: SQLite document store (db.rs), models (model.rs), jobs + scheduler
           (pipeline.rs), yt-dlp (ytdlp.rs), whisper via mlx_whisper CLI (whisper.rs),
           reel finding through `claude -p` or ollama (brain.rs), ASS captions (captions.rs),
           ffmpeg render / covers / waiting loop (ffmpeg.rs), YouTube OAuth + resumable
           upload (youtube.rs), posters via Claude+Higgsfield MCP + local QR (posters.rs),
           loopback HTTP: /mcp (MCP), /dispatch (CLI), /health (mcp.rs).
           ONE write entry point: Library::dispatch(action, json) — same names in JS, CLI, MCP.
cli/       `cuttar`: talks to the running app over /dispatch; `cuttar headless` runs the core
           without a window; `cuttar mcp` is a stdio bridge; `cuttar mcp-url` prints the endpoint.
desktop/   Tauri v2 + React 19 + Vite, plain CSS (src/app.css = the design tokens).
           src/store.js = invoke("dispatch") + snapshot on `library-changed`.
tools/     add_qr.py (pastes + verifies the QR into a poster's white panel; embedded in the core).
bin/       dev (Cuttar Dev identity), smoke (end-to-end check on a scratch library).
```

## Commands

```sh
bin/dev                              # "Cuttar Dev" (com.cuttar.desktop.dev, port 47252) — the play identity
bin/app-build ["string in binary"]   # release bundle that really embeds the current frontend (touches main.rs; cargo misses dist changes)
bin/app-restart                      # relaunch the bundle once the queue is idle
cd desktop && yarn install:app       # build, sign, install /Applications/Cuttar.app (com.cuttar.desktop, port 47251)
cd desktop && yarn install:app:dev   # same for "Cuttar Dev"
cargo test -p cuttar-core            # the tests that matter
bin/smoke                            # synthetic lecture through the whole pipeline (needs claude, ffmpeg, mlx_whisper)
bin/version                          # 0.1.<commit count>: what every release (and local build) is tagged
bin/release-secrets                  # once: signing, notarizing, updater and YouTube secrets onto GitHub (gh auth)
cargo build --release -p cuttar && ln -sf $PWD/target/release/cuttar ~/.local/bin/cuttar
```

Data: `~/Library/Application Support/com.cuttar.desktop[.dev]/` — `cuttar.sqlite`, `cuttar.log`,
`mcp-token`, `mcp.json` (the `claude mcp add` line), `add_qr.py`. Output: `~/Movies/Cuttar/<source>/<reel>/<format>.mp4`
(+ cover, captions.srt, caption.txt), `~/Movies/Cuttar/posters/<event>/`.

## Decisions that must hold

- **One process owns the database.** The app (or `cuttar headless`) runs the workers, the
  scheduler and the HTTP server on a fixed port; the CLI and Claude go through it. Never open
  cuttar.sqlite from a second process.
- **Reels are complete thoughts, aimed at `settings.target_reel_s` (60), never past
  `max_reel_s` (90; a stored limit below the target is lifted to 1.5×).** The brain gets segment
  indices, never timestamps, and must keep the whole point without padding. `brain::to_candidates`
  DROPS a draft over the max instead of cutting it (a clamped reel loses its point). The trimmer
  refuses a longer cut; Trim has ± line / ± 1 s at both edges over a ±15 s context strip.
- **Teaser first.** Each reel opens with its punchline (`candidate.punch_start/end`, found by the
  brain as `punch_seg` + a verbatim quote located on word timings, `brain::punch_times`, ≤ 8 s),
  then `ffmpeg::TRANSITIONS` (xfade, picture only: no whoosh, the music carries it — Waseem 2026-09-28), then the reel. The title rides on the
  teaser. `settings.intro` / `candidate.intro_on`, `transition`; `punchline` job asks again.
  One filter graph in `ffmpeg::render`: teaser+cut (own ASS each) → xfade → logo → loudnorm → end card.
  `pipeline::plan` decides what a file gets and its length; verify_renders uses the same plan.
- **Every reel also renders `clean.mp4`** (`reel_formats`): the bare cut, no captions, title,
  teaser, logo or end card, no cover. captions.srt matches it.
- **Logo**: `settings.logo` (path, size, opacity, default place); `candidate.logo` {on,x,y} per
  reel, dragged in the preview. x/y place it within the free space (0..1), same maths both sides.
- **Background music**: `tracks` table (one YouTube video's audio each, in `<data>/music/<id>.m4a`).
  `add_music` expands a link with `ytdlp::expand` (a watch link with `&list=` = the whole list;
  private/deleted entries skipped), the `music` job downloads one track at a time from the table
  (additions picked up, removals respected). Per reel `music` = random | none | track id (random is
  a stable hash of the reel id, same in `store.js randomTrack`), `music_volume`; it loops, fades,
  ducks under speech (sidechaincompress). Everything is normalised last to `loudness` (default −11
  LUFS, per reel overridable). The clean cut gets no music. Music level = dB under the speech
  (`ffmpeg::music_gain`): every lecture (`source.meta.lufs`) and track (`track.lufs`) is measured once
  (download, music job, or the `loudness` job queued at startup), tracks here span −24 to −10 LUFS.
  The preview normalises too: a Web Audio gain per element (`store.js audioGain`) brings speech to
  −16 LUFS and sets the music against it; media is read crossOrigin, so `media://` answers CORS
  preflights; on a refusal the player remounts without CORS and plays unnormalised. Without an end card the music plays on
  `music_tail` s (last frame held, fading to black; `Plan.tail`); with one it plays under the card.
- **End card** = poster cards (`use_end_cards`) or any picture (`end_card_image`): centred on
  `end_card.background` or on its own blur; `image`/`background` are kept so a colour change remakes
  the set, and cleared when poster cards take over. Length 0.5–10 s everywhere. `end_card.music`:
  music on under the card (default) or fading where it starts; `logo.on_end_card`: the logo overlay
  goes over the whole file instead of the reel only.
- **New reels inherit the "Copy settings" ticks only when asked.** The ticks are local until "Copy";
  `apply_look` with `forNew` (the tick "Also use for new reels without a template") writes
  `settings.look_keys` + `look_from`, and "Stop" clears `look_from`. `add_candidate` and the find job run `Library::take_look`.
  Caption/title "None" lives in the template dropdowns (captions_on/title_on travel with style/hookStyle).
- **Templates** (`templates` table): a named reel look (`lib::LOOK_KEYS`, everything `copy_look` knows,
  incl. `targets`: empty = every target, `["none"]` = post nowhere) + `auto_approve_score`. Saved from a reel
  (`save_template`, same name replaces). `source.template_id` beats `look_from` in `take_look`;
  `settings.default_template` goes on every new lecture. `set_source_template` sets it for new reels and,
  unless `apply: false`, restyles the reels the lecture has; its approval threshold comes with the template and
  goes to 0 with "No template" or `delete_template`. A template is a copy: saving over one changes new reels only.
  `TemplatePick.jsx` is the one picker (import popup, Reels, Library): it applies at once when no reel is approved
  or rendered, else waits for "Apply to N reels…" and its confirm; the lecture's own threshold sits beside it.
  The add sheet picks one; the import popup (`ImportProgress.jsx`, minimises into the status bar) shows the
  stages, the language heard (saved as soon as the sample says it) with override, and the template.
  `pipeline::set_stage` takes the user-editable fields from the current row: a job's copy is stale.
- **Panels resize** by the `Grip` in the gap (`ui.jsx useSize`, remembered in localStorage per key).
- **Nothing posts without a confirm** unless a channel says `auto_schedule`. YouTube uploads
  as private with `publishAt`; TikTok/Meta are not linked (need approved apps): a confirmed post
  there fails with the file path + caption.txt for a manual upload. Messy is out (Waseem, 2026-09-26).
- **Transcripts keep word timings** (whisper). YouTube captions are cue-level; karaoke then
  spreads words evenly over the cue.
- **Posters follow the tafsir-flyer recipe**: 3 variants per run, palette history to avoid
  repeats, blank white panel → real QR pasted and decoded locally. Generation runs `claude -p`
  with the Higgsfield MCP already in Claude Code; the app holds no Higgsfield key.
- **Quality before speed.** yt-dlp takes the best stream YouTube has (any resolution, VP9/AV1;
  AAC audio when offered). Renders use x264 `slow` crf 16 by default (`settings.render_quality`:
  best | good | fast) at the source frame rate, capped at 60. A source the in-app player cannot
  play (VP9, AV1, above 1080p, Opus) gets `preview.mp4`, a 1080p H.264 copy; the UI plays
  `previewPath || videoPath`, renders read the original. `redownload` refetches and keeps
  transcript, reels and edits (old file parked as `source.prev.mp4` until the new one lands).
- **The crop follows the speaker** (`faces.rs`). The first render of a reel samples it every 0.5 s with
  macOS Vision (`tools/faces.swift`, compiled by swiftc into `<data>/faces` on first use) and finds the
  camera cuts with ffmpeg's scene score. Per shot, the face whose lips move most is the speaker, so a
  two-person stage frames the speaker, not the gap. The result lands on `candidate.crop` as
  `{x: median, shots: [[t, x]…], range}`; the render turns the shots into a per-frame crop expression
  (`ffmpeg::crop_filter_shots`). A crop dragged or zoomed by hand has `y` and wins; "reset" clears it
  back to auto. A trim outside `range` finds the speaker again. Audience cutaways get whichever face moves.
- **Covers are chosen, not taken at +1 s.** The first render of a reel tiles nine numbered frames
  of the cut (`ffmpeg::cover_sheet`), the brain reads the sheet (both claude and ollama take a file
  path in the prompt) and answers `{"frame": n}`. The time lands on `candidate.cover_t`; other
  formats reuse it, a later render job of the same reel waits instead of asking again. The sheet
  stays beside the reel as `cover-sheet.jpg`. Fallback on any error: one second in. The nine
  frames are the speaker's steadiest moments in nine windows of the cut (`faces::cover_times`: Vision
  capture quality of the face nearest the crop centre minus 3× how much it moves in 0.1 s); when the
  speaker is hardly in view, the sharpest (`ffmpeg::sharp_times`, mean Sobel edge strength). The cover
  image is the crop enlarged 4× by VideoToolbox super resolution (`tools/upscale.swift`, macOS 26+,
  model downloads once), then scaled to the format; without it, lanczos and a stronger sharpen. The cover carries the title at 1.5× the reel's title size
  (`captions::cover`). `covers` redoes cover images without re-encoding; `pick_cover` forgets the
  frame and renders the reel again ("New cover" on the Reels screen).
- **Post targets, not channels.** `targets` table: kind youtube | instagram | tiktok | facebook |
  folder, own name, hours, format, auto_schedule; a YouTube target holds its own login (the OAuth
  client in `settings.youtube` is shared, and built in). `post.target_id` says where a post goes,
  `candidate.targets` (empty = all) which targets a reel is offered to; `autofill` walks targets.
  A folder target copies file + cover + caption into a drop folder at post time; Instagram/TikTok/
  Facebook are "by hand" until an approved developer app exists. Watched channels (`channels`)
  are the ingest side and unrelated. `settings.cadence` is legacy, unused.
- **A post is one render going to one target at one time.** It goes to its own target only (`target_for`: a
  removed target fails the post). `confirm` queues a YouTube post at once and every other post at its time
  (`pipeline::post_due`); `autofill` takes approved, undiscarded reels; a new render repoints the unposted posts of
  the one it replaces. States: planned | confirmed | posting | ready | posted | failed. Instagram/TikTok/Facebook
  end as `ready` (file + `caption-<kind>-<post>.txt`, then `mark_posted`); the UI derives "missed" (planned, time passed)
  and offers "Next free slot". A post that is on YouTube sends title, caption and time changes there
  (`youtube::update_video`), its target is fixed, and removing it leaves the video. The Publish screen plans by
  hand to the target chosen above "Unscheduled".
- **Undo is global and in the core.** `Library::dispatch` journals the first state of every row an
  action writes (thread-local, so worker writes never count; `jobs`/`renders` never), `undo` puts the
  last action's rows back. ⌘Z outside a text field (App.jsx). Only rows: files, queued jobs and posts
  stay done. ⇧⌘Z / `redo` replays what undo took back; a new change clears it. In memory, 100 steps,
  lost on restart.
- **Design language**: panels on #1A1D2A with 26 px header strips, magenta #F52ACB the only
  action colour (primary buttons, active tab). Tiffany #0ABAB5 for selection state: segmented
  controls, checks, slider thumbs, links, inspector group heads. Mint = done, the trim timeline
  and the current word; coral = failed. No stat tiles, no caps labels, no pill nav.

- **Releases are automatic.** Every push to main (github.com/Kunba-Labs/cutter) runs
  `.github/workflows/release.yml`: Apple silicon build, Developer ID signed, notarized, released as
  `v<bin/version>` with latest.json. Every copy built with `tauri.release.conf.json` (CI,
  `bin/app-build`, `yarn install:app`) polls `releases/latest/download/latest.json` every 30 min
  (`desktop/src-tauri/src/updater.rs`); the status bar then offers "Update · Restart", refused
  while a job runs. The updater key is `~/Desktop/cuttar-updater-key`: losing it strands every
  install. Local builds carry the same version scheme, so they are only offered newer releases.
- **No secrets in the repo** (public on GitHub). The YouTube OAuth client secret comes from the
  deploy environment: `CUTTAR_YT_SECRET` or `.deploy.env` at the root (gitignored), read by
  `core/build.rs`. The client id stays in code (it is an identifier).

## Gotchas

- libass: BorderStyle 3 (opaque box) is drawn in the OUTLINE colour, padded by the Outline width;
  BackColour is only the shadow. Outline 0 means no box at all.
- Caption fonts: every name in store.js `FONTS` was checked to resolve in libass (`-loglevel verbose`
  shows `fontselect:`). Six OFL fonts ship in desktop/src/fonts; the core `include_bytes!`s them into
  `<data>/fonts` and every `ass=` goes through `ffmpeg::ass_filter` (adds `fontsdir`). One-weight faces
  (`FIXED_FONTS`, both sides) are never bolded. The preview asks 700/400 like libass, not 800/500.
- libass sizes a font by its line height, CSS by its em: captions::build multiplies sizes by
  EM = 1.18 so a render matches the preview (Helvetica Bold). Other fonts differ a little.

- The webview loads local files through `media://` (our handler in `src-tauri/src/main.rs`), not `asset://`: Tauri's asset protocol caps a range at 1 MB and WebKit then can't read a movie index larger than that (long 60 fps lectures: black picture, audio plays). `fileUrl` in store.js picks the scheme.

- Never pipe `bin/app-build` into `tail`: the pipe hides its exit code and a missing literal (stale dist) slips through. Redirect to a file and check `$?`.

- A new document table must be listed in `db::TABLES`, or `put` fails quietly and `all` is empty.

- A GUI app gets launchd's PATH: `tools::inherit_login_path()` runs first in both binaries.
- yt-dlp: `--sub-langs xx.*` gets 429'd; ask for `xx,xx-orig,xx-xx`. `--dump-single-json` line
  is the last `{` line of stdout regardless of exit code.
- Whisper never reads the video: `whisper::transcribe` first lays the sound on the timeline
  (`aresample=async=1:first_pts=0`, 16 kHz wav). Phone recordings start their sound late and overlap
  it; read raw, word times drifted 0.5 → 2 s early over 23 min (biic.mp4).
- mlx_whisper prints `[mm:ss.mmm --> mm:ss.mmm]` per segment in verbose mode — that is the progress.
- `claude -p` reads the prompt from stdin (argv has a size limit); `--output-format json` wraps
  the answer in `{"result": …}`. A raw string holding `"#` needs `r##"…"##`.
- libass: the `ass=` filter path must escape `:` and `\`; ASS colours are `&HAABBGGRR`.
- ffmpeg drawtext countdown: `%{eif:…}` with `\:` and `\,` escaped inside the filter.
- Tauri `dragDropEnabled` is false so the webview gets its own drops.
- Release profile says `strip = false` (also for build-override): Cargo strips debuginfo by default
  and Xcode 27's strip breaks freshly built proc-macro dylibs (E0463 "can't find crate for
  ctor_proc_macro / futures_macro"). Old builds only worked because those dylibs were cached.
- Release profile has no `lto` and no `strip`: on this toolchain (rustc 1.96, Xcode 27) `lto = true` corrupts proc-macro dylibs (darling, ctor: "mis-aligned LINKEDIT string pool", surfacing as E0463). `cargo clean --release` after changing the profile.
- The desktop executable is `cuttar-desktop` (tauri.conf `mainBinaryName`), never `Cuttar`: on the case-insensitive disk that name overwrote `target/release/cuttar`, the CLI, and every CLI call launched a second app.
- Verify a frontend change in `desktop/dist/assets/*.js`, never by grepping the binary: Tauri embeds the assets brotli-compressed. `bin/app-build "literal"` does that check. Edit scripts that assert on old text abort BEFORE writing; check the source (`git status`) before building.
- Two processes must never write the same output file: cancel or wait for a job before queueing the same one with different args (`enqueue` only dedupes identical args). `render` again cancels a running render of the same reel + format and queues a new one; `claim_job` holds a job while one with the same kind/ref/args still runs. Every long ffmpeg must hand its pid to `register_child`, or a cancel cannot stop it.
