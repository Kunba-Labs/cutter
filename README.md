# Cuttar

![The Reels screen with a demo lecture: candidates on the left, the vertical preview with captions and the teaser line in the middle, the reel's text on the right](docs/screenshot.png)

<sub>Demo data: an invented lecture, its reels and three placeholder tracks.</sub>

Cuttar is a Mac app for Islamic lectures. You add a lecture and you get short reels, scheduled posts and the poster for the weekly lesson.

A mosque or a teacher records one or two hours every week. Most of that recording stays in a YouTube archive with few views. To cut one reel by hand, you search the recording, trim at the right word and add captions. Then you export three formats, write a caption for each platform and upload each file. Most people stop after the second week.

With Cuttar you review the reels and approve the good ones.

## Features

**Find the reels.** Cuttar downloads the lecture in the best quality on YouTube. Whisper transcribes it word by word on your Mac. Claude then returns the passages that are complete thoughts. Each reel aims at 60 seconds and stops before 90. Cuttar drops a longer thought, because a cut at 90 seconds removes the sentence that makes the point. A 90-minute lecture gave 24 candidates in one run.

**Open with the punchline.** Each reel starts with its strongest line, then a short transition, then the reel. Claude returns the line word for word, and Cuttar finds those words on the timeline. You can use another line, change the transition or turn the teaser off for each reel.

**Review and render.** Trim by line or by second. Move the crop, the captions, the logo and the title in the preview. Tick the reels you approve and click Render. Each reel becomes a YouTube Short, an Instagram Reel and a TikTok file, plus a clean copy with no text. Every file has the same loudness. Press ⌘Z to undo your last change.

**Apply one look to a whole lecture.** Save the look of a reel as a template: captions, title, logo, music, end card and post targets. Choose the template when you add a lecture, and every reel of that lecture gets it. A template can also approve the reels above a score that you set.

**Captions match the preview.** You have 12 caption templates and 22 fonts, and six of the fonts ship with the app. We tested every font in the renderer, so the file shows the same captions as the preview. Arabic and Urdu use Geeza Pro in both.

**Choose the cover.** The cover is one of the nine sharpest frames of the reel, with the title on it. Click "New cover" to get another frame.

**Music under the speech.** Add a YouTube video or a playlist of nasheeds. Cuttar downloads the audio and measures the loudness of each track. You set the music level in dB under the speech, so a loud track and a quiet track play at the same level. The music gets quieter during speech and continues for a few seconds after the last word.

**Post on a schedule.** Add a target for YouTube, Instagram, TikTok, Facebook or a folder. Each target has its own posting hours and format. You confirm every post, or you let a target schedule its own posts. A YouTube upload is private until its publish time. Instagram, TikTok and Facebook need an approved developer app, so you upload those files yourself: the file and its caption are ready in the reel folder at post time.

**Make the weekly poster.** Claude makes three variants through the Higgsfield MCP. Cuttar adds the real QR code and scans it as a test. The poster also becomes the end card of your reels and a "starting soon" video with a countdown to the lesson.

## Install

Download the `.dmg` from the [latest release](https://github.com/Kunba-Labs/cutter/releases/latest) and move Cuttar to Applications. You need a Mac with Apple silicon.

Every push to `main` is a signed and notarized release. A new release shows as "Update · Restart" in the status bar within 30 minutes. You can restart after the running jobs finish.

## Build from source

You need macOS on Apple silicon, Rust, Node with Yarn, and these tools from Homebrew:

```sh
brew install ffmpeg-full yt-dlp uv    # ffmpeg-full: the plain formula has no libass for captions
uv tool install mlx-whisper           # the Whisper model downloads on first use
```

The reel finder uses the [Claude Code](https://claude.com/claude-code) CLI with your own login. Ollama works offline in its place.

```sh
bin/dev                              # "Cuttar Dev", its own library, for trying things
cd desktop && yarn install:app       # build, sign and install /Applications/Cuttar.app
cargo test -p cuttar-core            # the tests that matter
bin/smoke                            # a synthetic lecture through the whole pipeline
```

The `cuttar` command sends actions to the running app:

```sh
cargo build --release -p cuttar && ln -sf $PWD/target/release/cuttar ~/.local/bin/cuttar
cuttar add https://www.youtube.com/watch?v=...   # a lecture
cuttar status                                    # sources, reels and running jobs
cuttar headless                                  # the core without a window
```

## Files on your Mac

Your library is in `~/Library/Application Support/com.cuttar.desktop/`: the database, the log, the downloaded music and the key for the Claude connection. Finished reels go to `~/Movies/Cuttar/<lecture>/<reel>/`, one file per platform with its cover, `captions.srt` and `caption.txt`. Posters go to `~/Movies/Cuttar/posters/`.

## Architecture

A Rust core runs the downloads, the transcripts, the reel finder, the ffmpeg renders, the uploads and the job queue. A Tauri window with React shows the library. Every change goes through one function, `Library::dispatch`. The window, the `cuttar` command and Claude (over MCP) call it with the same action names. One process owns the database.

The plan and its decisions are in [`docs/PLAN.md`](docs/PLAN.md). The rules for every change are in [`CLAUDE.md`](CLAUDE.md).
