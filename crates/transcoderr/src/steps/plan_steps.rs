//! All `plan.*` mutator steps. Each one tweaks `ctx.steps["_plan"]` (the
//! `StreamPlan`) without spawning ffmpeg. The single `plan.execute` step
//! (in `plan_execute.rs`) materializes the plan into one ffmpeg invocation.

use crate::flow::plan::{require_plan, save_plan, AddedAudio, StreamPlan, VideoMode};
use crate::flow::Context;
use crate::steps::{Step, StepProgress};
use async_trait::async_trait;
use serde_json::Value;
use std::collections::BTreeMap;

/// Subtitle codec allowlists per output container. Streams whose codec
/// isn't in the list for the planned container get dropped by
/// `plan.subs.drop_unsupported` -- otherwise ffmpeg fails at mux time
/// with "Function not implemented" because we use `-c:s copy` and don't
/// transcode subs.
///
/// `mov_text` is MP4/MOV native and is rejected by the MKV muxer. The
/// rest are MKV-friendly text/image subs that don't go into MP4. WebM
/// only takes `webvtt`.
const SUB_CODECS_MKV: &[&str] = &[
    "srt",
    "subrip",
    "ass",
    "ssa",
    "hdmv_pgs_subtitle",
    "pgssub",
    "dvd_subtitle",
    "dvdsub",
    "dvb_subtitle",
    "webvtt",
];
const SUB_CODECS_MP4: &[&str] = &["mov_text"];
const SUB_CODECS_WEBM: &[&str] = &["webvtt"];

/// Lookup: container -> codec allowlist. Unknown containers fall through
/// to the MKV list (least-destructive default -- a future container
/// addition won't silently strip every subtitle stream from operators'
/// flows). The caller logs which list it picked.
fn supported_sub_codecs(container: &str) -> (&'static [&'static str], bool) {
    match container.to_lowercase().as_str() {
        "mkv" | "matroska" => (SUB_CODECS_MKV, true),
        "mp4" | "m4v" | "mov" | "mov_text" => (SUB_CODECS_MP4, true),
        "webm" => (SUB_CODECS_WEBM, true),
        _ => (SUB_CODECS_MKV, false),
    }
}

const PLAYABLE_AUDIO: &[&str] = &["aac", "ac3", "eac3", "mp3", "opus"];

