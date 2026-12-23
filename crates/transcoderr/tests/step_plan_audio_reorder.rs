//! `plan.audio.reorder` end to end: probe -> plan.init -> plan.audio.reorder
//! -> plan.execute against a real multi-audio file, checking the order and
//! dispositions ffprobe reports on the output.

use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use tempfile::tempdir;
use tokio::process::Command;
use transcoderr::ffmpeg::ffprobe_json;
use transcoderr::ffmpeg_caps::FfmpegCaps;
use transcoderr::flow::Context;
use transcoderr::hw::semaphores::DeviceRegistry;
use transcoderr::steps::{
    plan_execute::PlanExecuteStep,
    plan_steps::{PlanAudioReorderStep, PlanInitStep},
    probe::ProbeStep,
    Step, StepProgress,
};

/// A 1s mkv with video plus three audio tracks, in this input order:
///   a:0 jpn aac, 440 Hz, the source's `default` track
///   a:1 eng ac3, 660 Hz, titled "Commentary"
///   a:2 eng aac, 880 Hz
async fn make_multi_audio_mkv(dest: &Path) {
    let status = Command::new("ffmpeg")
        .args(["-y", "-v", "error"])
        .args([
            "-f",
            "lavfi",
            "-i",
            "testsrc=duration=1:size=160x120:rate=10",
        ])
        .args(["-f", "lavfi", "-i", "sine=duration=1:frequency=440"])
        .args(["-f", "lavfi", "-i", "sine=duration=1:frequency=660"])
        .args(["-f", "lavfi", "-i", "sine=duration=1:frequency=880"])
        .args(["-map", "0:v", "-map", "1:a", "-map", "2:a", "-map", "3:a"])
        .args([
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-pix_fmt",
            "yuv420p",
        ])
        .args(["-c:a:0", "aac", "-c:a:1", "ac3", "-c:a:2", "aac"])
        .args(["-metadata:s:a:0", "language=jpn"])
        .args(["-metadata:s:a:1", "language=eng"])
        .args(["-metadata:s:a:1", "title=Commentary"])
        .args(["-metadata:s:a:2", "language=eng"])
        .args(["-disposition:a:0", "default"])
        .args(["-disposition:a:1", "0"])
        .args(["-disposition:a:2", "0"])
        .arg(dest)
        .status()
        .await
        .unwrap();
    assert!(status.success(), "fixture generation failed");
}

fn with(v: Value) -> BTreeMap<String, Value> {
    serde_json::from_value(v).unwrap()
}

/// (language, codec, default flag) of each audio stream, in output order.
fn audio_summary(probe: &Value) -> Vec<(String, String, i64)> {
    probe["streams"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|s| s["codec_type"] == "audio")
        .map(|s| {
            (
                s["tags"]["language"].as_str().unwrap_or("").to_string(),
                s["codec_name"].as_str().unwrap().to_string(),
                s["disposition"]["default"].as_i64().unwrap(),
            )
        })
        .collect()
}

async fn run_chain(src: &Path, reorder: Value) -> Value {
    let mut ctx = Context::for_file(src.to_string_lossy());
    let mut cb = |_: StepProgress| {};
    let none = BTreeMap::new();
    ProbeStep.execute(&none, &mut ctx, &mut cb).await.unwrap();
    PlanInitStep
        .execute(&none, &mut ctx, &mut cb)
        .await
        .unwrap();
    PlanAudioReorderStep
        .execute(&with(reorder), &mut ctx, &mut cb)
        .await
        .unwrap();
    PlanExecuteStep {
        hw: DeviceRegistry::empty(),
        ffmpeg_caps: Arc::new(FfmpegCaps::default()),
    }
    .execute(&none, &mut ctx, &mut cb)
    .await
    .unwrap();
    let out = ctx.steps["transcode"]["output_path"].as_str().unwrap();
    ffprobe_json(Path::new(out)).await.unwrap()
}

#[tokio::test]
async fn reorders_audio_and_moves_the_default_flag() {
    let dir = tempdir().unwrap();
    let src = dir.path().join("Movie.mkv");
    make_multi_audio_mkv(&src).await;

    // Precondition: the source really is jpn-first with jpn as default.
    let before = audio_summary(&ffprobe_json(&src).await.unwrap());
    assert_eq!(
        before,
        vec![
            ("jpn".into(), "aac".into(), 1),
            ("eng".into(), "ac3".into(), 0),
            ("eng".into(), "aac".into(), 0),
        ]
    );

    let out = run_chain(
        &src,
        json!({"languages": ["eng", "jpn"], "commentary_last": true}),
    )
    .await;

    // eng first (the commentary excepted), then jpn; commentary_last sends
    // the eng commentary behind everything. The new first track is default.
    assert_eq!(
        audio_summary(&out),
        vec![
            ("eng".into(), "aac".into(), 1),
            ("jpn".into(), "aac".into(), 0),
            ("eng".into(), "ac3".into(), 0),
        ],
        "{out}"
    );
    // Video is untouched and still first.
    assert_eq!(out["streams"][0]["codec_type"], "video");
}

#[tokio::test]
async fn set_default_false_keeps_the_source_dispositions() {
    let dir = tempdir().unwrap();
    let src = dir.path().join("Movie.mkv");
    make_multi_audio_mkv(&src).await;

    let out = run_chain(&src, json!({"languages": ["eng"], "set_default": false})).await;

    // eng tracks first, but the flag stays with the jpn track.
    assert_eq!(
        audio_summary(&out),
        vec![
            ("eng".into(), "ac3".into(), 0),
            ("eng".into(), "aac".into(), 0),
            ("jpn".into(), "aac".into(), 1),
        ],
        "{out}"
    );
}

#[tokio::test]
async fn a_later_drop_step_does_not_break_the_order() {
    // plan.audio.reorder runs before another step removes a stream; the
    // order list then names a stream that is no longer mapped.
    let dir = tempdir().unwrap();
    let src = dir.path().join("Movie.mkv");
    make_multi_audio_mkv(&src).await;

    let mut ctx = Context::for_file(src.to_string_lossy());
    let mut cb = |_: StepProgress| {};
    let none = BTreeMap::new();
    ProbeStep.execute(&none, &mut ctx, &mut cb).await.unwrap();
    PlanInitStep
        .execute(&none, &mut ctx, &mut cb)
        .await
        .unwrap();
    PlanAudioReorderStep
        .execute(&with(json!({"languages": ["eng"]})), &mut ctx, &mut cb)
        .await
        .unwrap();
    // Drop audio stream 2 (the eng ac3 commentary) after the reorder.
    let mut plan = transcoderr::flow::plan::require_plan(&ctx).unwrap();
    plan.stream_keep.insert(2, false);
    transcoderr::flow::plan::save_plan(&mut ctx, &plan);
    PlanExecuteStep {
        hw: DeviceRegistry::empty(),
        ffmpeg_caps: Arc::new(FfmpegCaps::default()),
    }
    .execute(&none, &mut ctx, &mut cb)
    .await
    .unwrap();

    let out_path = ctx.steps["transcode"]["output_path"].as_str().unwrap();
    let out = ffprobe_json(Path::new(out_path)).await.unwrap();
    assert_eq!(
        audio_summary(&out),
        vec![
            ("eng".into(), "aac".into(), 1),
            ("jpn".into(), "aac".into(), 0),
        ],
        "{out}"
    );
}
