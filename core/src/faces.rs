//! Speaker framing. macOS Vision finds the faces (`tools/faces.swift`, compiled once into the data
//! dir), ffmpeg's scene score finds the camera cuts, and each shot is centred on the face whose lips
//! move most: on a stage with two people the speaker, not the gap between them.
//! Covers use the same sampler for the speaker's steadiest, sharpest moments, and
//! `tools/upscale.swift` (VideoToolbox super resolution) to enlarge the chosen frame.

use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::{json, Value};

pub const SRC: &str = include_str!("../../tools/faces.swift");
pub const UPSCALE_SRC: &str = include_str!("../../tools/upscale.swift");
/// Seconds between sampled frames.
const STEP: f64 = 0.5;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Face {
    pub x: f64,
    pub h: f64,
    pub mouth: f64,
    /// With `still`: Vision's capture quality (0..1) and how much the face moves in 0.1 s (0..1).
    pub q: f64,
    pub motion: f64,
}

/// `<data>/<name>`, compiled with swiftc from the embedded source whenever that changes.
fn tool(data_dir: &Path, name: &str, code: &str) -> Result<PathBuf, String> {
    let (src, bin) = (data_dir.join(format!("{name}.swift")), data_dir.join(name));
    if std::fs::read_to_string(&src).ok().as_deref() != Some(code) || !bin.exists() {
        std::fs::write(&src, code).map_err(|e| e.to_string())?;
        crate::tools::run(Command::new("swiftc").arg("-O").arg(&src).arg("-o").arg(&bin)).map_err(|e| format!("swiftc: {e}"))?;
    }
    Ok(bin)
}

/// Source times of the camera cuts between `start` and `end`.
fn cuts(src: &Path, start: f64, end: f64) -> Result<Vec<f64>, String> {
    let out = crate::tools::run(Command::new(crate::tools::ffmpeg_bin()).args(["-hide_banner", "-nostats", "-loglevel", "error", "-ss", &format!("{start:.3}"), "-to", &format!("{end:.3}")]).arg("-i").arg(src).args(["-an", "-vf", "scale=320:-2,select='gt(scene,0.3)',metadata=print:file=-", "-f", "null", "-"]))?;
    Ok(out.split("pts_time:").skip(1).filter_map(|s| s.split_whitespace().next()?.parse::<f64>().ok()).map(|t| start + t).collect())
}

/// Every sampled frame: its source time and the faces on it.
fn samples(bin: &Path, src: &Path, start: f64, end: f64, still: bool) -> Result<Vec<(f64, Vec<Face>)>, String> {
    let out = crate::tools::run(Command::new(bin).arg(src).arg(format!("{start:.3}")).arg(format!("{end:.3}")).arg(STEP.to_string()).args(still.then_some("still")))?;
    Ok(out
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .map(|v| {
            let faces = v["faces"].as_array().into_iter().flatten().map(|f| Face { x: f["x"].as_f64().unwrap_or(0.5), h: f["h"].as_f64().unwrap_or(0.0), mouth: f["mouth"].as_f64().unwrap_or(0.0), q: f["q"].as_f64().unwrap_or(0.0), motion: f["motion"].as_f64().unwrap_or(1.0) }).collect();
            (v["t"].as_f64().unwrap_or(0.0), faces)
        })
        .collect())
}

/// One `(source time it starts, centre x)` per shot. In a shot the faces are grouped by place;
/// the group that talks most (lip opening, a little face size as tie-break) is the speaker and
/// its median x the centre. A shot without faces keeps the shot before it (or `fallback`).
pub fn shots(samples: &[(f64, Vec<Face>)], cuts: &[f64], start: f64, end: f64, fallback: f64) -> Vec<(f64, f64)> {
    let mut bounds = vec![start];
    bounds.extend(cuts.iter().copied().filter(|&t| t > start && t < end));
    bounds.push(end);
    let mut out: Vec<(f64, f64)> = Vec::new();
    for w in bounds.windows(2) {
        // (centre, xs, score)
        let mut groups: Vec<(f64, Vec<f64>, f64)> = Vec::new();
        for (_, faces) in samples.iter().filter(|(t, _)| *t >= w[0] && *t < w[1]) {
            for f in faces {
                let score = f.mouth + 0.1 * f.h;
                match groups.iter_mut().find(|g| (g.0 - f.x).abs() < 0.08) {
                    Some(g) => {
                        g.1.push(f.x);
                        g.0 = g.1.iter().sum::<f64>() / g.1.len() as f64;
                        g.2 += score;
                    }
                    None => groups.push((f.x, vec![f.x], score)),
                }
            }
        }
        let x = match groups.into_iter().max_by(|a, b| a.2.total_cmp(&b.2)) {
            Some((_, mut xs, _)) => {
                xs.sort_by(f64::total_cmp);
                xs[xs.len() / 2]
            }
            None => out.last().map_or(fallback, |s| s.1),
        };
        // ponytail: one centre per shot, no panning inside it; add smoothing if a speaker walks.
        if out.last().is_none_or(|s| (s.1 - x).abs() > 0.02) {
            out.push((w[0], (x * 1000.0).round() / 1000.0));
        }
    }
    out
}

/// The crop for a reel covering `start..end`: `{"x": median, "shots": [[t, x], …], "range": [a, b]}`.
pub fn detect(data_dir: &Path, src: &Path, start: f64, end: f64) -> Result<Value, String> {
    let bin = tool(data_dir, "faces", SRC)?;
    let samples = samples(&bin, src, start, end, false)?;
    let shots = shots(&samples, &cuts(src, start, end)?, start, end, 0.5);
    let mut xs: Vec<f64> = shots.iter().map(|s| s.1).collect();
    xs.sort_by(f64::total_cmp);
    let x = xs.get(xs.len() / 2).copied().unwrap_or(0.5);
    Ok(json!({ "x": x, "shots": shots.iter().map(|s| json!([(s.0 * 100.0).round() / 100.0, s.1])).collect::<Vec<_>>(), "range": [start, end] }))
}

