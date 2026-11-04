use crate::config::Config;
use crate::segment;
use crate::transcribe;
use anyhow::{anyhow, Result};
use std::ffi::OsString;
use std::fs;
use std::process::Command;

/// Run ffmpeg, returning an error if it exits non-zero.
pub fn ffmpeg(args: &[OsString]) -> Result<()> {
    let status = Command::new("ffmpeg")
        .args(args)
        .status()
        .map_err(|e| anyhow!("cannot run ffmpeg (is it installed?): {e}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(anyhow!("ffmpeg exited with {status}"))
    }
}

pub fn slugify(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut last_dash = false;
    for c in s.chars().flat_map(char::to_lowercase) {
        if c.is_ascii_alphanumeric() {
            out.push(c);
            last_dash = false;
        } else if !last_dash && !out.is_empty() {
            out.push('-');
            last_dash = true;
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    out.truncate(40);
    while out.ends_with('-') {
        out.pop();
    }
    if out.is_empty() {
        "topic".to_string()
    } else {
        out
    }
}

pub fn run(cfg: &Config, bvid: &str, force: bool) -> Result<()> {
    let dir = cfg.video_dir(bvid);
    let topics = segment::load(cfg, bvid)?;
    let transcript = transcribe::load(cfg, bvid)?;
    let audio = transcribe::audio_path(cfg, bvid)?;
    let clips = dir.join("clips");
    fs::create_dir_all(&clips)?;
    // Remove stale clips from a previous segmentation.
    let expected: Vec<String> = topics
        .iter()
        .enumerate()
        .flat_map(|(i, t)| {
            let name = format!("{:02}-{}", i + 1, slugify(&t.title));
            [format!("{name}.mp3"), format!("{name}.srt")]
        })
        .collect();
    for entry in fs::read_dir(&clips)? {
        let path = entry?.path();
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        if !expected.iter().any(|e| e == name.as_ref()) {
            fs::remove_file(&path).ok();
        }
    }
    for (i, t) in topics.iter().enumerate() {
        let name = format!("{:02}-{}", i + 1, slugify(&t.title));
        let out = clips.join(format!("{name}.mp3"));
        // Per-clip subtitle file, timestamps rebased to the clip start.
        let clip_segments: Vec<_> = transcript
            .iter()
            .filter(|s| s.end > t.start && s.start < t.end)
            .cloned()
            .collect();
        fs::write(
            clips.join(format!("{name}.srt")),
            transcribe::to_srt(&clip_segments, t.start),
        )?;
        if out.exists() && !force {
            println!("clip exists: {}", out.display());
            continue;
        }
        ffmpeg(&[
            "-y".into(),
            "-ss".into(),
            format!("{:.3}", t.start).into(),
            "-to".into(),
            format!("{:.3}", t.end).into(),
            "-i".into(),
            audio.clone().into_os_string(),
            "-vn".into(),
            "-c:a".into(),
            "libmp3lame".into(),
            "-q:a".into(),
            "4".into(),
            out.clone().into_os_string(),
        ])?;
        println!("clip: {}", out.display());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slugify_basic() {
        assert_eq!(slugify("Fed Cuts Rates!"), "fed-cuts-rates");
        assert_eq!(slugify("  spaces -- everywhere  "), "spaces-everywhere");
        assert_eq!(slugify("日本語タイトル"), "topic");
    }
}
