//! Stream plan: declarative description of what one ffmpeg pass should do.
//!
//! Plan-mutator steps (`plan.video`, `plan.audio.ensure`, `plan.streams.drop_*`,
//! `plan.subs.*`, etc.) build up `ctx.plan` without running ffmpeg. The single
//! `plan.execute` step materializes the plan into ONE ffmpeg invocation. This
//! avoids the multi-pass / multi-tmp problem of the old per-step ffmpeg model
//! and lets users compose orthogonal concerns (audio, subs, cover-art, video)
//! in any order.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct StreamPlan {
    pub container: String,
    pub global_input_args: Vec<String>,

    pub video: VideoPlan,
    /// Per-stream-index decisions for the input. true = include in output.
    pub stream_keep: BTreeMap<i64, bool>,

    /// Brand-new audio streams to add (encoded from a seed input stream).
    pub audio_added: Vec<AddedAudio>,

    /// Desired output order of the *input* audio stream indices, set by
    /// `plan.audio.reorder`. `None` keeps the input order. Indices that a
    /// later step drops are skipped at execute time, and kept audio streams
    /// missing from the list follow in input order, so a stale list can never
    /// lose a stream. Absent in checkpoints written before this field existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio_order: Option<Vec<i64>>,

    /// When true, the first output audio stream gets the `default`
    /// disposition and every other audio stream has it cleared. Without this
    /// a player that honours the flag keeps picking the track that was
    /// default in the source, whatever its new position.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub audio_default_first: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct VideoPlan {
    pub mode: VideoMode,
    pub crf: Option<i64>,
    pub preset: Option<String>,
    pub preserve_10bit: bool,
    pub hw_prefer: Vec<String>,
    pub hw_fallback_cpu: bool,
    /// Set by `plan.video.tonemap` when the source is HDR10 / HLG. None
    /// means no tonemap will be applied. Serialized to `_plan` as
    /// `null` when absent — old checkpoints without this field
    /// deserialize to `None`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tonemap: Option<TonemapPlan>,
}