/// Commentary tracks shouldn't satisfy the "wanted audio codec" check — a
/// director's commentary in AC3 6ch eng is not a usable main audio track,
/// even though it matches the codec/channels/language spec on paper. We
/// detect commentary by either the `disposition.comment=1` flag (set by some
/// muxers) or a "comment(ary)" substring in the title.
fn is_commentary(s: &Value) -> bool {
    let comment_disp = s
        .get("disposition")
        .and_then(|d| d.get("comment"))
        .and_then(|v| v.as_i64())
        == Some(1);
    let title = s
        .get("tags")
        .and_then(|t| t.get("title"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_lowercase();
    comment_disp || title.contains("comment")
}

fn audio_lang_matches_target(s: &Value, target_lang: &str) -> bool {
    let lang = s
        .get("tags")
        .and_then(|t| t.get("language"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_lowercase();
    lang == target_lang || lang.is_empty() || lang == "und"
}

/// True when ffmpeg tagged the stream with a Lavc encoder — i.e. we added
/// it in a prior transcoderr pass. Used to replace mis-seeded re-encodes.
fn is_lavc_encoded(s: &Value) -> bool {
    s.get("tags")
        .and_then(|t| t.get("ENCODER"))
        .and_then(|v| v.as_str())
        .is_some_and(|e| e.contains("Lavc"))
}

fn matches_audio_target(
    s: &Value,
    target_codec: &str,
    target_channels: i64,
    target_lang: &str,
) -> bool {
    if is_commentary(s) {
        return false;
    }
    let codec = s
        .get("codec_name")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_lowercase();
    let ch = s.get("channels").and_then(|v| v.as_i64()).unwrap_or(0);
    codec == target_codec && ch >= target_channels && audio_lang_matches_target(s, target_lang)
}

/// Pick the seed stream for a newly-encoded audio track. Prefer
/// non-commentary streams in the target language; fall back to any
/// language only when none match. Among candidates, take highest channels.
fn pick_audio_seed<'a>(
    streams: impl Iterator<Item = &'a Value>,
    target_lang: &str,
) -> Option<&'a Value> {
    let non_commentary: Vec<&Value> = streams.filter(|s| !is_commentary(s)).collect();
    let in_target: Vec<&&Value> = non_commentary
        .iter()
        .filter(|s| audio_lang_matches_target(s, target_lang))
        .collect();
    let pool: Vec<&&Value> = if in_target.is_empty() {
        non_commentary.iter().collect()
    } else {
        in_target
    };
    pool.into_iter()
        .max_by_key(|s| s.get("channels").and_then(|v| v.as_i64()).unwrap_or(0))
        .copied()
}

fn channel_layout_label(channels: i64) -> String {
    match channels {
        1 => "Mono".into(),
        2 => "Stereo".into(),
        6 => "5.1".into(),
        8 => "7.1".into(),
        n => format!("{n}ch"),
    }
}

/// Returns `Some("hdr10")` | `Some("hlg")` | `None` based on the first
/// video stream's `color_transfer` field. Dolby Vision detection (via
/// stream side data) is deferred — for now we treat DV the same as the
/// base HDR10 layer it falls back to.
fn detect_hdr_kind(probe: &serde_json::Value) -> Option<&'static str> {
    let streams = probe.get("streams")?.as_array()?;
    for s in streams {
        if s.get("codec_type")?.as_str()? != "video" {
            continue;
        }
        let transfer = s.get("color_transfer")?.as_str()?;
        return match transfer {
            "smpte2084" => Some("hdr10"),
            "arib-std-b67" => Some("hlg"),
            _ => None,
        };
    }
    None
}

// ---------------------------------------------------------------------------
// plan.init — seeds StreamPlan from probe (every stream copied, container=mkv)
// ---------------------------------------------------------------------------

pub struct PlanInitStep;

#[async_trait]
impl Step for PlanInitStep {
    fn name(&self) -> &'static str {
        "plan.init"
    }

    fn with_schema(&self) -> Option<Value> {
        Some(super::schemas::empty_schema())
    }

    async fn execute(
        &self,
        _with: &BTreeMap<String, Value>,
        ctx: &mut Context,
        on_progress: &mut (dyn FnMut(StepProgress) + Send),
    ) -> anyhow::Result<()> {
        let probe = ctx
            .probe
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("plan.init: no probe data; run `probe` first"))?;
        let plan = StreamPlan::from_probe(probe);
        let kept = plan.kept_indices().len();
        save_plan(ctx, &plan);
        on_progress(StepProgress::Log(format!(
            "plan.init: seeded plan with {} streams, container=mkv, video=copy",
            kept
        )));
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// plan.input.tolerate_errors — append -err_detect ignore_err -fflags +discardcorrupt
// ---------------------------------------------------------------------------

pub struct PlanTolerateErrorsStep;

#[async_trait]
impl Step for PlanTolerateErrorsStep {
    fn name(&self) -> &'static str {
        "plan.input.tolerate_errors"
    }

    fn with_schema(&self) -> Option<Value> {
        Some(super::schemas::empty_schema())
    }

    async fn execute(
        &self,
        _with: &BTreeMap<String, Value>,
        ctx: &mut Context,
        on_progress: &mut (dyn FnMut(StepProgress) + Send),
    ) -> anyhow::Result<()> {
        let mut plan = require_plan(ctx)?;
        for arg in ["-err_detect", "ignore_err", "-fflags", "+discardcorrupt"] {
            if !plan.global_input_args.iter().any(|a| a == arg) {
                plan.global_input_args.push(arg.to_string());
            }
        }
        save_plan(ctx, &plan);
        on_progress(StepProgress::Log(
            "plan.input.tolerate_errors: enabled".into(),
        ));
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// plan.streams.drop_cover_art — mark video streams with attached_pic=1 as removed
// ---------------------------------------------------------------------------

pub struct PlanDropCoverArtStep;

#[async_trait]
impl Step for PlanDropCoverArtStep {
    fn name(&self) -> &'static str {
        "plan.streams.drop_cover_art"
    }

    fn with_schema(&self) -> Option<Value> {
        Some(super::schemas::empty_schema())
    }

    async fn execute(
        &self,
        _with: &BTreeMap<String, Value>,
        ctx: &mut Context,
        on_progress: &mut (dyn FnMut(StepProgress) + Send),
    ) -> anyhow::Result<()> {
        let probe = ctx
            .probe
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("plan.streams.drop_cover_art: no probe data"))?
            .clone();
        let mut plan = require_plan(ctx)?;
        let dropped = plan.drop_streams_where(&probe, |s| {
            s.get("disposition")
                .and_then(|d| d.get("attached_pic"))
                .and_then(|v| v.as_i64())
                == Some(1)
        });
        save_plan(ctx, &plan);
        on_progress(StepProgress::Log(format!(
            "plan.streams.drop_cover_art: dropped {dropped} cover-art stream(s)"
        )));
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// plan.streams.drop_data — drop every data stream
// ---------------------------------------------------------------------------

pub struct PlanDropDataStep;

#[async_trait]
impl Step for PlanDropDataStep {
    fn name(&self) -> &'static str {
        "plan.streams.drop_data"
    }

    fn with_schema(&self) -> Option<Value> {
        Some(super::schemas::empty_schema())
    }

    async fn execute(
        &self,
        _with: &BTreeMap<String, Value>,
        ctx: &mut Context,
        on_progress: &mut (dyn FnMut(StepProgress) + Send),
    ) -> anyhow::Result<()> {
        let probe = ctx
            .probe
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("plan.streams.drop_data: no probe data"))?
            .clone();
        let mut plan = require_plan(ctx)?;
        let dropped = plan.drop_streams_where(&probe, |s| {
            s.get("codec_type").and_then(|v| v.as_str()) == Some("data")
        });
        save_plan(ctx, &plan);
        on_progress(StepProgress::Log(format!(
            "plan.streams.drop_data: dropped {dropped} data stream(s)"
        )));
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// plan.subs.drop_unsupported — drop subtitles whose codec isn't in the allowlist
// ---------------------------------------------------------------------------

pub struct PlanDropUnsupportedSubsStep;

#[async_trait]
impl Step for PlanDropUnsupportedSubsStep {
    fn name(&self) -> &'static str {
        "plan.subs.drop_unsupported"
    }

    fn with_schema(&self) -> Option<Value> {
        Some(super::schemas::empty_schema())
    }

    async fn execute(
        &self,
        _with: &BTreeMap<String, Value>,
        ctx: &mut Context,
        on_progress: &mut (dyn FnMut(StepProgress) + Send),
    ) -> anyhow::Result<()> {
        let probe = ctx
            .probe
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("plan.subs.drop_unsupported: no probe data"))?
            .clone();
        let mut plan = require_plan(ctx)?;
        let (allowed, recognized) = supported_sub_codecs(&plan.container);
        if !recognized {
            on_progress(StepProgress::Log(format!(
                "plan.subs.drop_unsupported: container {:?} not in the per-container allowlist; \
                 falling back to MKV codecs -- ffmpeg may still reject incompatible streams at mux time",
                plan.container
            )));
        }
        let container = plan.container.clone();
        let dropped = plan.drop_streams_where(&probe, |s| {
            if s.get("codec_type").and_then(|v| v.as_str()) != Some("subtitle") {
                return false;
            }
            let codec = s
                .get("codec_name")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_lowercase();
            !allowed.contains(&codec.as_str())
        });
        save_plan(ctx, &plan);
        on_progress(StepProgress::Log(format!(
            "plan.subs.drop_unsupported: container={container}, dropped {dropped} stream(s)"
        )));
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// plan.container — set output container (e.g. "mkv", "mp4")
// ---------------------------------------------------------------------------

pub struct PlanContainerStep;

#[async_trait]
impl Step for PlanContainerStep {
    fn name(&self) -> &'static str {
        "plan.container"
    }

    fn with_schema(&self) -> Option<Value> {
        Some(super::schemas::plan_container_schema())
    }

    async fn execute(
        &self,
        with: &BTreeMap<String, Value>,
        ctx: &mut Context,
        on_progress: &mut (dyn FnMut(StepProgress) + Send),
    ) -> anyhow::Result<()> {
        let container = with
            .get("container")
            .or_else(|| with.get("name"))
            .and_then(|v| v.as_str())
            .ok_or_else(|| {
                anyhow::anyhow!("plan.container: missing `container` (or `name`) — e.g. mkv, mp4")
            })?;
        let mut plan = require_plan(ctx)?;
        plan.container = container.to_string();
        save_plan(ctx, &plan);
        on_progress(StepProgress::Log(format!("plan.container: {container}")));
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// plan.video.encode — mark video for re-encode (codec/crf/preset/hw/preserve_10bit)
// ---------------------------------------------------------------------------

pub struct PlanVideoEncodeStep;

#[async_trait]
impl Step for PlanVideoEncodeStep {
    fn name(&self) -> &'static str {
        "plan.video.encode"
    }

    fn with_schema(&self) -> Option<Value> {
        Some(super::schemas::plan_video_encode_schema())
    }

    async fn execute(
        &self,
        with: &BTreeMap<String, Value>,
        ctx: &mut Context,
        on_progress: &mut (dyn FnMut(StepProgress) + Send),
    ) -> anyhow::Result<()> {
        let codec = with
            .get("codec")
            .and_then(|v| v.as_str())
            .unwrap_or("x265")
            .to_string();
        let crf = with.get("crf").and_then(|v| v.as_i64());
        let preset = with
            .get("preset")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string());
        let preserve_10bit = with
            .get("preserve_10bit")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let hw_block = with.get("hw").cloned().unwrap_or(Value::Null);
        let prefer = hw_block
            .get("prefer")
            .and_then(|v| v.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str().map(|s| s.to_string()))
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let cpu_fallback = hw_block.get("fallback").and_then(|v| v.as_str()) == Some("cpu");

        let mut plan = require_plan(ctx)?;
        plan.video.mode = VideoMode::Encode {
            codec: codec.clone(),
        };
        plan.video.crf = crf;
        plan.video.preset = preset;
        plan.video.preserve_10bit = preserve_10bit;
        plan.video.hw_prefer = prefer.clone();
        plan.video.hw_fallback_cpu = cpu_fallback;
        save_plan(ctx, &plan);
        on_progress(StepProgress::Log(format!(
            "plan.video.encode: {codec} crf={:?} preset={:?} hw_prefer={:?} fallback_cpu={cpu_fallback}",
            crf, plan.video.preset, prefer
        )));
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// plan.video.tonemap — mark HDR sources for HDR→SDR conversion at execute time
// ---------------------------------------------------------------------------

pub struct PlanVideoTonemapStep;

#[async_trait]
impl Step for PlanVideoTonemapStep {
    fn name(&self) -> &'static str {
        "plan.video.tonemap"
    }

    fn with_schema(&self) -> Option<Value> {
        Some(super::schemas::plan_video_tonemap_schema())
    }

    async fn execute(
        &self,
        with: &BTreeMap<String, Value>,
        ctx: &mut Context,
        on_progress: &mut (dyn FnMut(StepProgress) + Send),
    ) -> anyhow::Result<()> {
        let probe = ctx
            .probe
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("plan.video.tonemap: no probe data"))?
            .clone();

        let Some(kind) = detect_hdr_kind(&probe) else {
            on_progress(StepProgress::Log(
                "plan.video.tonemap: no HDR detected, skipping".into(),
            ));
            return Ok(());
        };

        let engine: crate::flow::plan::TonemapEngine = with
            .get("engine")
            .and_then(|v| v.as_str())
            .map(parse_tonemap_engine)
            .unwrap_or(crate::flow::plan::TonemapEngine::Auto);

        let mut plan = require_plan(ctx)?;
        plan.video.tonemap = Some(crate::flow::plan::TonemapPlan {
            engine,
            source_kind: kind.to_string(),
        });
        save_plan(ctx, &plan);

        on_progress(StepProgress::Log(format!(
            "plan.video.tonemap: {kind} source detected, engine={engine:?}"
        )));
        Ok(())
    }
}

fn parse_tonemap_engine(s: &str) -> crate::flow::plan::TonemapEngine {
    use crate::flow::plan::TonemapEngine;
    match s {
        "libplacebo" => TonemapEngine::Libplacebo,
        "zscale" => TonemapEngine::Zscale,
        // "auto" or anything unrecognized → Auto. The serde rename_all is
        // snake_case, so the YAML strings line up.
        _ => TonemapEngine::Auto,
    }
}

// ---------------------------------------------------------------------------
// plan.audio.ensure — add a transcoded audio stream if no existing track meets the spec
// ---------------------------------------------------------------------------

pub struct PlanAudioEnsureStep;

#[async_trait]
impl Step for PlanAudioEnsureStep {
    fn name(&self) -> &'static str {
        "plan.audio.ensure"
    }

    fn with_schema(&self) -> Option<Value> {
        Some(super::schemas::plan_audio_ensure_schema())
    }

    async fn execute(
        &self,
        with: &BTreeMap<String, Value>,
        ctx: &mut Context,
        on_progress: &mut (dyn FnMut(StepProgress) + Send),
    ) -> anyhow::Result<()> {
        let target_codec = with
            .get("codec")
            .and_then(|v| v.as_str())
            .unwrap_or("ac3")
            .to_string();
        let target_lang = with
            .get("language")
            .and_then(|v| v.as_str())
            .unwrap_or("eng")
            .to_string();
        let target_channels = with.get("channels").and_then(|v| v.as_i64()).unwrap_or(6);
        let dedupe = with.get("dedupe").and_then(|v| v.as_bool()).unwrap_or(true);

        let probe = ctx
            .probe
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("plan.audio.ensure: no probe data"))?
            .clone();
        let mut plan = require_plan(ctx)?;

        let streams = probe
            .get("streams")
            .and_then(|s| s.as_array())
            .cloned()
            .unwrap_or_default();

        // Existing audio tracks (kept ones only — we don't want to dedupe against
        // a track another step has already marked for removal).
        let existing_audio: Vec<&Value> = streams
            .iter()
            .filter(|s| {
                let idx = s.get("index").and_then(|v| v.as_i64()).unwrap_or(-1);
                let kept = plan.stream_keep.get(&idx).copied().unwrap_or(true);
                kept && s.get("codec_type").and_then(|v| v.as_str()) == Some("audio")
            })
            .collect();

        let mut native_target = false;
        let mut lavc_targets = vec![];
        for s in &existing_audio {
            if !matches_audio_target(s, &target_codec, target_channels, &target_lang) {
                continue;
            }
            let idx = s.get("index").and_then(|v| v.as_i64()).unwrap_or(-1);
            if is_lavc_encoded(s) {
                lavc_targets.push(idx);
            } else {
                native_target = true;
            }
        }

        if native_target {
            on_progress(StepProgress::Log(format!(
                "plan.audio.ensure: existing {target_codec} {target_channels}ch [{target_lang}] track found; nothing to add"
            )));
            save_plan(ctx, &plan);
            return Ok(());
        }

        if !lavc_targets.is_empty() {
            for idx in &lavc_targets {
                plan.stream_keep.insert(*idx, false);
            }
            on_progress(StepProgress::Log(format!(
                "plan.audio.ensure: replacing lavc-encoded {target_codec} [{target_lang}] track(s) {lavc_targets:?}"
            )));
        }

        let seed = pick_audio_seed(
            existing_audio.iter().copied().filter(|s| {
                let idx = s.get("index").and_then(|v| v.as_i64()).unwrap_or(-1);
                plan.stream_keep.get(&idx).copied().unwrap_or(true)
            }),
            &target_lang,
        )
        .ok_or_else(|| {
            anyhow::anyhow!("plan.audio.ensure: no non-commentary audio stream to seed from")
        })?;
        let seed_index = seed.get("index").and_then(|v| v.as_i64()).unwrap_or(-1);
        let seed_ch = seed.get("channels").and_then(|v| v.as_i64()).unwrap_or(0);

        // Dedupe: skip add when an existing playable track in the target
        // language already covers the channel count. Foreign-language AC3
        // tracks must not satisfy dedupe when we're ensuring English.
        // Skip dedupe when replacing a prior lavc mis-encode — we need the
        // fresh track even if e.g. English DTS already covers 6ch.
        if dedupe && lavc_targets.is_empty() {
            let playable_max = existing_audio
                .iter()
                .copied()
                .filter(|s| !is_commentary(s))
                .filter(|s| {
                    let codec = s
                        .get("codec_name")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_lowercase();
                    PLAYABLE_AUDIO.contains(&codec.as_str())
                })
                .filter(|s| audio_lang_matches_target(s, &target_lang))
                .filter_map(|s| s.get("channels").and_then(|v| v.as_i64()))
                .max()
                .unwrap_or(0);
            if target_channels <= playable_max {
                on_progress(StepProgress::Log(format!(
                    "plan.audio.ensure: dedupe skip (existing playable {playable_max}ch [{target_lang}] >= target {target_channels}ch)"
                )));
                save_plan(ctx, &plan);
                return Ok(());
            }
        }

        let title = format!(
            "{} {}",
            target_codec.to_uppercase(),
            channel_layout_label(target_channels)
        );
        plan.audio_added.push(AddedAudio {
            seed_index,
            codec: target_codec.clone(),
            channels: target_channels,
            language: target_lang.clone(),
            title: title.clone(),
        });
        save_plan(ctx, &plan);
        on_progress(StepProgress::Log(format!(
            "plan.audio.ensure: + {target_codec} {target_channels}ch [{target_lang}] from source stream {seed_index} (seed had {seed_ch}ch), title={title:?}"
        )));
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// plan.audio.reorder — choose the order of the output audio streams
// ---------------------------------------------------------------------------

/// Read `with[key]` as a list of lower-cased strings. Absent -> empty list;
/// present but not a list of strings -> error, so a typo in a flow surfaces
/// instead of silently reordering nothing.
fn lowercase_string_list(with: &BTreeMap<String, Value>, key: &str) -> anyhow::Result<Vec<String>> {
    let Some(v) = with.get(key) else {
        return Ok(vec![]);
    };
    let arr = v
        .as_array()
        .ok_or_else(|| anyhow::anyhow!("plan.audio.reorder: `{key}` must be a list of strings"))?;
    arr.iter()
        .map(|x| {
            x.as_str().map(|s| s.to_lowercase()).ok_or_else(|| {
                anyhow::anyhow!("plan.audio.reorder: `{key}` must be a list of strings")
            })
        })
        .collect()
}

pub struct PlanAudioReorderStep;

#[async_trait]
impl Step for PlanAudioReorderStep {
    fn name(&self) -> &'static str {
        "plan.audio.reorder"
    }

    fn with_schema(&self) -> Option<Value> {
        Some(super::schemas::plan_audio_reorder_schema())
    }

    async fn execute(
        &self,
        with: &BTreeMap<String, Value>,
        ctx: &mut Context,
        on_progress: &mut (dyn FnMut(StepProgress) + Send),
    ) -> anyhow::Result<()> {
        let languages = lowercase_string_list(with, "languages")?;
        let codecs = lowercase_string_list(with, "codecs")?;
        let commentary_last = with
            .get("commentary_last")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let set_default = with
            .get("set_default")
            .and_then(|v| v.as_bool())
            .unwrap_or(true);

        if languages.is_empty() && codecs.is_empty() && !commentary_last {
            anyhow::bail!(
                "plan.audio.reorder: nothing to order by; set `languages`, `codecs` or `commentary_last`"
            );
        }

        let probe = ctx
            .probe
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("plan.audio.reorder: no probe data"))?
            .clone();
        let mut plan = require_plan(ctx)?;

        // Audio streams another step has already dropped have no position to
        // choose, so only the kept ones take part.
        let mut audio: Vec<&Value> = probe
            .get("streams")
            .and_then(|s| s.as_array())
            .map(|streams| {
                streams
                    .iter()
                    .filter(|s| s.get("codec_type").and_then(|v| v.as_str()) == Some("audio"))
                    .filter(|s| {
                        let idx = s.get("index").and_then(|v| v.as_i64()).unwrap_or(-1);
                        idx >= 0 && plan.stream_keep.get(&idx).copied().unwrap_or(true)
                    })
                    .collect()
            })
            .unwrap_or_default();

        if audio.is_empty() {
            on_progress(StepProgress::Log(
                "plan.audio.reorder: no audio streams in the plan; nothing to reorder".into(),
            ));
            return Ok(());
        }

        // Rank of `value` in `list`; anything unlisted sorts after every
        // listed value. `sort_by_key` is stable, so ties keep input order.
        let rank = |list: &[String], value: &str| {
            list.iter().position(|l| l == value).unwrap_or(list.len())
        };
        audio.sort_by_key(|s| {
            let lang = s
                .get("tags")
                .and_then(|t| t.get("language"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_lowercase();
            let codec = s
                .get("codec_name")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_lowercase();
            (
                commentary_last && is_commentary(s),
                rank(&languages, &lang),
                rank(&codecs, &codec),
            )
        });

        let order: Vec<i64> = audio
            .iter()
            .filter_map(|s| s.get("index").and_then(|v| v.as_i64()))
            .collect();
        plan.audio_order = Some(order.clone());
        plan.audio_default_first = set_default;
        save_plan(ctx, &plan);
        on_progress(StepProgress::Log(format!(
            "plan.audio.reorder: audio order (input stream indices) = {order:?}{}",
            if set_default {
                ", first marked default"
            } else {
                ""
            }
        )));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::flow::plan::{load_plan, save_plan, StreamPlan, TonemapEngine};
    use serde_json::json;

    #[tokio::test]
    async fn plan_init_seeds_from_probe() {
        let mut ctx = crate::flow::Context::for_file("/x");
        ctx.probe = Some(json!({
            "streams": [
                {"index": 0, "codec_type": "video", "codec_name": "h264"},
                {"index": 1, "codec_type": "audio", "codec_name": "aac"},
                {"index": 2, "codec_type": "subtitle", "codec_name": "subrip"},
            ]
        }));
        let mut events = vec![];
        let mut cb = |e: StepProgress| events.push(e);
        PlanInitStep
            .execute(&Default::default(), &mut ctx, &mut cb)
            .await
            .unwrap();
        let plan = load_plan(&ctx).unwrap();
        assert_eq!(plan.kept_indices(), vec![0, 1, 2]);
        assert_eq!(plan.container, "mkv");
        assert!(matches!(plan.video.mode, VideoMode::Copy));
    }

    #[tokio::test]
    async fn plan_drop_cover_art_marks_attached_pic() {
        let mut ctx = crate::flow::Context::for_file("/x");
        ctx.probe = Some(json!({
            "streams": [
                {"index": 0, "codec_type": "video", "codec_name": "h264", "disposition": {}},
                {"index": 1, "codec_type": "video", "codec_name": "mjpeg", "disposition": {"attached_pic": 1}},
                {"index": 2, "codec_type": "audio", "codec_name": "aac"},
            ]
        }));
        let plan = StreamPlan::from_probe(ctx.probe.as_ref().unwrap());
        save_plan(&mut ctx, &plan);
        let mut cb = |_: StepProgress| {};
        PlanDropCoverArtStep
            .execute(&Default::default(), &mut ctx, &mut cb)
            .await
            .unwrap();
        let plan = load_plan(&ctx).unwrap();
        assert_eq!(plan.kept_indices(), vec![0, 2]);
    }

    #[tokio::test]
    async fn plan_audio_ensure_adds_when_missing() {
        let mut ctx = crate::flow::Context::for_file("/x");
        ctx.probe = Some(json!({
            "streams": [
                {"index": 0, "codec_type": "video"},
                {"index": 1, "codec_type": "audio", "codec_name": "dts", "channels": 6, "tags": {"language": "eng"}},
            ]
        }));
        let plan = StreamPlan::from_probe(ctx.probe.as_ref().unwrap());
        save_plan(&mut ctx, &plan);
        let mut with: BTreeMap<String, Value> = BTreeMap::new();
        with.insert("codec".into(), json!("ac3"));
        with.insert("channels".into(), json!(6));
        with.insert("language".into(), json!("eng"));
        with.insert("dedupe".into(), json!(false));
        let mut cb = |_: StepProgress| {};
        PlanAudioEnsureStep
            .execute(&with, &mut ctx, &mut cb)
            .await
            .unwrap();
        let plan = load_plan(&ctx).unwrap();
        assert_eq!(plan.audio_added.len(), 1);
        assert_eq!(plan.audio_added[0].codec, "ac3");
        assert_eq!(plan.audio_added[0].title, "AC3 5.1");
    }

    #[tokio::test]
    async fn plan_audio_ensure_adds_when_only_foreign_ac3_exists() {
        // Blu-ray remux pattern: English DTS-HD MA + foreign AC3 dubs. Dedupe
        // must not treat the German AC3 as satisfying an English AC3 target.
        let mut ctx = crate::flow::Context::for_file("/x");
        ctx.probe = Some(json!({
            "streams": [
                {"index": 0, "codec_type": "video", "codec_name": "hevc"},
                {"index": 1, "codec_type": "audio", "codec_name": "dts", "channels": 6,
                 "tags": {"language": "eng", "title": "DTS-HD MA 5.1"}},
                {"index": 2, "codec_type": "audio", "codec_name": "ac3", "channels": 6,
                 "tags": {"language": "ger", "title": "DD 5.1"}},
            ]
        }));
        let plan = StreamPlan::from_probe(ctx.probe.as_ref().unwrap());
        save_plan(&mut ctx, &plan);
        let mut with: BTreeMap<String, Value> = BTreeMap::new();
        with.insert("codec".into(), json!("ac3"));
        with.insert("channels".into(), json!(6));
        with.insert("language".into(), json!("eng"));
        with.insert("dedupe".into(), json!(true));
        let mut cb = |_: StepProgress| {};
        PlanAudioEnsureStep
            .execute(&with, &mut ctx, &mut cb)
            .await
            .unwrap();
        let plan = load_plan(&ctx).unwrap();
        assert_eq!(plan.audio_added.len(), 1);
        assert_eq!(plan.audio_added[0].seed_index, 1);
        assert_eq!(plan.audio_added[0].language, "eng");
        assert_eq!(plan.audio_added[0].codec, "ac3");
        assert_eq!(plan.audio_added[0].channels, 6);
    }

    #[tokio::test]
    async fn plan_audio_ensure_replaces_lavc_misencoded_target() {
        let mut ctx = crate::flow::Context::for_file("/x");
        ctx.probe = Some(json!({
            "streams": [
                {"index": 0, "codec_type": "video", "codec_name": "hevc"},
                {"index": 1, "codec_type": "audio", "codec_name": "dts", "channels": 6,
                 "tags": {"language": "eng", "title": "DTS-HD MA 5.1"}},
                {"index": 14, "codec_type": "audio", "codec_name": "ac3", "channels": 6,
                 "tags": {"language": "eng", "title": "AC3 5.1", "ENCODER": "Lavc62.28.100 ac3"}},
            ]
        }));
        let plan = StreamPlan::from_probe(ctx.probe.as_ref().unwrap());
        save_plan(&mut ctx, &plan);
        let mut with: BTreeMap<String, Value> = BTreeMap::new();
        with.insert("codec".into(), json!("ac3"));
        with.insert("channels".into(), json!(6));
        with.insert("language".into(), json!("eng"));
        with.insert("dedupe".into(), json!(true));
        let mut cb = |_: StepProgress| {};
        PlanAudioEnsureStep
            .execute(&with, &mut ctx, &mut cb)
            .await
            .unwrap();
        let plan = load_plan(&ctx).unwrap();
        assert_eq!(plan.stream_keep.get(&14), Some(&false));
        assert_eq!(plan.audio_added.len(), 1);
        assert_eq!(plan.audio_added[0].seed_index, 1);
    }

    #[tokio::test]
    async fn plan_audio_ensure_skips_when_already_present() {
        let mut ctx = crate::flow::Context::for_file("/x");
        ctx.probe = Some(json!({
            "streams": [
                {"index": 0, "codec_type": "video"},
                {"index": 1, "codec_type": "audio", "codec_name": "ac3", "channels": 6, "tags": {"language": "eng"}},
            ]
        }));
        let plan = StreamPlan::from_probe(ctx.probe.as_ref().unwrap());
        save_plan(&mut ctx, &plan);
        let mut with: BTreeMap<String, Value> = BTreeMap::new();
        with.insert("codec".into(), json!("ac3"));
        with.insert("channels".into(), json!(6));
        with.insert("language".into(), json!("eng"));
        let mut cb = |_: StepProgress| {};
        PlanAudioEnsureStep
            .execute(&with, &mut ctx, &mut cb)
            .await
            .unwrap();
        let plan = load_plan(&ctx).unwrap();
        assert!(plan.audio_added.is_empty());
    }

    #[tokio::test]
    async fn plan_audio_ensure_does_not_count_commentary_as_target() {
        // Source has DTS-HD MA 5.1 main audio + an AC3 6ch eng COMMENTARY track.
        // The target is AC3 6ch eng. The commentary matches on paper but it's
        // not a usable main track, so audio.ensure must still add a real one.
        // Both commentary and the new track should be present in the plan.
        let mut ctx = crate::flow::Context::for_file("/x");
        ctx.probe = Some(json!({
            "streams": [
                {"index": 0, "codec_type": "video", "codec_name": "h264"},
                {"index": 1, "codec_type": "audio", "codec_name": "dts", "channels": 6,
                 "tags": {"language": "eng", "title": "DTS-HD MA 5.1"}},
                {"index": 2, "codec_type": "audio", "codec_name": "ac3", "channels": 6,
                 "tags": {"language": "eng", "title": "Director's Commentary"},
                 "disposition": {"comment": 1}},
            ]
        }));
        let plan = StreamPlan::from_probe(ctx.probe.as_ref().unwrap());
        save_plan(&mut ctx, &plan);
        let mut with: BTreeMap<String, Value> = BTreeMap::new();
        with.insert("codec".into(), json!("ac3"));
        with.insert("channels".into(), json!(6));
        with.insert("language".into(), json!("eng"));
        with.insert("dedupe".into(), json!(false));
        let mut cb = |_: StepProgress| {};
        PlanAudioEnsureStep
            .execute(&with, &mut ctx, &mut cb)
            .await
            .unwrap();

        let plan = load_plan(&ctx).unwrap();
        // The commentary did NOT satisfy has_target → a new AC3 6ch was added.
        assert_eq!(plan.audio_added.len(), 1);
        // Seed must be the main DTS track (idx 1), not the commentary (idx 2).
        assert_eq!(plan.audio_added[0].seed_index, 1);
        // Both original audio streams (main + commentary) are still kept.
        assert_eq!(plan.kept_indices(), vec![0, 1, 2]);
    }

    #[tokio::test]
    async fn plan_audio_ensure_commentary_detected_via_title_substring() {
        // Some encodes don't set disposition.comment but put "commentary" in
        // the title. The title-substring fallback should still catch it.
        let mut ctx = crate::flow::Context::for_file("/x");
        ctx.probe = Some(json!({
            "streams": [
                {"index": 0, "codec_type": "video"},
                {"index": 1, "codec_type": "audio", "codec_name": "dts", "channels": 6,
                 "tags": {"language": "eng"}},
                {"index": 2, "codec_type": "audio", "codec_name": "ac3", "channels": 6,
                 "tags": {"language": "eng", "title": "Filmmakers' Commentary"}},
            ]
        }));
        let plan = StreamPlan::from_probe(ctx.probe.as_ref().unwrap());
        save_plan(&mut ctx, &plan);
        let mut with: BTreeMap<String, Value> = BTreeMap::new();
        with.insert("codec".into(), json!("ac3"));
        with.insert("channels".into(), json!(6));
        with.insert("language".into(), json!("eng"));
        with.insert("dedupe".into(), json!(false));
        let mut cb = |_: StepProgress| {};
        PlanAudioEnsureStep
            .execute(&with, &mut ctx, &mut cb)
            .await
            .unwrap();
        let plan = load_plan(&ctx).unwrap();
        assert_eq!(
            plan.audio_added.len(),
            1,
            "commentary by title should not satisfy target"
        );
    }

    #[test]
    fn detect_hdr_kind_returns_none_for_sdr_probe() {
        let probe = json!({
            "streams": [{
                "codec_type": "video",
                "color_transfer": "bt709"
            }]
        });
        assert!(detect_hdr_kind(&probe).is_none());
    }

    #[test]
    fn detect_hdr_kind_returns_hdr10_for_smpte2084() {
        let probe = json!({
            "streams": [{
                "codec_type": "video",
                "color_transfer": "smpte2084"
            }]
        });
        assert_eq!(detect_hdr_kind(&probe), Some("hdr10"));
    }

    #[test]
    fn detect_hdr_kind_returns_hlg_for_arib_std_b67() {
        let probe = json!({
            "streams": [{
                "codec_type": "video",
                "color_transfer": "arib-std-b67"
            }]
        });
        assert_eq!(detect_hdr_kind(&probe), Some("hlg"));
    }

    #[test]
    fn detect_hdr_kind_ignores_audio_streams() {
        let probe = json!({
            "streams": [{
                "codec_type": "audio",
                "channels": 6
            }]
        });
        assert!(detect_hdr_kind(&probe).is_none());
    }

    fn seed_empty_plan(ctx: &mut Context) {
        save_plan(ctx, &StreamPlan::default());
    }

    #[tokio::test]
    async fn tonemap_step_skips_sdr_source() {
        let mut ctx = Context::for_file("/m/Movie.mkv");
        seed_empty_plan(&mut ctx);
        ctx.probe = Some(json!({
            "streams": [{"codec_type": "video", "color_transfer": "bt709"}]
        }));

        let mut log_count = 0usize;
        let mut on_progress = |p: StepProgress| {
            if matches!(p, StepProgress::Log(_)) {
                log_count += 1;
            }
        };
        PlanVideoTonemapStep
            .execute(&BTreeMap::new(), &mut ctx, &mut on_progress)
            .await
            .expect("ok");

        let plan = load_plan(&ctx).expect("plan present");
        assert!(plan.video.tonemap.is_none(), "SDR -> no tonemap");
        assert!(log_count >= 1);
    }

    #[tokio::test]
    async fn tonemap_step_marks_hdr10_source() {
        let mut ctx = Context::for_file("/m/Movie.mkv");
        seed_empty_plan(&mut ctx);
        ctx.probe = Some(json!({
            "streams": [{"codec_type": "video", "color_transfer": "smpte2084"}]
        }));

        let mut on_progress = |_p: StepProgress| {};
        PlanVideoTonemapStep
            .execute(&BTreeMap::new(), &mut ctx, &mut on_progress)
            .await
            .expect("ok");

        let plan = load_plan(&ctx).expect("plan present");
        let tm = plan.video.tonemap.expect("HDR10 -> tonemap set");
        assert_eq!(tm.engine, TonemapEngine::Auto);
        assert_eq!(tm.source_kind, "hdr10");
    }

    /// MKV planned (the default): full text+image allowlist; mov_text dropped.
    #[tokio::test]
    async fn drop_unsupported_subs_mkv_keeps_text_and_image_subs_drops_mov_text() {
        let mut ctx = Context::for_file("/x");
        ctx.probe = Some(json!({
            "streams": [
                {"index": 0, "codec_type": "video", "codec_name": "h264"},
                {"index": 1, "codec_type": "subtitle", "codec_name": "subrip"},
                {"index": 2, "codec_type": "subtitle", "codec_name": "ass"},
                {"index": 3, "codec_type": "subtitle", "codec_name": "hdmv_pgs_subtitle"},
                {"index": 4, "codec_type": "subtitle", "codec_name": "mov_text"},
            ]
        }));
        let plan = StreamPlan::from_probe(ctx.probe.as_ref().unwrap());
        save_plan(&mut ctx, &plan);

        let mut cb = |_: StepProgress| {};
        PlanDropUnsupportedSubsStep
            .execute(&Default::default(), &mut ctx, &mut cb)
            .await
            .unwrap();
        let plan = load_plan(&ctx).unwrap();
        // 0 video, 1 subrip, 2 ass, 3 pgs survive; 4 mov_text dropped.
        assert_eq!(plan.kept_indices(), vec![0, 1, 2, 3]);
    }

    /// MP4 planned: only mov_text survives. Everything else gets dropped
    /// because we use `-c:s copy` and ffmpeg can't mux subrip / ass / pgs
    /// into MP4.
    #[tokio::test]
    async fn drop_unsupported_subs_mp4_only_keeps_mov_text() {
        let mut ctx = Context::for_file("/x");
        ctx.probe = Some(json!({
            "streams": [
                {"index": 0, "codec_type": "video", "codec_name": "h264"},
                {"index": 1, "codec_type": "subtitle", "codec_name": "subrip"},
                {"index": 2, "codec_type": "subtitle", "codec_name": "ass"},
                {"index": 3, "codec_type": "subtitle", "codec_name": "mov_text"},
            ]
        }));
        let mut plan = StreamPlan::from_probe(ctx.probe.as_ref().unwrap());
        plan.container = "mp4".into();
        save_plan(&mut ctx, &plan);

        let mut cb = |_: StepProgress| {};
        PlanDropUnsupportedSubsStep
            .execute(&Default::default(), &mut ctx, &mut cb)
            .await
            .unwrap();
        let plan = load_plan(&ctx).unwrap();
        assert_eq!(plan.kept_indices(), vec![0, 3]);
    }

    /// WebM planned: only webvtt survives.
    #[tokio::test]
    async fn drop_unsupported_subs_webm_only_keeps_webvtt() {
        let mut ctx = Context::for_file("/x");
        ctx.probe = Some(json!({
            "streams": [
                {"index": 0, "codec_type": "video", "codec_name": "vp9"},
                {"index": 1, "codec_type": "subtitle", "codec_name": "subrip"},
                {"index": 2, "codec_type": "subtitle", "codec_name": "webvtt"},
                {"index": 3, "codec_type": "subtitle", "codec_name": "ass"},
            ]
        }));
        let mut plan = StreamPlan::from_probe(ctx.probe.as_ref().unwrap());
        plan.container = "webm".into();
        save_plan(&mut ctx, &plan);

        let mut cb = |_: StepProgress| {};
        PlanDropUnsupportedSubsStep
            .execute(&Default::default(), &mut ctx, &mut cb)
            .await
            .unwrap();
        let plan = load_plan(&ctx).unwrap();
        assert_eq!(plan.kept_indices(), vec![0, 2]);
    }

    /// Unrecognized container: the step falls back to the MKV allowlist
    /// (least-surprising default) and emits a warning log line so the
    /// operator sees what happened in the run timeline.
    #[tokio::test]
    async fn drop_unsupported_subs_unknown_container_falls_back_to_mkv_with_warning() {
        let mut ctx = Context::for_file("/x");
        ctx.probe = Some(json!({
            "streams": [
                {"index": 0, "codec_type": "video", "codec_name": "h264"},
                {"index": 1, "codec_type": "subtitle", "codec_name": "subrip"},
                {"index": 2, "codec_type": "subtitle", "codec_name": "mov_text"},
            ]
        }));
        let mut plan = StreamPlan::from_probe(ctx.probe.as_ref().unwrap());
        plan.container = "exotic".into();
        save_plan(&mut ctx, &plan);

        let mut events = vec![];
        let mut cb = |e: StepProgress| events.push(e);
        PlanDropUnsupportedSubsStep
            .execute(&Default::default(), &mut ctx, &mut cb)
            .await
            .unwrap();

        let plan = load_plan(&ctx).unwrap();
        // Falls back to MKV allowlist: subrip kept, mov_text dropped.
        assert_eq!(plan.kept_indices(), vec![0, 1]);
        // Warning log line surfaced.
        assert!(
            events.iter().any(|e| matches!(e, StepProgress::Log(s) if s.contains("not in the per-container allowlist"))),
            "expected fallback warning log line, got: {events:?}"
        );
    }

    #[tokio::test]
    async fn tonemap_step_respects_yaml_engine_override() {
        let mut ctx = Context::for_file("/m/Movie.mkv");
        seed_empty_plan(&mut ctx);
        ctx.probe = Some(json!({
            "streams": [{"codec_type": "video", "color_transfer": "smpte2084"}]
        }));

        let mut with: BTreeMap<String, Value> = BTreeMap::new();
        with.insert("engine".into(), json!("zscale"));

        let mut on_progress = |_p: StepProgress| {};
        PlanVideoTonemapStep
            .execute(&with, &mut ctx, &mut on_progress)
            .await
            .expect("ok");

        let plan = load_plan(&ctx).expect("plan present");
        let tm = plan.video.tonemap.expect("tonemap set");
        assert_eq!(tm.engine, TonemapEngine::Zscale);
    }

    // ---- plan.audio.reorder -------------------------------------------------

    fn reorder_probe() -> Value {
        json!({ "streams": [
            {"index": 0, "codec_type": "video", "codec_name": "h264"},
            {"index": 1, "codec_type": "audio", "codec_name": "aac",
             "tags": {"language": "jpn"}},
            {"index": 2, "codec_type": "audio", "codec_name": "ac3",
             "tags": {"language": "eng", "title": "Director's Commentary"}},
            {"index": 3, "codec_type": "audio", "codec_name": "ac3",
             "tags": {"language": "ENG"}},
            {"index": 4, "codec_type": "audio", "codec_name": "dts"},
            {"index": 5, "codec_type": "subtitle", "codec_name": "subrip"},
        ]})
    }

    async fn run_reorder(
        with: Value,
        mutate: impl FnOnce(&mut StreamPlan),
    ) -> (Context, anyhow::Result<()>) {
        let mut ctx = Context::for_file("/m/Movie.mkv");
        ctx.probe = Some(reorder_probe());
        let mut plan = StreamPlan::from_probe(ctx.probe.as_ref().unwrap());
        mutate(&mut plan);
        save_plan(&mut ctx, &plan);
        let with: BTreeMap<String, Value> = serde_json::from_value(with).unwrap();
        let mut cb = |_: StepProgress| {};
        let res = PlanAudioReorderStep.execute(&with, &mut ctx, &mut cb).await;
        (ctx, res)
    }

    #[tokio::test]
    async fn reorder_puts_preferred_languages_first_case_insensitively() {
        let (ctx, res) = run_reorder(json!({"languages": ["eng", "jpn"]}), |_| {}).await;
        res.unwrap();
        let plan = load_plan(&ctx).unwrap();
        // eng (2, then "ENG" 3 in input order), jpn, then untagged dts.
        assert_eq!(plan.audio_order, Some(vec![2, 3, 1, 4]));
        assert!(plan.audio_default_first);
    }

    #[tokio::test]
    async fn reorder_commentary_last_beats_language() {
        let (ctx, res) = run_reorder(
            json!({"languages": ["eng"], "commentary_last": true}),
            |_| {},
        )
        .await;
        res.unwrap();
        let plan = load_plan(&ctx).unwrap();
        // The eng commentary (2) goes after everything else, even jpn/dts.
        assert_eq!(plan.audio_order, Some(vec![3, 1, 4, 2]));
    }

    #[tokio::test]
    async fn reorder_uses_codecs_as_tie_breaker_within_a_language() {
        let (ctx, res) = run_reorder(
            json!({"languages": ["eng"], "codecs": ["dts", "ac3"]}),
            |_| {},
        )
        .await;
        res.unwrap();
        let plan = load_plan(&ctx).unwrap();
        // eng tracks first (2, 3 both ac3 -> input order), then the rest
        // ranked by codec: dts (4) before the unlisted aac (1).
        assert_eq!(plan.audio_order, Some(vec![2, 3, 4, 1]));
    }

    #[tokio::test]
    async fn reorder_ignores_audio_another_step_dropped() {
        let (ctx, res) = run_reorder(json!({"languages": ["jpn"]}), |p| {
            p.stream_keep.insert(1, false);
        })
        .await;
        res.unwrap();
        let plan = load_plan(&ctx).unwrap();
        assert_eq!(plan.audio_order, Some(vec![2, 3, 4]));
    }

    #[tokio::test]
    async fn reorder_set_default_false_leaves_dispositions_alone() {
        let (ctx, res) =
            run_reorder(json!({"languages": ["eng"], "set_default": false}), |_| {}).await;
        res.unwrap();
        assert!(!load_plan(&ctx).unwrap().audio_default_first);
    }

    #[tokio::test]
    async fn reorder_without_criteria_is_an_error() {
        let (_, res) = run_reorder(json!({}), |_| {}).await;
        let msg = res.unwrap_err().to_string();
        assert!(msg.contains("nothing to order by"), "got {msg}");
    }

    #[tokio::test]
    async fn reorder_rejects_non_list_languages() {
        let (_, res) = run_reorder(json!({"languages": "eng"}), |_| {}).await;
        let msg = res.unwrap_err().to_string();
        assert!(msg.contains("must be a list of strings"), "got {msg}");
    }

    #[tokio::test]
    async fn reorder_requires_a_plan() {
        let mut ctx = Context::for_file("/m/Movie.mkv");
        ctx.probe = Some(reorder_probe());
        let with: BTreeMap<String, Value> =
            serde_json::from_value(json!({"languages": ["eng"]})).unwrap();
        let mut cb = |_: StepProgress| {};
        let err = PlanAudioReorderStep
            .execute(&with, &mut ctx, &mut cb)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("plan.init"), "got {err}");
    }

    #[tokio::test]
    async fn reorder_with_no_audio_is_a_logged_no_op() {
        let mut ctx = Context::for_file("/m/Movie.mkv");
        ctx.probe = Some(json!({"streams": [{"index": 0, "codec_type": "video"}]}));
        let plan = StreamPlan::from_probe(ctx.probe.as_ref().unwrap());
        save_plan(&mut ctx, &plan);
        let with: BTreeMap<String, Value> =
            serde_json::from_value(json!({"languages": ["eng"]})).unwrap();
        let mut events = vec![];
        let mut cb = |e: StepProgress| events.push(e);
        PlanAudioReorderStep
            .execute(&with, &mut ctx, &mut cb)
            .await
            .unwrap();
        assert!(load_plan(&ctx).unwrap().audio_order.is_none());
        assert!(events
            .iter()
            .any(|e| matches!(e, StepProgress::Log(s) if s.contains("nothing to reorder"))));
    }
}