/// `n` cover times, one per equal window of `start..end`: the moment the speaker's face (the one
/// nearest the crop centre) is sharpest and stillest. None when the speaker is hardly ever found.
pub fn still_times(samples: &[(f64, Vec<Face>)], crop: &Value, start: f64, end: f64, n: usize) -> Option<Vec<f64>> {
    let scored: Vec<(f64, f64)> = samples
        .iter()
        .filter_map(|(t, faces)| {
            let cx = x_at(crop, *t);
            let f = faces.iter().filter(|f| (f.x - cx).abs() < 0.2).min_by(|a, b| (a.x - cx).abs().total_cmp(&(b.x - cx).abs()))?;
            Some((*t, f.q - 3.0 * f.motion))
        })
        .collect();
    if scored.len() < n {
        return None;
    }
    let w = (end - start) / n as f64;
    Some((0..n).map(|i| {
        let (a, b) = (start + w * i as f64, start + w * (i + 1) as f64);
        scored.iter().filter(|(t, _)| *t >= a && *t < b).max_by(|x, y| x.1.total_cmp(&y.1)).map_or(a + w / 2.0, |s| s.0)
    }).collect())
}

/// Cover candidates for a reel: see `still_times`. A short margin keeps them off the cut edges.
pub fn cover_times(data_dir: &Path, src: &Path, crop: &Value, start: f64, end: f64, n: usize) -> Result<Vec<f64>, String> {
    let pad = ((end - start) * 0.08).min(0.5);
    let bin = tool(data_dir, "faces", SRC)?;
    still_times(&samples(&bin, src, start + pad, end - pad, true)?, crop, start + pad, end - pad, n).ok_or_else(|| "the speaker is hardly ever in view".to_string())
}

/// `input` enlarged 4× into `output` by the on-device super-resolution model.
pub fn upscale(data_dir: &Path, input: &Path, output: &Path) -> Result<(), String> {
    let bin = tool(data_dir, "upscale", UPSCALE_SRC)?;
    crate::tools::run(Command::new(bin).arg(input).arg(output)).map(|_| ())
}

/// The shots stored on a reel's crop, only while nobody placed the crop by hand (a hand-placed crop has `y`).
pub fn stored(crop: &Value) -> Vec<(f64, f64)> {
    if !crop["y"].is_null() {
        return Vec::new();
    }
    crop["shots"].as_array().into_iter().flatten().filter_map(|s| Some((s[0].as_f64()?, s[1].as_f64()?))).collect()
}

/// The centre at source time `t`.
pub fn x_at(crop: &Value, t: f64) -> f64 {
    stored(crop).iter().rev().find(|s| s.0 <= t).or(stored(crop).first()).map_or(crop["x"].as_f64().unwrap_or(0.5), |s| s.1)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn f(x: f64, mouth: f64) -> Face {
        Face { x, h: 0.23, mouth, q: 0.0, motion: 0.0 }
    }

    #[test]
    fn covers_take_the_stillest_sharpest_speaker_frame() {
        let face = |x: f64, q: f64, motion: f64| Face { x, h: 0.23, mouth: 0.0, q, motion };
        let crop = json!({ "x": 0.3, "shots": [[0.0, 0.3]] });
        // Window 0..2: 1.0 is sharp but moving, 1.5 is a bit less sharp and still. The listener at 0.76 is sharpest and ignored.
        let s = vec![
            (0.0, vec![face(0.3, 0.3, 0.02), face(0.76, 0.9, 0.0)]),
            (1.0, vec![face(0.3, 0.6, 0.08)]),
            (1.5, vec![face(0.3, 0.55, 0.005)]),
            (2.5, vec![face(0.3, 0.4, 0.01)]),
            (3.0, vec![face(0.76, 0.9, 0.0)]),
        ];
        assert_eq!(still_times(&s, &crop, 0.0, 4.0, 2), Some(vec![1.5, 2.5]));
        assert_eq!(still_times(&s, &crop, 0.0, 4.0, 9), None);
    }

    #[test]
    fn the_talking_face_wins_per_shot() {
        // Two people on stage; the left one talks. After a cut at 10 s a close-up of the right one talking.
        let mut s = Vec::new();
        for i in 0..20 {
            s.push((i as f64 * 0.5, vec![f(0.30 + (i % 3) as f64 * 0.01, 0.05), f(0.76, 0.008)]));
        }
        for i in 20..30 {
            s.push((i as f64 * 0.5, vec![f(0.62, 0.06)]));
        }
        s.push((15.0, vec![])); // a frame without faces changes nothing
        let shots = shots(&s, &[10.0], 0.0, 15.0, 0.5);
        assert_eq!(shots, vec![(0.0, 0.31), (10.0, 0.62)]);
        // No faces at all: the fallback.
        assert_eq!(super::shots(&[], &[], 0.0, 5.0, 0.5), vec![(0.0, 0.5)]);
        // Lookups, and a hand-placed crop wins.
        let crop = json!({ "x": 0.31, "shots": [[0.0, 0.31], [10.0, 0.62]] });
        assert_eq!((x_at(&crop, 3.0), x_at(&crop, 12.0)), (0.31, 0.62));
        assert_eq!(x_at(&json!({ "x": 0.4, "y": 0.5, "shots": [[0.0, 0.31]] }), 3.0), 0.4);
    }
}