/// Engine choice for HDR→SDR conversion.
/// - `Auto`: boot-probe picks `Libplacebo` if present, else `Zscale`.
/// - `Libplacebo`: single-filter, GPU-accelerated when available.
/// - `Zscale`: software zscale + tonemap chain. Always available.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TonemapEngine {
    #[default]
    Auto,
    Libplacebo,
    Zscale,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TonemapPlan {
    pub engine: TonemapEngine,
    /// "hdr10" or "hlg" — surfaced in the run UI for clarity.
    pub source_kind: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum VideoMode {
    #[default]
    Copy,
    Encode {
        codec: String,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AddedAudio {
    pub seed_index: i64,
    pub codec: String,
    pub channels: i64,
    pub language: String,
    pub title: String,
}

impl StreamPlan {
    /// Seed the plan from probe data: every stream is initially kept-as-copy,
    /// container defaults to mkv, video is copy.
    pub fn from_probe(probe: &serde_json::Value) -> Self {
        let mut plan = StreamPlan {
            container: "mkv".to_string(),
            ..Default::default()
        };
        if let Some(streams) = probe.get("streams").and_then(|s| s.as_array()) {
            for s in streams {
                let idx = s.get("index").and_then(|v| v.as_i64()).unwrap_or(-1);
                if idx >= 0 {
                    plan.stream_keep.insert(idx, true);
                }
            }
        }
        plan
    }

    /// Drop every input stream where `pred(stream)` returns true.
    pub fn drop_streams_where(
        &mut self,
        probe: &serde_json::Value,
        pred: impl Fn(&serde_json::Value) -> bool,
    ) -> usize {
        let Some(streams) = probe.get("streams").and_then(|s| s.as_array()) else {
            return 0;
        };
        let mut dropped = 0;
        for s in streams {
            let idx = s.get("index").and_then(|v| v.as_i64()).unwrap_or(-1);
            if idx < 0 {
                continue;
            }
            if pred(s) {
                self.stream_keep.insert(idx, false);
                dropped += 1;
            }
        }
        dropped
    }

    pub fn kept_indices(&self) -> Vec<i64> {
        let mut v: Vec<i64> = self
            .stream_keep
            .iter()
            .filter_map(|(idx, keep)| if *keep { Some(*idx) } else { None })
            .collect();
        v.sort();
        v
    }

    /// Kept input stream indices in the order they are mapped to the output.
    ///
    /// Same as [`kept_indices`](Self::kept_indices) unless `audio_order` is
    /// set, in which case the audio streams are permuted among the positions
    /// the kept audio streams already occupy (video, subtitles and data keep
    /// their places).
    pub fn output_order(&self, probe: &serde_json::Value) -> Vec<i64> {
        let kept = self.kept_indices();
        let Some(order) = &self.audio_order else {
            return kept;
        };
        let audio: std::collections::BTreeSet<i64> = probe
            .get("streams")
            .and_then(|s| s.as_array())
            .map(|streams| {
                streams
                    .iter()
                    .filter(|s| s.get("codec_type").and_then(|v| v.as_str()) == Some("audio"))
                    .filter_map(|s| s.get("index").and_then(|v| v.as_i64()))
                    .collect()
            })
            .unwrap_or_default();
        let kept_audio: Vec<i64> = kept.iter().copied().filter(|i| audio.contains(i)).collect();

        let mut ordered: Vec<i64> = Vec::with_capacity(kept_audio.len());
        for idx in order.iter().chain(kept_audio.iter()) {
            if kept_audio.contains(idx) && !ordered.contains(idx) {
                ordered.push(*idx);
            }
        }

        let mut next = ordered.into_iter();
        kept.into_iter()
            .map(|idx| {
                if audio.contains(&idx) {
                    next.next().unwrap_or(idx)
                } else {
                    idx
                }
            })
            .collect()
    }
}

/// Reads `ctx.steps["_plan"]` if present and returns it. Steps that mutate the
/// plan call this to load, then [`save_plan`] to persist.
pub fn load_plan(ctx: &crate::flow::Context) -> Option<StreamPlan> {
    ctx.steps
        .get("_plan")
        .and_then(|v| serde_json::from_value(v.clone()).ok())
}

pub fn save_plan(ctx: &mut crate::flow::Context, plan: &StreamPlan) {
    if let Ok(v) = serde_json::to_value(plan) {
        ctx.steps.insert("_plan".to_string(), v);
    }
}

pub fn require_plan(ctx: &crate::flow::Context) -> anyhow::Result<StreamPlan> {
    load_plan(ctx).ok_or_else(|| {
        anyhow::anyhow!("no plan in context — run `plan.init` first to seed the stream plan")
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn video_plan_serializes_without_tonemap_when_absent() {
        let plan = VideoPlan::default();
        let json = serde_json::to_string(&plan).unwrap();
        // skip_serializing_if drops the field entirely when None.
        assert!(!json.contains("tonemap"), "got {json}");
    }

    #[test]
    fn video_plan_round_trips_with_tonemap() {
        let plan = VideoPlan {
            tonemap: Some(TonemapPlan {
                engine: TonemapEngine::Zscale,
                source_kind: "hdr10".into(),
            }),
            ..VideoPlan::default()
        };
        let json = serde_json::to_string(&plan).unwrap();
        let back: VideoPlan = serde_json::from_str(&json).unwrap();
        assert_eq!(plan.tonemap, back.tonemap);
    }

    #[test]
    fn video_plan_deserializes_old_checkpoint_without_tonemap_field() {
        // Simulates a snapshot persisted by the v0.8.3 binary.
        let json = r#"{
            "mode": "copy",
            "crf": null,
            "preset": null,
            "preserve_10bit": false,
            "hw_prefer": [],
            "hw_fallback_cpu": false
        }"#;
        let plan: VideoPlan = serde_json::from_str(json).unwrap();
        assert!(plan.tonemap.is_none());
    }

    fn probe_va_aaa() -> serde_json::Value {
        serde_json::json!({ "streams": [
            {"index": 0, "codec_type": "video"},
            {"index": 1, "codec_type": "audio"},
            {"index": 2, "codec_type": "audio"},
            {"index": 3, "codec_type": "subtitle"},
            {"index": 4, "codec_type": "audio"},
        ]})
    }

    #[test]
    fn output_order_is_kept_order_without_audio_order() {
        let probe = probe_va_aaa();
        let plan = StreamPlan::from_probe(&probe);
        assert_eq!(plan.output_order(&probe), vec![0, 1, 2, 3, 4]);
    }

    #[test]
    fn output_order_permutes_audio_in_place() {
        let probe = probe_va_aaa();
        let mut plan = StreamPlan::from_probe(&probe);
        plan.audio_order = Some(vec![4, 1, 2]);
        // Video and subtitle keep their slots; audio fills the audio slots.
        assert_eq!(plan.output_order(&probe), vec![0, 4, 1, 3, 2]);
    }

    #[test]
    fn output_order_skips_dropped_and_appends_unlisted_audio() {
        let probe = probe_va_aaa();
        let mut plan = StreamPlan::from_probe(&probe);
        plan.audio_order = Some(vec![4, 2, 99]);
        plan.stream_keep.insert(4, false);
        // 4 was dropped later, 99 never existed, 1 was never listed.
        assert_eq!(plan.output_order(&probe), vec![0, 2, 1, 3]);
    }

    #[test]
    fn output_order_never_loses_or_duplicates_streams() {
        let probe = probe_va_aaa();
        let mut plan = StreamPlan::from_probe(&probe);
        plan.audio_order = Some(vec![2, 2, 4, 4]);
        let mut got = plan.output_order(&probe);
        assert_eq!(got.len(), 5);
        got.sort();
        assert_eq!(got, vec![0, 1, 2, 3, 4]);
    }

    #[test]
    fn plan_without_audio_order_serializes_without_the_new_fields() {
        let json = serde_json::to_string(&StreamPlan::default()).unwrap();
        assert!(!json.contains("audio_order"), "got {json}");
        assert!(!json.contains("audio_default_first"), "got {json}");
    }

    #[test]
    fn plan_deserializes_old_checkpoint_without_audio_order() {
        let json = r#"{
            "container": "mkv",
            "global_input_args": [],
            "video": {"mode": "copy", "crf": null, "preset": null,
                      "preserve_10bit": false, "hw_prefer": [], "hw_fallback_cpu": false},
            "stream_keep": {"0": true},
            "audio_added": []
        }"#;
        let plan: StreamPlan = serde_json::from_str(json).unwrap();
        assert!(plan.audio_order.is_none());
        assert!(!plan.audio_default_first);
    }
}
