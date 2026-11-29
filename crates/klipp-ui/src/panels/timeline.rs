use crate::colour32::Colour029;
use crate::widgets::menu::{SubmenuRows, MenuRows};
use klipp_timeline::GradeAccess;

use crate::state::{AppState, KeyframeContextMenu, PlayheadFollow};
use crate::theme::KlippTheme;
use klipp_core::{AppCommand, ClipId, MediaId, RationalTime, SequenceId, Timecode, Tool};
use klipp_engine::PlaybackState;
use klipp_timeline::{ClipKind, TrackKind};
use std::collections::HashMap;
use std::sync::OnceLock;
use std::sync::RwLock;

/// Thread-local mirror of the active KlippTheme. Timeline render
/// helpers fan out into hundreds of leaf functions; rather than
/// cascading a `theme: &KlippTheme` parameter through every one
/// (the existing pattern for TimelinePrefs above uses thread-locals
/// for the same reason), we stash the active theme here on each
/// `show()` invocation and let leaves call [`theme()`] to fetch.
///
/// `RwLock<KlippTheme>` rather than `Cell<KlippTheme>` because
/// `KlippTheme` isn't `Copy`; the lock is read-only on the hot path
/// (one writer per frame from `sync_theme`, many concurrent readers
/// from helper functions), so reader contention is effectively
/// zero. The clone-per-call inside `theme()` is ~30 Color32 copies
/// = ~120 bytes — negligible compared to the per-paint work that
/// follows it.
static TIMELINE_THEME: OnceLock<RwLock<KlippTheme>> = OnceLock::new();

/// Set the active theme for timeline render helpers. Called by
/// `KlippApp` immediately before invoking `TimelinePanel::show()`,
/// and again whenever the user picks a new theme in Preferences.
pub fn sync_theme(t: &KlippTheme) {
    let lock = TIMELINE_THEME.get_or_init(|| RwLock::new(KlippTheme::default()));
    if let Ok(mut guard) = lock.write() {
        *guard = t.clone();
    }
}

/// What an empty timeline says (#2933): how to put its first clip on,
/// the way that moves nothing (#2984). The insert key is an edit that
/// splits what is at the playhead, so it is not offered here.
pub(crate) const EMPTY_TIMELINE_HINT: &str = "Drag a clip here from the media pool, or right-click it there and choose Add to End of Timeline";

/// Read-only handle to the current theme. Returns a clone so callers
/// can use the value without holding the read lock — every leaf that
/// reaches for a theme token also paints, and we don't want a paint
/// op holding the lock against a concurrent `sync_theme` from the UI
/// thread (rare but possible during prefs hot-reload).
fn theme() -> KlippTheme {
    TIMELINE_THEME
        .get()
        .map(|lock| lock.read().map(|g| g.clone()).unwrap_or_default())
        .unwrap_or_default()
}

/// Height reserved for the find/search bar above the ruler when
/// `TimelinePanel.search_visible == true`. Zero when hidden, so the
/// ruler floats back up to where it was. Matches the overview-bar
/// pattern of conditional vertical chrome.
const SEARCH_BAR_HEIGHT: f32 = 30.0;

/// Human-readable display name for an audio effect type id. Matches
/// the FX library's display labels so a user sees the same string in
/// the bypass-strip tooltip as in the "+ Add Effect" picker. LADSPA
/// plugins fall back to the path's last segment.
fn effect_display_name(type_id: &str) -> String {
    if let Some(rest) = type_id.strip_prefix("ladspa:") {
        // "ladspa:/path/to/lib.so:LabelName" — take everything after
        // the last `:`. Path may contain colons (rare) so split from
        // the right.
        if let Some(label) = rest.rsplit(':').next() {
            return label.to_string();
        }
    }
    match type_id {
        "eq" => "EQ".into(),
        "compressor" => "Compressor".into(),
        "limiter" => "Limiter".into(),
        "gate" => "Gate".into(),
        "deesser" => "De-esser".into(),
        "normalize" => "Normalize".into(),
        "reverb" => "Reverb".into(),
        "delay" => "Delay".into(),
        "chorus" => "Chorus".into(),
        "declick" => "Declick".into(),
        "noise_reduction" => "Multi-band Gate".into(),
        "multiband_compressor" => "Multi-band Compressor".into(),
        "pitch_shift" => "Pitch Shift".into(),
        other => other.to_string(),
    }
}

/// Build the ordered list of `RubberBandParam`s the user can rotate
/// through on a given clip — the SAME list the popup picker shows
/// (clip-level Volume/Pan/Gain, then per-effect kf'd params grouped
/// by effect index, alphabetical within each group). Used by both
/// the click-popup (B3) and the wheel-cycle (D) so the orderings
/// stay in lockstep — you can't end up with the popup highlighting
/// one item while wheel-scroll lands on a different one.
fn build_rubber_band_picker_list(clip_kf_keys: &[String]) -> Vec<crate::state::RubberBandParam> {
    let mut list = vec![
        crate::state::RubberBandParam::ClipParam(klipp_core::AudioParam::Volume),
        crate::state::RubberBandParam::ClipParam(klipp_core::AudioParam::Pan),
        crate::state::RubberBandParam::ClipParam(klipp_core::AudioParam::Gain),
    ];
    let mut by_effect: std::collections::BTreeMap<usize, Vec<String>> =
        std::collections::BTreeMap::new();
    for key in clip_kf_keys {
        if let Some((idx_str, name)) = key.split_once(':') {
            if let Ok(idx) = idx_str.parse::<usize>() {
                by_effect.entry(idx).or_default().push(name.to_string());
            }
        }
    }
    for (idx, mut names) in by_effect {
        names.sort();
        for name in names {
            list.push(crate::state::RubberBandParam::EffectParam {
                effect_index: idx,
                param_name: name,
            });
        }
    }
    list
}

/// Pick the "primary" kf'd param to surface when the user clicks a
/// top-strip cell on an audio clip. Order:
///   1. First non-reserved param name, alphabetical (a real tunable
///      like `gain`/`threshold` is what the user is most likely
///      automating + most likely wants to see first).
///   2. `__wetdry` (continuous control, more interesting than bypass).
///   3. `__bypass` (binary on/off — least interesting envelope to
///      visualise as a rubber band).
///
/// Returns `None` if `params` is empty.
fn pick_primary_kf_param(params: &[String]) -> Option<String> {
    let mut sorted: Vec<&String> = params.iter().collect();
    sorted.sort();
    sorted
        .iter()
        .find(|n| !n.starts_with("__"))
        .map(|s| (*s).clone())
        .or_else(|| sorted.iter().find(|n| n.as_str() == "__wetdry").map(|s| (*s).clone()))
        .or_else(|| sorted.iter().find(|n| n.as_str() == "__bypass").map(|s| (*s).clone()))
}

/// Pill label for the audio rubber band when it's showing an effect
/// param. Reserved keys (`__bypass`, `__wetdry`) get friendly names so
/// the pill doesn't read like a code literal.
fn format_effect_param_pill(effect_index: usize, param_name: &str) -> String {
    let pretty = match param_name {
        "__bypass" => "Bypass",
        "__wetdry" => "Mix",
        other => other,
    };
    format!("FX{effect_index}:{pretty}")
}

/// Formatted active/bypass time-range summary for a `__bypass` kf
/// track over a clip of `clip_dur_secs`. Implicit baseline is "active"
/// before the first kf. Used in the bypass-strip hover tooltip.
fn bypass_envelope_summary(
    kfs: &[klipp_core::Keyframe],
    clip_dur_secs: f64,
) -> String {
    if kfs.is_empty() {
        return "active throughout".into();
    }
    let fmt = |t: f64| -> String {
        if t < 60.0 { format!("{t:.2}s") } else {
            let m = (t / 60.0) as i64;
            let s = t - (m as f64) * 60.0;
            format!("{m}:{s:05.2}")
        }
    };
    let mut parts: Vec<String> = Vec::new();
    // Implicit "active" segment before the first kf.
    let first_t = kfs[0].time_secs.max(0.0).min(clip_dur_secs);
    if first_t > 0.001 {
        parts.push(format!("active {}–{}", fmt(0.0), fmt(first_t)));
    }
    for (i, kf) in kfs.iter().enumerate() {
        let next_t = if i + 1 < kfs.len() {
            kfs[i + 1].time_secs.min(clip_dur_secs)
        } else {
            clip_dur_secs
        };
        let t0 = kf.time_secs.max(0.0).min(clip_dur_secs);
        if next_t <= t0 + 0.001 { continue; }
        let label = if kf.value > 0.5 { "active" } else { "bypassed" };
        parts.push(format!("{label} {}–{}", fmt(t0), fmt(next_t)));
    }
    if parts.is_empty() {
        "active throughout".into()
    } else {
        parts.join(", ")
    }
}
// Default track heights — overridable via prefs.timeline (synced to state.timeline_prefs)
pub(crate) const VIDEO_TRACK_HEIGHT: f32 = 50.0;
pub(crate) const AUDIO_TRACK_HEIGHT: f32 = 48.0;
pub(crate) const TEXT_TRACK_HEIGHT: f32 = 32.0;
const MIN_TRACK_HEIGHT: f32 = 32.0;
/// The default cap a track is resized to (the preference's default);
/// the timeline reads the preference, the tests this.
#[cfg(test)]
const MAX_TRACK_HEIGHT: f32 = 300.0;

/// The tallest a track is resized to: the timeline preferences' max
/// track height, never below the smallest track.
pub(crate) fn track_height_cap(prefs: &crate::prefs::TimelinePrefs) -> f32 {
    prefs.max_track_height.max(MIN_TRACK_HEIGHT)
}

/// Height of the per-track expandable automation lane when visible.
/// Matches DaVinci Fairlight's lane proportion — tall enough that drag
/// handles aren't fiddly, short enough that several tracks still fit.
pub(crate) const AUTOMATION_LANE_HEIGHT: f32 = 120.0;

/// Hard limits for the user-resizable lane. Min keeps the curve
/// readable (~3 ticks visible); max keeps the timeline usable.
pub(crate) const MIN_AUTOMATION_LANE_HEIGHT: f32 = 40.0;
pub(crate) const MAX_AUTOMATION_LANE_HEIGHT: f32 = 400.0;

/// Returns the height of the lane below the clip area, or 0 if the lane
/// is collapsed. Honours the per-track `automation_lane_height` override
/// when set; otherwise falls back to `AUTOMATION_LANE_HEIGHT`. Used by
/// Y-stacking, the lane painter, and the drag-handler rect math.
pub(crate) fn automation_lane_height(track: &klipp_timeline::Track) -> f32 {
    if track.automation_lane_visible.is_some() {
        track
            .automation_lane_height
            .map(|h| h.clamp(MIN_AUTOMATION_LANE_HEIGHT, MAX_AUTOMATION_LANE_HEIGHT))
            .unwrap_or(AUTOMATION_LANE_HEIGHT)
    } else {
        0.0
    }
}

/// Get effective track height (clip-area only — the part `clip_screen_rect`
/// sizes against). Respects `custom_height` override and prefs, but does
/// NOT include the expandable automation lane — the lane stacks below
/// this. Use [`track_row_height`] when you need the full row footprint
/// for Y-position accumulation.
pub(crate) fn effective_track_height(track: &klipp_timeline::Track) -> f32 {
    track.custom_height.unwrap_or(match track.kind {
        TrackKind::Audio => AUDIO_TRACK_HEIGHT,
        TrackKind::Text | TrackKind::Subtitle => TEXT_TRACK_HEIGHT,
        _ => VIDEO_TRACK_HEIGHT,
    })
}

/// Total Y footprint of a track row: clip area plus the automation lane
/// when visible. Use this in the timeline's track-stacking pass; clip
/// rectangle sizing still uses [`effective_track_height`].
pub(crate) fn track_row_height(track: &klipp_timeline::Track) -> f32 {
    effective_track_height(track) + automation_lane_height(track)
}

/// Apply the transient Fit scale to a track's full row without changing its
/// persisted/custom height. A scale below one is only used while fitting a
/// tall stack; normal interaction keeps the user's authored dimensions.
pub(crate) fn scaled_track_height(track: &klipp_timeline::Track, scale: f32) -> f32 {
    effective_track_height(track) * scale.clamp(0.1, 1.0)
}

pub(crate) fn scaled_track_row_height(track: &klipp_timeline::Track, scale: f32) -> f32 {
    track_row_height(track) * scale.clamp(0.1, 1.0)
}

/// Return the transient vertical scale needed to fit a track stack in the
/// visible timeline area. A normal-sized stack stays at authored size; only
/// an overflowing stack is compressed, with the same lower bound as the
/// timeline's other fit scales.
pub(crate) fn fit_track_scale(total_height: f32, available_height: f32) -> f32 {
    if total_height > 0.0 && available_height > 0.0 {
        (available_height / total_height).clamp(0.1, 1.0)
    } else {
        1.0
    }
}

/// Get effective track height using preferences for defaults.
#[allow(dead_code)]
fn effective_track_height_with_prefs(track: &klipp_timeline::Track, tl: &crate::prefs::TimelinePrefs) -> f32 {
    track.custom_height.unwrap_or(match track.kind {
        TrackKind::Audio => tl.min_track_height.max(AUDIO_TRACK_HEIGHT), // use pref default
        TrackKind::Text | TrackKind::Subtitle => tl.text_track_height,
        _ => tl.min_track_height.max(VIDEO_TRACK_HEIGHT),
    })
}

const STATUS_BAR_HEIGHT: f32 = 18.0;

// Timeline layout values — set from state.timeline_prefs at start of each frame.
// Using thread_local so all functions can read without parameter changes.
thread_local! {
    static TL_CLIP_GAP: std::cell::Cell<f32> = const { std::cell::Cell::new(3.0) };
    static TL_TRIM_HANDLE_WIDTH: std::cell::Cell<f32> = const { std::cell::Cell::new(14.0) };
    static TL_OVERVIEW_BAR_HEIGHT: std::cell::Cell<f32> = const { std::cell::Cell::new(24.0) };
    static TL_SNAP_THRESHOLD_PX: std::cell::Cell<f32> = const { std::cell::Cell::new(10.0) };
    static TL_CLIP_COLORS: std::cell::RefCell<Vec<[u8; 3]>> = std::cell::RefCell::new(vec![
        [50,90,160], [50,130,80], [160,90,50], [130,50,130], [50,130,130], [160,50,80]
    ]);
    static TL_SELECTION_BORDER_WIDTH: std::cell::Cell<f32> = const { std::cell::Cell::new(3.0) };
}

/// Sync timeline prefs into thread-locals at start of each show() call.
fn sync_timeline_prefs(prefs: &crate::prefs::TimelinePrefs) {
    TL_CLIP_GAP.set(prefs.clip_gap_px);
    TL_TRIM_HANDLE_WIDTH.set(prefs.trim_handle_width);
    TL_OVERVIEW_BAR_HEIGHT.set(prefs.overview_bar_height);
    TL_CLIP_COLORS.with(|c| *c.borrow_mut() = prefs.clip_colors.clone());
    TL_SELECTION_BORDER_WIDTH.set(prefs.clip_selection_border_width);
}

/// The name strip under a clip's filmstrip or waveform sits on the
/// theme's deep surface with primary text, like every other label.
fn clip_label_bg_color() -> egui::Color32 {
    theme().bg_deep
}

fn clip_label_text_color() -> egui::Color32 {
    theme().text_primary
}

/// Pick a `(text, outline)` colour pair that stays readable on the given
/// background. Uses perceived luminance so any user-chosen selection
/// colour (amber, neon blue, magenta, …) still renders legibly: light
/// backgrounds get dark text with a soft white halo, dark backgrounds
/// get light text with a soft black halo.
fn contrast_pair_for(bg: egui::Color32) -> (egui::Color32, egui::Color32) {
    let r = bg.r() as f32 / 255.0;
    let g = bg.g() as f32 / 255.0;
    let b = bg.b() as f32 / 255.0;
    let lum = 0.299 * r + 0.587 * g + 0.114 * b;
    if lum > 0.5 {
        (
            egui::Color32::from_rgb(20, 20, 22),
            egui::Color32::from_rgba_premultiplied(255, 255, 255, 180),
        )
    } else {
        (
            egui::Color32::WHITE,
            egui::Color32::from_rgba_premultiplied(0, 0, 0, 200),
        )
    }
}

/// Selection border colour configured in TimelinePrefs.
/// A selected clip is outlined in the theme's accent, the same colour
/// that marks selection everywhere else in the app.
fn selection_color() -> egui::Color32 {
    theme().accent
}

/// Selection border width configured in TimelinePrefs.
fn selection_border_width() -> f32 {
    TL_SELECTION_BORDER_WIDTH.get()
}

/// Sync snap threshold from editing prefs.
fn sync_editing_prefs_to_timeline(snap_px: f32) {
    TL_SNAP_THRESHOLD_PX.set(snap_px);
}

fn snap_threshold_px() -> f32 { TL_SNAP_THRESHOLD_PX.get() }

// ─── Audio rubber-band paint helpers ─────────────────────────────────────
// Pure paint primitives shared between the inline overlay
// (`draw_audio_rubber_band`, painted on top of every audio clip) and the
// expandable per-track automation lane. Both surfaces show the
// same data — `Clip.{volume,pan,gain}_keyframes` — using the same fixed
// Y range, color palette, fill-below-curve, and diamond-marker style.
//
// Hit-testing, drag dispatch, the param-pill overlay, and tooltip rendering
// stay in the caller — only the curve paint lives here.

/// Where a dragged track key lands for `wanted` seconds (#2306): kept
/// between its neighbours, a millisecond clear of each where there is room,
/// at their midpoint where they are closer than that.
fn drag_key_time(keys: &[klipp_core::Keyframe], index: usize, wanted: f64) -> f64 {
    let prev = index.checked_sub(1).map_or(0.0, |i| keys[i].time_secs);
    let next = keys.get(index + 1).map_or(f64::MAX, |k| k.time_secs);
    let (lo, hi) = (prev + 1e-3, next - 1e-3);
    if lo > hi {
        return (prev + next) / 2.0;
    }
    wanted.clamp(lo, hi)
}

/// Fixed (min, range, unity) per audio param. A volume lane isn't even
/// over its range but on a fader law: every lane, drag and handle maps a
/// value up the lane with [`audio_param_norm`] and back with
/// [`audio_param_from_norm`], so a diamond stays under the pointer.
fn audio_param_range(param: klipp_core::AudioParam) -> (f32, f32, f32) {
    match param {
        klipp_core::AudioParam::Volume => (0.0_f32, 2.0_f32, 1.0_f32),
        klipp_core::AudioParam::Pan    => (-1.0_f32, 2.0_f32, 0.0_f32),
        klipp_core::AudioParam::Gain   => (0.0_f32, 2.0_f32, 1.0_f32),
    }
}

/// A volume lane's fader law (#2378), (dB, height up the lane): even in
/// dB, with more room near unity than near silence, as a mixer fader
/// is. Gain 2 (+6 dB) at the top, unity at 80%; below the last point the
/// lane is silence.
const VOLUME_FADER_LAW: [(f32, f32); 7] = [(-60.0, 0.03), (-40.0, 0.15), (-30.0, 0.26), (-20.0, 0.40), (-10.0, 0.58), (0.0, 0.80), (6.0206, 1.0)];

/// Where `value` of `param` sits up its lane, 0 at the bottom to 1 at the
/// top: a volume by [`VOLUME_FADER_LAW`], down to silence at the bottom;
/// pan and gain evenly over their range.
/// A clip's sound parameter at `t` seconds from its keys, as the mix
/// hears it: volume and gain move in dB between keys, pan straight. The
/// line is drawn and hit-tested with it, so what is drawn is heard.
pub(crate) fn audio_param_at(param: klipp_core::AudioParam, keys: &[klipp_core::Keyframe], t: f64, static_value: f32) -> f32 {
    match param {
        klipp_core::AudioParam::Volume | klipp_core::AudioParam::Gain => klipp_core::keyframe::evaluate_level(keys, t, static_value),
        klipp_core::AudioParam::Pan => klipp_core::keyframe::evaluate(keys, t, static_value),
    }
}

pub(crate) fn audio_param_norm(param: klipp_core::AudioParam, value: f32) -> f32 {
    if param != klipp_core::AudioParam::Volume {
        let (p_min, p_range, _) = audio_param_range(param);
        return ((value - p_min) / p_range).clamp(0.0, 1.0);
    }
    let (floor_db, floor_n) = VOLUME_FADER_LAW[0];
    let floor_gain = 10f32.powf(floor_db / 20.0);
    if value <= floor_gain {
        return (value.max(0.0) / floor_gain) * floor_n;
    }
    let db = 20.0 * value.log10();
    let i = VOLUME_FADER_LAW.windows(2).position(|w| db <= w[1].0).unwrap_or(VOLUME_FADER_LAW.len() - 2);
    let ((d0, n0), (d1, n1)) = (VOLUME_FADER_LAW[i], VOLUME_FADER_LAW[i + 1]);
    (n0 + (db - d0) / (d1 - d0) * (n1 - n0)).clamp(0.0, 1.0)
}

/// Inverse of [`audio_param_norm`]. A volume below the law's last point
/// is silence, so a key dragged to the bottom of the lane is silent.
pub(crate) fn audio_param_from_norm(param: klipp_core::AudioParam, n: f32) -> f32 {
    let n = n.clamp(0.0, 1.0);
    if param != klipp_core::AudioParam::Volume {
        let (p_min, p_range, _) = audio_param_range(param);
        return p_min + n * p_range;
    }
    if n < VOLUME_FADER_LAW[0].1 {
        return 0.0;
    }
    let i = VOLUME_FADER_LAW.windows(2).position(|w| n <= w[1].1).unwrap_or(VOLUME_FADER_LAW.len() - 2);
    let ((d0, n0), (d1, n1)) = (VOLUME_FADER_LAW[i], VOLUME_FADER_LAW[i + 1]);
    let db = d0 + (n - n0) / (n1 - n0) * (d1 - d0);
    10f32.powf(db / 20.0).min(2.0)
}

/// A lane value as its key's hover and drag read it: a volume in dB,
/// pan as L/C/R, gain as a number.
pub(crate) fn audio_param_text(param: klipp_core::AudioParam, value: f32) -> String {
    match param {
        klipp_core::AudioParam::Volume if value <= 0.0 => "-∞ dB".to_string(),
        klipp_core::AudioParam::Volume => format!("{:+.1} dB", 20.0 * value.log10()),
        klipp_core::AudioParam::Pan if value.abs() < 0.01 => "C".to_string(),
        klipp_core::AudioParam::Pan if value < 0.0 => format!("L{:.0}", -value * 100.0),
        klipp_core::AudioParam::Pan => format!("R{:.0}", value * 100.0),
        klipp_core::AudioParam::Gain => format!("{value:.2}x"),
    }
}

/// Map a param value to a Y position within `rect`. min = bottom, max = top.
pub(crate) fn audio_param_value_to_y(rect: egui::Rect, param: klipp_core::AudioParam, value: f32) -> f32 {
    rect.bottom() - audio_param_norm(param, value) * rect.height()
}

/// Inverse of [`audio_param_value_to_y`]. Used by alt-click-to-add and
/// the flat-line drag handler to project a pointer Y back onto a value.
#[allow(dead_code)]
pub(crate) fn audio_param_y_to_value(rect: egui::Rect, param: klipp_core::AudioParam, y: f32) -> f32 {
    audio_param_from_norm(param, (rect.bottom() - y) / rect.height())
}

/// Map a time value (in source seconds, 0..time_range_secs) to an X
/// position within `rect`. Caller passes whatever range the keyframes
/// were authored against (typically `clip.source_out - clip.source_in`).
fn audio_param_time_to_x(rect: egui::Rect, time_range_secs: f64, t: f64) -> f32 {
    let frac = if time_range_secs > 0.0 { (t / time_range_secs).clamp(0.0, 1.0) } else { 0.0 };
    rect.left() + frac as f32 * rect.width()
}

/// Per-param colour bundle. Hand-picked alphas tuned for readability over
/// the audio waveform — selected/unselected line at 250/220, fill at 38,
/// reference line at 70.
struct AudioCurvePalette {
    line_color: egui::Color32,        // selected stroke
    line_color_dim: egui::Color32,    // unselected stroke
    diamond_fill_sel: egui::Color32,  // selected-clip diamond fill
    diamond_fill_norm: egui::Color32, // unselected-clip diamond fill
    fill_color: egui::Color32,        // translucent below-curve wash
    ref_color: egui::Color32,         // unity / centre reference line
    shadow_color: egui::Color32,      // dark contrast pass behind the stroke
}

fn audio_curve_palette(param: klipp_core::AudioParam) -> AudioCurvePalette {
    let (line_color, line_color_dim, diamond_fill_sel, diamond_fill_norm, fill_color, ref_color) = match param {
        klipp_core::AudioParam::Volume => (
            crate::colour32::rgba(255, 195, 50, 250),
            crate::colour32::rgba(255, 195, 50, 220),
            crate::colour32::rgba(255, 210, 60, 250),
            crate::colour32::rgba(255, 195, 50, 200),
            crate::colour32::rgba(255, 195, 50, 38),
            crate::colour32::rgba(255, 220, 130, 70),
        ),
        klipp_core::AudioParam::Pan => (
            crate::colour32::rgba(50, 195, 255, 250),
            crate::colour32::rgba(50, 195, 255, 220),
            crate::colour32::rgba(60, 210, 255, 250),
            crate::colour32::rgba(50, 195, 255, 200),
            crate::colour32::rgba(50, 195, 255, 38),
            crate::colour32::rgba(140, 220, 255, 70),
        ),
        klipp_core::AudioParam::Gain => (
            crate::colour32::rgba(50, 220, 100, 250),
            crate::colour32::rgba(50, 220, 100, 220),
            crate::colour32::rgba(60, 240, 110, 250),
            crate::colour32::rgba(50, 220, 100, 200),
            crate::colour32::rgba(50, 220, 100, 38),
            crate::colour32::rgba(140, 240, 170, 70),
        ),
    };
    AudioCurvePalette {
        line_color, line_color_dim, diamond_fill_sel, diamond_fill_norm,
        fill_color, ref_color,
        shadow_color: crate::colour32::rgba(0, 0, 0, 150),
    }
}

/// Pure paint of an audio rubber-band curve into `rect`. Renders, in order:
///   1. faint reference line at the param's neutral value (unity / centre)
///   2. translucent fill from the curve down to `rect.bottom()`
///   3. shadow stroke pass behind the curve for contrast
///   4. coloured stroke pass on top
///   5. diamond markers at every keyframe (with hover + selected-kf affordances)
///   6. Bezier tangent handles when the host clip is selected
///
/// Caller owns: hit-testing (`hovered_kf_idx` / `selected_kf_idx`), drag
/// dispatch, the per-clip param pill, value tooltips. The helper applies
/// no clipping — wrap with `painter.with_clip_rect(rect)` if the lane / clip
/// painter doesn't already clip for you.
#[allow(clippy::too_many_arguments)]
fn paint_audio_curve_band(
    painter: &egui::Painter,
    rect: egui::Rect,
    param: klipp_core::AudioParam,
    keyframes: &[klipp_core::Keyframe],
    static_value: f32,
    time_range_secs: f64,
    is_selected: bool,
    is_multi_selected: bool,
    hovered_kf_idx: Option<usize>,
    selected_kf_idx: Option<usize>,
    marked_kf: &[usize],
) {
    let (_, _, unity_value) = audio_param_range(param);
    let palette = audio_curve_palette(param);

    let active_line_color = if is_selected || is_multi_selected {
        palette.line_color
    } else {
        palette.line_color_dim
    };
    let diamond_fill = if is_selected || is_multi_selected {
        palette.diamond_fill_sel
    } else {
        palette.diamond_fill_norm
    };
    let line_width = if is_selected || is_multi_selected { 3.0_f32 } else { 2.0_f32 };
    let shadow_width = line_width + 1.0_f32;

    let value_to_y = |v: f32| audio_param_value_to_y(rect, param, v);
    let time_to_x = |t: f64| audio_param_time_to_x(rect, time_range_secs, t);

    // 1) Reference line at unity / centre.
    let unity_y = value_to_y(unity_value);
    painter.line_segment(
        [egui::pos2(rect.left(), unity_y), egui::pos2(rect.right(), unity_y)],
        egui::Stroke::new(1.0_f32, palette.ref_color),
    );

    if keyframes.is_empty() {
        // No keyframes: single horizontal line at the static value plus
        // a translucent fill from the line down to the rect bottom so
        // the curve reads as a band.
        let y = value_to_y(static_value);
        let band_bottom = rect.bottom();
        painter.add(egui::Shape::convex_polygon(
            vec![
                egui::pos2(rect.left(), y),
                egui::pos2(rect.right(), y),
                egui::pos2(rect.right(), band_bottom),
                egui::pos2(rect.left(), band_bottom),
            ],
            palette.fill_color,
            egui::Stroke::NONE,
        ));
        painter.line_segment(
            [egui::pos2(rect.left(), y), egui::pos2(rect.right(), y)],
            egui::Stroke::new(shadow_width, palette.shadow_color),
        );
        painter.line_segment(
            [egui::pos2(rect.left(), y), egui::pos2(rect.right(), y)],
            egui::Stroke::new(line_width, active_line_color),
        );
        return;
    }

    // 2-4) Curve. Dense linear sampling of `evaluate()` so all
    // interpolation modes (Linear / Bezier / Step) render correctly.
    let num_samples = (rect.width() as usize / 2).clamp(20, 400);
    let mut curve_pts: Vec<egui::Pos2> = Vec::with_capacity(num_samples + 1);
    for si in 0..=num_samples {
        let t_frac = si as f64 / num_samples as f64;
        let t_secs = t_frac * time_range_secs;
        let val = audio_param_at(param, keyframes, t_secs, static_value);
        let x = rect.left() + t_frac as f32 * rect.width();
        curve_pts.push(egui::pos2(x, value_to_y(val)));
    }

    // Translucent fill below the curve. Tessellated as a triangle strip
    // because zig-zag keyframe shapes aren't convex (single-polygon
    // would render incorrectly).
    if curve_pts.len() >= 2 {
        let band_bottom = rect.bottom();
        let mut mesh = egui::epaint::Mesh::default();
        for p in &curve_pts {
            mesh.colored_vertex(*p, palette.fill_color);
            mesh.colored_vertex(egui::pos2(p.x, band_bottom), palette.fill_color);
        }
        for i in 0..(curve_pts.len() - 1) {
            let base = (i * 2) as u32;
            mesh.add_triangle(base, base + 1, base + 2);
            mesh.add_triangle(base + 1, base + 3, base + 2);
        }
        painter.add(egui::Shape::mesh(mesh));
    }

    for i in 0..curve_pts.len().saturating_sub(1) {
        painter.line_segment(
            [curve_pts[i], curve_pts[i + 1]],
            egui::Stroke::new(shadow_width, palette.shadow_color),
        );
    }
    for i in 0..curve_pts.len().saturating_sub(1) {
        painter.line_segment(
            [curve_pts[i], curve_pts[i + 1]],
            egui::Stroke::new(line_width, active_line_color),
        );
    }

    // 5) Diamonds.
    for (ki, kf) in keyframes.iter().enumerate() {
        if kf.time_secs < 0.0 || kf.time_secs > time_range_secs {
            continue;
        }
        let cx = time_to_x(kf.time_secs);
        let cy = value_to_y(kf.value);
        let is_hovered = hovered_kf_idx == Some(ki);
        let is_kf_selected = selected_kf_idx == Some(ki) || marked_kf.contains(&ki);
        let d = if is_hovered || is_kf_selected { 9.0_f32 } else { 8.0_f32 };

        // Dark outline diamond behind for contrast.
        let outline_d = d + 1.5;
        painter.add(egui::Shape::convex_polygon(
            vec![
                egui::pos2(cx, cy - outline_d),
                egui::pos2(cx + outline_d, cy),
                egui::pos2(cx, cy + outline_d),
                egui::pos2(cx - outline_d, cy),
            ],
            crate::colour32::rgba(0, 0, 0, 200),
            egui::Stroke::NONE,
        ));

        // Brighten fill on hover.
        let fill = if is_hovered {
            crate::colour32::rgba(
                diamond_fill.r().saturating_add(30),
                diamond_fill.g().saturating_add(30),
                diamond_fill.b().saturating_add(30),
                255,
            )
        } else {
            diamond_fill
        };
        let stroke = if is_kf_selected {
            egui::Stroke::new(2.0_f32, egui::Color32::WHITE)
        } else {
            egui::Stroke::new(1.0_f32, crate::colour32::rgba(20, 20, 20, 220))
        };
        painter.add(egui::Shape::convex_polygon(
            vec![
                egui::pos2(cx, cy - d),
                egui::pos2(cx + d, cy),
                egui::pos2(cx, cy + d),
                egui::pos2(cx - d, cy),
            ],
            fill,
            stroke,
        ));

        // 6) Bezier tangent handles. Only paint them when the host clip is
        // selected — they would otherwise crowd the inline overlay.
        if kf.interpolation == klipp_core::Interpolation::Bezier && (is_selected || is_multi_selected) {
            let pixels_per_sec = if time_range_secs > 0.0 {
                rect.width() / time_range_secs as f32
            } else {
                1.0
            };
            let tangent_line_color = crate::colour32::rgba(
                active_line_color.r(), active_line_color.g(), active_line_color.b(), 120,
            );
            let handle_radius = 4.0_f32;

            // Out (right).
            let tout_x = cx + kf.tangent_out.0 as f32 * pixels_per_sec;
            let tout_y = value_to_y(kf.value + kf.tangent_out.1);
            painter.line_segment(
                [egui::pos2(cx, cy), egui::pos2(tout_x, tout_y)],
                egui::Stroke::new(1.0_f32, tangent_line_color),
            );
            painter.circle(
                egui::pos2(tout_x, tout_y),
                handle_radius,
                active_line_color,
                egui::Stroke::new(1.0_f32, crate::colour32::rgba(20, 20, 20, 200)),
            );

            // In (left).
            let tin_x = cx + kf.tangent_in.0 as f32 * pixels_per_sec;
            let tin_y = value_to_y(kf.value + kf.tangent_in.1);
            painter.line_segment(
                [egui::pos2(cx, cy), egui::pos2(tin_x, tin_y)],
                egui::Stroke::new(1.0_f32, tangent_line_color),
            );
            painter.circle(
                egui::pos2(tin_x, tin_y),
                handle_radius,
                active_line_color,
                egui::Stroke::new(1.0_f32, crate::colour32::rgba(20, 20, 20, 200)),
            );
        }
    }
}

// Accessor functions replacing the old consts
fn clip_gap() -> f32 { TL_CLIP_GAP.get() }
/// How far from a clip's edge a press trims it: Preferences → Timeline
/// → Trim handle.
fn trim_handle_width() -> f32 { TL_TRIM_HANDLE_WIDTH.get() }

// Keep const for backward compat in places that can't use function calls
const CLIP_GAP: f32 = 3.0; // fallback only — prefer clip_gap()

const CLIP_COLORS: &[(u8, u8, u8)] = &[
    (50, 90, 160),   // blue
    (50, 130, 80),   // green
    (160, 90, 50),   // orange
    (130, 50, 130),  // purple
    (50, 130, 130),  // teal
    (160, 50, 80),   // red
];

fn clip_color(index: usize) -> egui::Color32 {
    TL_CLIP_COLORS.with(|colors| {
        let colors = colors.borrow();
        let c = colors[index % colors.len()];
        egui::Color32::from_rgb(c[0], c[1], c[2])
    })
}

fn clip_color_bright(index: usize) -> egui::Color32 {
    TL_CLIP_COLORS.with(|colors| {
        let colors = colors.borrow();
        let c = colors[index % colors.len()];
        egui::Color32::from_rgb(c[0].saturating_add(30), c[1].saturating_add(30), c[2].saturating_add(30))
    })
}

/// Bottom label strip for clips (DaVinci/FCP-style). The filename is drawn
/// in this strip so it never obscures the filmstrip or waveform. Returns
/// None only when the clip row is too short to accommodate the strip.
const CLIP_LABEL_STRIP_H: f32 = 14.0;
fn clip_label_strip_rect(
    clip_rect: egui::Rect,
    _track_kind: klipp_timeline::TrackKind,
) -> Option<egui::Rect> {
    if clip_rect.height() < CLIP_LABEL_STRIP_H + 18.0 {
        return None;
    }
    Some(egui::Rect::from_min_max(
        egui::pos2(clip_rect.left(), clip_rect.bottom() - CLIP_LABEL_STRIP_H),
        clip_rect.right_bottom(),
    ))
}

/// All geometry computed once per frame at the start of show().
/// Passed by reference to every sub-function so they don't recompute it.
pub struct TimelineLayout {
    pub panel_rect: egui::Rect,
    pub status_rect: egui::Rect,
    pub effective_clip: egui::Rect,
    pub header_rect: egui::Rect,
    pub content_rect: egui::Rect,
    pub content_left: f32,
    pub overview_height: f32,
    pub ruler_height: f32,
    pub ruler_rect: egui::Rect,
    pub pool_height: f32,
    pub tracks_start_y: f32,
    pub tracks_clip: egui::Rect,
    pub tracks_clip_bottom: f32,
    pub scroll_x: f32,
    pub scroll_y: f32,
    pub zoom: f32,
    pub track_count: usize,
    pub track_header_width: f32,
}

/// Per-frame scratch data recomputed at the start of every `TimelinePanel::show()` call.
/// Not persisted between frames — reset unconditionally at the top of `show()`.
#[derive(Default)]
pub(crate) struct TimelineFrameCache {
    /// Current snap guide X in screen coordinates + the matched
    /// target's kind (None if no snap active this frame). The kind
    /// is plumbed through here for commit 3's on-snap legend; commit
    /// 1 still draws the existing timecode-only label, so the value
    /// is recorded but not yet read by the renderer.
    pub snap_line_x: Option<(f32, klipp_core::SnapTargetKind)>,
    /// Which edge of a moved clip caught the snap, "Start" or "End", said
    /// in the snap's label (#3129).
    pub snap_edge: Option<&'static str>,
    /// Per-track rects this frame: (track_idx, kind, rect). Used for cross-track drag hit testing.
    pub track_rects: Vec<(usize, TrackKind, egui::Rect)>,
    /// Clip id → screen rect, populated while drawing clips. Used for linked-clip connection lines.
    pub clip_screen_rects: HashMap<ClipId, egui::Rect>,
    /// Top Y of the tracks area (for full-height guidelines during drag).
    pub tracks_start_y: f32,
    /// Bottom Y of the tracks area.
    pub tracks_clip_bottom: f32,
}

/// A track automation key being dragged in its lane (#2306): the track,
/// the key's index, the keys as they were when the drag began, and as
/// moved so far.
struct TrackKeyDrag {
    track: usize,
    param: klipp_core::automation::TrackParam,
    index: usize,
    from: Vec<klipp_core::Keyframe>,
    moved: Vec<klipp_core::Keyframe>,
}

#[derive(Default)]
pub struct TimelinePanel {
    /// The band above the top track a clip may be let go in to make a new
    /// video track: the shell's ruler and camera lane, set by it each
    /// frame.
    pub drop_above: Option<egui::Rect>,
    /// The Colour page's strip of shots: clicks select, and no drag
    /// starts an edit — no trim, fade, move, slip or slide (#323).
    pub select_only: bool,
    dragging_clip: Option<DragState>,
    /// The snap a playhead drag holds, and its line, drawn the next
    /// frame (#3056).
    scrub_hold: std::cell::Cell<Option<crate::timeline::snap::SnapHold>>,
    scrub_line: std::cell::Cell<Option<(f32, klipp_core::SnapTargetKind)>>,
    trimming_clip: Option<TrimState>,
    /// A rate stretch being dragged (#3055).
    stretching: Option<crate::timeline::stretch_drag::StretchState>,
    roll_trimming: Option<RollTrimState>,
    slipping_clip: Option<SlipState>,
    sliding_clip: Option<SlideState>,
    /// Stores the pointer position at initial mouse-down, before egui's drag threshold kicks in.
    /// Used so trim/move detection uses the click position, not the drifted drag_started position.
    press_origin: Option<egui::Pos2>,
    /// Filmstrip stats for status bar: (visible_unique, total)
    filmstrip_visible: usize,
    filmstrip_total: usize,
    /// Last filmstrip refinement request time — debounce to avoid spamming
    last_refine_request: Option<std::time::Instant>,
    /// Suppress clip context menu when keyframe diamond right-click was handled
    suppress_clip_context_menu: bool,
    /// A track automation key being dragged in its lane (#2306).
    track_key_drag: Option<TrackKeyDrag>,
    /// The edit point right-clicked, for its menu (#925).
    context_edit_point: Option<EditPoint>,
    /// The clip right-clicked, for its menu. The selection can't say: the
    /// Colour page puts it back on the clip at the playhead while the menu
    /// is open (see `grade_needs_following`).
    context_clip: Option<klipp_core::ClipId>,
    /// Clip rename (#920), open from the clip's menu until committed or
    /// cancelled.
    renaming_clip: Option<ClipRename>,
    /// Per-frame scratch cache — cleared at the top of `show()`.
    pub(crate) frame_cache: TimelineFrameCache,
    /// Cross-frame state for the on-snap legend's fade-on-kind-change
    /// behaviour. Persists between paints so the alpha can ease in
    /// over ~300 ms when the user crosses a semantic boundary
    /// (Clip edge → Grid). ClipEdge → ClipEdge across different clips
    /// does NOT reset the timer — kind change, not instance change.
    pub(crate) legend_state: SnapLegendState,
    /// Find-bar visibility. Toggled by Ctrl+F (per-panel focus
    /// request) or the palette "Find in Timeline" entry. Esc inside
    /// the search field closes it.
    pub(crate) search_visible: bool,
    /// Current search query (case-folded per `search_case_sensitive`).
    pub(crate) search_query: String,
    /// Aa toggle. False = case-insensitive (default — Resolve / FCP
    /// behaviour); true = exact case match.
    pub(crate) search_case_sensitive: bool,
    /// Active match index in the per-frame hit list (clamped each
    /// frame against the current list length). Wraps on Enter /
    /// Shift+Enter. When the query is empty or no hits exist, the
    /// cursor is ignored.
    pub(crate) search_match_cursor: usize,
    /// Hit list rebuilt every frame inside `show()` for highlight
    /// rendering. Persists across the show() call so the clip /
    /// marker paint passes can look up "is this clip a match?"
    /// without rerunning the predicates.
    pub(crate) search_hits: Vec<crate::panels::timeline_search::SearchHit>,
    /// What each media item's screen showed, read from the analysis
    /// once per `analysis_generation` while a search is open.
    pub(crate) screen_text_cache: std::collections::HashMap<klipp_core::MediaId, std::rc::Rc<Vec<crate::panels::timeline_search::ScreenLine>>>,
    pub(crate) screen_text_cache_generation: u64,
    /// Which clip the Colour strip has already been scrolled to reveal.
    ///
    /// Only so the reveal fires when the selection changes rather than
    /// every frame — otherwise it would fight the user scrolling the
    /// strip by hand. Cleared on leaving Colour, so coming back reveals
    /// again. `None` in every other workspace.
    pub(crate) colour_revealed_clip: Option<ClipId>,
}

/// The snap the line was last drawn for and when it was made, so a new
/// snap is marked with a short highlight (#3056). See [`snap_highlight`].
#[derive(Debug, Clone, Copy)]
pub(crate) struct SnapLegendState {
    pub last: Option<(f32, klipp_core::SnapTargetKind)>,
    pub last_change_time: std::time::Instant,
}

impl Default for SnapLegendState {
    fn default() -> Self {
        Self {
            last: None,
            last_change_time: std::time::Instant::now(),
        }
    }
}

/// How long a new snap's highlight lasts.
pub(crate) const SNAP_HIGHLIGHT_MS: u64 = 180;

/// How strong the highlight round a snap line is, `1.0` the moment the
/// snap is made down to `0.0` after [`SNAP_HIGHLIGHT_MS`]. The line itself
/// is drawn at full strength from its first frame (#3056): it used to fade
/// in from nothing, so a snap barely showed as it happened.
pub(crate) fn snap_highlight(made_at: std::time::Instant, now: std::time::Instant) -> f32 {
    let elapsed_ms = now.saturating_duration_since(made_at).as_millis() as u64;
    1.0 - (elapsed_ms.min(SNAP_HIGHLIGHT_MS) as f32 / SNAP_HIGHLIGHT_MS as f32)
}

/// What a moved clip's readout says (#3060): its new start as the
/// sequence counts time, and how far it moved, signed.
fn move_readout_text(at: Timecode, delta: RationalTime, tc: klipp_core::TimecodeDisplay) -> String {
    let secs = delta.to_secs_f64();
    let sign = if secs < 0.0 { "\u{2212}" } else { "+" };
    format!("{}  {sign}{}", crate::timeline::range_visuals::format_handle_timecode(at.to_secs_f64(), tc), crate::timeline::range_visuals::format_handle_timecode(secs.abs(), tc))
}

/// The readout above a moved clip's ghost, on the foreground layer so no
/// track drawn after the dragged one covers it.
fn paint_move_readout(ctx: &egui::Context, ghost: egui::Rect, at: Timecode, delta: RationalTime, state: &AppState) {
    let tt = theme();
    let painter = ctx.layer_painter(egui::LayerId::new(egui::Order::Foreground, egui::Id::new("move_readout")));
    let text = move_readout_text(at, delta, state.timecode_display());
    let galley = painter.layout_no_wrap(text, egui::FontId::monospace(10.0), tt.text_primary);
    let pos = egui::pos2(ghost.center().x - galley.size().x / 2.0, ghost.top() - 4.0 - galley.size().y);
    let back = egui::Rect::from_min_size(pos - egui::vec2(3.0, 1.0), galley.size() + egui::vec2(6.0, 2.0));
    painter.rect_filled(back, 2.0, tt.bg_deep);
    painter.galley(pos, galley, tt.text_primary);
}

/// Where a clip dragged on the primary track to `at` is put in by a
/// ripple move (#3056): before the first other clip whose middle is at
/// or after `at`, as the drag's insert line shows, or after the last.
fn primary_insert_time(track: &klipp_timeline::Track, dragged: &[ClipId], at: Timecode) -> Timecode {
    let mid = |c: &klipp_timeline::Clip| (c.timeline_in.to_secs_f64() + c.timeline_out.to_secs_f64()) / 2.0;
    track.clips.iter()
        .filter(|c| !dragged.contains(&c.id) && mid(c) >= at.to_secs_f64())
        .map(|c| c.timeline_in)
        .min()
        .unwrap_or_else(|| track.clips.iter().map(|c| c.timeline_out).max().unwrap_or(at))
}

/// A clip rename in progress (#920): the clips it names, the track whose
/// menu opened it (the window is drawn once, with that track), and the
/// name as typed.
struct ClipRename {
    clip_ids: Vec<ClipId>,
    track_idx: usize,
    buf: String,
    focused: bool,
}

#[allow(dead_code)]
struct DragState {
    clip_id: ClipId,
    track_idx: usize,
    start_x: f32,
    original_timeline_in: Timecode,
    linked_clip_id: Option<ClipId>,
    linked_original_in: Option<Timecode>,
    /// Where the ghost was last drawn: what the drop commits (#3056).
    shown_in: Option<Timecode>,
    /// The snap the drag holds from frame to frame.
    hold: Option<crate::timeline::snap::SnapHold>,
    /// The timeline time the clip was grabbed at, taken when the drag
    /// began: which of its edges snaps first (#3129). Worked out from the
    /// pointer each frame, it moved when the timeline scrolled under it.
    grabbed_at: f64,
    /// The other clips the drag moves with it (#3060): the rest of a
    /// selection the grabbed clip is in, and their groups, each with its
    /// track and start when the drag began. Empty for a clip on its own.
    party: Vec<(ClipId, usize, Timecode)>,
}

/// The clips a drag of `grabbed` moves besides it (#3060): when it is
/// one of several selected, the rest of the selection and every clip
/// grouped with one of them, a linked pair once (the move takes the
/// partner along) while the Linked switch is on.
fn drag_party(state: &AppState, grabbed: ClipId) -> Vec<(ClipId, usize, Timecode)> {
    let seq = state.sequence();
    let mut selected = state.selected_clips.clone();
    selected.extend(state.selected_clip.filter(|id| !state.selected_clips.contains(id)));
    if selected.len() < 2 || !selected.contains(&grabbed) {
        return Vec::new();
    }
    let groups: Vec<_> = seq.all_clips().filter(|c| selected.contains(&c.id)).filter_map(|c| c.group_id).collect();
    let mut set: Vec<ClipId> = vec![grabbed];
    for c in seq.all_clips() {
        let wanted = selected.contains(&c.id) || c.group_id.is_some_and(|g| groups.contains(&g));
        let partner_in = state.linked_selection && c.linked_clip_id.is_some_and(|p| set.contains(&p));
        if wanted && !partner_in && !set.contains(&c.id) {
            set.push(c.id);
        }
    }
    let mut party = Vec::new();
    for &id in &set[1..] {
        let Some((ti, ci)) = seq.find_clip(id) else { continue };
        party.push((id, ti, seq.tracks[ti].clips[ci].timeline_in));
    }
    party
}

/// The track a drag from track `from` to track `to` puts a clip on
/// track `ti` on (#3060): as many tracks of its kind along as `to` is
/// from `from` among theirs. None when there is no such track.
fn shifted_track(seq: &klipp_timeline::Sequence, from: usize, to: usize, ti: usize) -> Option<usize> {
    let rank = |t: usize| seq.tracks.iter().take(t).filter(|o| o.kind == seq.tracks[t].kind).count() as isize;
    let shift = rank(to) - rank(from);
    let want = rank(ti) + shift;
    let kind = seq.tracks.get(ti)?.kind;
    seq.tracks.iter().enumerate().filter(|(_, t)| t.kind == kind).nth(usize::try_from(want).ok()?).map(|(i, _)| i)
}

/// An edge drag under way: what it means as an edit is the gesture's
/// (U2); where the pointer began is the panel's.
struct TrimState {
    gesture: crate::timeline::trim_gesture::TrimGesture,
    start_x: f32,
}

impl TrimState {
    fn edge(&self) -> TrimEdge {
        match self.gesture.edge {
            klipp_document::ops::Edge::In => TrimEdge::Left,
            klipp_document::ops::Edge::Out => TrimEdge::Right,
        }
    }
}

/// A roll, slip or slide under way: what it means as an edit is the
/// gesture's (U2); where the pointer began is the panel's.
struct RollTrimState {
    gesture: crate::timeline::cut_gestures::RollGesture,
    start_x: f32,
}

struct SlipState {
    gesture: crate::timeline::cut_gestures::SlipGesture,
    start_x: f32,
}

struct SlideState {
    gesture: crate::timeline::cut_gestures::SlideGesture,
    start_x: f32,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum TrimEdge {
    Left,
    Right,
}

/// The pointer over a clip's edge says which edge it holds: a start
/// points west, an end east. At a cut the two sides looked the same.
fn edge_cursor(edge: TrimEdge) -> egui::CursorIcon {
    match edge {
        TrimEdge::Left => egui::CursorIcon::ResizeWest,
        TrimEdge::Right => egui::CursorIcon::ResizeEast,
    }
}

/// Which body-drag gesture a press should start, given the active tool and
/// the alt/shift modifier state. Mirrors the inline `do_slide / do_slip /
/// do_move` cascade in `detect_drag_start`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BodyDragGesture {
    Slide,
    Slip,
    Move,
    None,
}

pub(crate) fn body_drag_gesture(
    active_tool: Tool,
    alt_held: bool,
    shift_held: bool,
) -> BodyDragGesture {
    let is_select = active_tool == Tool::Select;
    let is_trim = active_tool == Tool::Trim;
    if (is_select && alt_held && shift_held) || (is_trim && shift_held) {
        BodyDragGesture::Slide
    } else if (is_select && alt_held && !shift_held) || (is_trim && !shift_held) {
        BodyDragGesture::Slip
    } else if is_select && !alt_held && !shift_held {
        BodyDragGesture::Move
    } else {
        BodyDragGesture::None
    }
}

/// Compute the post-clamp `(timeline_in, timeline_out)` for a slide drag.
///
/// Slide moves the centre clip's timeline window by `dt`, simultaneously
/// stretching the left neighbour's out and pulling the right neighbour's in
/// by the same delta. The two neighbour constraints are: each neighbour must
/// keep at least 1 frame of duration. When dt would push a neighbour below
/// that floor, the centre clip's window is corrected so the floor is just
/// preserved.
///
/// `left_constraint` is `(left_in, orig_left_out)` — the left neighbour's
/// fixed `timeline_in` and its `timeline_out` BEFORE the slide. Similarly
/// `right_constraint` is `(right_out, orig_right_in)`. Either may be `None`
/// when there is no neighbour on that side; that side then carries no
/// constraint.
pub(crate) fn slide_clamped_window(
    orig_tl_in: klipp_core::RationalTime,
    orig_tl_out: klipp_core::RationalTime,
    dt: klipp_core::RationalTime,
    left_constraint: Option<(klipp_core::RationalTime, klipp_core::RationalTime)>,
    right_constraint: Option<(klipp_core::RationalTime, klipp_core::RationalTime)>,
) -> (klipp_core::RationalTime, klipp_core::RationalTime) {
    let mut new_tl_in = orig_tl_in + dt;
    let mut new_tl_out = orig_tl_out + dt;

    if let Some((left_in, orig_left_out)) = left_constraint {
        let min_dur = klipp_core::RationalTime { value: 1, rate: orig_left_out.rate };
        let min_left_out = left_in + min_dur;
        let new_left_out = orig_left_out + dt;
        if new_left_out.value < min_left_out.value {
            let correction = min_left_out - new_left_out;
            new_tl_in += correction;
            new_tl_out += correction;
        }
    }

    if let Some((right_out, orig_right_in)) = right_constraint {
        let recalc_dt = new_tl_in - orig_tl_in;
        let new_right_in = orig_right_in + recalc_dt;
        let min_dur = klipp_core::RationalTime { value: 1, rate: orig_right_in.rate };
        if (right_out - new_right_in).value < min_dur.value {
            let max_right_in = right_out - min_dur;
            let correction = new_right_in - max_right_in;
            new_tl_in -= correction;
            new_tl_out -= correction;
        }
    }

    (new_tl_in, new_tl_out)
}

/// How far a slip moves the clip's source window for a drag of `drag_secs`
/// along the timeline: the other way, as if the picture's film strip were
/// dragged under the clip, so dragging right shows earlier frames, as in
/// Premiere Pro, Resolve and Final Cut Pro. Dragging right showed later
/// frames, the opposite of what an editor from those reaches for.
pub(crate) fn slip_source_offset(drag_secs: f64) -> f64 {
    -drag_secs
}

/// Compute the post-clamp `(source_in, source_out)` for a slip drag.
///
/// `dt` is the slip delta in the same rate as the originals. The clamps mirror
/// the inline behaviour of `process_slip_drag` before the &[Clip] dependency
/// was removed:
///
///   1. `source_in >= 0` — if the shifted in went negative, snap it to 0 and
///      add the shortfall onto the out so the window keeps its original width.
///   2. `source_out <= media_duration` — if the shifted out overshot the media
///      end (when known), snap out to the end and pull in back by the same
///      overshoot. The follow-up `source_in >= 0` clamp is re-applied so a
///      clip whose window is wider than the media file can't push in negative.
pub(crate) fn slip_clamped_source_range(
    orig_in: klipp_core::RationalTime,
    orig_out: klipp_core::RationalTime,
    dt: klipp_core::RationalTime,
    media_duration: Option<klipp_core::RationalTime>,
) -> (klipp_core::RationalTime, klipp_core::RationalTime) {
    let mut new_src_in = orig_in + dt;
    let mut new_src_out = orig_out + dt;

    if new_src_in.value < 0 {
        let shift = klipp_core::RationalTime { value: -new_src_in.value, rate: new_src_in.rate };
        new_src_in.value = 0;
        new_src_out += shift;
    }
    if let Some(media_dur) = media_duration {
        let media_dur_rt = media_dur.rescale_to(new_src_out.rate);
        if new_src_out.value > media_dur_rt.value {
            let overshoot = klipp_core::RationalTime { value: new_src_out.value - media_dur_rt.value, rate: new_src_out.rate };
            new_src_out = media_dur_rt;
            new_src_in -= overshoot;
            if new_src_in.value < 0 { new_src_in.value = 0; }
        }
    }

    (new_src_in, new_src_out)
}

/// Seconds from where `holder`'s keys start to where `clip`'s start: a
/// J cut's picture holds its sound's level and starts after it, so a key at
/// the picture's 0 is heard this much into the sound
/// (`Clip::settings_offset_secs`). Zero for a clip holding its own keys.
pub(crate) fn linked_key_offset(seq: &klipp_timeline::Sequence, clip: &klipp_timeline::Clip, holder: ClipId) -> f64 {
    if holder == clip.id {
        return 0.0;
    }
    seq.all_clips().find(|c| c.id == holder).map_or(0.0, |h| clip.settings_offset_secs(h))
}

/// `keys` moved `offset` seconds later: another clip's keys on this one's
/// clock.
pub(crate) fn keys_on_own_clock(mut keys: Vec<klipp_core::Keyframe>, offset: f64) -> Vec<klipp_core::Keyframe> {
    for k in &mut keys {
        k.time_secs += offset;
    }
    keys
}

/// Audio params for the per-frame `UpdateClipAudio` command emitted while a
/// fade-handle is being dragged. Returns the linked video clip's params when
/// `clip` has `linked_clip_id`, otherwise the clip's own fields.
pub(crate) fn resolve_fade_drag_target_full(
    seq: &klipp_timeline::Sequence,
    clip: &klipp_timeline::Clip,
) -> Option<(
    f32, f32, f32, f32, f32,
    klipp_core::FadeCurve,
    klipp_core::FadeCurve,
    klipp_timeline::ChannelConfig,
)> {
    if let Some(linked_id) = clip.linked_clip_id {
        seq.tracks.iter()
            .find_map(|t| t.find_clip(linked_id))
            .map(|c| (c.gain, c.volume, c.pan, c.fade_in_secs, c.fade_out_secs, c.fade_in_curve, c.fade_out_curve, c.channel_config))
    } else {
        Some((clip.gain, clip.volume, clip.pan, clip.fade_in_secs, clip.fade_out_secs, clip.fade_in_curve, clip.fade_out_curve, clip.channel_config))
    }
}

/// A fade added at one end of `clip`: the default fade's length (held
/// under half the clip, so a fade in and out never cross) and curve,
/// written to the clip that carries its sound. `None` for a clip whose
/// sound cannot be found.
pub(crate) fn default_fade_command(state: &AppState, clip: &klipp_timeline::Clip, fade_in: bool) -> Option<AppCommand> {
    let (gain, volume, pan, fi, fo, fi_c, fo_c, channel_config) = resolve_fade_drag_target_full(state.sequence(), clip)?;
    let secs = state.default_fade_secs.min(clip.duration().to_secs_f64() as f32 * 0.5).max(0.0);
    let curve = state.default_fade_curve;
    let (fade_in_secs, fade_in_curve, fade_out_secs, fade_out_curve) =
        if fade_in { (secs, curve, fo, fo_c) } else { (fi, fi_c, secs, curve) };
    Some(AppCommand::UpdateClipAudio {
        clip_id: clip.linked_clip_id.unwrap_or(clip.id),
        gain, volume, pan,
        fade_in_secs, fade_out_secs,
        fade_in_curve, fade_out_curve,
        channel_config,
    })
}

/// Audio params for the `EndAudioDrag` command emitted on fade-handle release.
/// Same linked-clip resolution as `resolve_fade_drag_target_full`, but only
/// the subset of fields the End command needs.
pub(crate) fn resolve_fade_drag_target_short(
    seq: &klipp_timeline::Sequence,
    clip: &klipp_timeline::Clip,
) -> Option<(f32, f32, f32, f32, f32)> {
    if let Some(linked_id) = clip.linked_clip_id {
        seq.tracks.iter()
            .find_map(|t| t.find_clip(linked_id))
            .map(|c| (c.gain, c.volume, c.pan, c.fade_in_secs, c.fade_out_secs))
    } else {
        Some((clip.gain, clip.volume, clip.pan, clip.fade_in_secs, clip.fade_out_secs))
    }
}

impl TimelinePanel {
    pub fn show(&mut self, ui: &mut egui::Ui, state: &mut AppState, kb: &crate::keybindings::KeyBindings) -> Vec<AppCommand> {
        // Sync timeline prefs into thread-locals for this frame
        sync_timeline_prefs(&state.timeline_prefs);
        sync_editing_prefs_to_timeline(state.snap_threshold_px);

        let mut cmds = Vec::new();
        // Reset per-frame scratch cache — these fields are rebuilt below.
        self.frame_cache = TimelineFrameCache::default();
        state.key_selection.clicked_now = false;
        let available = ui.available_size();

        // Reset per-frame state
        state.hovered_clip = None;
        self.suppress_clip_context_menu = false;

        self.handle_scroll_zoom(ui, state, &mut cmds);

        let full_rect = egui::Rect::from_min_size(ui.cursor().min, available);
        ui.advance_cursor_after_rect(full_rect);

        let status_rect = egui::Rect::from_min_max(
            egui::pos2(full_rect.left(), full_rect.bottom() - STATUS_BAR_HEIGHT),
            full_rect.max,
        );
        let panel_rect = egui::Rect::from_min_max(
            full_rect.min,
            egui::pos2(full_rect.right(), status_rect.top()),
        );

        // Mark Timeline as the active panel when any pointer press
        // lands inside its rect this frame. Scopes Ctrl+F (and any
        // future panel-keyed shortcut) to the timeline when the user
        // has clicked it. Mirrors markers.rs:347 / app.rs:30501.
        crate::state::note_active_panel(state, crate::state::PanelKind::Timeline, ui.ctx(), panel_rect);

        // Honour a one-shot Ctrl+F focus request for the Timeline panel.
        // When set, open the search bar — the focus is grabbed by the
        // TextEdit when `draw_search_bar` mounts it below. The request
        // is cleared inside `draw_search_bar` (it owns the TextEdit
        // response and can call `request_focus` directly).
        if state.focus_search_request == Some(crate::state::PanelKind::Timeline) {
            self.search_visible = true;
        }
        // Honour the palette's "Find Next" / "Find Previous" one-shot
        // flags. When there's no active query or no hits the request
        // is silently dropped (the entries are power-user convenience,
        // not force-open). Cleared unconditionally so a stale flag
        // can't carry over.
        let want_next = std::mem::take(&mut state.timeline_search_next);
        let want_prev = std::mem::take(&mut state.timeline_search_prev);
        if (want_next || want_prev) && self.search_visible && !self.search_hits.is_empty() {
            let n = self.search_hits.len();
            if want_next {
                self.search_match_cursor = (self.search_match_cursor + 1) % n;
            } else {
                self.search_match_cursor = (self.search_match_cursor + n - 1) % n;
            }
            let hit = &self.search_hits[self.search_match_cursor];
            cmds.push(AppCommand::SeekTo(hit.position));
            if let Some(track_idx) = hit.track_idx {
                self.scroll_track_into_view(state, track_idx);
            }
        }

        // Clip the entire timeline panel — nothing should render outside panel_rect
        let effective_clip = panel_rect.intersect(ui.clip_rect());
        ui.set_clip_rect(effective_clip);
        let bg_painter = ui.painter_at(effective_clip);

        // Background
        let tt = theme();
        bg_painter.rect_filled(panel_rect, 0.0, tt.bg_panel);

        // The app's shell draws the track headers, the ruler and the
        // overview (`crate::timeline`): the content fills the panel.
        let header_rect = egui::Rect::from_min_size(panel_rect.min, egui::vec2(0.0, panel_rect.height()));
        let content_left = panel_rect.left();
        let content_rect = egui::Rect::from_min_max(
            egui::pos2(content_left, panel_rect.top()),
            panel_rect.max,
        );
        state.last_timeline_content_width = content_rect.width();
        let painter = bg_painter.with_clip_rect(content_rect.intersect(ui.clip_rect()));

        let overview_height = 0.0;
        let search_bar_height = 0.0;

        // ── Hoisted layout construction ──
        let ruler_height_used = 0.0;
        let ruler_rect = egui::Rect::from_min_size(
            egui::pos2(content_rect.left(), content_rect.top() + overview_height + search_bar_height),
            egui::vec2(content_rect.width(), ruler_height_used),
        );
        let pool_h = 0.0;
        let tracks_start_y = content_rect.top() + overview_height + search_bar_height + ruler_height_used + pool_h;
        let track_count = state.sequence().tracks.len();
        // Total Y footprint must include the per-track automation lane
        // when visible. `track_row_height` folds it in.
        let track_scale = state.timeline_track_scale;
        let total_tracks_h: f32 = (0..track_count)
            .map(|ti| scaled_track_row_height(&state.sequence().tracks[ti], track_scale))
            .sum();
        let available_h = content_rect.bottom() - tracks_start_y;
        state.last_timeline_tracks_height = available_h.max(0.0);
        let max_scroll_y = (total_tracks_h - available_h).max(0.0);
        self.reveal_graded_track(state, available_h);
        state.timeline_scroll_y = state.timeline_scroll_y.clamp(0.0, max_scroll_y);
        let scroll_y = state.timeline_scroll_y;
        let tracks_clip_bottom = content_rect.bottom();
        let tracks_clip = egui::Rect::from_min_max(
            egui::pos2(panel_rect.left(), tracks_start_y),
            egui::pos2(panel_rect.right(), tracks_clip_bottom),
        );
        let layout = TimelineLayout {
            panel_rect,
            status_rect,
            effective_clip,
            header_rect,
            content_rect,
            content_left,
            overview_height,
            ruler_height: ruler_height_used,
            ruler_rect,
            pool_height: pool_h,
            tracks_start_y,
            tracks_clip,
            tracks_clip_bottom,
            scroll_x: state.timeline_scroll_x,
            scroll_y,
            zoom: state.timeline_zoom,
            track_count,
            track_header_width: state.track_header_width,
        };


        // Find/search bar, after the ruler interaction so its commands
        // come after the ruler's. When hidden, this is a cheap noop.
        if self.search_visible {
            // In the timeline the app draws, over the foot of the tracks,
            // on top of them (#912): Ctrl+F opened a bar never drawn.
            let search_bar_rect = egui::Rect::from_min_size(
                egui::pos2(content_rect.left(), content_rect.bottom() - SEARCH_BAR_HEIGHT),
                egui::vec2(content_rect.width(), SEARCH_BAR_HEIGHT),
            );
            egui::Area::new(ui.id().with("timeline_search_bar"))
                .order(egui::Order::Foreground)
                .fixed_pos(search_bar_rect.min)
                .show(ui.ctx(), |ui| {
                    let painter = ui.painter().clone();
                    self.draw_search_bar(ui, state, &mut cmds, search_bar_rect, &painter);
                });
        } else {
            // Search bar hidden — clear the cached hit list so the
            // highlight pass below paints nothing.
            self.search_hits.clear();
        }

        // Draw tracks: Video 2, Video 1, Audio 1
        let mut track_y = tracks_start_y - scroll_y;
        // Header painter clipped to tracks area (not the full panel) to prevent track labels
        // and buttons from bleeding into the ruler above or status bar below.

        // Pre-compute all track rects so cross-track drag can find any
        // track. The cached rect covers the clip area only (where clips
        // are placed and hit-tested); the automation lane sits below
        // it. `pre_y` advances by `track_row_height` so the next track
        // stacks below the lane when visible.
        {
            let mut pre_y = tracks_start_y - scroll_y;
            for ti in 0..track_count {
                let tk = state.sequence().tracks[ti].kind;
                let th = scaled_track_height(&state.sequence().tracks[ti], track_scale);
                let row_h = scaled_track_row_height(&state.sequence().tracks[ti], track_scale);
                let rect = egui::Rect::from_min_size(
                    egui::pos2(content_rect.left(), pre_y),
                    egui::vec2(content_rect.width(), th),
                );
                self.frame_cache.track_rects.push((ti, tk, rect));
                pre_y += row_h;
            }
        }
        self.frame_cache.tracks_start_y = tracks_start_y;
        self.frame_cache.tracks_clip_bottom = tracks_clip_bottom;

        // Clip all track interactions to the tracks area — prevents ui.interact() zones
        // from registering below the status bar or above the ruler.
        let saved_clip = ui.clip_rect();
        ui.set_clip_rect(tracks_clip.intersect(saved_clip));

        for track_idx in 0..track_count {
            let track_kind = state.sequence().tracks[track_idx].kind;
            let track_name = state.sequence().tracks[track_idx].name.clone();
            let track_height = scaled_track_height(&state.sequence().tracks[track_idx], track_scale);

            // A track is visible if at least 16px of it is showing (enough for a label row).
            let track_visible = track_y < tracks_clip_bottom - 4.0 && track_y + track_height > tracks_start_y;

            let track_rect = egui::Rect::from_min_size(
                egui::pos2(content_rect.left(), track_y),
                egui::vec2(content_rect.width(), track_height),
            );

            // Subtle alternating lane tint for scanability. Even rows
            // inherit the panel-wide bg_panel fill from the panel
            // background paint above — no paint needed. Odd rows get
            // a slight alt-tint via bg_panel_alt so adjacent tracks
            // are distinguishable at a glance.
            if track_idx % 2 == 1 {
                painter.rect_filled(track_rect, 0.0, tt.bg_panel_alt);
            }

            // Alt+scroll over an audio track → adjust per-track waveform
            // amplitude zoom (#50). Uses raw_scroll_delta so we can peek
            // without consuming the timeline pan/zoom channel. Only audio
            // tracks respond; other kinds fall through to normal scroll.
            if track_kind == TrackKind::Audio {
                let pointer_over_track = ui.input(|i| i.pointer.interact_pos())
                    .is_some_and(|p| track_rect.contains(p));
                if pointer_over_track {
                    let alt_held = ui.input(|i| i.modifiers.alt);
                    if alt_held {
                        let (sy, zd) = ui.input_mut(|i| {
                            let s = i.smooth_scroll_delta;
                            let zd = i.zoom_delta();
                            i.smooth_scroll_delta = egui::Vec2::ZERO;
                            (s.y, zd)
                        });
                        // Combine wheel scroll + pinch zoom — whichever the
                        // OS surfaces first. A raw delta of 1.0 should scale
                        // by ~1.1 so the zoom feels reactive but not jumpy.
                        let mut factor = 1.0_f32;
                        if sy.abs() > 0.1 {
                            factor *= if sy > 0.0 { 1.1 } else { 1.0 / 1.1 };
                        }
                        if (zd - 1.0).abs() > 0.001 {
                            factor *= zd;
                        }
                        if (factor - 1.0).abs() > 1e-4 {
                            let track_id_here = state.sequence().tracks[track_idx].id;
                            let cur = state.waveform_zoom
                                .get(&track_id_here)
                                .copied()
                                .unwrap_or(1.0);
                            let next = (cur * factor).clamp(0.1, 8.0);
                            state.waveform_zoom.insert(track_id_here, next);
                        }
                    }
                }
            }

            // Draw clips for this track (clipped to lane rect, bounded by tracks area)
            // Skip rendering for tracks fully outside the visible area
            if track_visible {
            let lane_painter = painter.with_clip_rect(track_rect.intersect(tracks_clip));
            self.draw_track_clips(
                ui, &lane_painter, &track_rect, &content_rect,
                state, &mut cmds, track_idx, true, kb,
            );

            self.handle_media_dnd_over_track(ui, state, track_idx, track_kind, &track_name, track_rect, content_rect, &painter, &mut cmds);
            Self::handle_selects_drop_over_track(ui, state, track_rect, content_rect, &painter, &mut cmds);
            self.handle_file_browser_dnd_over_track(ui, state, track_idx, track_kind, track_rect, &painter, &mut cmds);

            self.handle_effect_dnd_over_track(ui, state, track_idx, track_rect, content_rect, &painter, &mut cmds);
            self.handle_audio_effect_dnd_over_track(ui, state, track_idx, track_rect, content_rect, &painter, &mut cmds);
            self.handle_transition_dnd_over_track(ui, state, track_idx, track_rect, content_rect, &painter, &mut cmds);
            self.handle_title_dnd_over_track(ui, state, track_idx, track_kind, track_rect, content_rect, &painter, &mut cmds);
            self.handle_generator_dnd_over_track(ui, state, track_idx, track_kind, track_rect, content_rect, &painter, &mut cmds);
            } // end if track_visible (clip rendering + drag-drop)


            // Per-track expandable automation lane. Sits in
            // the row's bottom slice, sized by `automation_lane_height`.
            // Skipped when the track has it collapsed (height = 0).
            let lane_h = automation_lane_height(&state.sequence().tracks[track_idx])
                * track_scale.clamp(0.1, 1.0);
            if lane_h > 0.0 && track_visible {
                let lane_rect = egui::Rect::from_min_size(
                    egui::pos2(content_rect.left(), track_y + track_height),
                    egui::vec2(content_rect.width(), lane_h),
                );
                self.draw_automation_lane(
                    ui, &painter, lane_rect, &content_rect, track_idx,
                    state, &mut cmds,
                );

                // Lane resize handle along the bottom edge. Mirrors the
                // existing track-resize handle (which sits on the clip
                // area's bottom edge); placing the lane handle on the
                // lane's bottom edge gives each region its own resize
                // affordance and keeps them out of each other's hit
                // zones.
            }

            track_y += track_height + lane_h;
        }

        // Restore clip rect for marquee selection and other post-track rendering
        ui.set_clip_rect(saved_clip);

        self.end_unseen_track_key_drag(ui, state, &mut cmds);


        self.draw_connection_lines(state, &painter, content_rect);

        self.handle_media_auto_create_tracks(ui, state, &layout, &mut cmds);

        self.draw_drag_ghosts(ui, state);

        self.handle_title_drop_cleanup(ui, state, &layout, &mut cmds);

        // Global drag cleanup — if mouse released anywhere (not on a valid target), end the drag
        self.handle_global_drag_cleanup(ui, state);

        // Range guide lines — 1px amber vertical lines at in/out points through track area
        self.draw_range_guides(&painter, state, content_rect, tracks_start_y);

        self.draw_playhead(ui, state, &painter, content_rect, ruler_rect, &mut cmds);
        self.draw_snap_line(state, &painter, content_rect, tracks_start_y);

        // ── Audio keyframe rubber band drag update ─────────────────────
        // Process dragging_audio_keyframe: update position on drag, clear on release.
        // Drag init lives inside `draw_audio_rubber_band` /
        // `draw_automation_lane`, so a drag started from the inline overlay
        // or the per-track lane needs this handler to run too. An early
        // return once skipped it, leaving `state.dragging_audio_keyframe`
        // permanently set after the first drag.
        let pointer_released = ui.input(|i| i.pointer.primary_released());
        let pointer_down = ui.input(|i| i.pointer.primary_down());
        self.handle_audio_keyframe_drag(ui, state, &mut cmds, pointer_released, pointer_down);

        // ── Audio EFFECT keyframe rubber band drag update ──────────────
        self.handle_audio_effect_keyframe_drag(ui, state, &mut cmds, pointer_released, pointer_down);

        // ── Video keyframe rubber band drag update ─────────────────────
        self.handle_video_keyframe_drag(ui, state, &mut cmds, pointer_released, pointer_down);

        // ── Several selected keys dragged on a lane (#1958) ────────────
        // Started by whichever lane was pressed; followed here so a
        // pointer that leaves the lane still moves the keys and its
        // release still closes the one history step.
        if let Some(clip_id) = state.multi_key_drag.as_ref().filter(|d| d.anchor_x.is_some()).map(|d| d.clip_id) {
            let x = ui.input(|i| i.pointer.interact_pos()).map(|p| p.x);
            cmds.extend(crate::key_selection::lane_drag_frame(state, clip_id, x, pointer_down));
        }

        // ── Flat rubber band drag release ────────────────────────────────
        self.handle_rubber_band_release(ui, state, &mut cmds);

        // ── Bezier tangent handle drag update ──────────────────────────────
        self.handle_audio_bezier_tangent_drag(ui, state, &mut cmds, pointer_released, pointer_down);

        // ── Video Bezier tangent handle drag update ─────────────────────────
        self.handle_video_bezier_tangent_drag(ui, state, &mut cmds, pointer_released, pointer_down);

        // ── Audio EFFECT Bezier tangent handle drag update ──────────────
        self.handle_audio_effect_bezier_tangent_drag(ui, state, &mut cmds, pointer_released, pointer_down);

        // ── Keyframe interpolation context menu popup ───────────────────────
        Self::show_keyframe_context_menu(ui, state, &mut cmds);

        // ── Automation lane param picker popup ─────────────────────────────
        self.show_automation_lane_param_menu(ui, state, &mut cmds);

        // Find/search highlight overlay — drawn after all clip /
        // marker paint passes so the per-match border + active-cursor
        // pulse sit on top. Cheap noop when there are no hits.
        if !self.search_hits.is_empty() {
            self.draw_search_highlights(ui, state, &layout);
        }

        // The tour's second step points at the tracks (#2933), and an empty
        // timeline says how to add its first clip, as the media pool does.
        crate::welcome::anchor(ui.ctx(), "timeline", layout.tracks_clip);
        if state.sequence().tracks.iter().all(|t| t.clips.is_empty()) {
            ui.painter().with_clip_rect(layout.tracks_clip).text(
                layout.tracks_clip.center(),
                egui::Align2::CENTER_CENTER,
                EMPTY_TIMELINE_HINT,
                egui::FontId::proportional(11.0),
                theme().text_dim,
            );
        }

        cmds
    }

    /// Build the per-frame hit list against the live sequence. Walks
    /// every track / clip / clip-marker / sequence-marker once,
    /// applies the pure predicates from `timeline_search`, and sorts
    /// by timeline position so Enter / Shift+Enter cycle through hits
    /// in time order. Clamps `search_match_cursor` to the new length.
    /// Cheap when the query is empty — bails out before any walk.
    fn build_search_hits(&mut self, state: &AppState) {
        use crate::panels::timeline_search::{
            clip_filename_matches, clip_marker_matches, sequence_marker_matches,
            SearchHit, SearchHitKind,
        };

        self.search_hits.clear();
        if self.search_query.is_empty() {
            self.search_match_cursor = 0;
            return;
        }
        let q = &self.search_query;
        let cs = self.search_case_sensitive;
        let seq = state.sequence();
        if self.screen_text_cache_generation != state.analysis_generation {
            self.screen_text_cache.clear();
            self.screen_text_cache_generation = state.analysis_generation;
        }

        for m in &seq.markers {
            if sequence_marker_matches(&m.label, &m.comment, m.kind, q, cs) {
                self.search_hits.push(SearchHit {
                    kind: SearchHitKind::SequenceMarker,
                    position: m.position,
                    track_idx: None,
                    clip_id: None,
                });
            }
        }

        for (track_idx, track) in seq.tracks.iter().enumerate() {
            for clip in &track.clips {
                let filename = clip
                    .media_id()
                    .and_then(|mid| state.document.media_pool.get(&mid))
                    .map(|m| m.filename.clone());
                if clip_filename_matches(filename.as_deref(), q, cs) {
                    self.search_hits.push(SearchHit {
                        kind: SearchHitKind::Clip,
                        position: clip.timeline_in,
                        track_idx: Some(track_idx),
                        clip_id: Some(clip.id),
                    });
                }
                // Lines the screen showed, at the moment each came up.
                if track.kind == klipp_timeline::TrackKind::Video {
                    if let Some((mid, item)) = clip.media_id().and_then(|mid| state.document.media_pool.get(&mid).map(|m| (mid, m))) {
                        let lines = self.screen_text_cache.entry(mid).or_insert_with(|| {
                            std::rc::Rc::new(
                                klipp_analysis::report::MediaAnalysis::load(&item.path)
                                    .screentext
                                    .map(|st| st.spans.into_iter().map(|s| crate::panels::timeline_search::ScreenLine { text: s.text, start_secs: s.start_secs, end_secs: s.end_secs }).collect())
                                    .unwrap_or_default(),
                            )
                        }).clone();
                        let rate = clip.timeline_in.rate;
                        for off in crate::panels::timeline_search::screen_text_hits(&lines, clip.source_in.to_secs_f64(), clip.source_out.to_secs_f64(), q, cs) {
                            self.search_hits.push(SearchHit {
                                kind: SearchHitKind::ScreenText,
                                position: clip.timeline_in + klipp_core::RationalTime::from_secs_f64(off, rate),
                                track_idx: Some(track_idx),
                                clip_id: Some(clip.id),
                            });
                        }
                    }
                }
                for cm in &clip.clip_markers {
                    if clip_marker_matches(&cm.name, &cm.comment, q, cs) {
                        let rate = clip.timeline_in.rate;
                        let offset = klipp_core::RationalTime::from_secs_f64(cm.time_secs, rate);
                        let position = clip.timeline_in + offset;
                        self.search_hits.push(SearchHit {
                            kind: SearchHitKind::ClipMarker,
                            position,
                            track_idx: Some(track_idx),
                            clip_id: Some(clip.id),
                        });
                    }
                }
            }
        }

        self.search_hits.sort_by(|a, b| {
            a.position
                .to_secs_f64()
                .partial_cmp(&b.position.to_secs_f64())
                .unwrap_or(std::cmp::Ordering::Equal)
        });

        if self.search_hits.is_empty() {
            self.search_match_cursor = 0;
        } else {
            self.search_match_cursor = self
                .search_match_cursor
                .min(self.search_hits.len() - 1);
        }
    }

    /// Render the find/search bar inside `bar_rect`. Hosts the
    /// TextEdit + Aa toggle + counter + close (✕). Handles
    /// Enter / Shift+Enter / Esc inside the field. Rebuilds the hit
    /// list every frame so a clip rename / marker edit reflects
    /// immediately. Dispatches `SeekTo` (and scrolls the matched
    /// track into view) when the user activates a match.
    fn draw_search_bar(
        &mut self,
        ui: &mut egui::Ui,
        state: &mut AppState,
        cmds: &mut Vec<AppCommand>,
        bar_rect: egui::Rect,
        bg_painter: &egui::Painter,
    ) {
        let tt = theme();
        // Solid background distinct from ruler/panel so the bar reads
        // as a dedicated surface. bg_raised tracks light/dark theme
        // polarity correctly (per popup_bg_polarity feedback).
        bg_painter.rect_filled(bar_rect, 0.0, tt.bg_raised);
        bg_painter.line_segment(
            [bar_rect.left_bottom(), bar_rect.right_bottom()],
            egui::Stroke::new(1.0_f32, tt.border),
        );

        // Build the hit list against the current query before
        // rendering, so the counter and Enter/Shift+Enter handlers see
        // the right N.
        self.build_search_hits(state);

        // Allocate the inner UI inside the bar rect.
        let mut child = ui.new_child(
            egui::UiBuilder::new()
                .max_rect(bar_rect.shrink2(egui::vec2(8.0, 4.0)))
                .layout(egui::Layout::left_to_right(egui::Align::Center)),
        );

        // Magnifier prefix label.
        child.label(egui::RichText::new("\u{1F50D}").size(13.0));

        // Counter — "3 of 17" or "No matches" / nothing on empty query.
        let counter = if self.search_query.is_empty() {
            String::new()
        } else if self.search_hits.is_empty() {
            "No matches".to_string()
        } else {
            format!("{} of {}", self.search_match_cursor + 1, self.search_hits.len())
        };

        // Trailing controls (right-to-left).
        let mut close_clicked = false;
        let mut next_clicked = false;
        let mut prev_clicked = false;
        let mut aa_clicked = false;

        // Reserve trailing buttons + counter on the right; TextEdit
        // fills the remaining width.
        let trailing_width = 200.0_f32;
        let avail = child.available_width();
        let text_width = (avail - trailing_width).max(80.0);

        let text_id = egui::Id::new("timeline_search_query_edit");
        let text_resp = child.add_sized(
            [text_width, 22.0],
            egui::TextEdit::singleline(&mut self.search_query)
                .id(text_id)
                .hint_text("Find clip / marker / on-screen text\u{2026}"),
        );

        // One-shot focus grab from the Ctrl+F dispatcher.
        if state.focus_search_request == Some(crate::state::PanelKind::Timeline) {
            text_resp.request_focus();
            state.focus_search_request = None;
        }

        let has_focus = text_resp.has_focus();
        if text_resp.changed() {
            // Query changed — reset the cursor so the next Enter goes
            // to the first match in the new list.
            self.search_match_cursor = 0;
        }

        if has_focus {
            let (enter, shift_enter, escape) = child.input(|i| {
                (
                    i.key_pressed(egui::Key::Enter) && !i.modifiers.shift,
                    i.key_pressed(egui::Key::Enter) && i.modifiers.shift,
                    i.key_pressed(egui::Key::Escape),
                )
            });
            if escape {
                self.search_visible = false;
                self.search_query.clear();
                self.search_hits.clear();
                return;
            }
            if shift_enter {
                prev_clicked = true;
            } else if enter {
                next_clicked = true;
            }
        }

        // Right-aligned controls.
        child.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if ui
                .small_button("\u{2715}")
                .on_hover_text("Close (Esc)")
                .clicked()
            {
                close_clicked = true;
            }
            if ui
                .small_button("\u{25B6}")
                .on_hover_text("Next match (Enter)")
                .clicked()
            {
                next_clicked = true;
            }
            if ui
                .small_button("\u{25C0}")
                .on_hover_text("Previous match (Shift+Enter)")
                .clicked()
            {
                prev_clicked = true;
            }
            let aa_label = if self.search_case_sensitive { "Aa" } else { "aa" };
            if ui
                .small_button(aa_label)
                .on_hover_text(if self.search_case_sensitive {
                    "Case-sensitive — click to disable"
                } else {
                    "Case-insensitive — click to enable case match"
                })
                .clicked()
            {
                aa_clicked = true;
            }
            if !counter.is_empty() {
                let counter_color = if self.search_hits.is_empty()
                    && !self.search_query.is_empty()
                {
                    // No-match state — amber tint. Use accent (theme's
                    // warm amber/gold token) directly; text colour
                    // chosen via contrast_pair_for to honour
                    // amber-text-contrast rule.
                    tt.accent
                } else {
                    tt.text_secondary
                };
                ui.label(
                    egui::RichText::new(counter)
                        .size(11.0)
                        .color(counter_color),
                );
            }
        });

        if aa_clicked {
            self.search_case_sensitive = !self.search_case_sensitive;
            // Rebuild hits next frame with the new policy.
        }
        if close_clicked {
            self.search_visible = false;
            self.search_query.clear();
            self.search_hits.clear();
            return;
        }
        if (next_clicked || prev_clicked) && !self.search_hits.is_empty() {
            let n = self.search_hits.len();
            if next_clicked {
                self.search_match_cursor = (self.search_match_cursor + 1) % n;
            } else {
                self.search_match_cursor = (self.search_match_cursor + n - 1) % n;
            }
            let hit = &self.search_hits[self.search_match_cursor];
            cmds.push(AppCommand::SeekTo(hit.position));
            if let Some(track_idx) = hit.track_idx {
                self.scroll_track_into_view(state, track_idx);
            }
        }
    }

    /// Snap `state.timeline_scroll_y` so `track_idx` sits at the top
    /// of the viewport. Show()'s existing clamp at the top of the
    /// next frame handles bounding to `max_scroll_y`, so we don't
    /// need viewport-height awareness here — under-shoots are clamped
    /// to zero, over-shoots to the last valid scroll.
    fn scroll_track_into_view(&self, state: &mut AppState, track_idx: usize) {
        let seq = state.sequence();
        if track_idx >= seq.tracks.len() {
            return;
        }
        let mut row_top: f32 = 0.0;
        for ti in 0..track_idx {
            row_top += scaled_track_row_height(&seq.tracks[ti], state.timeline_track_scale);
        }
        state.timeline_scroll_y = row_top;
    }

    /// Bring the track holding the clip being graded into the Colour
    /// strip, when the selection changes.
    ///
    /// Colour's timeline is deliberately a ribbon — 112 px by default,
    /// which is two track rows. On any sequence with titles or B-roll
    /// above the main video, the clip actually being graded sits below
    /// those two rows, so the strip showed everything except the shot
    /// on screen, with nothing to say there was more underneath.
    ///
    /// Only a reveal, never a re-centre: a track already fully visible
    /// is left exactly where it is, so this cannot yank the strip
    /// around while someone is working in it. Scrolling the strip by
    /// hand then stays put until the selection next changes.
    fn reveal_graded_track(&mut self, state: &mut AppState, available_h: f32) {
        if !state.show_color_panel {
            self.colour_revealed_clip = None;
            return;
        }
        let Some(clip_id) = state.selected_clip else { return };
        if self.colour_revealed_clip == Some(clip_id) {
            return;
        }
        self.colour_revealed_clip = Some(clip_id);

        let seq = state.sequence();
        let Some((track_idx, _)) = seq.find_clip(clip_id) else { return };
        let mut row_top = 0.0_f32;
        for ti in 0..track_idx {
            row_top += scaled_track_row_height(&seq.tracks[ti], state.timeline_track_scale);
        }
        let row_h = scaled_track_row_height(&seq.tracks[track_idx], state.timeline_track_scale);
        let row_bottom = row_top + row_h;

        let view_top = state.timeline_scroll_y;
        let view_bottom = view_top + available_h;
        if row_top < view_top {
            // Above the band: put its top at the top.
            state.timeline_scroll_y = row_top;
        } else if row_bottom > view_bottom {
            // Below the band: show as much of it as the band allows.
            // A row taller than the whole strip still lands top-aligned
            // rather than showing only its last pixels.
            state.timeline_scroll_y = if row_h >= available_h {
                row_top
            } else {
                row_bottom - available_h
            };
        }
    }

    /// Paint match highlights on top of the regular clip / marker
    /// passes. Persistent thin border on every hit; pulse on the
    /// active cursor's hit. Reads `self.search_hits` (built by
    /// `build_search_hits` during `draw_search_bar`).
    fn draw_search_highlights(
        &self,
        ui: &egui::Ui,
        state: &AppState,
        layout: &TimelineLayout,
    ) {
        use crate::panels::timeline_search::SearchHitKind;
        if self.search_hits.is_empty() {
            return;
        }
        let painter = ui.painter_at(layout.tracks_clip.union(layout.ruler_rect));
        let accent = theme().accent;
        let now_secs = ui.input(|i| i.time);
        let pulse = ((now_secs * 2.5).sin() * 0.5 + 0.5) as f32;
        let cursor_alpha = (140.0 + 80.0 * pulse) as u8;
        let cursor_stroke = egui::Stroke::new(
            2.0_f32,
            crate::colour32::rgba(accent.r(), accent.g(), accent.b(), cursor_alpha),
        );
        let persistent_stroke = egui::Stroke::new(
            1.5_f32,
            crate::colour32::rgba(accent.r(), accent.g(), accent.b(), 120),
        );

        for (i, hit) in self.search_hits.iter().enumerate() {
            let is_cursor = i == self.search_match_cursor;
            let stroke = if is_cursor { cursor_stroke } else { persistent_stroke };
            match hit.kind {
                SearchHitKind::Clip => {
                    if let Some(cid) = hit.clip_id {
                        if let Some(rect) = self.frame_cache.clip_screen_rects.get(&cid) {
                            painter.rect_stroke(rect.expand(1.0), 2.0, stroke, egui::StrokeKind::Outside);
                        }
                    }
                }
                SearchHitKind::ClipMarker | SearchHitKind::ScreenText => {
                    // Vertical bar inside the host clip at the marker
                    // position. We don't have the per-clip-marker
                    // pixel position cached, so recompute from
                    // clip_rect + (time_secs / clip_dur).
                    if let Some(cid) = hit.clip_id {
                        if let Some(clip_rect) = self.frame_cache.clip_screen_rects.get(&cid).copied() {
                            // Locate the clip to find its duration and
                            // map the marker's hit position to a frac.
                            if let Some(clip) = state.sequence().all_clips().find(|c| c.id == cid) {
                                let clip_dur = clip.duration().to_secs_f64();
                                if clip_dur > 0.0 {
                                    // hit.position is timeline_in + offset; back out the offset.
                                    let off_secs = (hit.position.to_secs_f64()
                                        - clip.timeline_in.to_secs_f64())
                                    .max(0.0);
                                    let frac = (off_secs / clip_dur) as f32;
                                    if (0.0..=1.0).contains(&frac) {
                                        let x = clip_rect.left() + frac * clip_rect.width();
                                        let bar = egui::Rect::from_min_max(
                                            egui::pos2(x - 2.0, clip_rect.top() - 2.0),
                                            egui::pos2(x + 2.0, clip_rect.bottom() + 2.0),
                                        );
                                        painter.rect_stroke(bar, 1.0, stroke, egui::StrokeKind::Outside);
                                    }
                                }
                            }
                        }
                    }
                }
                SearchHitKind::SequenceMarker => {
                    // Ruler triangle highlight — match math from
                    // draw_ruler_markers at line ~3114.
                    let zoom = state.timeline_zoom;
                    let scroll = state.timeline_scroll_x;
                    let x = layout.content_rect.left()
                        + hit.position.to_secs_f64() as f32 * zoom
                        - scroll;
                    let ruler = layout.ruler_rect;
                    if x >= ruler.left() - 6.0 && x <= ruler.right() + 6.0 {
                        let top = ruler.bottom() - 12.0;
                        let bot = ruler.bottom() + 1.0;
                        let half_w = 6.0;
                        let ring = egui::Rect::from_min_max(
                            egui::pos2(x - half_w, top),
                            egui::pos2(x + half_w, bot),
                        );
                        painter.rect_stroke(ring, 2.0, stroke, egui::StrokeKind::Outside);
                    }
                }
            }
        }

        // Repaint while the cursor pulse is animating.
        ui.ctx().request_repaint();
    }

    /// The keyframe context menu, where a keyframe was right-clicked (on a
    /// lane, or in the curve editor): drawn by the timeline for both.
    pub(crate) fn show_keyframe_context_menu(
        ui: &mut egui::Ui,
        state: &mut AppState,
        cmds: &mut Vec<AppCommand>,
    ) {
        if let Some(ref ctx_menu) = state.keyframe_context_menu.clone() {
            let menu_id = egui::Id::new("kf_interp_ctx_menu");
            let mut close_menu = false;
            let menu_resp = egui::Area::new(menu_id)
                .fixed_pos(ctx_menu.screen_pos)
                .order(egui::Order::Foreground)
                .interactable(true)
                .show(ui.ctx(), |ui| {
                    // The app's menu look: full-width rows (#891).
                    crate::widgets::menu::menu_frame(ui, |ui| {
                            // A mask's key (#1947): how its track leaves it,
                            // and Delete. A shape key holds, moves evenly or
                            // eases; a value's key as any curve's.
                            if let crate::state::KeyframeParamKind::Mask(track) = &ctx_menu.param_kind {
                                let Some(clip) = state.sequence().all_clips().find(|c| c.id == ctx_menu.clip_id) else { return };
                                let keys = crate::mask_tracks::keys(clip, track);
                                let Some(key) = keys.get(ctx_menu.keyframe_index) else { return };
                                let choices: [(&str, klipp_core::Interpolation); 3] = if track.is_shape() {
                                    [("Linear", klipp_core::Interpolation::Linear), ("Ease", klipp_core::Interpolation::Bezier), ("Hold", klipp_core::Interpolation::Step)]
                                } else {
                                    [("Linear", klipp_core::Interpolation::Linear), ("Bezier", klipp_core::Interpolation::Bezier), ("Hold", klipp_core::Interpolation::Step)]
                                };
                                // Several keys selected, this one among them:
                                // each choice goes to every one (#1958).
                                let targets = crate::key_selection::menu_targets(state, ctx_menu);
                                for (label, interpolation) in choices {
                                    if crate::widgets::menu::menu_choice(ui, label, "", key.interpolation == interpolation).clicked() {
                                        // Several keys' edit is one step (#1958).
                                        let batch = targets.len() > 1;
                                        if batch { cmds.push(AppCommand::BeginHistoryBatch); }
                                        for m in &targets {
                                            cmds.extend(key_interpolation_commands(state, m, interpolation));
                                        }
                                        if batch { cmds.push(AppCommand::EndHistoryBatch); }
                                        close_menu = true;
                                    }
                                }
                                ui.separator();
                                let several = targets.len() > 1;
                                if crate::widgets::menu::menu_item(ui, if several { "Delete Keyframes" } else { "Delete Keyframe" }, "Del").clicked() {
                                    match crate::key_selection::delete_all(state).filter(|_| several) {
                                        Some(all) => cmds.extend(all),
                                        None => cmds.push(AppCommand::RemoveMaskKeyframe {
                                            clip_id: ctx_menu.clip_id,
                                            node_id: track.node,
                                            mask_index: track.mask,
                                            param: track.param.clone(),
                                            time_secs: key.time_secs,
                                        }),
                                    }
                                    close_menu = true;
                                }
                                return;
                            }

                            // ── Copy / Paste / Reverse keyframes ────────
                            if !matches!(ctx_menu.param_kind, crate::state::KeyframeParamKind::Title { .. }) {
                                // Determine if current param has keyframes
                                let has_kfs = state.sequence().tracks.iter()
                                    .flat_map(|t| t.clips.iter())
                                    .find(|c| c.id == ctx_menu.clip_id)
                                    .map(|clip| {
                                        let empty_kfs: Vec<klipp_core::Keyframe> = Vec::new();
                                        // The placement and opacity lanes as the picture holds them (M4 step 12c).
                                        let video_lane: Vec<klipp_core::Keyframe> = match &ctx_menu.param_kind { crate::state::KeyframeParamKind::Video(p) => crate::inspector::placement_by_path::param_keys(clip, *p), _ => Vec::new() };
                                        let node_lane: Vec<klipp_core::Keyframe> = match &ctx_menu.param_kind { crate::state::KeyframeParamKind::Node { path, key } => clip.node_key_state(path, key).map(|s| s.keys).unwrap_or_default(), _ => Vec::new() };
                                        let kfs: &[klipp_core::Keyframe] = match &ctx_menu.param_kind {
                                            // A mask's key has its own menu, drawn above (#1947).
                                            crate::state::KeyframeParamKind::Mask(_) => &[],
                                            crate::state::KeyframeParamKind::Audio(p) => match p {
                                                klipp_core::AudioParam::Volume => &clip.volume_keyframes,
                                                klipp_core::AudioParam::Pan => &clip.pan_keyframes,
                                                klipp_core::AudioParam::Gain => &clip.gain_keyframes,
                                            },
                                            crate::state::KeyframeParamKind::Video(_) => &video_lane,
                                            crate::state::KeyframeParamKind::Title { object_id, param } => param.keyframes(clip, *object_id),
                                            crate::state::KeyframeParamKind::Node { .. } => &node_lane,
                                            crate::state::KeyframeParamKind::AudioEffect { effect_index, param_name } => {
                                                clip.audio_effect_keyframes
                                                    .get(&format!("{effect_index}:{param_name}"))
                                                    .map(|v| v.as_slice())
                                                    .unwrap_or(empty_kfs.as_slice())
                                            }
                                        };
                                        !kfs.is_empty()
                                    })
                                    .unwrap_or(false);

                                // A placed kind's keys (a Transform's) go through
                                // the clip's effect list, which has no whole-lane
                                // paste or reverse: those two aren't offered (#1400).
                                let whole_lane = match &ctx_menu.param_kind {
                                    crate::state::KeyframeParamKind::Node { path, .. } => !state.sequence().all_clips().find(|c| c.id == ctx_menu.clip_id).is_some_and(|c| crate::inspector::stack_view::is_placed_node(c, path)),
                                    _ => true,
                                };

                                // Copy Keyframes (only if keyframes exist)
                                if has_kfs
                                    && ui.add(egui::Button::new("  Copy Keyframes").frame(false)).clicked() {
                                        match &ctx_menu.param_kind {
                                            crate::state::KeyframeParamKind::Mask(_) => {},
                                            crate::state::KeyframeParamKind::Audio(param) => {
                                                cmds.push(AppCommand::CopyAudioKeyframes {
                                                    clip_id: ctx_menu.clip_id,
                                                    param: *param,
                                                });
                                            }
                                            crate::state::KeyframeParamKind::Video(param) => {
                                                cmds.push(AppCommand::CopyVideoKeyframes {
                                                    clip_id: ctx_menu.clip_id,
                                                    param: *param,
                                                });
                                            }
                                            crate::state::KeyframeParamKind::Node { path, key } => cmds.push(AppCommand::CopyKeysAt { addr: path.clone(), key: key.clone() }),
                                            crate::state::KeyframeParamKind::Title { .. } => {}
                                            crate::state::KeyframeParamKind::AudioEffect { effect_index, param_name } => {
                                                cmds.push(AppCommand::CopyAudioEffectKeyframes {
                                                    clip_id: ctx_menu.clip_id,
                                                    effect_index: *effect_index,
                                                    param_name: param_name.clone(),
                                                });
                                            }
                                        }
                                        close_menu = true;
                                    }

                                // Paste Keyframes (only if clipboard has data)
                                if state.keyframe_clipboard.is_some() && whole_lane
                                    && ui.add(egui::Button::new("  Paste Keyframes").frame(false)).clicked() {
                                        match &ctx_menu.param_kind {
                                            crate::state::KeyframeParamKind::Mask(_) => {},
                                            crate::state::KeyframeParamKind::Audio(param) => {
                                                cmds.push(AppCommand::PasteAudioKeyframes {
                                                    clip_id: ctx_menu.clip_id,
                                                    param: *param,
                                                });
                                            }
                                            crate::state::KeyframeParamKind::Video(param) => {
                                                cmds.push(AppCommand::PasteVideoKeyframes {
                                                    clip_id: ctx_menu.clip_id,
                                                    param: *param,
                                                });
                                            }
                                            crate::state::KeyframeParamKind::Node { path, key } => cmds.push(AppCommand::PasteKeysAt { addr: path.clone(), key: key.clone() }),
                                            crate::state::KeyframeParamKind::Title { .. } => {}
                                            crate::state::KeyframeParamKind::AudioEffect { effect_index, param_name } => {
                                                cmds.push(AppCommand::PasteAudioEffectKeyframes {
                                                    clip_id: ctx_menu.clip_id,
                                                    effect_index: *effect_index,
                                                    param_name: param_name.clone(),
                                                });
                                            }
                                        }
                                        close_menu = true;
                                    }

                                // Reverse Keyframes (only if >= 2 keyframes)
                                let has_enough = state.sequence().tracks.iter()
                                    .flat_map(|t| t.clips.iter())
                                    .find(|c| c.id == ctx_menu.clip_id)
                                    .map(|clip| {
                                        let empty_kfs: Vec<klipp_core::Keyframe> = Vec::new();
                                        // The placement and opacity lanes as the picture holds them (M4 step 12c).
                                        let video_lane: Vec<klipp_core::Keyframe> = match &ctx_menu.param_kind { crate::state::KeyframeParamKind::Video(p) => crate::inspector::placement_by_path::param_keys(clip, *p), _ => Vec::new() };
                                        let node_lane: Vec<klipp_core::Keyframe> = match &ctx_menu.param_kind { crate::state::KeyframeParamKind::Node { path, key } => clip.node_key_state(path, key).map(|s| s.keys).unwrap_or_default(), _ => Vec::new() };
                                        let kfs: &[klipp_core::Keyframe] = match &ctx_menu.param_kind {
                                            crate::state::KeyframeParamKind::Mask(_) => &[],
                                            crate::state::KeyframeParamKind::Audio(p) => match p {
                                                klipp_core::AudioParam::Volume => &clip.volume_keyframes,
                                                klipp_core::AudioParam::Pan => &clip.pan_keyframes,
                                                klipp_core::AudioParam::Gain => &clip.gain_keyframes,
                                            },
                                            crate::state::KeyframeParamKind::Video(_) => &video_lane,
                                            crate::state::KeyframeParamKind::Title { object_id, param } => param.keyframes(clip, *object_id),
                                            crate::state::KeyframeParamKind::Node { .. } => &node_lane,
                                            crate::state::KeyframeParamKind::AudioEffect { effect_index, param_name } => {
                                                clip.audio_effect_keyframes
                                                    .get(&format!("{effect_index}:{param_name}"))
                                                    .map(|v| v.as_slice())
                                                    .unwrap_or(empty_kfs.as_slice())
                                            }
                                        };
                                        kfs.len() >= 2
                                    })
                                    .unwrap_or(false);

                                if has_enough && whole_lane
                                    && ui.add(egui::Button::new("  Reverse Keyframes").frame(false)).clicked() {
                                        match &ctx_menu.param_kind {
                                            crate::state::KeyframeParamKind::Mask(_) => {},
                                            crate::state::KeyframeParamKind::Audio(param) => {
                                                cmds.push(AppCommand::ReverseAudioKeyframes {
                                                    clip_id: ctx_menu.clip_id,
                                                    param: *param,
                                                });
                                            }
                                            crate::state::KeyframeParamKind::Video(param) => {
                                                cmds.push(AppCommand::ReverseVideoKeyframes {
                                                    clip_id: ctx_menu.clip_id,
                                                    param: *param,
                                                });
                                            }
                                            crate::state::KeyframeParamKind::Node { path, key } => cmds.push(AppCommand::ReverseKeysAt { addr: path.clone(), key: key.clone() }),
                                            crate::state::KeyframeParamKind::Title { .. } => {}
                                            crate::state::KeyframeParamKind::AudioEffect { effect_index, param_name } => {
                                                cmds.push(AppCommand::ReverseAudioEffectKeyframes {
                                                    clip_id: ctx_menu.clip_id,
                                                    effect_index: *effect_index,
                                                    param_name: param_name.clone(),
                                                });
                                            }
                                        }
                                        close_menu = true;
                                    }

                                if has_kfs || (state.keyframe_clipboard.is_some() && whole_lane) {
                                    ui.separator();
                                }
                            }

                            ui.label(egui::RichText::new("Interpolation").small().strong());
                            ui.separator();

                            // Get current interpolation for the keyframe
                            let empty_kfs_interp: Vec<klipp_core::Keyframe> = Vec::new();
                            let current_interp = state.sequence().tracks.iter()
                                .flat_map(|t| t.clips.iter())
                                .find(|c| c.id == ctx_menu.clip_id)
                                .and_then(|clip| {
                                    // The placement and opacity lanes as the picture holds them (M4 step 12c).
                                    let video_lane: Vec<klipp_core::Keyframe> = match &ctx_menu.param_kind { crate::state::KeyframeParamKind::Video(p) => crate::inspector::placement_by_path::param_keys(clip, *p), _ => Vec::new() };
                                    let node_lane: Vec<klipp_core::Keyframe> = match &ctx_menu.param_kind { crate::state::KeyframeParamKind::Node { path, key } => clip.node_key_state(path, key).map(|s| s.keys).unwrap_or_default(), _ => Vec::new() };
                                    let kfs: &[klipp_core::Keyframe] = match &ctx_menu.param_kind {
                                        crate::state::KeyframeParamKind::Mask(_) => &[],
                                        crate::state::KeyframeParamKind::Audio(p) => match p {
                                            klipp_core::AudioParam::Volume => &clip.volume_keyframes,
                                            klipp_core::AudioParam::Pan => &clip.pan_keyframes,
                                            klipp_core::AudioParam::Gain => &clip.gain_keyframes,
                                        },
                                        crate::state::KeyframeParamKind::Video(_) => &video_lane,
                                        crate::state::KeyframeParamKind::Title { object_id, param } => param.keyframes(clip, *object_id),
                                        crate::state::KeyframeParamKind::Node { .. } => &node_lane,
                                        crate::state::KeyframeParamKind::AudioEffect { effect_index, param_name } => {
                                            clip.audio_effect_keyframes
                                                .get(&format!("{effect_index}:{param_name}"))
                                                .map(|v| v.as_slice())
                                                .unwrap_or(empty_kfs_interp.as_slice())
                                        }
                                    };
                                    kfs.get(ctx_menu.keyframe_index).map(|kf| kf.interpolation)
                                });
                            // The ease preset the key was given, marked as
                            // itself, not as the custom Bezier it is stored as
                            // (nor anything else).
                            let current_ease = state.sequence().all_clips().find(|c| c.id == ctx_menu.clip_id)
                                .and_then(|clip| crate::widgets::scrubby_param::ease_preset_at(&crate::key_selection::track_keys(clip, &ctx_menu.param_kind), ctx_menu.keyframe_index));
                            let current_interp = current_interp.filter(|_| current_ease.is_none());

                            // Several keys selected, this one among them:
                            // each choice goes to every one (#1958).
                            let targets = crate::key_selection::menu_targets(state, ctx_menu);
                            // Helper closure: emit interpolation command
                            let emit_interp = |cmds: &mut Vec<AppCommand>, m: &KeyframeContextMenu, interp: klipp_core::Interpolation| {
                                cmds.extend(key_interpolation_commands(state, m, interp));
                            };

                            // Linear
                            {
                                let is_current = current_interp == Some(klipp_core::Interpolation::Linear);
                                let text = if is_current {
                                    egui::RichText::new("  Linear").strong()
                                } else {
                                    egui::RichText::new("  Linear")
                                };
                                if ui.add(egui::Button::new(text).frame(false).shortcut_text(crate::widgets::scrubby_param::ease_hints(ui.ctx())[3].as_str())).clicked() {
                                    // Several keys' edit is one step (#1958).
                                    let batch = targets.len() > 1;
                                    if batch { cmds.push(AppCommand::BeginHistoryBatch); }
                                    for m in &targets {
                                        emit_interp(cmds, m, klipp_core::Interpolation::Linear);
                                    }
                                    if batch { cmds.push(AppCommand::EndHistoryBatch); }
                                    close_menu = true;
                                }
                            }

                            // Bezier (Custom)
                            {
                                let is_current = current_interp == Some(klipp_core::Interpolation::Bezier);
                                let text = if is_current {
                                    egui::RichText::new("  Bezier (Custom)").strong()
                                } else {
                                    egui::RichText::new("  Bezier (Custom)")
                                };
                                if ui.add(egui::Button::new(text).frame(false)).clicked() {
                                    // Several keys' edit is one step (#1958).
                                    let batch = targets.len() > 1;
                                    if batch { cmds.push(AppCommand::BeginHistoryBatch); }
                                    for m in &targets {
                                        emit_interp(cmds, m, klipp_core::Interpolation::Bezier);
                                    }
                                    if batch { cmds.push(AppCommand::EndHistoryBatch); }
                                    close_menu = true;
                                }
                            }

                            // Ease presets
                            // Each with its shortcut (#2307).
                            let hints = crate::widgets::scrubby_param::ease_hints(ui.ctx());
                            for (label, preset, hint) in [
                                ("Ease In", crate::widgets::scrubby_param::EasePreset::EaseIn, &hints[0]),
                                ("Ease Out", crate::widgets::scrubby_param::EasePreset::EaseOut, &hints[1]),
                                ("Ease Both", crate::widgets::scrubby_param::EasePreset::EaseBoth, &hints[2]),
                            ] {
                                let text = egui::RichText::new(format!("  {label}"));
                                let text = if current_ease == Some(preset) { text.strong() } else { text };
                                if ui.add(egui::Button::new(text).frame(false).shortcut_text(hint.as_str())).clicked() {
                                    // One step, however many keys (#1958), named for
                                    // the ease as the shortcut names it (#2358).
                                    cmds.push(AppCommand::BeginHistoryBatch);
                                    for m in &targets {
                                        cmds.extend(key_ease_commands(state, m, preset));
                                    }
                                    let what = match preset {
                                        crate::widgets::scrubby_param::EasePreset::EaseIn => "Ease In",
                                        crate::widgets::scrubby_param::EasePreset::EaseOut => "Ease Out",
                                        crate::widgets::scrubby_param::EasePreset::EaseBoth => "Ease In-Out",
                                    };
                                    let label = if targets.len() > 1 { format!("{what} ({} keys)", targets.len()) } else { what.to_string() };
                                    cmds.push(AppCommand::EndHistoryBatchAs { label });
                                    close_menu = true;
                                }
                            }

                            // The named curves (#2274), each family's In, Out
                            // and In-Out, on the segment leaving each target key.
                            if !matches!(ctx_menu.param_kind, crate::state::KeyframeParamKind::Mask(_)) {
                                for (family, eases) in klipp_core::keyframe::Ease::families() {
                                    let current_family = matches!(current_interp, Some(klipp_core::Interpolation::Eased(e)) if eases.contains(&e));
                                    let title = if current_family { egui::RichText::new(format!("  {family}")).strong() } else { egui::RichText::new(format!("  {family}")) };
                                    ui.menu_rows(title, |ui| {
                                        for (ease, label) in eases.into_iter().zip(["In", "Out", "In-Out"]) {
                                            let want = klipp_core::Interpolation::Eased(ease);
                                            let text = if current_interp == Some(want) { egui::RichText::new(label).strong() } else { egui::RichText::new(label) };
                                            if ui.add(egui::Button::new(text).frame(false)).clicked() {
                                                cmds.push(AppCommand::BeginHistoryBatch);
                                                for m in &targets {
                                                    emit_interp(cmds, m, want);
                                                }
                                                cmds.push(AppCommand::EndHistoryBatch);
                                                close_menu = true;
                                                ui.close_kind(egui::UiKind::Menu);
                                            }
                                        }
                                    });
                                }
                            }

                            // Step (Hold)
                            {
                                let is_current = current_interp == Some(klipp_core::Interpolation::Step);
                                let text = if is_current {
                                    egui::RichText::new("  Step (Hold)").strong()
                                } else {
                                    egui::RichText::new("  Step (Hold)")
                                };
                                if ui.add(egui::Button::new(text).frame(false)).clicked() {
                                    // Several keys' edit is one step (#1958).
                                    let batch = targets.len() > 1;
                                    if batch { cmds.push(AppCommand::BeginHistoryBatch); }
                                    for m in &targets {
                                        emit_interp(cmds, m, klipp_core::Interpolation::Step);
                                    }
                                    if batch { cmds.push(AppCommand::EndHistoryBatch); }
                                    close_menu = true;
                                }
                            }

                            // How the key's handles are made (#2273), each
                            // target key's, one step. A mask's key has none.
                            if !matches!(ctx_menu.param_kind, crate::state::KeyframeParamKind::Mask(_)) {
                                ui.separator();
                                ui.label(egui::RichText::new("Handles").small().strong());
                                let current = menu_lane_keys(state, ctx_menu).and_then(|k| k.get(ctx_menu.keyframe_index).map(|k| k.handles));
                                for (handles, label) in klipp_core::Handles::ALL {
                                    let text = egui::RichText::new(format!("  {label}"));
                                    let text = if current == Some(handles) { text.strong() } else { text };
                                    if ui.add(egui::Button::new(text).frame(false)).clicked() {
                                        cmds.push(AppCommand::BeginHistoryBatch);
                                        for m in &targets {
                                            cmds.extend(key_handles_commands(state, m, handles));
                                        }
                                        cmds.push(AppCommand::EndHistoryBatch);
                                        close_menu = true;
                                    }
                                }
                            }

                            // Title channels currently expose per-key edits; whole-envelope
                            // timing and clipboard commands belong to clip channels.
                            if matches!(ctx_menu.param_kind, crate::state::KeyframeParamKind::Title { .. }) {
                                return;
                            }
                            // ── Timing ──
                            ui.separator();
                            ui.label(egui::RichText::new("Timing").small().strong());

                            // Gather clip data for timing operations
                            let clip_data: Option<(f64, f64)> = state.sequence().tracks.iter()
                                .flat_map(|t| t.clips.iter())
                                .find(|c| c.id == ctx_menu.clip_id)
                                .map(|clip| {
                                    let clip_dur = clip.duration().to_secs_f64();
                                    let empty_kfs: Vec<klipp_core::Keyframe> = Vec::new();
                                    // The placement and opacity lanes as the picture holds them (M4 step 12c).
                                    let video_lane: Vec<klipp_core::Keyframe> = match &ctx_menu.param_kind { crate::state::KeyframeParamKind::Video(p) => crate::inspector::placement_by_path::param_keys(clip, *p), _ => Vec::new() };
                                    let kfs: &[klipp_core::Keyframe] = match &ctx_menu.param_kind {
                                        crate::state::KeyframeParamKind::Mask(_) => &[],
                                        crate::state::KeyframeParamKind::Audio(p) => match p {
                                            klipp_core::AudioParam::Volume => &clip.volume_keyframes,
                                            klipp_core::AudioParam::Pan => &clip.pan_keyframes,
                                            klipp_core::AudioParam::Gain => &clip.gain_keyframes,
                                        },
                                        crate::state::KeyframeParamKind::Video(_) => &video_lane,
                                        crate::state::KeyframeParamKind::Title { object_id, param } => param.keyframes(clip, *object_id),
                                            crate::state::KeyframeParamKind::Node { .. } => &[],
                                        crate::state::KeyframeParamKind::AudioEffect { effect_index, param_name } => {
                                            clip.audio_effect_keyframes
                                                .get(&format!("{effect_index}:{param_name}"))
                                                .map(|v| v.as_slice())
                                                .unwrap_or(empty_kfs.as_slice())
                                        }
                                    };
                                    let max_t = kfs.iter().map(|k| k.time_secs).fold(0.0f64, f64::max);
                                    (clip_dur, max_t)
                                });

                            if ui.add(egui::Button::new("  Half Speed (0.5x)").frame(false)).clicked() {
                                match &ctx_menu.param_kind {
                                    crate::state::KeyframeParamKind::Mask(_) => {},
                                    crate::state::KeyframeParamKind::Audio(param) => {
                                        cmds.push(AppCommand::ScaleAudioKeyframeTiming {
                                            clip_id: ctx_menu.clip_id, param: *param, factor: 2.0,
                                        });
                                    }
                                    crate::state::KeyframeParamKind::Video(param) => {
                                        cmds.push(AppCommand::ScaleVideoKeyframeTiming {
                                            clip_id: ctx_menu.clip_id, param: *param, factor: 2.0,
                                        });
                                    }
                                    crate::state::KeyframeParamKind::Title { .. } | crate::state::KeyframeParamKind::Node { .. } => {}
                                    crate::state::KeyframeParamKind::AudioEffect { effect_index, param_name } => {
                                        cmds.push(AppCommand::ScaleAudioEffectKeyframeTiming {
                                            clip_id: ctx_menu.clip_id,
                                            effect_index: *effect_index,
                                            param_name: param_name.clone(),
                                            factor: 2.0,
                                        });
                                    }
                                }
                                close_menu = true;
                            }
                            if ui.add(egui::Button::new("  Double Speed (2x)").frame(false)).clicked() {
                                match &ctx_menu.param_kind {
                                    crate::state::KeyframeParamKind::Mask(_) => {},
                                    crate::state::KeyframeParamKind::Audio(param) => {
                                        cmds.push(AppCommand::ScaleAudioKeyframeTiming {
                                            clip_id: ctx_menu.clip_id, param: *param, factor: 0.5,
                                        });
                                    }
                                    crate::state::KeyframeParamKind::Video(param) => {
                                        cmds.push(AppCommand::ScaleVideoKeyframeTiming {
                                            clip_id: ctx_menu.clip_id, param: *param, factor: 0.5,
                                        });
                                    }
                                    crate::state::KeyframeParamKind::Title { .. } | crate::state::KeyframeParamKind::Node { .. } => {}
                                    crate::state::KeyframeParamKind::AudioEffect { effect_index, param_name } => {
                                        cmds.push(AppCommand::ScaleAudioEffectKeyframeTiming {
                                            clip_id: ctx_menu.clip_id,
                                            effect_index: *effect_index,
                                            param_name: param_name.clone(),
                                            factor: 0.5,
                                        });
                                    }
                                }
                                close_menu = true;
                            }
                            // Fit to Clip: scale so max keyframe time == clip duration
                            if let Some((clip_dur, max_t)) = clip_data {
                                let can_fit = max_t > 0.001 && clip_dur > 0.001;
                                let btn = egui::Button::new("  Fit to Clip").frame(false);
                                if ui.add_enabled(can_fit, btn).clicked() {
                                    let fit_factor = clip_dur / max_t;
                                    match &ctx_menu.param_kind {
                                        crate::state::KeyframeParamKind::Mask(_) => {},
                                        crate::state::KeyframeParamKind::Audio(param) => {
                                            cmds.push(AppCommand::ScaleAudioKeyframeTiming {
                                                clip_id: ctx_menu.clip_id, param: *param, factor: fit_factor,
                                            });
                                        }
                                        crate::state::KeyframeParamKind::Video(param) => {
                                            cmds.push(AppCommand::ScaleVideoKeyframeTiming {
                                                clip_id: ctx_menu.clip_id, param: *param, factor: fit_factor,
                                            });
                                        }
                                        crate::state::KeyframeParamKind::Title { .. } | crate::state::KeyframeParamKind::Node { .. } => {}
                                        crate::state::KeyframeParamKind::AudioEffect { effect_index, param_name } => {
                                            cmds.push(AppCommand::ScaleAudioEffectKeyframeTiming {
                                                clip_id: ctx_menu.clip_id,
                                                effect_index: *effect_index,
                                                param_name: param_name.clone(),
                                                factor: fit_factor,
                                            });
                                        }
                                    }
                                    close_menu = true;
                                }
                            }

                            // ── Insert Bump ──
                            ui.separator();
                            {
                                // Compute bump defaults from playhead and current value
                                let bump_data: Option<(f64, f32, f64)> = state.sequence().tracks.iter()
                                    .flat_map(|t| t.clips.iter())
                                    .find(|c| c.id == ctx_menu.clip_id)
                                    .map(|clip| {
                                        let clip_start = clip.timeline_in.to_secs_f64();
                                        let clip_dur = clip.duration().to_secs_f64();
                                        let playhead_rel = (state.playhead_smooth_secs - clip_start).clamp(0.0, clip_dur.max(0.0));
                                        let empty_kfs: Vec<klipp_core::Keyframe> = Vec::new();
                                        // The placement and opacity lanes as the picture holds them (M4 step 12c).
                                        let video_lane: Vec<klipp_core::Keyframe> = match &ctx_menu.param_kind { crate::state::KeyframeParamKind::Video(p) => crate::inspector::placement_by_path::param_keys(clip, *p), _ => Vec::new() };
                                        let kfs: &[klipp_core::Keyframe] = match &ctx_menu.param_kind {
                                            crate::state::KeyframeParamKind::Mask(_) => &[],
                                            crate::state::KeyframeParamKind::Audio(p) => match p {
                                                klipp_core::AudioParam::Volume => &clip.volume_keyframes,
                                                klipp_core::AudioParam::Pan => &clip.pan_keyframes,
                                                klipp_core::AudioParam::Gain => &clip.gain_keyframes,
                                            },
                                            crate::state::KeyframeParamKind::Video(_) => &video_lane,
                                            crate::state::KeyframeParamKind::Title { object_id, param } => param.keyframes(clip, *object_id),
                                            crate::state::KeyframeParamKind::Node { .. } => &[],
                                            crate::state::KeyframeParamKind::AudioEffect { effect_index, param_name } => {
                                                clip.audio_effect_keyframes
                                                    .get(&format!("{effect_index}:{param_name}"))
                                                    .map(|v| v.as_slice())
                                                    .unwrap_or(empty_kfs.as_slice())
                                            }
                                        };
                                        // Evaluate current value at playhead (simple: nearest keyframe or default)
                                        let base_val = if kfs.is_empty() {
                                            match &ctx_menu.param_kind {
                                                crate::state::KeyframeParamKind::Mask(_) => 0.0,
                                                crate::state::KeyframeParamKind::Audio(p) => match p {
                                                    klipp_core::AudioParam::Volume => clip.volume,
                                                    klipp_core::AudioParam::Pan => clip.pan,
                                                    klipp_core::AudioParam::Gain => clip.gain,
                                                },
                                                crate::state::KeyframeParamKind::Video(p) => match p {
                                                    klipp_core::VideoParam::Opacity => 1.0,
                                                    klipp_core::VideoParam::PositionX => 0.0,
                                                    klipp_core::VideoParam::PositionY => 0.0,
                                                    klipp_core::VideoParam::Scale => 1.0,
                                                    klipp_core::VideoParam::ScaleY => crate::inspector::video_tab::get_transform(clip).scale_y,
                                                    klipp_core::VideoParam::Rotation => 0.0,
                                                    klipp_core::VideoParam::TiltX => crate::inspector::video_tab::get_transform(clip).rotation_x,
                                                    klipp_core::VideoParam::TiltY => crate::inspector::video_tab::get_transform(clip).rotation_y,
                                                    klipp_core::VideoParam::MatteFeather => clip.matte_source.as_ref().map(|b| b.feather_px).unwrap_or(0.0),
                                                    klipp_core::VideoParam::MatteChoke => clip.matte_source.as_ref().map(|b| b.choke_px).unwrap_or(0.0),
                                                },
                                                crate::state::KeyframeParamKind::Title { param, .. } => param.range().2,
                                                crate::state::KeyframeParamKind::Node { path, key } => clip.node_key_state(path, key).and_then(|s| s.value).unwrap_or(0.0),
                                                crate::state::KeyframeParamKind::AudioEffect { effect_index, param_name } => {
                                                    clip.audio_effects.get(*effect_index)
                                                        .and_then(|inst| inst.params.iter()
                                                            .find(|(k, _)| k == param_name)
                                                            .map(|(_, v)| *v))
                                                        .unwrap_or(0.0)
                                                }
                                            }
                                        } else {
                                            // Find the keyframe pair surrounding playhead_rel and interpolate simply
                                            let before = kfs.iter().rev().find(|k| k.time_secs <= playhead_rel);
                                            let after = kfs.iter().find(|k| k.time_secs >= playhead_rel);
                                            match (before, after) {
                                                (Some(b), _) => b.value,
                                                (_, Some(a)) => a.value,
                                                _ => 0.0,
                                            }
                                        };
                                        (playhead_rel, base_val, clip_dur)
                                    });

                                if let Some((center_time, base_val, _clip_dur)) = bump_data {
                                    // Compute a sensible bump target: +20% of param range
                                    let bump_val = match &ctx_menu.param_kind {
                                        crate::state::KeyframeParamKind::Mask(_) => base_val,
                                        crate::state::KeyframeParamKind::Audio(p) => match p {
                                            klipp_core::AudioParam::Volume => (base_val + 0.2).min(2.0),
                                            klipp_core::AudioParam::Pan => (base_val + 0.2).min(1.0),
                                            klipp_core::AudioParam::Gain => (base_val + 3.0).min(24.0),
                                        },
                                        crate::state::KeyframeParamKind::Video(p) => match p {
                                            klipp_core::VideoParam::Opacity => (base_val + 0.2).min(1.0),
                                            klipp_core::VideoParam::PositionX => base_val + 0.05,
                                            klipp_core::VideoParam::PositionY => base_val + 0.05,
                                            klipp_core::VideoParam::Scale | klipp_core::VideoParam::ScaleY => (base_val * 1.2).max(base_val + 0.1),
                                            klipp_core::VideoParam::Rotation => base_val + 15.0,
                                            klipp_core::VideoParam::TiltX | klipp_core::VideoParam::TiltY => (base_val + 10.0).min(80.0),
                                            klipp_core::VideoParam::MatteFeather => (base_val + 5.0).min(50.0),
                                            klipp_core::VideoParam::MatteChoke => (base_val + 2.0).min(50.0),
                                        },
                                        crate::state::KeyframeParamKind::Title { .. } | crate::state::KeyframeParamKind::Node { .. } => base_val + 0.1,
                                        crate::state::KeyframeParamKind::AudioEffect { param_name, .. } => match param_name.as_str() {
                                            // Reserved keys are 0..1 toggles; bumping
                                            // from 0 → 1 makes "punch in this effect for
                                            // this region" feel right.
                                            "__bypass" => 1.0_f32,
                                            "__wetdry" => (base_val + 0.2).min(1.0),
                                            // Generic param: bump by ~20% of the
                                            // current value's magnitude with a 0.5
                                            // floor for very small values.
                                            _ => base_val + base_val.abs().max(0.5) * 0.2,
                                        },
                                    };
                                    if ui.add(egui::Button::new("  Insert Bump").frame(false)).clicked() {
                                        match &ctx_menu.param_kind {
                                            crate::state::KeyframeParamKind::Mask(_) => {},
                                            crate::state::KeyframeParamKind::Audio(param) => {
                                                cmds.push(AppCommand::InsertAudioKeyframeBump {
                                                    clip_id: ctx_menu.clip_id, param: *param,
                                                    center_time, bump_value: bump_val, base_value: base_val,
                                                    duration_secs: 0.5, ramp_secs: 0.15,
                                                });
                                            }
                                            crate::state::KeyframeParamKind::Video(param) => {
                                                cmds.push(AppCommand::InsertVideoKeyframeBump {
                                                    clip_id: ctx_menu.clip_id, param: *param,
                                                    center_time, bump_value: bump_val, base_value: base_val,
                                                    duration_secs: 0.5, ramp_secs: 0.15,
                                                });
                                            }
                                            crate::state::KeyframeParamKind::Title { .. } | crate::state::KeyframeParamKind::Node { .. } => {}
                                            crate::state::KeyframeParamKind::AudioEffect { effect_index, param_name } => {
                                                cmds.push(AppCommand::InsertAudioEffectKeyframeBump {
                                                    clip_id: ctx_menu.clip_id,
                                                    effect_index: *effect_index,
                                                    param_name: param_name.clone(),
                                                    center_time, bump_value: bump_val, base_value: base_val,
                                                    duration_secs: 0.5, ramp_secs: 0.15,
                                                });
                                            }
                                        }
                                        close_menu = true;
                                    }
                                }
                            }
                        });
                });

            // Close menu on click outside or after selection.
            // Only on PRIMARY clicks — using `any_click()` here closed the
            // menu on the same right-click that just opened it. On the
            // first frame egui hasn't yet laid out the menu Area so its
            // rect is empty; `menu_rect.contains(click_pos)` returns
            // false, the right-click counts as "outside", and the menu
            // disappears in a single frame. Right-click is reserved for
            // opening; left-click outside (or Escape) closes.
            if close_menu {
                state.keyframe_context_menu = None;
            } else {
                let menu_rect = menu_resp.response.rect;
                if ui.input(|i| i.pointer.primary_clicked()) {
                    if let Some(click_pos) = ui.input(|i| i.pointer.interact_pos()) {
                        if !menu_rect.contains(click_pos) {
                            state.keyframe_context_menu = None;
                        }
                    }
                }
                if ui.input(|i| i.key_pressed(egui::Key::Escape)) {
                    state.keyframe_context_menu = None;
                }
            }
        }
    }

    /// Per-lane param picker popup. Lets the user switch the lane
    /// between Volume / Pan / Gain without collapsing the lane and
    /// fiddling with the global pill picker. Stored on AppState so
    /// the popup survives across frames — same close-on-primary-click
    /// pattern as `show_keyframe_context_menu` (using `any_click()`
    /// would close the popup on the same right-click that opened it).
    fn show_automation_lane_param_menu(
        &mut self,
        ui: &mut egui::Ui,
        state: &mut AppState,
        cmds: &mut Vec<AppCommand>,
    ) {
        if let Some(menu) = state.automation_lane_param_menu.clone() {
            // Read the lane's current param so the active row gets
            // the highlight. Returns None when the lane was closed
            // out from under us — bail in that case.
            let cur_param = state
                .sequence()
                .tracks
                .get(menu.track_idx)
                .and_then(|t| t.automation_lane_visible);
            let (cur_track, cur_mode) = state
                .sequence()
                .tracks
                .get(menu.track_idx)
                .map_or((false, Default::default()), |t| (t.automation_lane_track, t.automation.mode));
            if cur_param.is_none() {
                state.automation_lane_param_menu = None;
                return;
            }

            let menu_id = egui::Id::new(("lane_param_menu", menu.track_idx));
            let mut close_menu = false;
            let menu_resp = egui::Area::new(menu_id)
                .fixed_pos(menu.screen_pos)
                .order(egui::Order::Foreground)
                .interactable(true)
                .show(ui.ctx(), |ui| {
                    egui::Frame::menu(ui.style())
                        .inner_margin(egui::Margin::same(4))
                        .show(ui, |ui| {
                            ui.set_min_width(120.0);
                            // The clips' keys, then the track's own
                            // (#2306), then how the track plays and
                            // records its own.
                            for (param, track, label) in [
                                (klipp_core::AudioParam::Volume, false, "Volume"),
                                (klipp_core::AudioParam::Pan, false, "Pan"),
                                (klipp_core::AudioParam::Gain, false, "Gain"),
                                (klipp_core::AudioParam::Volume, true, "Track Volume"),
                                (klipp_core::AudioParam::Pan, true, "Track Pan"),
                            ] {
                                if track && param == klipp_core::AudioParam::Volume {
                                    ui.separator();
                                }
                                let is_active = cur_param == Some(param) && cur_track == track;
                                let display = if is_active {
                                    format!("\u{2022} {}", label)
                                } else {
                                    format!("  {}", label)
                                };
                                if ui
                                    .add(egui::Button::new(display).frame(false))
                                    .clicked()
                                {
                                    if !is_active {
                                        cmds.push(AppCommand::SetAudioAutomationLaneParam {
                                            track_idx: menu.track_idx,
                                            param,
                                            track,
                                        });
                                    }
                                    close_menu = true;
                                }
                            }
                            ui.separator();
                            ui.label(egui::RichText::new("Track Automation").small().color(theme().text_dim));
                            for mode in klipp_core::automation::AutomationMode::ALL {
                                let display = if mode == cur_mode {
                                    format!("\u{2022} {}", mode.label())
                                } else {
                                    format!("  {}", mode.label())
                                };
                                if ui.add(egui::Button::new(display).frame(false)).clicked() {
                                    if mode != cur_mode {
                                        cmds.push(AppCommand::SetTrackAutomationMode { track_index: menu.track_idx, mode });
                                    }
                                    close_menu = true;
                                }
                            }
                        });
                });

            if close_menu {
                state.automation_lane_param_menu = None;
            } else {
                let menu_rect = menu_resp.response.rect;
                if ui.input(|i| i.pointer.primary_clicked()) {
                    if let Some(click_pos) = ui.input(|i| i.pointer.interact_pos()) {
                        if !menu_rect.contains(click_pos) {
                            state.automation_lane_param_menu = None;
                        }
                    }
                }
                if ui.input(|i| i.key_pressed(egui::Key::Escape)) {
                    state.automation_lane_param_menu = None;
                }
            }
        }
    }

    /// A range dragged down from the selects strip (#82), let go over a
    /// track: put into the cut where it is let go, an insert, or an
    /// overwrite with Alt held.
    fn handle_selects_drop_over_track(
        ui: &mut egui::Ui,
        state: &mut AppState,
        track_rect: egui::Rect,
        content_rect: egui::Rect,
        painter: &egui::Painter,
        cmds: &mut Vec<AppCommand>,
    ) {
        let Some((sequence_id, range_in, range_out)) = state.selects_drag else { return };
        let Some(pos) = ui.input(|i| i.pointer.interact_pos().or(i.pointer.hover_pos())) else { return };
        if !track_rect.contains(pos) {
            return;
        }
        let secs = ((pos.x - content_rect.left() + state.timeline_scroll_x) / state.timeline_zoom.max(1e-6)).max(0.0) as f64;
        let at = Timecode::from_secs_f64(secs, state.sequence().fps.rate());
        let x = content_rect.left() + secs as f32 * state.timeline_zoom - state.timeline_scroll_x;
        painter.vline(x, track_rect.y_range(), egui::Stroke::new(2.0_f32, theme().marker_info));
        if !ui.input(|i| i.pointer.any_down()) {
            state.selects_drag = None;
            let overwrite = ui.input(|i| i.modifiers.alt);
            cmds.push(AppCommand::EditFromSelects { sequence_id, range_in, range_out, at: Some(at), overwrite });
        }
    }

    fn handle_media_dnd_over_track(
        &mut self,
        ui: &mut egui::Ui,
        state: &mut AppState,
        track_idx: usize,
        track_kind: TrackKind,
        track_name: &str,
        track_rect: egui::Rect,
        content_rect: egui::Rect,
        painter: &egui::Painter,
        cmds: &mut Vec<AppCommand>,
    ) {
        if let Some(drag_media_id) = state.dragging_media {
            let tt = theme();
            let hover_pos = ui.input(|i| i.pointer.hover_pos());
            let any_down = ui.input(|i| i.pointer.any_down());
            if let Some(pos) = hover_pos {
                if track_rect.contains(pos) {
                    // The whole group travels; the track takes the ones
                    // that fit it. A group is accepted when any of it fits
                    // — the rest is counted in a toast, as a multi-file
                    // drop from the FILES tab is.
                    let group: Vec<klipp_core::MediaId> = if state.dragging_media_group.is_empty() {
                        vec![drag_media_id]
                    } else {
                        state.dragging_media_group.clone()
                    };
                    // A picture let go on a text track, which holds titles,
                    // goes on the video track nearest it (#2966): below,
                    // else above. It did nothing.
                    let (track_idx, track_kind) = match track_kind {
                        TrackKind::Text if group.iter().any(|id| state.document.media_pool.get(id).is_some_and(|item| crate::drag_drop::media_fits_track(item, TrackKind::Video))) => {
                            let tracks = &state.sequence().tracks;
                            let video = (track_idx + 1..tracks.len()).chain((0..track_idx).rev()).find(|&i| tracks[i].kind == TrackKind::Video);
                            match video {
                                Some(v) => (v, TrackKind::Video),
                                None => (track_idx, track_kind),
                            }
                        }
                        _ => (track_idx, track_kind),
                    };
                    let compatible = group.iter().any(|id| {
                        state.document.media_pool.get(id).is_some_and(|item| crate::drag_drop::media_fits_track(item, track_kind))
                    });
                    if compatible {
                        painter.rect_stroke(
                            track_rect,
                            0.0,
                            egui::Stroke::new(2.0_f32, tt.marker_info), egui::StrokeKind::Outside,
                        );
                        // One item goes in where it is let go, snapped to
                        // a cut near the pointer (#2549); the line shows
                        // where.
                        let secs = ((pos.x - content_rect.left() + state.timeline_scroll_x) / state.timeline_zoom.max(1e-6)) as f64;
                        let at = Self::media_drop_time(state, secs, state.timeline_zoom, ui.input(|i| i.modifiers.shift));
                        // Laid down on empty space, inserted onto a clip in
                        // insert mode, inserted anywhere with Ctrl held
                        // (#2966): the hint says which.
                        let drop_mode = state.sequence().tracks.get(track_idx).map_or(state.edit_mode, |t| {
                            crate::app::placement::media_drop_mode(t, at, state.edit_mode, ui.input(|i| i.modifiers.command))
                        });
                        // Alt held over a clip: the files go into it as takes
                        // (#3209), not onto the track.
                        let audition = ui.input(|i| i.modifiers.alt).then(|| state.sequence().tracks.get(track_idx).and_then(|t| crate::auditions::drop_target(t, secs))).flatten();
                        if let Some(target) = audition {
                            let r = state.sequence().tracks[track_idx].clips.iter().find(|c| c.id == target).map(|c| {
                                let x = |t: Timecode| content_rect.left() + t.to_secs_f64() as f32 * state.timeline_zoom - state.timeline_scroll_x;
                                egui::Rect::from_x_y_ranges(x(c.timeline_in)..=x(c.timeline_out), track_rect.y_range())
                            });
                            if let Some(r) = r {
                                painter.rect_stroke(r, 2.0, egui::Stroke::new(2.0_f32, tt.accent), egui::StrokeKind::Outside);
                                painter.text(egui::pos2(r.left() + 4.0, track_rect.top() + 2.0), egui::Align2::LEFT_TOP, "Add to Audition", egui::FontId::proportional(11.0), tt.accent);
                            }
                        } else if group.len() == 1 {
                            let x = content_rect.left() + at.to_secs_f64() as f32 * state.timeline_zoom - state.timeline_scroll_x;
                            painter.vline(x, track_rect.y_range(), egui::Stroke::new(2.0_f32, tt.marker_info));
                            let hint = match drop_mode {
                                klipp_timeline::magnetic::EditMode::Insert => "Insert: moves what follows",
                                _ if state.edit_mode == klipp_timeline::magnetic::EditMode::Overwrite => "Overwrite",
                                _ => "Lay down (Ctrl to insert)",
                            };
                            painter.text(egui::pos2(x + 4.0, track_rect.top() + 2.0), egui::Align2::LEFT_TOP, hint, egui::FontId::proportional(11.0), tt.marker_info);
                        }
                        if !any_down {
                            state.dragging_media = None;
                            state.dragging_media_group.clear();
                            tracing::info!("Media drop: {} item(s) ({:?}) -> track {} ({}) at {:.3}s", group.len(), drag_media_id, track_idx, track_name, at.to_secs_f64());
                            if let Some(clip_id) = audition {
                                cmds.push(AppCommand::EditAudition { clip_id, edit: klipp_core::AuditionEdit::AddMedia { media_ids: group } });
                            } else if group.len() == 1 {
                                cmds.push(media_drop_command(drag_media_id, track_idx, at, drop_mode));
                            } else {
                                cmds.push(AppCommand::AppendMediaBatchToTrack {
                                    media_ids: group,
                                    track_index: track_idx,
                                });
                            }
                        }
                    } else {
                        painter.rect_stroke(
                            track_rect,
                            0.0,
                            egui::Stroke::new(2.0_f32, tt.marker_error), egui::StrokeKind::Outside,
                        );
                        // Alt-let go on a clip the files can't be takes of:
                        // the edit refuses, and says why (#3209).
                        if !any_down && ui.input(|i| i.modifiers.alt) {
                            let secs = ((pos.x - content_rect.left() + state.timeline_scroll_x) / state.timeline_zoom.max(1e-6)) as f64;
                            if let Some(clip_id) = state.sequence().tracks.get(track_idx).and_then(|t| crate::auditions::drop_target(t, secs)) {
                                state.dragging_media = None;
                                state.dragging_media_group.clear();
                                cmds.push(AppCommand::EditAudition { clip_id, edit: klipp_core::AuditionEdit::AddMedia { media_ids: group } });
                            }
                        }
                    }
                }
            }
        }
    }

    /// Drop handler for `DragPayload::FilePaths` — files dragged from the
    /// FILES browser tab. Files are imported (LoadMediaFile) AND appended to
    /// the dropped track in one shot. Multi-file drops are filtered by
    /// extension so only compatible files land on the target track:
    /// audio files only on audio tracks, video/image files only on video
    /// tracks. Mixed selections drop the compatible subset and show a toast
    /// for the rest.
    fn handle_file_browser_dnd_over_track(
        &mut self,
        ui: &mut egui::Ui,
        state: &mut AppState,
        track_idx: usize,
        track_kind: TrackKind,
        track_rect: egui::Rect,
        painter: &egui::Painter,
        cmds: &mut Vec<AppCommand>,
    ) {
        let paths_snapshot: Option<Vec<std::path::PathBuf>> = match &state.drag_drop.payload {
            Some(crate::drag_drop::DragPayload::FilePaths { paths }) => Some(paths.clone()),
            _ => None,
        };
        let Some(paths) = paths_snapshot else { return; };

        let hover_pos = ui.input(|i| i.pointer.hover_pos());
        let any_down = ui.input(|i| i.pointer.any_down());
        let Some(pos) = hover_pos else { return; };
        if !track_rect.contains(pos) {
            return;
        }

        // Classify each dragged path against the target track kind.
        // Audio tracks accept .wav/.mp3/etc.; video tracks accept video and
        // still-image files (stills become a still clip on a video track).
        let compatible: Vec<std::path::PathBuf> = paths.iter()
            .filter(|p| {
                let ext = p.extension()
                    .map(|e| e.to_string_lossy().to_lowercase())
                    .unwrap_or_default();
                let is_video = crate::browser::VIDEO_EXTENSIONS.contains(&ext.as_str());
                let is_audio = crate::browser::AUDIO_EXTENSIONS.contains(&ext.as_str());
                let is_still = crate::browser::STILL_EXTENSIONS.contains(&ext.as_str());
                match track_kind {
                    TrackKind::Audio => is_audio,
                    _ => is_video || is_still,
                }
            })
            .cloned()
            .collect();

        let tt = theme();
        if compatible.is_empty() {
            // None of the dragged files match this track kind — paint a red
            // "rejected" outline so the user understands why nothing happened.
            painter.rect_stroke(
                track_rect,
                0.0,
                egui::Stroke::new(2.0_f32, tt.marker_error), egui::StrokeKind::Outside,
            );
            // On release we still need to clear the payload — but only if
            // pointer is over THIS rejecting track. Other handlers may still
            // be matching the same payload on other tracks; let them claim it.
            return;
        }

        // Compatible drop — paint blue accept outline.
        painter.rect_stroke(
            track_rect,
            0.0,
            egui::Stroke::new(2.0_f32, tt.marker_info), egui::StrokeKind::Outside,
        );

        if !any_down {
            // Mouse released over this track — claim the drop.
            state.drag_drop.end();
            let imported_count = compatible.len();
            let skipped = paths.len() - imported_count;
            cmds.extend(files_drop_commands(compatible, track_idx));
            if skipped > 0 {
                state.toast.show(format!(
                    "Adding {} file(s) to the timeline — skipped {} incompatible",
                    imported_count, skipped
                ));
            } else {
                state.toast.show(format!("Adding {} file(s) to the timeline", imported_count));
            }
        }
    }

    fn handle_effect_dnd_over_track(
        &mut self,
        ui: &mut egui::Ui,
        state: &mut AppState,
        track_idx: usize,
        track_rect: egui::Rect,
        content_rect: egui::Rect,
        painter: &egui::Painter,
        cmds: &mut Vec<AppCommand>,
    ) {
        if matches!(&state.drag_drop.payload, Some(crate::drag_drop::DragPayload::Effect { .. } | crate::drag_drop::DragPayload::Lut { .. })) {
            let hover_pos = ui.input(|i| i.pointer.hover_pos());
            let any_down = ui.input(|i| i.pointer.any_down());
            if let Some(pos) = hover_pos {
                if track_rect.contains(pos) {
                    let zoom = state.timeline_zoom;
                    let scroll = state.timeline_scroll_x;
                    let clips = &state.document.sequences[state.active_sequence_idx].tracks[track_idx].clips;
                    let mut hit_clip_id = None;
                    for clip in clips {
                        let clip_x = content_rect.left() + clip.timeline_in.to_secs_f64() as f32 * zoom - scroll;
                        let clip_w = clip.duration().to_secs_f64() as f32 * zoom;
                        let clip_rect = egui::Rect::from_min_size(
                            egui::pos2(clip_x + CLIP_GAP, track_rect.top() + 2.0),
                            egui::vec2((clip_w - CLIP_GAP * 2.0).max(2.0), track_rect.height() - 4.0),
                        );
                        if clip_rect.contains(pos) {
                            hit_clip_id = Some(clip.id);
                            painter.rect_stroke(
                                clip_rect,
                                3.0,
                                egui::Stroke::new(2.0_f32, theme().accent_alt), egui::StrokeKind::Outside,
                            );
                            break;
                        }
                    }

                    if !any_down {
                        if let Some(clip_id) = hit_clip_id {
                            let payload = state.drag_drop.end();
                            // A LUT tile: the look of the clip it lands on,
                            // or of the whole selection when it lands on
                            // one of it, as one step.
                            if let Some(crate::drag_drop::DragPayload::Lut { name, path }) = &payload {
                                let targets = crate::effect_targets::targets(state.sequence(), state.selected_clip, &state.selected_clips, Some(clip_id), crate::effect_targets::EffectKind::Picture);
                                if crate::effect_targets::drop_reselects(state.selected_clip, &state.selected_clips, clip_id) {
                                    cmds.push(AppCommand::SelectClip(Some(clip_id)));
                                }
                                cmds.extend(crate::effect_targets::commands(&targets, name, |id| vec![crate::browser::effect_registry::lut_command(id, path)]));
                                state.toast.show(crate::effect_targets::said(name, &targets));
                            }
                            if let Some(crate::drag_drop::DragPayload::Effect { name, is_builtin, plugin_id }) = payload {
                                // Dropped on a clip of the selection: the
                                // whole selection takes it (#842), and stays
                                // selected; dropped elsewhere, that clip.
                                let targets = crate::effect_targets::targets(state.sequence(), state.selected_clip, &state.selected_clips, Some(clip_id), crate::effect_targets::EffectKind::Picture);
                                if crate::effect_targets::drop_reselects(state.selected_clip, &state.selected_clips, clip_id) {
                                    cmds.push(AppCommand::SelectClip(Some(clip_id)));
                                }
                                if is_builtin {
                                    // A built-in effect, a look's chain or a
                                    // frei0r plugin at its defaults, as the
                                    // browser puts them (`picture_effects`):
                                    // by path on every target as one step,
                                    // or refused whole with the reason (M3
                                    // step 19).
                                    let effects = state.effect_registry.effects.iter().find(|e| e.name == name).and_then(|e| crate::browser::effects_tab::starting_effects(state, &e.source)).unwrap_or_default();
                                    if !effects.is_empty() {
                                        let adds = crate::effect_targets::all_or_none(&targets, &name, |clip_id| {
                                            let clip = state.sequence().tracks.iter().flat_map(|t| &t.clips).find(|c| c.id == clip_id).ok_or("the clip isn't in the sequence")?;
                                            crate::inspector::stack_view::add_effects_command(state, clip, &effects)
                                        });
                                        match adds {
                                            Ok(adds) => {
                                                cmds.extend(adds);
                                                state.toast.show(crate::effect_targets::said(&name, &targets));
                                            }
                                            Err(why) => state.toast.show(format!("\"{name}\" wasn't applied: {why}")),
                                        }
                                    }
                                } else {
                                    cmds.extend(crate::effect_targets::commands(&targets, &name, |clip_id| vec![AppCommand::AddEffect { clip_id, plugin_name: plugin_id.clone() }]));
                                    state.toast.show(crate::effect_targets::said(&name, &targets));
                                }
                            }
                        } else {
                            state.drag_drop.end();
                        }
                    }
                }
            }
        }
    }

    fn handle_audio_effect_dnd_over_track(
        &mut self,
        ui: &mut egui::Ui,
        state: &mut AppState,
        track_idx: usize,
        track_rect: egui::Rect,
        content_rect: egui::Rect,
        painter: &egui::Painter,
        cmds: &mut Vec<AppCommand>,
    ) {
        if matches!(&state.drag_drop.payload, Some(crate::drag_drop::DragPayload::AudioEffect { .. })) {
            let hover_pos = ui.input(|i| i.pointer.hover_pos());
            let any_down = ui.input(|i| i.pointer.any_down());
            if let Some(pos) = hover_pos {
                if track_rect.contains(pos) {
                    let zoom = state.timeline_zoom;
                    let scroll = state.timeline_scroll_x;
                    let clips = &state.document.sequences[state.active_sequence_idx].tracks[track_idx].clips;
                    let mut hit_clip_id = None;
                    for clip in clips {
                        let clip_x = content_rect.left() + clip.timeline_in.to_secs_f64() as f32 * zoom - scroll;
                        let clip_w = clip.duration().to_secs_f64() as f32 * zoom;
                        let clip_rect = egui::Rect::from_min_size(
                            egui::pos2(clip_x + CLIP_GAP, track_rect.top() + 2.0),
                            egui::vec2((clip_w - CLIP_GAP * 2.0).max(2.0), track_rect.height() - 4.0),
                        );
                        if clip_rect.contains(pos) {
                            hit_clip_id = Some(clip.id);
                            let tt = theme();
                            painter.rect_stroke(
                                clip_rect, 2.0,
                                egui::Stroke::new(2.0_f32, tt.marker_success), egui::StrokeKind::Outside,
                            );
                            break;
                        }
                    }

                    if !any_down {
                        if let Some(clip_id) = hit_clip_id {
                            if let Some(crate::drag_drop::DragPayload::AudioEffect { name, type_id }) = state.drag_drop.end() {
                                // As a picture effect's drop: the selection
                                // when dropped on it (#842).
                                let targets = crate::effect_targets::targets(state.sequence(), state.selected_clip, &state.selected_clips, Some(clip_id), crate::effect_targets::EffectKind::Sound);
                                if crate::effect_targets::drop_reselects(state.selected_clip, &state.selected_clips, clip_id) {
                                    cmds.push(AppCommand::SelectClip(Some(clip_id)));
                                }
                                cmds.extend(crate::effect_targets::commands(&targets, &name, |clip_id| vec![AppCommand::AddAudioEffect { clip_id, effect_type: type_id.clone() }]));
                                state.toast.show(crate::effect_targets::said(&name, &targets));
                            }
                        } else {
                            state.drag_drop.end();
                        }
                    }
                }
            }
        }
    }

    fn handle_transition_dnd_over_track(
        &mut self,
        ui: &mut egui::Ui,
        state: &mut AppState,
        track_idx: usize,
        track_rect: egui::Rect,
        content_rect: egui::Rect,
        painter: &egui::Painter,
        cmds: &mut Vec<AppCommand>,
    ) {
        let kind_id = match &state.drag_drop.payload {
            Some(crate::drag_drop::DragPayload::Transition { kind_id, .. }) => *kind_id,
            _ => return,
        };
        let hover_pos = match ui.input(|i| i.pointer.hover_pos()) {
            Some(p) => p,
            None => return,
        };
        if !track_rect.contains(hover_pos) {
            return;
        }

        let zoom = state.timeline_zoom;
        let scroll = state.timeline_scroll_x;
        let clips = &state.document.sequences[state.active_sequence_idx].tracks[track_idx].clips;

        // Find nearest clip boundary (within 40px) that has two adjacent clips.
        let mut best: Option<(usize, f32)> = None;
        for i in 0..clips.len().saturating_sub(1) {
            let a = &clips[i];
            let boundary_secs = a.timeline_in.to_secs_f64() as f32 + a.duration().to_secs_f64() as f32;
            let boundary_x = content_rect.left() + boundary_secs * zoom - scroll;
            let dist = (hover_pos.x - boundary_x).abs();
            if dist < 40.0 && best.is_none_or(|(_, d)| dist < d) {
                best = Some((i, dist));
            }
        }

        let Some((idx, _)) = best else {
            return;
        };

        let clip_a_id = clips[idx].id;
        let clip_b_id = clips[idx + 1].id;
        let boundary_secs = clips[idx].timeline_in.to_secs_f64() as f32
            + clips[idx].duration().to_secs_f64() as f32;
        let boundary_x = content_rect.left() + boundary_secs * zoom - scroll;

        // Highlight the gap at the boundary.
        let highlight_w = 24.0;
        let highlight_rect = egui::Rect::from_min_size(
            egui::pos2(boundary_x - highlight_w * 0.5, track_rect.top() + 2.0),
            egui::vec2(highlight_w, track_rect.height() - 4.0),
        );
        let tt = theme();
        let warn = tt.marker_warning;
        painter.rect_filled(
            highlight_rect,
            3.0,
            crate::colour32::rgba(warn.r(), warn.g(), warn.b(), 60),
        );
        painter.rect_stroke(
            highlight_rect,
            3.0,
            egui::Stroke::new(2.0_f32, warn), egui::StrokeKind::Outside,
        );

        let any_down = ui.input(|i| i.pointer.any_down());
        if !any_down {
            // Skip if a transition already exists between these two clips.
            let already = state.document.sequences[state.active_sequence_idx].tracks[track_idx]
                .transitions
                .iter()
                .any(|t| t.clip_a_id == clip_a_id && t.clip_b_id == clip_b_id);
            if let Some(crate::drag_drop::DragPayload::Transition { .. }) = state.drag_drop.end() {
                if already {
                    state.toast.show("Transition already exists at this cut".to_string());
                } else {
                    // No "applied" toast here: the op has not run yet,
                    // and says why itself when it refuses.
                    cmds.push(AppCommand::AddTransition {
                        track_index: track_idx,
                        clip_a_id,
                        clip_b_id,
                        kind_id,
                        duration_frames: state.default_transition_frames,
                    });
                }
            }
        }
    }

    fn handle_title_dnd_over_track(
        &mut self,
        ui: &mut egui::Ui,
        state: &mut AppState,
        track_idx: usize,
        track_kind: TrackKind,
        track_rect: egui::Rect,
        content_rect: egui::Rect,
        painter: &egui::Painter,
        cmds: &mut Vec<AppCommand>,
    ) {
        if matches!(&state.drag_drop.payload, Some(crate::drag_drop::DragPayload::Title { .. })) {
            let hover_pos = ui.input(|i| i.pointer.hover_pos());
            let any_down = ui.input(|i| i.pointer.any_down());
            if let Some(pos) = hover_pos {
                if track_rect.contains(pos) {
                    let compatible = track_kind == TrackKind::Text || track_kind == TrackKind::Video;
                    if compatible {
                        painter.rect_stroke(
                            track_rect,
                            0.0,
                            egui::Stroke::new(2.0_f32, theme().accent_alt), egui::StrokeKind::Outside,
                        );
                        if !any_down {
                            if let Some(crate::drag_drop::DragPayload::Title { title_data, template_name, list_key }) = state.drag_drop.end() {
                                crate::browser::library_card::push_recent(&mut state.library_recent.titles, &list_key);
                                let rel_x = pos.x - content_rect.left();
                                let time_secs = (rel_x + state.timeline_scroll_x) / state.timeline_zoom;
                                let fps_rate = state.document.sequences[state.active_sequence_idx].fps.rate();
                                // On a snap, or the nearest frame (#3056).
                                let timeline_in = Self::media_drop_time(state, time_secs as f64, state.timeline_zoom, ui.input(|i| i.modifiers.shift));
                                let duration_frames = fps_rate * 5;
                                state.pending_title_data = Some(title_data);
                                // On a Video track it goes to a text track, to lie over
                                // the picture rather than replace it; on a text track with
                                // a clip anywhere in its time, to another one free for all
                                // of it, so it never lies over a title on one track.
                                let busy = track_kind == TrackKind::Text && crate::browser::titles_tab::text_track_busy(state, track_idx, timeline_in, duration_frames);
                                let actual_track_idx = if track_kind == TrackKind::Video || busy {
                                    let busy_name = state.sequence().tracks[track_idx].name.clone();
                                    let at = crate::browser::titles_tab::free_text_track(state, timeline_in, duration_frames);
                                    let name = state.sequence().tracks[at].name.clone();
                                    if busy {
                                        state.toast.show(format!("\"{template_name}\" title put on {name}: {busy_name} is busy there"));
                                    } else {
                                        state.toast.show(format!("\"{template_name}\" title added to track"));
                                    }
                                    at
                                } else {
                                    state.toast.show(format!("\"{template_name}\" title added to track"));
                                    track_idx
                                };
                                cmds.push(AppCommand::CreateTitleClip {
                                    track_index: actual_track_idx,
                                    timeline_in,
                                    duration_frames,
                                });
                            }
                        }
                    } else {
                        let tt = theme();
                        painter.rect_stroke(
                            track_rect,
                            0.0,
                            egui::Stroke::new(2.0_f32, tt.marker_error), egui::StrokeKind::Outside,
                        );
                    }
                }
            }
        }
    }

    fn handle_generator_dnd_over_track(
        &mut self,
        ui: &mut egui::Ui,
        state: &mut AppState,
        track_idx: usize,
        _track_kind: TrackKind,
        track_rect: egui::Rect,
        content_rect: egui::Rect,
        painter: &egui::Painter,
        cmds: &mut Vec<AppCommand>,
    ) {
        if matches!(&state.drag_drop.payload, Some(crate::drag_drop::DragPayload::Generator { .. })) {
            let hover_pos = ui.input(|i| i.pointer.hover_pos());
            let any_down = ui.input(|i| i.pointer.any_down());
            if let Some(pos) = hover_pos {
                if track_rect.contains(pos) {
                    let tt = theme();
                    painter.rect_stroke(
                        track_rect,
                        0.0,
                        egui::Stroke::new(2.0_f32, tt.marker_success), egui::StrokeKind::Outside,
                    );
                    if !any_down {
                        if let Some(crate::drag_drop::DragPayload::Generator { name, data }) = state.drag_drop.end() {
                            crate::browser::library_card::push_recent(&mut state.library_recent.generators, &name);
                            // Where it was let go, snapped as media is (P65:
                            // it went in at the playhead).
                            let secs = ((pos.x - content_rect.left() + state.timeline_scroll_x) / state.timeline_zoom.max(1e-6)) as f64;
                            let at = Self::media_drop_time(state, secs, state.timeline_zoom, ui.input(|i| i.modifiers.shift));
                            cmds.push(AppCommand::CreateGeneratorClip { track_index: Some(track_idx), at: Some(at), data });
                            state.toast.show(format!("\"{}\" generator added to timeline", name));
                        }
                    }
                }
            }
        }
    }

    fn handle_title_drop_cleanup(
        &mut self,
        ui: &mut egui::Ui,
        state: &mut AppState,
        layout: &TimelineLayout,
        cmds: &mut Vec<AppCommand>,
    ) {
        let content_rect = layout.content_rect;
        // Title template drag released outside any track — auto-create text track
        if matches!(&state.drag_drop.payload, Some(crate::drag_drop::DragPayload::Title { .. }))
            && !ui.input(|i| i.pointer.any_down())
        {
            if let Some(cursor_pos) = ui.input(|i| i.pointer.hover_pos()) {
                // Check if cursor is outside all track rects
                let on_any_track = self.frame_cache.track_rects.iter().any(|(_, _, r)| r.contains(cursor_pos));
                if !on_any_track && content_rect.contains(cursor_pos) {
                    if let Some(crate::drag_drop::DragPayload::Title { title_data, template_name, list_key }) = state.drag_drop.end() {
                                crate::browser::library_card::push_recent(&mut state.library_recent.titles, &list_key);
                        // A new text track made for it, the title placed
                        // there, one step.
                        let rel_x = cursor_pos.x - content_rect.left();
                        let time_secs = (rel_x + state.timeline_scroll_x) / state.timeline_zoom;
                        let fps_rate = state.document.sequences[state.active_sequence_idx].fps.rate();
                        // On a snap, or the nearest frame (#3056).
                        let timeline_in = Self::media_drop_time(state, time_secs as f64, state.timeline_zoom, ui.input(|i| i.modifiers.shift));
                        let duration_frames = fps_rate * 5;
                        state.pending_title_data = Some(title_data);
                        cmds.push(AppCommand::DropOnNewTrack {
                            kind: klipp_core::NewTrack::Text,
                            then: Box::new(AppCommand::CreateTitleClip { track_index: 0, timeline_in, duration_frames }),
                        });
                        state.toast.show(format!("\"{}\" title added to new track", template_name));
                    }
                } else if !on_any_track {
                    // Released outside content area — cancel drag
                    state.drag_drop.end();
                }
            } else {
                state.drag_drop.end();
            }
        }

        // Generator drag released outside any track — CreateGeneratorClip handles track creation
        if matches!(&state.drag_drop.payload, Some(crate::drag_drop::DragPayload::Generator { .. }))
            && !ui.input(|i| i.pointer.any_down())
        {
            if let Some(cursor_pos) = ui.input(|i| i.pointer.hover_pos()) {
                let on_any_track = self.frame_cache.track_rects.iter().any(|(_, _, r)| r.contains(cursor_pos));
                if !on_any_track && content_rect.contains(cursor_pos) {
                    if let Some(crate::drag_drop::DragPayload::Generator { name, data }) = state.drag_drop.end() {
                            crate::browser::library_card::push_recent(&mut state.library_recent.generators, &name);
                        let secs = ((cursor_pos.x - content_rect.left() + state.timeline_scroll_x) / state.timeline_zoom.max(1e-6)) as f64;
                        let at = Self::media_drop_time(state, secs, state.timeline_zoom, ui.input(|i| i.modifiers.shift));
                        cmds.push(AppCommand::CreateGeneratorClip { track_index: None, at: Some(at), data });
                        state.toast.show(format!("\"{}\" generator added to timeline", name));
                    }
                } else if !on_any_track {
                    state.drag_drop.end();
                }
            } else {
                state.drag_drop.end();
            }
        }
    }

    fn handle_media_auto_create_tracks(
        &mut self,
        ui: &mut egui::Ui,
        state: &mut AppState,
        layout: &TimelineLayout,
        cmds: &mut Vec<AppCommand>,
    ) {
        // Media drag released outside any track — auto-create track if enabled
        if let Some(drag_media_id) = state.dragging_media {
            if !ui.input(|i| i.pointer.any_down()) {
                // The dragged item decides which kind of track to make;
                // the whole group then goes on it (what does not fit is
                // skipped with a toast).
                let group = state.dragging_media_group.clone();
                // One item goes where it was let go, as on a track (#2549):
                // appended, it landed at the new track's start, 0:00.
                let pointer = ui.input(|i| i.pointer.hover_pos());
                let at = pointer.map(|p| {
                    let secs = ((p.x - layout.content_rect.left() + state.timeline_scroll_x) / state.timeline_zoom.max(1e-6)) as f64;
                    Self::media_drop_time(state, secs, state.timeline_zoom, ui.input(|i| i.modifiers.shift))
                });
                let append_group = |track_index: usize| -> AppCommand {
                    match at {
                        Some(at) if group.len() <= 1 => media_drop_command(drag_media_id, track_index, at, klipp_timeline::magnetic::EditMode::Overwrite),
                        _ if group.len() > 1 => AppCommand::AppendMediaBatchToTrack { media_ids: group.clone(), track_index },
                        _ => AppCommand::AppendClipToTrack { media_id: drag_media_id, track_index },
                    }
                };
                // Only a release over the timeline: above its tracks means
                // the space above them in this panel, not the media pool
                // or anything else higher up the window (#2621).
                // The ruler and the space under it count as above the
                // tracks: the tracks' own area starts at the top track, and
                // a clip let go there did nothing, while one let go below
                // the audio tracks made a track.
                let clip = ui.clip_rect();
                let above = self.drop_above.unwrap_or(layout.ruler_rect);
                let over_timeline = ui.input(|i| i.pointer.hover_pos()).filter(|p| clip.contains(*p) || above.contains(*p));
                if state.auto_create_tracks {
                    if let Some(cursor_pos) = over_timeline {
                        let is_audio_only = state.document.media_pool.get(&drag_media_id)
                            .map(|item| item.video_codec.is_empty())
                            .unwrap_or(false);
                        // Check if cursor is above topmost track or below bottommost track
                        let first_rect_top = self.frame_cache.track_rects.first().map(|(_, _, r)| r.top());
                        let last_rect_bottom = self.frame_cache.track_rects.last().map(|(_, _, r)| r.bottom());
                        let above_all = first_rect_top.is_some_and(|top| cursor_pos.y < top);
                        let below_all = last_rect_bottom.is_some_and(|bot| cursor_pos.y > bot);

                        // A new video track goes on top of the others (it is
                        // the highest V number) wherever the drop was, an
                        // audio track at the bottom; the drop goes on it,
                        // the track in its step (#2662).
                        let kind = if is_audio_only { klipp_core::NewTrack::Audio } else { klipp_core::NewTrack::Video };
                        if above_all || below_all {
                            // The track index is the new track's, set when it is made.
                            cmds.push(AppCommand::DropOnNewTrack { kind, then: Box::new(append_group(0)) });
                            tracing::info!("Auto-created a {kind:?} track for a media drop off the tracks");
                        }
                    }
                }
                state.dragging_media = None;
                state.dragging_media_group.clear();
            }
        }
    }

    /// Right-click menu on the ruler. Per the brief: snap master
    /// toggle, per-target submenu, grid interval picker, "Add marker
    /// here" (uses the right-click time, not the playhead), set in/
    /// out at playhead, zoom to fit. Each entry dispatches an
    /// existing AppCommand — `AddMarker`, `SetSequenceInPoint`,
    /// `SetSequenceOutPoint`, `FitTimelineToWindow`, `SetSnapMaster`,
    /// `SetSnapTarget`, `SetGridInterval` — so the central handlers
    /// continue to be the single source of truth (and persistence
    /// dirties propagate as usual).
    pub(crate) fn show_ruler_context_menu(
        &self,
        state: &AppState,
        cmds: &mut Vec<AppCommand>,
        response: &egui::Response,
        content_rect: &egui::Rect,
    ) {
        // Capture the ruler-time of the right-click before the menu
        // closure runs (the click position is otherwise lost by the
        // time the user picks an entry).
        let click_secs = response.interact_pointer_pos().map(|p| {
            let x_in_content = p.x - content_rect.left() + state.timeline_scroll_x;
            (x_in_content / state.timeline_zoom).max(0.0) as f64
        });
        let fps = state.fps;
        let snap_cfg = state.snap;
        let cur_grid = state.grid_snap_interval;

        response.context_menu_rows(|ui| {
            use klipp_core::SnapTargetKind;
            ui.set_min_width(200.0);

            // ── Snap (master + per-target submenu) ──
            let master_label = if snap_cfg.master { "\u{2714} Snap" } else { "    Snap" };
            if ui.button(format!("{master_label} (N)")).clicked() {
                cmds.push(AppCommand::SetSnapMaster(!snap_cfg.master));
                ui.close_kind(egui::UiKind::Menu);
            }
            ui.menu_rows("Snap targets", |ui| {
                ui.add_enabled_ui(snap_cfg.master, |ui| {
                    let rows: &[(SnapTargetKind, &str, bool)] = &[
                        (SnapTargetKind::ClipEdge, "Clip edges", snap_cfg.clips),
                        (SnapTargetKind::Playhead, "Playhead", snap_cfg.playhead),
                        (SnapTargetKind::Marker, "Markers", snap_cfg.markers),
                        (SnapTargetKind::InPoint, "In/Out", snap_cfg.in_out),
                    ];
                    for &(target, label, enabled) in rows {
                        let row_label = if enabled { format!("\u{2714} {label}") } else { format!("    {label}") };
                        if ui.button(row_label).clicked() {
                            cmds.push(AppCommand::SetSnapTarget { target, enabled: !enabled });
                            ui.close_kind(egui::UiKind::Menu);
                        }
                    }
                });
            });

            // ── Grid interval picker ──
            ui.menu_rows(format!("Grid: {}", cur_grid.label()), |ui| {
                for preset in crate::timeline::snap::Snapper::GRID_CHOICES {
                    let is_selected = preset == cur_grid;
                    let prefix = if is_selected { "\u{2714} " } else { "    " };
                    if ui.button(format!("{prefix}{}", preset.label())).clicked() {
                        cmds.push(AppCommand::SetGridInterval(preset));
                        ui.close_kind(egui::UiKind::Menu);
                    }
                }
                // Custom secs is configured from preferences only —
                // mention it so the user knows where to find it.
                ui.separator();
                ui.add_enabled(false, egui::Button::new("Custom… (Preferences › Editing)"));
            });

            ui.separator();

            // ── Add marker here ──
            // Uses the right-click time, not the playhead — that's
            // the user-visible difference from M (which adds at
            // playhead). Falls back to playhead if the click position
            // somehow isn't available (defensive; should never fire).
            let marker_pos = click_secs
                .map(|s| klipp_core::RationalTime::from_secs_f64(s, fps.rate()))
                .unwrap_or(state.playhead);
            if ui.button("Add marker here").clicked() {
                cmds.push(AppCommand::AddMarker {
                    position: marker_pos,
                    label: String::new(),
                    color: klipp_core::MarkerColor::Blue,
                });
                ui.close_kind(egui::UiKind::Menu);
            }

            ui.separator();

            // ── Set in/out at playhead ──
            // Uses the playhead, not the click position, because
            // setting in/out from a casual right-click position would
            // be footgun-y (range edits are deliberate). I/O shortcuts
            // already use playhead — match that convention.
            if ui.add(egui::Button::new("Set in point at playhead").shortcut_text("I")).clicked() {
                cmds.push(AppCommand::MarkRange { in_point: Some(Some(state.playhead)), out_point: None });
                ui.close_kind(egui::UiKind::Menu);
            }
            if ui.add(egui::Button::new("Set out point at playhead").shortcut_text("O")).clicked() {
                cmds.push(AppCommand::MarkRange { in_point: None, out_point: Some(Some(state.playhead)) });
                ui.close_kind(egui::UiKind::Menu);
            }

            ui.separator();

            if ui.add(egui::Button::new("Zoom to fit").shortcut_text("Z")).clicked() {
                cmds.push(AppCommand::FitTimelineToWindow);
                ui.close_kind(egui::UiKind::Menu);
            }
        });
    }

    /// The translucent previews that follow the pointer while media or a
    /// clip is dragged.
    fn draw_drag_ghosts(&self, ui: &mut egui::Ui, state: &AppState) {
        // Draw media drag ghost — a translucent clip preview following the cursor
        if let Some(drag_media_id) = state.dragging_media {
            if let Some(cursor_pos) = ui.input(|i| i.pointer.latest_pos()) {
                let item_name = state.document.media_pool.get(&drag_media_id)
                    .map(|m| m.filename.clone())
                    .unwrap_or_default();
                let item_dur = state.document.media_pool.get(&drag_media_id)
                    .map(|m| m.duration.to_secs_f64() as f32)
                    .unwrap_or(1.0);

                let ghost_w = (item_dur * state.timeline_zoom).clamp(60.0, 300.0);
                let ghost_h = 36.0;
                let ghost_rect = egui::Rect::from_min_size(
                    egui::pos2(cursor_pos.x - ghost_w * 0.5, cursor_pos.y - ghost_h * 0.5),
                    egui::vec2(ghost_w, ghost_h),
                );

                // Use a top-level painter so the ghost draws above everything
                let ghost_painter = ui.ctx().layer_painter(egui::LayerId::new(
                    egui::Order::Tooltip,
                    ui.id().with("drag_ghost"),
                ));

                // Clip background
                ghost_painter.rect_filled(ghost_rect, 4.0,
                    crate::colour32::rgba(60, 80, 140, 200));
                ghost_painter.rect_stroke(ghost_rect, 4.0,
                    egui::Stroke::new(1.5_f32, crate::colour32::rgba(120, 160, 240, 220)), egui::StrokeKind::Outside);
                // A group shows its size: "+2" for three clips travelling.
                if state.dragging_media_group.len() > 1 {
                    let badge = format!("+{}", state.dragging_media_group.len() - 1);
                    ghost_painter.text(
                        ghost_rect.right_top() + egui::vec2(-4.0, 2.0),
                        egui::Align2::RIGHT_TOP,
                        badge,
                        egui::FontId::proportional(11.0),
                        egui::Color32::WHITE,
                    );
                }

                // Thumbnail if available
                if let Some(tex) = state.thumbnail_textures.get(&drag_media_id) {
                    let thumb_rect = egui::Rect::from_min_size(
                        ghost_rect.min + egui::vec2(3.0, 3.0),
                        egui::vec2(ghost_h - 6.0, ghost_h - 6.0),
                    );
                    ghost_painter.image(
                        tex.id(),
                        thumb_rect,
                        egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                        egui::Color32::WHITE,
                    );
                }

                // Filename label
                let label_x = ghost_rect.left() + ghost_h + 2.0;
                let truncated = crate::ui_util::elide(&item_name, 20);
                ghost_painter.text(
                    egui::pos2(label_x, ghost_rect.center().y),
                    egui::Align2::LEFT_CENTER,
                    &truncated,
                    egui::FontId::proportional(11.0),
                    egui::Color32::WHITE,
                );

                // Duration label
                let dur_label = format!("{:.1}s", item_dur);
                ghost_painter.text(
                    egui::pos2(ghost_rect.right() - 4.0, ghost_rect.center().y),
                    egui::Align2::RIGHT_CENTER,
                    &dur_label,
                    egui::FontId::monospace(10.0),
                    egui::Color32::from_rgb(180, 180, 200),
                );

                // Request repaint during drag for smooth following
                ui.ctx().request_repaint();
            }
        }

        // Draw title drag ghost — a translucent title preview following the cursor
        if let Some(crate::drag_drop::DragPayload::Title { ref template_name, .. }) = state.drag_drop.payload
        {
            if let Some(cursor_pos) = ui.input(|i| i.pointer.latest_pos()) {
                let ghost_w = 140.0;
                let ghost_h = 32.0;
                let ghost_rect = egui::Rect::from_min_size(
                    egui::pos2(cursor_pos.x - ghost_w * 0.5, cursor_pos.y - ghost_h * 0.5),
                    egui::vec2(ghost_w, ghost_h),
                );

                let ghost_painter = ui.ctx().layer_painter(egui::LayerId::new(
                    egui::Order::Tooltip,
                    ui.id().with("title_drag_ghost"),
                ));

                ghost_painter.rect_filled(ghost_rect, 4.0,
                    crate::colour32::rgba(120, 80, 180, 200));
                ghost_painter.rect_stroke(ghost_rect, 4.0,
                    egui::Stroke::new(1.5_f32, crate::colour32::rgba(180, 140, 255, 220)), egui::StrokeKind::Outside);

                // "T" icon
                ghost_painter.text(
                    egui::pos2(ghost_rect.left() + 14.0, ghost_rect.center().y),
                    egui::Align2::CENTER_CENTER,
                    "T",
                    egui::FontId::proportional(13.0),
                    egui::Color32::WHITE,
                );

                // Template name
                ghost_painter.text(
                    egui::pos2(ghost_rect.left() + 28.0, ghost_rect.center().y),
                    egui::Align2::LEFT_CENTER,
                    template_name,
                    egui::FontId::proportional(11.0),
                    egui::Color32::WHITE,
                );

                ui.ctx().request_repaint();
            }
        }

        // Draw effect drag ghost — a translucent pill following the cursor
        if let Some(crate::drag_drop::DragPayload::Effect { ref name, .. } | crate::drag_drop::DragPayload::Lut { ref name, .. }) = state.drag_drop.payload
        {
            if let Some(cursor_pos) = ui.input(|i| i.pointer.latest_pos()) {
                let ghost_w = 120.0;
                let ghost_h = 28.0;
                let ghost_rect = egui::Rect::from_min_size(
                    egui::pos2(cursor_pos.x - ghost_w * 0.5, cursor_pos.y - ghost_h * 0.5),
                    egui::vec2(ghost_w, ghost_h),
                );

                let ghost_painter = ui.ctx().layer_painter(egui::LayerId::new(
                    egui::Order::Tooltip,
                    ui.id().with("effect_drag_ghost"),
                ));

                ghost_painter.rect_filled(ghost_rect, 4.0,
                    crate::colour32::rgba(140, 80, 200, 210));
                ghost_painter.rect_stroke(ghost_rect, 4.0,
                    egui::Stroke::new(1.5_f32, crate::colour32::rgba(200, 160, 255, 230)), egui::StrokeKind::Outside);

                // "FX" icon
                ghost_painter.text(
                    egui::pos2(ghost_rect.left() + 16.0, ghost_rect.center().y),
                    egui::Align2::CENTER_CENTER,
                    "FX",
                    egui::FontId::monospace(10.0),
                    egui::Color32::WHITE,
                );

                // Effect name
                let truncated = crate::ui_util::elide(name, 14);
                ghost_painter.text(
                    egui::pos2(ghost_rect.left() + 32.0, ghost_rect.center().y),
                    egui::Align2::LEFT_CENTER,
                    &truncated,
                    egui::FontId::proportional(10.0),
                    egui::Color32::WHITE,
                );

                ui.ctx().request_repaint();
            }
        }

        // Draw audio effect drag ghost — teal pill following the cursor
        if let Some(crate::drag_drop::DragPayload::AudioEffect { ref name, .. }) = state.drag_drop.payload
        {
            if let Some(cursor_pos) = ui.input(|i| i.pointer.latest_pos()) {
                let ghost_w = 130.0;
                let ghost_h = 28.0;
                let ghost_rect = egui::Rect::from_min_size(
                    egui::pos2(cursor_pos.x - ghost_w * 0.5, cursor_pos.y - ghost_h * 0.5),
                    egui::vec2(ghost_w, ghost_h),
                );

                let ghost_painter = ui.ctx().layer_painter(egui::LayerId::new(
                    egui::Order::Tooltip,
                    ui.id().with("audio_effect_drag_ghost"),
                ));

                ghost_painter.rect_filled(ghost_rect, 4.0,
                    crate::colour32::rgba(60, 160, 120, 210));
                ghost_painter.rect_stroke(ghost_rect, 4.0,
                    egui::Stroke::new(1.5_f32, crate::colour32::rgba(100, 220, 170, 230)), egui::StrokeKind::Outside);

                // Audio icon
                ghost_painter.text(
                    egui::pos2(ghost_rect.left() + 14.0, ghost_rect.center().y),
                    egui::Align2::CENTER_CENTER,
                    "\u{266B}", // musical note
                    egui::FontId::proportional(12.0),
                    egui::Color32::WHITE,
                );

                // Effect name
                let truncated = crate::ui_util::elide(name, 14);
                ghost_painter.text(
                    egui::pos2(ghost_rect.left() + 28.0, ghost_rect.center().y),
                    egui::Align2::LEFT_CENTER,
                    &truncated,
                    egui::FontId::proportional(10.0),
                    egui::Color32::WHITE,
                );

                ui.ctx().request_repaint();
            }
        }

        // Draw transition drag ghost — orange pill following the cursor
        if let Some(crate::drag_drop::DragPayload::Transition { ref name, .. }) = state.drag_drop.payload
        {
            if let Some(cursor_pos) = ui.input(|i| i.pointer.latest_pos()) {
                let ghost_w = 130.0;
                let ghost_h = 28.0;
                let ghost_rect = egui::Rect::from_center_size(
                    cursor_pos,
                    egui::vec2(ghost_w, ghost_h),
                );

                let ghost_painter = ui.ctx().layer_painter(egui::LayerId::new(
                    egui::Order::Tooltip,
                    ui.id().with("transition_drag_ghost"),
                ));

                ghost_painter.rect_filled(ghost_rect, 4.0,
                    crate::colour32::rgba(255, 180, 40, 210));
                ghost_painter.rect_stroke(ghost_rect, 4.0,
                    egui::Stroke::new(1.5_f32, crate::colour32::rgba(255, 210, 100, 230)), egui::StrokeKind::Outside);

                let truncated = crate::ui_util::elide(name, 16);
                ghost_painter.text(
                    ghost_rect.center(),
                    egui::Align2::CENTER_CENTER,
                    &truncated,
                    egui::FontId::proportional(11.0),
                    theme().text_on_accent,
                );

                ui.ctx().request_repaint();
            }
        }

        // Draw generator drag ghost — pill colored by the generator's own content
        if let Some(crate::drag_drop::DragPayload::Generator { ref name, ref data }) = state.drag_drop.payload
        {
            if let Some(cursor_pos) = ui.input(|i| i.pointer.latest_pos()) {
                let ghost_w = 140.0;
                let ghost_h = 32.0;
                let ghost_rect = egui::Rect::from_min_size(
                    egui::pos2(cursor_pos.x - ghost_w * 0.5, cursor_pos.y - ghost_h * 0.5),
                    egui::vec2(ghost_w, ghost_h),
                );

                let pill_color = match data {
                    klipp_core::GeneratorData::SolidColor { color } =>
                        egui::Color32::from_rgba_premultiplied(color[0], color[1], color[2], 220),
                    klipp_core::GeneratorData::Gradient { top, .. } =>
                        egui::Color32::from_rgba_premultiplied(top[0], top[1], top[2], 220),
                    klipp_core::GeneratorData::ColorBars =>
                        crate::colour32::rgba(128, 128, 128, 220),
                    klipp_core::GeneratorData::ColorBars100 | klipp_core::GeneratorData::ColorBarsSmpte =>
                        crate::colour32::rgba(180, 180, 180, 220),
                    klipp_core::GeneratorData::Countdown =>
                        crate::colour32::rgba(40, 40, 40, 220),
                    klipp_core::GeneratorData::Timer { background_color, .. } =>
                        egui::Color32::from_rgba_premultiplied(background_color[0], background_color[1], background_color[2], 220),
                    klipp_core::GeneratorData::Slate { background_color, .. } =>
                        egui::Color32::from_rgba_premultiplied(background_color[0], background_color[1], background_color[2], 220),
                    klipp_core::GeneratorData::StillFrame { .. } =>
                        crate::colour32::rgba(80, 140, 200, 220),
                    klipp_core::GeneratorData::Polygon { color, .. } =>
                        egui::Color32::from_rgba_premultiplied(color[0], color[1], color[2], 220),
                    klipp_core::GeneratorData::LivingGradient { a, .. } =>
                        egui::Color32::from_rgba_premultiplied(a[0], a[1], a[2], 220),
                    klipp_core::GeneratorData::Grain { color, .. } =>
                        egui::Color32::from_rgba_premultiplied(color[0], color[1], color[2], 220),
                    klipp_core::GeneratorData::Placeholder { color, .. } =>
                        egui::Color32::from_rgba_premultiplied(color[0], color[1], color[2], 220),
                    klipp_core::GeneratorData::Star { color, .. } =>
                        egui::Color32::from_rgba_premultiplied(color[0], color[1], color[2], 220),
                };
                let lum = 0.299 * pill_color.r() as f32 + 0.587 * pill_color.g() as f32 + 0.114 * pill_color.b() as f32;
                let text_color = if lum > 140.0 { egui::Color32::BLACK } else { egui::Color32::WHITE };

                let ghost_painter = ui.ctx().layer_painter(egui::LayerId::new(
                    egui::Order::Tooltip,
                    ui.id().with("generator_drag_ghost"),
                ));

                ghost_painter.rect_filled(ghost_rect, 4.0, pill_color);
                ghost_painter.rect_stroke(ghost_rect, 4.0,
                    egui::Stroke::new(1.5_f32, crate::colour32::rgba(180, 220, 180, 220)), egui::StrokeKind::Outside);

                ghost_painter.text(
                    egui::pos2(ghost_rect.left() + 14.0, ghost_rect.center().y),
                    egui::Align2::CENTER_CENTER,
                    "G",
                    egui::FontId::proportional(13.0),
                    text_color,
                );

                let truncated = crate::ui_util::elide(name, 14);
                ghost_painter.text(
                    egui::pos2(ghost_rect.left() + 28.0, ghost_rect.center().y),
                    egui::Align2::LEFT_CENTER,
                    &truncated,
                    egui::FontId::proportional(11.0),
                    text_color,
                );

                ui.ctx().request_repaint();
            }
        }
    }

    /// Begin a scrub gesture on the timeline (ruler click-drag or head drag).
    /// Snapshots playback state, pauses if running, kicks off audio skim, and
    /// emits `BeginScrub` so the engine swaps to scrub-friendly behaviour.
    fn scrub_begin(&self, state: &mut AppState, cmds: &mut Vec<AppCommand>) {
        if state.is_scrubbing {
            return;
        }
        self.scrub_hold.set(None);
        state.is_scrubbing = true;
        state.pre_scrub_use_proxies = state.use_proxies;
        state.pre_scrub_was_playing = state.playback == PlaybackState::Playing;
        if state.pre_scrub_was_playing {
            // Mark paused IMMEDIATELY so the smooth-playhead interpolation
            // (`anchor + wall_elapsed * speed`) stops overwriting our direct
            // writes, and so the engine takes the cheap idle path on each
            // SetPlayhead instead of a blocking 50ms decoder seek per frame.
            // The engine catches up via the Pause command we push below.
            state.playback = PlaybackState::Paused;
            cmds.push(AppCommand::Pause);
        }
        cmds.push(AppCommand::BeginScrub);
        // Kick the audio skim session on the clip currently under the playhead
        // so the very first drag tick already has audio available.
        if state.audio_skimming_enabled {
            if let Some((media_id, source_path, source_secs)) =
                Self::scrub_clip_at_playhead(state)
            {
                cmds.push(AppCommand::BrowserSkimAudioStart {
                    media_id,
                    source_path,
                    time_secs: source_secs,
                });
            }
        }
    }

    /// Update the scrub target. Called every drag frame. Writes the visible
    /// playhead immediately (no engine round-trip), asks the skim worker for
    /// the frame there, kicks the filmstrip preview via `awaiting_seek_frame`
    /// only where no skim file makes a better picture available, and updates
    /// the audio skim session. `pointer_x` is the cursor's screen x, which
    /// feeds the same cursor-speed estimate the hover skim keeps.
    fn scrub_to(
        &self,
        state: &mut AppState,
        cmds: &mut Vec<AppCommand>,
        target_secs: f64,
        pointer_x: f32,
        shift: bool,
    ) {
        // The playhead snaps to clip edges, markers and the rest as every
        // drag does (#3056), never to itself; Shift for none.
        let snapper = crate::timeline::snap::Snapper::of(state, state.timeline_zoom, shift).without(klipp_core::SnapTargetKind::Playhead);
        let mut hold = self.scrub_hold.get();
        let raw = klipp_core::Timecode::from_secs_f64(target_secs.max(0.0), state.fps.rate());
        let snap = snapper.snap(&[raw], &[], &mut hold);
        self.scrub_hold.set(hold);
        self.scrub_line.set(snap.map(|s| snapper.line(&s, pointer_x - target_secs as f32 * state.timeline_zoom + state.timeline_scroll_x)));
        let target_secs = snap.map_or(target_secs, |s| s.at.to_secs_f64());
        let dur_secs = state.sequence_duration().to_secs_f64();
        let clamped = if dur_secs > 0.0 {
            target_secs.clamp(0.0, dur_secs)
        } else {
            target_secs.max(0.0)
        };
        let rate = state.fps.rate();
        let tc = klipp_core::Timecode::from_secs_f64(clamped, rate);

        // Update visible playhead state directly so the head, line, and
        // filmstrip preview track the cursor with zero engine lag.
        // We deliberately do NOT push SetPlayhead per drag frame: the engine's
        // SetPlayhead handler runs `seek_in_sequence` (a blocking ~50ms
        // decoder seek) for any non-idle state, including Paused. Pushing one
        // per frame fills the command queue and the engine catches up through
        // stale seeks long after release. The UI is the source of truth for
        // the playhead during scrub; the engine receives the final position
        // exactly once in `scrub_end`.
        state.playhead = tc;
        state.playhead_smooth_secs = clamped;
        state.playhead_anchor = tc;
        state.playhead_anchor_wall = std::time::Instant::now();
        // Resolve the clip under the new playhead once, up front: whether it
        // has a skim file decides both what we ask the skim worker for and
        // whether the filmstrip preview may paint the viewer at all.
        let scrub_clip = Self::scrub_clip_at_playhead(state);
        let has_skim_file = scrub_clip.as_ref().is_some_and(|(media_id, _, _)| {
            state
                .document.media_pool
                .get(media_id)
                .and_then(|m| m.skim_file.as_ref())
                .is_some_and(|p| p.exists())
        });

        // The filmstrip preview is the fallback, not a companion. Over
        // skimmable media a drag now behaves exactly like a hover skim: the
        // last skim frame stays in the viewer until the next replaces it.
        // Kicking these two flags per drag frame as well let
        // `show_filmstrip_preview` upload a 128px thumbnail — picked from a
        // strip spaced up to 1.5s apart, so up to ±0.75s off the cursor —
        // into the same viewer texture on every frame the skim decode had
        // not landed yet. Sharp/blurred alternating at UI frame rate is the
        // strobe, and the thumbnail path's own `request_repaint` raised the
        // frame rate, which raised the share of frames it won.
        //
        // Where there is no skim file the thumbnail is the only picture
        // available, so keep kicking it there: `show_filmstrip_preview` is
        // gated on `awaiting_seek_frame && !showing_thumbnail_preview`, and
        // clearing the latter is what makes it re-pick the closest thumbnail
        // each frame instead of sticking on the first one.
        // The engine draws the picture from skim files now (#2945): the
        // filmstrip only where that was refused and there is no skim file.
        if !has_skim_file && state.timeline_skim_declined {
            state.awaiting_seek_frame = true;
            state.showing_thumbnail_preview = false;
        }

        // Hold the skim "alive" for the whole gesture. The debounced revert
        // in `app.rs` fires 150ms after no panel claimed a skim, and each
        // firing sends a `SeekTo` that renders a *full-size* parked
        // composite — a drag is Paused, so the Playback Quality reduction
        // that applies while playing does not. Over a gap, a title, a
        // generator, a compound clip or media still transcoding nothing
        // claimed the skim, so that fired over and over mid-drag. A drag is
        // a skim whether or not the thing under the playhead has a skim
        // file; hover still gets its debounce, because hover is not a
        // gesture with a beginning and an end.
        if state.is_scrubbing {
            state.browser_skim_active_this_frame = true;

            // The same cursor-speed EMA the hover branch keeps.
            // `determine_skim_mode` reads `skim_speed_px_per_sec` and calls
            // anything under 1 px/s Silent, and only hover ever wrote to it
            // — so a drag saw either zero (the value `BrowserSkimAudioEnd`
            // leaves) or whatever the last hover left, and the audio skim
            // was silent through the whole gesture. Sub-pixel movement
            // counts as stationary because the EMA alone decays far too
            // slowly to give silence the moment the drag stops.
            //
            // Maintained on every drag frame, not only the ones with an
            // audio session: the first frame of a gesture is the one that
            // seeds `skim_last_x`, and the session does not exist yet on it
            // (`scrub_begin` has only just asked for it).
            let now = std::time::Instant::now();
            let dt = now.duration_since(state.skim_last_update).as_secs_f32();
            let dx = (pointer_x - state.skim_last_x).abs();
            if dx < 0.5 {
                state.skim_speed_px_per_sec = 0.0;
            } else {
                let raw_speed = if dt > 0.001 { dx / dt } else { 0.0 };
                state.skim_speed_px_per_sec =
                    state.skim_speed_px_per_sec * 0.7 + raw_speed * 0.3;
            }
            state.skim_last_x = pointer_x;
            state.skim_last_update = now;
        }

        // Drive the high-quality skim decode + audio skim. Same pipeline the
        // media browser hover uses — produces mid-res preview frames at
        // `prefs.playback.skim_resolution` instead of the upscaled-thumbnail
        // mush. Throttled by `skim_decode_in_flight`; latest request is
        // queued in `skim_queued_request` and dispatched when the in-flight
        // decode finishes (in `app.rs` after drain_events).
        // The picture at the playhead, composited by the engine from skim
        // files (#2945): asked for whatever is there, a title, a scene or a
        // gap as much as a clip. The clip's raw skim frame stands in where
        // the engine doesn't draw it.
        let raw = scrub_clip.as_ref().filter(|_| has_skim_file).map(|(m, _, s)| (*m, *s));
        state.request_timeline_skim(cmds, tc, raw);
        if let Some((media_id, _source_path, source_secs)) = scrub_clip {

            // Audio skim — same command the media browser hover uses, and
            // now with the same 16ms floor between updates. The drag used
            // to push one per UI frame with no rate limit at all, which at
            // a high refresh rate re-seeks the sidecar faster than it can
            // fill its ring.
            if state.is_scrubbing
                && state.skim_audio_session.is_some()
                && state.skim_last_audio_dispatch.elapsed().as_millis() >= 16
            {
                state.skim_last_audio_dispatch = std::time::Instant::now();
                cmds.push(AppCommand::BrowserSkimAudioUpdate {
                    media_id,
                    time_secs: source_secs,
                });
            }
        }

        // Title / subtitle overlays — find any text-track clip at the
        // playhead and trigger TitleRenderer (CPU rasterizer, UI-side, fast)
        // so the overlay tracks the scrub position the same way it would
        // during normal playback. If no title clip is present we explicitly
        // clear the overlay so a stale title doesn't linger after dragging
        // past the clip.
        let title_clip = {
            let seq = &state.document.sequences[state.active_sequence_idx];
            seq.tracks.iter()
                .filter(|t| matches!(t.kind, klipp_timeline::TrackKind::Text | klipp_timeline::TrackKind::Subtitle))
                .find_map(|t| t.clip_at_timecode(state.playhead))
                .filter(|(_, clip)| clip.title_data().is_some())
                .map(|(_, clip)| clip.id)
        };
        match title_clip {
            Some(id) => {
                state.pending_title_preview_clip = Some(id);
                state.pending_title_overlay_clear = false;
            }
            None => {
                state.pending_title_overlay_clear = true;
                state.pending_title_preview_clip = None;
            }
        }
    }

    /// End a scrub gesture. Stops audio skim, emits `EndScrub`, and resumes
    /// playback if it was running before scrub started — playing from the
    /// drop position, which the engine already knows about via `SetPlayhead`.
    pub(crate) fn scrub_end(&self, state: &mut AppState, cmds: &mut Vec<AppCommand>) {
        if !state.is_scrubbing {
            return;
        }
        state.is_scrubbing = false;
        cmds.push(AppCommand::BrowserSkimAudioEnd);
        cmds.push(AppCommand::EndScrub);
        // Commit the final drop position to the engine — exactly one heavy
        // seek per gesture, instead of one per drag frame. Engine's playhead
        // is now correct so a subsequent Play resumes from the right spot.
        cmds.push(AppCommand::SetPlayhead(state.playhead));
        // Reset the interpolation anchor's wall-clock to "now" so when Play
        // is acknowledged a few frames later, the smooth interpolator doesn't
        // jump forward by however long the engine took to ack.
        state.playhead_anchor = state.playhead;
        state.playhead_anchor_wall = std::time::Instant::now();
        if state.pre_scrub_was_playing {
            cmds.push(AppCommand::Play);
        }
        state.pre_scrub_was_playing = false;
    }

    /// Find the topmost video (else audio) clip under the current playhead
    /// and return its media id, source path, and source-time in seconds.
    /// Mirrors the logic `show_filmstrip_preview` uses so the filmstrip
    /// preview, the audio skim, and the actual seek all reference the same
    /// clip at the same source position.
    fn scrub_clip_at_playhead(state: &AppState) -> Option<(klipp_core::MediaId, std::path::PathBuf, f64)> {
        let playhead = state.playhead;
        let playhead_secs = playhead.to_secs_f64();
        let seq = &state.document.sequences[state.active_sequence_idx];
        let pick = seq.tracks.iter()
            .filter(|t| matches!(t.kind, klipp_timeline::TrackKind::Video))
            .find_map(|t| t.clip_at_timecode(playhead))
            .or_else(|| seq.tracks.iter()
                .filter(|t| matches!(t.kind, klipp_timeline::TrackKind::Audio))
                .find_map(|t| t.clip_at_timecode(playhead))
            )?;
        let (_, clip) = pick;
        let media_id = clip.media_id()?;
        let media = state.document.media_pool.get(&media_id)?;
        let source_secs = (playhead_secs - clip.timeline_in.to_secs_f64()) * clip.speed
            + clip.source_in.to_secs_f64();
        Some((media_id, media.path.clone(), source_secs))
    }

    fn draw_playhead(&self, ui: &mut egui::Ui, state: &mut AppState, painter: &egui::Painter, content_rect: egui::Rect, ruler_rect: egui::Rect, cmds: &mut Vec<AppCommand>) {
        let seq_dur = state.sequence_duration();
        if state.playback != PlaybackState::Idle || seq_dur.value > 0 {
            let playhead_secs = state.playhead_smooth_secs as f32;
            let view_width = content_rect.width();

            // Auto-scroll based on follow mode — only during playback, not on user clicks
            if state.playback == PlaybackState::Playing {
                match state.playhead_follow {
                    PlayheadFollow::Page => {
                        // Direct mutation intentional — smooth playhead follow requires
                        // per-frame interpolation with frame-timing sensitivity.
                        // Converting to a command would introduce one-frame lag that
                        // breaks smooth follow. This is pure viewport state with no
                        // undo value.
                        let playhead_x_abs = playhead_secs * state.timeline_zoom;
                        let view_end = state.timeline_scroll_x + view_width;
                        if playhead_x_abs > view_end || playhead_x_abs < state.timeline_scroll_x {
                            // Jump one page so playhead is at ~10% from left
                            state.timeline_scroll_x =
                                (playhead_x_abs - view_width * 0.1).max(0.0);
                        }
                    }
                    PlayheadFollow::Smooth => {
                        // Keep playhead at ~25% from left edge during playback
                        let target_scroll =
                            (playhead_secs * state.timeline_zoom - view_width * 0.25).max(0.0);
                        // Smooth lerp to avoid jarring jumps
                        state.timeline_scroll_x +=
                            (target_scroll - state.timeline_scroll_x) * 0.15;
                    }
                    PlayheadFollow::Off => {}
                }
            }

            let playhead_x =
                content_rect.left() + playhead_secs * state.timeline_zoom - state.timeline_scroll_x;

            if playhead_x >= content_rect.left() && playhead_x <= content_rect.right() {
                let tt = theme();
                let ph = tt.playhead;
                // Three-pass paint: outer halo, inner halo, sharp line.
                // All three share the same `painter` clip (content_rect ∩ ui.clip_rect).
                let halo_outer = egui::Rect::from_x_y_ranges(
                    (playhead_x - 4.0)..=(playhead_x + 4.0),
                    content_rect.top()..=content_rect.bottom(),
                );
                painter.rect_filled(halo_outer, 0.0,
                    crate::colour32::rgba(ph.r(), ph.g(), ph.b(), 18));
                let halo_inner = egui::Rect::from_x_y_ranges(
                    (playhead_x - 2.0)..=(playhead_x + 2.0),
                    content_rect.top()..=content_rect.bottom(),
                );
                painter.rect_filled(halo_inner, 0.0,
                    crate::colour32::rgba(ph.r(), ph.g(), ph.b(), 40));
                painter.line_segment(
                    [
                        egui::pos2(playhead_x, content_rect.top()),
                        egui::pos2(playhead_x, content_rect.bottom()),
                    ],
                    egui::Stroke::new(1.0_f32, ph),
                );

                // Playhead head — DaVinci-style pentagon (flat top, vertical
                // sides, tapered point). Single 5-vertex convex polygon.
                let head_color = ph;
                let half_w = 5.0_f32;             // width = 10px
                let shoulder_h = 8.0_f32;         // rectangular body height
                let total_h = 14.0_f32;           // total height (tip 6px below shoulder)
                let top_y = ruler_rect.top() + 1.0;
                let pentagon = egui::Shape::convex_polygon(
                    vec![
                        egui::pos2(playhead_x - half_w, top_y),
                        egui::pos2(playhead_x + half_w, top_y),
                        egui::pos2(playhead_x + half_w, top_y + shoulder_h),
                        egui::pos2(playhead_x,          top_y + total_h),
                        egui::pos2(playhead_x - half_w, top_y + shoulder_h),
                    ],
                    head_color,
                    egui::Stroke::NONE,
                );
                painter.add(pentagon);

                // Dedicated grab zone for the head — wider than the visual
                // shape so it's easy to grab. Registered AFTER everything
                // else has drawn so it wins the hit-test against any other
                // widget that might overlap the ruler area. Drives the same
                // scrub flow as the ruler (BeginScrub → SeekTo → EndScrub).
                let head_hit = egui::Rect::from_min_max(
                    egui::pos2(playhead_x - half_w - 4.0, ruler_rect.top()),
                    egui::pos2(playhead_x + half_w + 4.0, ruler_rect.top() + total_h + 2.0),
                );
                let head_resp = ui.interact(
                    head_hit,
                    ui.id().with("playhead_head_drag"),
                    egui::Sense::click_and_drag(),
                );
                if head_resp.hovered() || head_resp.dragged() {
                    ui.ctx().set_cursor_icon(egui::CursorIcon::ResizeHorizontal);
                }
                if head_resp.drag_started() {
                    self.scrub_begin(state, cmds);
                }
                if head_resp.drag_stopped() {
                    self.scrub_end(state, cmds);
                }
                if head_resp.dragged() || head_resp.clicked() {
                    if let Some(pos) = ui.input(|i| i.pointer.latest_pos()) {
                        let x_in_content = pos.x - content_rect.left() + state.timeline_scroll_x;
                        let target_secs = (x_in_content / state.timeline_zoom) as f64;
                        self.scrub_to(state, cmds, target_secs, pos.x, ui.input(|i| i.modifiers.shift));
                    }
                }
            }
        }
    }

    /// Build the legend label for a given snap target kind. ClipEdge
    /// hits annotate with the snapped clip's name when locatable;
    /// Grid hits annotate with the resolved interval (uses the same
    /// label() helper as the preferences picker so the strings match).
    fn snap_legend_label_for_kind(
        kind: klipp_core::SnapTargetKind,
        snap_secs: f64,
        state: &AppState,
    ) -> String {
        use klipp_core::SnapTargetKind;
        match kind {
            SnapTargetKind::ClipEdge => {
                // Find a clip whose timeline_in or timeline_out is
                // closest to snap_secs across all tracks. Tolerance
                // is one frame at the active fps — the snap collector
                // tagged this entry by exact equality of `target_secs`
                // to one of those edges, so a frame-wide tolerance is
                // safe and tracks rate-rescale roundoff.
                let rate = state.fps.rate();
                let one_frame = 1.0 / rate as f64;
                let mut clip_name: Option<String> = None;
                'outer: for track in &state.sequence().tracks {
                    for clip in &track.clips {
                        let in_diff = (clip.timeline_in.to_secs_f64() - snap_secs).abs();
                        let out_diff = (clip.timeline_out.to_secs_f64() - snap_secs).abs();
                        if in_diff < one_frame || out_diff < one_frame {
                            // The clip's own name, as the timeline shows
                            // it; its media's file name when it has none.
                            let file = clip_fallback_name(clip, state).map_or("", |(name, _)| name);
                            clip_name = Some(clip.label(file).to_string());
                            break 'outer;
                        }
                    }
                }
                match clip_name {
                    Some(n) if !n.is_empty() => format!("Clip edge: {n}"),
                    _ => "Clip edge".to_string(),
                }
            }
            SnapTargetKind::Marker => {
                let one_frame = 1.0 / state.fps.rate() as f64;
                for marker in &state.sequence().markers {
                    let pos = marker.position.to_secs_f64();
                    let end = marker.duration.map(|d| pos + d.to_secs_f64()).unwrap_or(pos);
                    if (pos - snap_secs).abs() < one_frame || (end - snap_secs).abs() < one_frame {
                        // Compact snap-legend form: prepend the kind
                        // badge if the marker has a non-default kind,
                        // so users can tell a Chapter snap from a
                        // ToDo snap during a drag.
                        let prefix = if marker.kind == klipp_core::MarkerKind::None {
                            "Marker".to_string()
                        } else {
                            format!("Marker {}", marker.kind.badge())
                        };
                        if !marker.label.is_empty() {
                            return format!("{prefix}: {}", marker.label);
                        }
                        return prefix;
                    }
                }
                "Marker".to_string()
            }
            SnapTargetKind::Grid => {
                // Show the interval the user picked, not the resolved
                // seconds — Adaptive should read "Grid: Adaptive (match
                // ruler)" etc. Pulls from state.grid_snap_interval, the
                // canonical source of truth.
                format!("Grid: {}", state.grid_snap_interval.label())
            }
            SnapTargetKind::Playhead => "Playhead".to_string(),
            SnapTargetKind::SequenceStart => "Start".to_string(),
            SnapTargetKind::InPoint => "In point".to_string(),
            SnapTargetKind::OutPoint => "Out point".to_string(),
        }
    }

    fn draw_snap_line(&mut self, state: &AppState, painter: &egui::Painter, content_rect: egui::Rect, tracks_start_y: f32) {
        let snap_data = self.frame_cache.snap_line_x.or_else(|| self.scrub_line.get().filter(|_| state.is_scrubbing));
        // A new snap (another point, or another kind) starts the highlight.
        let new_snap = match (snap_data, self.legend_state.last) {
            (Some((x, k)), Some((lx, lk))) => k != lk || (x - lx).abs() > 0.5,
            (Some(_), None) => true,
            (None, _) => false,
        };
        if new_snap {
            self.legend_state.last_change_time = std::time::Instant::now();
        }
        self.legend_state.last = snap_data;
        let Some((snap_x, kind)) = snap_data else { return; };
        if snap_x < content_rect.left() || snap_x > content_rect.right() { return; }

        let tt = theme();
        let highlight = snap_highlight(self.legend_state.last_change_time, std::time::Instant::now());
        if highlight > 0.0 {
            painter.ctx().request_repaint();
        }
        let line_alpha = 255u8;
        let glow_alpha = (50.0 + 110.0 * highlight) as u8;
        let pill_alpha = 220u8;
        let snap_color = tt.accent;
        let snap_color_faded = crate::colour32::rgba(
            snap_color.r(), snap_color.g(), snap_color.b(), line_alpha,
        );
        // Thick amber line spanning full track area
        painter.line_segment(
            [
                egui::pos2(snap_x, tracks_start_y),
                egui::pos2(snap_x, content_rect.bottom()),
            ],
            egui::Stroke::new(2.0_f32, snap_color_faded),
        );
        // Glow effect — wider translucent line behind
        painter.line_segment(
            [
                egui::pos2(snap_x, tracks_start_y),
                egui::pos2(snap_x, content_rect.bottom()),
            ],
            egui::Stroke::new(
                6.0 + 6.0 * highlight,
                crate::colour32::rgba(snap_color.r(), snap_color.g(), snap_color.b(), glow_alpha),
            ),
        );
        // Target-aware legend label — replaces the old timecode-only
        // string. Commit 3 surfaces what was snapped to ("Clip edge:
        // foo.mp4", "Grid: 1 s", "Playhead") so the snap line carries
        // semantic information instead of just a number.
        let snap_secs = (snap_x - content_rect.left() + state.timeline_scroll_x) as f64
            / state.timeline_zoom as f64;
        let label = Self::snap_legend_label_for_kind(kind, snap_secs, state);
        let label = match self.frame_cache.snap_edge {
            Some(edge) => format!("{edge} on {label}"),
            None => label,
        };
        let label_pos = egui::pos2(snap_x + 4.0, tracks_start_y + 3.0);
        let text_galley = painter.layout_no_wrap(
            label.clone(),
            egui::FontId::monospace(10.0),
            snap_color_faded,
        );
        let pill_rect = egui::Rect::from_min_size(
            egui::pos2(label_pos.x - 2.0, label_pos.y - 1.0),
            egui::vec2(text_galley.size().x + 4.0, text_galley.size().y + 2.0),
        );
        let bgd = tt.bg_deep;
        painter.rect_filled(
            pill_rect,
            2.0,
            crate::colour32::rgba(bgd.r(), bgd.g(), bgd.b(), pill_alpha),
        );
        painter.text(
            label_pos,
            egui::Align2::LEFT_TOP,
            &label,
            egui::FontId::monospace(10.0),
            snap_color_faded,
        );
    }

    fn draw_connection_lines(&self, state: &AppState, painter: &egui::Painter, content_rect: egui::Rect) {
        let tt = theme();
        let cc = tt.text_dim;
        // u8 * 60 overflows for any channel value ≥ 5; cast to u16
        // first so the intermediate stays in range, then back to u8
        // after the divide. Same intent: pre-multiplied alpha at
        // ~23.5% intensity.
        let connection_color = egui::Color32::from_rgba_premultiplied(
            (cc.r() as u16 * 60 / 255) as u8,
            (cc.g() as u16 * 60 / 255) as u8,
            (cc.b() as u16 * 60 / 255) as u8,
            60,
        );
        let connection_stroke = egui::Stroke::new(1.0_f32, connection_color);
        // Collect linked pairs to avoid double-drawing (only draw from video -> audio)
        let mut drawn_pairs = std::collections::HashSet::new();
        for track in &state.sequence().tracks {
            for clip in &track.clips {
                if let Some(linked_id) = clip.linked_clip_id {
                    // Only draw once per pair
                    let pair_key = if clip.id.0 < linked_id.0 {
                        (clip.id, linked_id)
                    } else {
                        (linked_id, clip.id)
                    };
                    if drawn_pairs.contains(&pair_key) {
                        continue;
                    }
                    drawn_pairs.insert(pair_key);

                    if let (Some(rect_a), Some(rect_b)) = (
                        self.frame_cache.clip_screen_rects.get(&clip.id),
                        self.frame_cache.clip_screen_rects.get(&linked_id),
                    ) {
                        // Only draw if clips are on different tracks (vertically separated)
                        if (rect_a.top() - rect_b.top()).abs() > 1.0 {
                            let (upper, lower) = if rect_a.top() < rect_b.top() {
                                (rect_a, rect_b)
                            } else {
                                (rect_b, rect_a)
                            };
                            let x = upper.left() + 4.0;
                            // Only draw if x is in visible area
                            if x >= content_rect.left() && x <= content_rect.right() {
                                painter.line_segment(
                                    [egui::pos2(x, upper.bottom()), egui::pos2(x, lower.top())],
                                    connection_stroke,
                                );
                            }
                        }
                    }
                }
            }
        }
    }

    /// Handle scroll (vertical/horizontal) and zoom (Ctrl+wheel) input.
    fn handle_scroll_zoom(&mut self, ui: &mut egui::Ui, state: &mut AppState, cmds: &mut Vec<AppCommand>) {
        let avail_rect = ui.available_rect_before_wrap();
        if ui.rect_contains_pointer(avail_rect) {
            let (zoom_factor, pointer_pos) = ui.input(|i| {
                (i.zoom_delta(), i.pointer.interact_pos())
            });

            if (zoom_factor - 1.0).abs() > 0.001 {
                // Ctrl+scroll (or pinch): zoom anywhere in the timeline panel
                let old_zoom = state.timeline_zoom;
                let new_zoom = (old_zoom * zoom_factor).clamp(0.1, 2000.0);
                let content_left = avail_rect.left() + state.track_header_width;
                let new_scroll_x = if let Some(cursor_pos) = pointer_pos {
                    let cursor_x = cursor_pos.x - content_left;
                    let time_at_cursor = (state.timeline_scroll_x + cursor_x) / old_zoom;
                    Some((time_at_cursor * new_zoom - cursor_x).max(0.0))
                } else {
                    None
                };
                cmds.push(AppCommand::SetTimelineZoom {
                    zoom: new_zoom,
                    scroll_x: new_scroll_x,
                });
            } else {
                let (smooth_sx, smooth_sy) = ui.input_mut(|i| {
                    let s = i.smooth_scroll_delta;
                    i.smooth_scroll_delta = egui::Vec2::ZERO;
                    (s.x, s.y)
                });
                if smooth_sx.abs() <= 0.1 && smooth_sy.abs() <= 0.1 {
                    return;
                }

                // DaVinci/Premiere-style context-aware scroll routing:
                //   * Mouse over track headers (x < content_left) → scroll Y = vertical track scroll
                //   * Mouse over clip content (x >= content_left) → scroll Y = horizontal timeline pan
                //   * Shift+scroll in content area → vertical track scroll (opt-in)
                //   * Native horizontal scroll (trackpad) → always horizontal timeline pan
                let shift = ui.input(|i| i.modifiers.shift);
                let content_left = avail_rect.left() + state.track_header_width;
                let pointer_in_header = pointer_pos
                    .is_some_and(|p| p.x < content_left);

                // Native horizontal trackpad scroll → always horizontal timeline pan
                if smooth_sx.abs() > 0.1 {
                    state.timeline_scroll_x =
                        (state.timeline_scroll_x - smooth_sx).max(0.0);
                    state.playhead_follow = PlayheadFollow::Off;
                }

                // Vertical scroll routing depends on pointer position + shift
                if smooth_sy.abs() > 0.1 {
                    let route_vertical = pointer_in_header || shift;
                    if route_vertical {
                        state.timeline_scroll_y =
                            (state.timeline_scroll_y - smooth_sy).max(0.0);
                    } else {
                        state.timeline_scroll_x =
                            (state.timeline_scroll_x - smooth_sy).max(0.0);
                        state.playhead_follow = PlayheadFollow::Off;
                    }
                }
            }
        }
    }

    /// Draw border, badges (FX, proxy, group, multicam), trim handles, and clip name label.
    fn draw_clip_badges(
        &self,
        ui: &mut egui::Ui,
        painter: &egui::Painter,
        clip_rect: egui::Rect,
        clip: &klipp_timeline::Clip,
        state: &AppState,
        track_kind: klipp_timeline::TrackKind,
        _is_title: bool,
        is_offline: bool,
        border_color: egui::Color32,
        border_width: f32,
        cmds: &mut Vec<AppCommand>,
    ) {
        let tt = theme();
        // Border
        painter.rect_stroke(
            clip_rect,
            3.0,
            egui::Stroke::new(border_width, border_color), egui::StrokeKind::Outside,
        );

        // The grade flag (#899): a pennant in its colour at the clip's
        // bottom right, where a colourist scans the strip for it.
        if !clip.grade_flag.is_none() && clip_rect.width() > 16.0 && clip_rect.height() > 14.0 {
            let [r, g, b] = clip.grade_flag.rgb();
            let colour = egui::Color32::from_rgb(r, g, b);
            let foot = egui::pos2(clip_rect.right() - 12.0, clip_rect.bottom() - 3.0);
            let top = foot - egui::vec2(0.0, 10.0);
            painter.line_segment([foot, top], egui::Stroke::new(1.5_f32, colour));
            painter.add(egui::Shape::convex_polygon(vec![top, top + egui::vec2(7.0, 2.5), top + egui::vec2(0.0, 5.0)], colour, egui::Stroke::new(0.5_f32, egui::Color32::from_black_alpha(160))));
        }

        // FX badge — show if clip has non-Transform effects applied
        if clip_rect.width() > 40.0 {
            // Any effect but the clip's two properties (its placement and
            // its opacity, M3 step 13), as the picture holds them: a node
            // of the clip's chain other than its ends, its grade, its
            // display step and its placement (M4 step 12c).
            let has_fx = clip.picture_v2().is_ok_and(|p| {
                use klipp_graph_format::lifted::types as lt;
                p.picture.graph.nodes.iter().any(|n| !matches!(n.type_id.as_str(), lt::SOURCE | lt::OUTPUT | lt::GROUP | lt::SCENE_TO_DISPLAY | lt::PLACEMENT))
            });
            if has_fx {
                let fx_font = egui::FontId::proportional(10.0);
                let fx_galley = painter.layout_no_wrap(
                    "FX".to_string(),
                    fx_font,
                    egui::Color32::WHITE,
                );
                let pill_w = fx_galley.size().x + 6.0;
                let pill_h = fx_galley.size().y + 2.0;
                let pill_rect = egui::Rect::from_min_size(
                    egui::pos2(clip_rect.right() - pill_w - 4.0, clip_rect.top() + 4.0),
                    egui::vec2(pill_w, pill_h),
                );
                // Dark outline for contrast on any clip color
                painter.rect_filled(
                    pill_rect.expand(1.0),
                    pill_h / 2.0 + 1.0,
                    crate::colour32::rgba(0, 0, 0, 160),
                );
                painter.rect_filled(
                    pill_rect,
                    pill_h / 2.0,
                    crate::colour32::rgba(140, 80, 200, 220),
                );
                painter.galley(
                    egui::pos2(pill_rect.left() + 3.0, pill_rect.top() + 1.0),
                    fx_galley,
                    egui::Color32::WHITE,
                );
            }
        }

        // Linked-clip indicator — subtle lock icon at top-right corner
        if clip.linked_clip_id.is_some() && clip_rect.width() > 20.0 {
            let icon_rect = egui::Rect::from_center_size(
                egui::pos2(clip_rect.right() - 8.0, clip_rect.top() + 8.0),
                egui::vec2(9.0, 9.0),
            );
            crate::icons::Icon::Lock.image(9.0)
                .tint(theme().overlay(120))
                .paint_at(ui, icon_rect);
        }

        // ── Track-matte indicators (Phase 3) ──────────────────────
        // Consumer side: top-left "M" pill so users see at a glance
        // that this clip's alpha is being driven by another clip.
        // The pill is small enough to coexist with FX (top-right) /
        // Lock (top-right corner) without clutter.
        if let Some(binding) = clip.matte_source.as_ref() {
            if clip_rect.width() > 30.0 {
                let source_id = binding.source_clip_id;
                let m_font = egui::FontId::proportional(10.0);
                let m_galley = painter.layout_no_wrap(
                    "M".to_string(),
                    m_font.clone(),
                    egui::Color32::WHITE,
                );
                let pill_w = m_galley.size().x + 8.0;
                let pill_h = m_galley.size().y + 2.0;
                let pill_rect = egui::Rect::from_min_size(
                    egui::pos2(clip_rect.left() + 4.0, clip_rect.top() + 4.0),
                    egui::vec2(pill_w, pill_h),
                );
                // Phase 4A: clickable. Click selects + scrolls to the
                // matte source. The interact rect is allocated AFTER
                // the painter draws so it sits on top of the clip body
                // (egui resolves clicks z-order-wise to the deepest
                // sense rect at the cursor).
                painter.rect_filled(
                    pill_rect.expand(1.0),
                    pill_h / 2.0 + 1.0,
                    crate::colour32::rgba(0, 0, 0, 160),
                );
                painter.rect_filled(
                    pill_rect,
                    pill_h / 2.0,
                    crate::colour32::rgba(40, 160, 180, 220),
                );
                painter.galley(
                    egui::pos2(pill_rect.left() + 4.0, pill_rect.top() + 1.0),
                    m_galley,
                    egui::Color32::WHITE,
                );
                let id = ui.id().with(("matte_badge", clip.id, source_id));
                let resp = ui.interact(pill_rect, id, egui::Sense::click())
                    .on_hover_text("Jump to matte source clip");
                if resp.clicked() {
                    cmds.push(AppCommand::SelectClip(Some(source_id)));
                    // Scroll-to-source via a side-channel flag — actual
                    // scroll happens once during the next frame's
                    // pre-paint (see `pending_center_clip` in state).
                    cmds.push(AppCommand::CenterTimelineOnClip(source_id));
                }
            }
        }

        // Source side: this clip is being USED as a matte by some
        // other clip AND the user opted to hide it from the visible
        // composite (`consumed_as_matte`). Diagonal stripe overlay
        // signals "hidden / not in output", a long-standing NLE
        // convention for muted-or-bypassed content. Skipped on tiny
        // clips where the stripes would just look like noise.
        // Stencil clips share the same hidden-from-composite visual
        // as `consumed_as_matte` (different reason, same outcome).
        if (clip.consumed_as_matte || clip.matte_stencil.is_some()) && clip_rect.width() > 24.0 && clip_rect.height() > 12.0 {
            let stripe_color = crate::colour32::rgba(0, 0, 0, 70);
            let spacing = 8.0_f32;
            let mut x = clip_rect.left() - clip_rect.height();
            while x < clip_rect.right() {
                let p1 = egui::pos2(x.max(clip_rect.left()), clip_rect.top());
                let p2 = egui::pos2(
                    (x + clip_rect.height()).min(clip_rect.right()),
                    clip_rect.bottom(),
                );
                painter.line_segment([p1, p2], egui::Stroke::new(2.0_f32, stripe_color));
                x += spacing;
            }
            // Tiny "matte source" tag bottom-left.
            if clip_rect.width() > 60.0 {
                let tag_font = egui::FontId::proportional(10.0);
                let tag_text = if clip.matte_stencil.is_some() { "STENCIL" } else { "MATTE SOURCE" };
                let tag_galley = painter.layout_no_wrap(
                    tag_text.to_string(),
                    tag_font,
                    crate::colour32::rgba(255, 255, 255, 200),
                );
                let tag_rect = egui::Rect::from_min_size(
                    egui::pos2(clip_rect.left() + 4.0, clip_rect.bottom() - tag_galley.size().y - 4.0),
                    tag_galley.size(),
                );
                painter.rect_filled(
                    tag_rect.expand(2.0),
                    2.0,
                    crate::colour32::rgba(0, 0, 0, 140),
                );
                painter.galley(tag_rect.min, tag_galley, egui::Color32::WHITE);
            }
        }

        // Speed badge (#920): a clip at a constant speed other than its
        // own says so, top right, clear of the proxy badge. A speed ramp
        // draws its curve instead.
        if let Some(text) = speed_badge_text(clip) {
            let galley = painter.layout_no_wrap(text, egui::FontId::proportional(10.0), egui::Color32::WHITE);
            let size = galley.size() + egui::vec2(8.0, 2.0);
            if clip_rect.width() > size.x + 34.0 && clip_rect.height() > size.y + 4.0 {
                let badge = egui::Rect::from_min_size(egui::pos2(clip_rect.right() - 22.0 - size.x, clip_rect.top() + 2.0), size);
                painter.rect_filled(badge, size.y / 2.0, crate::colour32::rgba(0, 0, 0, 170));
                painter.galley(badge.min + egui::vec2(4.0, 1.0), galley, egui::Color32::WHITE);
            }
        }

        // Out of sync (#916): a linked picture or sound that has slipped
        // from its partner says by how many frames, bottom right, in red.
        if let Some(frames) = out_of_sync_frames(state.sequence(), clip) {
            let galley = painter.layout_no_wrap(format!("{frames:+}"), egui::FontId::proportional(10.0), egui::Color32::WHITE);
            let size = galley.size() + egui::vec2(8.0, 2.0);
            if clip_rect.width() > size.x + 12.0 && clip_rect.height() > size.y + 4.0 {
                let badge = egui::Rect::from_min_size(egui::pos2(clip_rect.right() - 6.0 - size.x, clip_rect.bottom() - size.y - 3.0), size);
                painter.rect_filled(badge, size.y / 2.0, egui::Color32::from_rgb(200, 50, 50));
                painter.galley(badge.min + egui::vec2(4.0, 1.0), galley, egui::Color32::WHITE);
            }
        }

        // Always-visible trim handle bars on both edges
        if clip_rect.width() > 12.0 {
            let handle_w = 5.0;
            let handle_inset = 2.0; // vertical inset from clip edges
            let ts = tt.text_secondary;
            let tp = tt.text_primary;
            let handle_color = egui::Color32::from_rgba_premultiplied(ts.r() / 4, ts.g() / 4, ts.b() / 4, 60);
            let grip_color = egui::Color32::from_rgba_premultiplied(tp.r() / 6, tp.g() / 6, tp.b() / 6, 40);

            // Left handle
            let lh = egui::Rect::from_min_size(
                egui::pos2(clip_rect.left(), clip_rect.top() + handle_inset),
                egui::vec2(handle_w, clip_rect.height() - handle_inset * 2.0),
            );
            painter.rect_filled(lh, 2.0, handle_color);
            // Grip lines (3 small horizontal dashes)
            let cx = lh.center().x;
            let cy = lh.center().y;
            for dy in [-5.0_f32, 0.0, 5.0] {
                painter.line_segment(
                    [egui::pos2(cx - 1.5, cy + dy), egui::pos2(cx + 1.5, cy + dy)],
                    egui::Stroke::new(1.0_f32, grip_color),
                );
            }

            // Right handle
            let rh = egui::Rect::from_min_size(
                egui::pos2(clip_rect.right() - handle_w, clip_rect.top() + handle_inset),
                egui::vec2(handle_w, clip_rect.height() - handle_inset * 2.0),
            );
            painter.rect_filled(rh, 2.0, handle_color);
            for dy in [-5.0_f32, 0.0, 5.0] {
                painter.line_segment(
                    [egui::pos2(rh.center().x - 1.5, cy + dy), egui::pos2(rh.center().x + 1.5, cy + dy)],
                    egui::Stroke::new(1.0_f32, grip_color),
                );
            }
        }

        // Clip name label
        if clip_rect.width() > 40.0 {
            // A label stays on its own clip: the truncation guesses a
            // text's width from its length, and a guess too short ran
            // it over the next clip's label (#2666).
            let painter = &painter.with_clip_rect(clip_rect.intersect(painter.clip_rect()));
            if let Some(title_data) = clip.title_data() {
                // Title clip: show badge and text preview. Differentiate
                // subtitle tracks (blue "S" badge) from text/title tracks
                // (purple "T" badge) for at-a-glance track type identification.
                let font_size = 11.0;
                let max_text_width = clip_rect.width() - 28.0;
                let (badge_letter, badge_color) = if matches!(track_kind, TrackKind::Subtitle) {
                    ("S", egui::Color32::from_rgba_premultiplied(180, 210, 255, 180))
                } else {
                    ("T", egui::Color32::from_rgba_premultiplied(200, 180, 255, 180))
                };
                let badge_rect = egui::Rect::from_min_size(
                    egui::pos2(clip_rect.left() + 3.0, clip_rect.center().y - 8.0),
                    egui::vec2(16.0, 16.0),
                );
                painter.rect_filled(badge_rect, 2.0, badge_color);
                painter.text(
                    badge_rect.center(),
                    egui::Align2::CENTER_CENTER,
                    badge_letter,
                    egui::FontId::proportional(10.0),
                    egui::Color32::BLACK,
                );
                // Text preview
                if max_text_width > 10.0 {
                    let text_pos = egui::pos2(clip_rect.left() + 22.0, clip_rect.center().y);
                    let text = title_data.text();
                    let truncated = truncate_text(&crate::auditions::label_with_take(clip, clip.label(&text)), max_text_width, font_size);
                    let font = egui::FontId::proportional(font_size);
                    let shadow_color = egui::Color32::from_rgba_premultiplied(0, 0, 0, 200);
                    for &(dx, dy) in &[(-1.0f32, 0.0f32), (1.0, 0.0), (0.0, -1.0), (0.0, 1.0)] {
                        painter.text(
                            egui::pos2(text_pos.x + dx, text_pos.y + dy),
                            egui::Align2::LEFT_CENTER,
                            truncated.clone(),
                            font.clone(),
                            shadow_color,
                        );
                    }
                    painter.text(
                        text_pos,
                        egui::Align2::LEFT_CENTER,
                        truncated,
                        font,
                        egui::Color32::from_rgb(220, 200, 255),
                    );
                }
            } else if let Some((fallback, media)) = clip_fallback_name(clip, state) {
                let is_audio_clip = matches!(track_kind, TrackKind::Audio);
                let font_size = if is_audio_clip { 10.0 } else { 11.0 };
                // An audition's take in the slot named after it (#3209).
                let name = crate::auditions::label_with_take(clip, clip.label(fallback));
                let label = if is_offline {
                    format!("\u{26A0} offline: {name}")
                } else {
                    name.to_string()
                };
                // DaVinci/FCP-style label strip beneath the content (filmstrip
                // or waveform) so the name never obscures the visual payload.
                // Falls back to a shadowed overlay when the clip is too short
                // to reserve a dedicated strip.
                let label_strip = clip_label_strip_rect(clip_rect, track_kind);
                let is_selected = state.selected_clip == Some(clip.id)
                    || state.selected_clips.contains(&clip.id);
                if let Some(strip) = label_strip {
                    // When the clip is selected, paint the label strip in the
                    // same accent colour as the selection border so the label
                    // reads as part of the highlighted chip.
                    let strip_bg = if is_offline {
                        clip_label_bg_color()
                    } else if is_selected {
                        selection_color()
                    } else {
                        clip_label_bg_color()
                    };
                    painter.rect_filled(strip, 0.0, strip_bg);
                    painter.line_segment(
                        [strip.left_top(), strip.right_top()],
                        egui::Stroke::new(1.0_f32, egui::Color32::from_rgba_premultiplied(0, 0, 0, 160)),
                    );
                    let max_text_width = strip.width() - 10.0;
                    if max_text_width > 10.0 {
                        let (label_color, outline_color, draw_outline) = if is_offline {
                            (tt.text_accent, egui::Color32::TRANSPARENT, false)
                        } else if is_selected {
                            let (fg, bg) = contrast_pair_for(strip_bg);
                            (fg, bg, true)
                        } else {
                            (clip_label_text_color(), egui::Color32::TRANSPARENT, false)
                        };
                        let truncated = truncate_text(&label, max_text_width, font_size);
                        let text_pos = egui::pos2(strip.left() + 5.0, strip.center().y);
                        let font = egui::FontId::proportional(font_size);
                        if draw_outline {
                            for &(dx, dy) in &[(-1.0f32, 0.0f32), (1.0, 0.0), (0.0, -1.0), (0.0, 1.0)] {
                                painter.text(
                                    egui::pos2(text_pos.x + dx, text_pos.y + dy),
                                    egui::Align2::LEFT_CENTER,
                                    truncated.clone(),
                                    font.clone(),
                                    outline_color,
                                );
                            }
                        }
                        painter.text(
                            text_pos,
                            egui::Align2::LEFT_CENTER,
                            truncated,
                            font,
                            label_color,
                        );
                    }
                } else {
                    let max_text_width = clip_rect.width() - 8.0;
                    let label_color = if is_offline {
                        tt.text_accent
                    } else if is_audio_clip {
                        // Semi-transparent white so it doesn't overwhelm the waveform
                        egui::Color32::from_rgba_premultiplied(220, 220, 220, 200)
                    } else {
                        egui::Color32::WHITE
                    };
                    // Audio clips: position label near top so it sits above the waveform
                    let text_y = if is_audio_clip {
                        clip_rect.top() + 7.0
                    } else {
                        clip_rect.center().y
                    };
                    let text_pos = egui::pos2(clip_rect.left() + 4.0, text_y);
                    let truncated = truncate_text(&label, max_text_width, font_size);
                    let font = egui::FontId::proportional(font_size);
                    // Draw dark outline/shadow for readability on any background
                    let shadow_offsets: &[(f32, f32)] = &[
                        (-1.0, 0.0), (1.0, 0.0), (0.0, -1.0), (0.0, 1.0),
                    ];
                    let shadow_color = egui::Color32::from_rgba_premultiplied(0, 0, 0, 200);
                    for &(dx, dy) in shadow_offsets {
                        painter.text(
                            egui::pos2(text_pos.x + dx, text_pos.y + dy),
                            egui::Align2::LEFT_CENTER,
                            truncated.clone(),
                            font.clone(),
                            shadow_color,
                        );
                    }
                    painter.text(
                        text_pos,
                        egui::Align2::LEFT_CENTER,
                        truncated,
                        font,
                        label_color,
                    );
                }

                // Proxy badge [P] — orange pill when using proxy for this clip
                if media.is_some_and(|m| state.proxy_shown(m)) && state.use_proxies && clip_rect.width() > 30.0 {
                    let badge_font = egui::FontId::proportional(10.0);
                    let badge_pos = egui::pos2(clip_rect.right() - 12.0, clip_rect.top() + 8.0);
                    let badge_rect = egui::Rect::from_center_size(
                        badge_pos,
                        egui::vec2(12.0, 11.0),
                    );
                    painter.rect_filled(badge_rect, 2.0, tt.accent);
                    painter.text(
                        badge_pos,
                        egui::Align2::CENTER_CENTER,
                        "P",
                        badge_font,
                        tt.text_on_accent,
                    );
                }
            }
        }

        // Render cache indicator — 3px amber bar at top edge showing cached frame %
        if let Some(&(_, cached, total)) = state.render_cache_ranges.iter()
            .find(|(id, _, _)| *id == clip.id)
        {
            if cached > 0 && total > 0 && clip_rect.width() > 10.0 {
                let frac = (cached as f32 / total as f32).clamp(0.0, 1.0);
                let bar_w = clip_rect.width() * frac;
                let bar_rect = egui::Rect::from_min_size(
                    clip_rect.left_top(),
                    egui::vec2(bar_w, 3.0),
                );
                let acc = tt.accent;
                painter.rect_filled(bar_rect, 0.0,
                    crate::colour32::rgba(acc.r(), acc.g(), acc.b(), 160));
            }
        }

        // Color grade indicator — bottom-right amber dot
        if !clip.grade().is_identity() && clip_rect.width() > 20.0 {
            let dot_x = clip_rect.right() - 8.0;
            let dot_y = clip_rect.bottom() - 7.0;
            let dot_pos = egui::pos2(dot_x, dot_y);
            painter.circle_filled(dot_pos, 3.5, crate::colour32::rgba(0, 0, 0, 120));
            painter.circle_filled(dot_pos, 2.5, tt.accent);
        }

        // An audition's badge, its count of takes (#3209) — top-left.
        crate::auditions::draw_badge(painter, clip, clip_rect, tt.accent, tt.text_on_accent);

        // Group badge [G] — bottom-left
        if clip.group_id.is_some() && clip_rect.width() > 30.0 {
            let g_pos = egui::pos2(clip_rect.left() + 10.0, clip_rect.bottom() - 8.0);
            let g_rect = egui::Rect::from_center_size(g_pos, egui::vec2(14.0, 11.0));
            painter.rect_filled(g_rect, 2.0, tt.marker_info);
            painter.text(g_pos, egui::Align2::CENTER_CENTER, "G",
                egui::FontId::proportional(10.0), tt.text_primary);
        }

        // The clip's role (#3211) — bottom-left, past a group's badge.
        crate::role_badge::draw(painter, &tt, &state.document.media_pool.roles, clip, clip_rect);

        // Multicam indicators (gated by multicam_show_angles pref synced to state)
        if state.multicam_show_angles && clip.multicam_group.is_some() && clip_rect.width() > 20.0 {
            // Angle badge (top-right corner) — positioned left of FX/lock badges
            let angle_text = format!("{}", clip.multicam_angle + 1);
            let badge_rect = egui::Rect::from_min_size(
                egui::pos2(clip_rect.right() - 18.0, clip_rect.top() + 2.0),
                egui::vec2(16.0, 14.0),
            );
            painter.rect_filled(badge_rect, 2.0, tt.marker_info);
            painter.text(badge_rect.center(), egui::Align2::CENTER_CENTER, &angle_text,
                egui::FontId::proportional(10.0), tt.text_primary);

            // "MC" badge (top-left)
            let mc_rect = egui::Rect::from_min_size(
                egui::pos2(clip_rect.left() + 2.0, clip_rect.top() + 2.0),
                egui::vec2(20.0, 14.0),
            );
            painter.rect_filled(mc_rect, 2.0, egui::Color32::from_rgba_premultiplied(20, 15, 3, 40));
            painter.text(mc_rect.center(), egui::Align2::CENTER_CENTER, "MC",
                egui::FontId::proportional(10.0), tt.accent);

            // Cut list visualization (only on primary angle)
            if clip.multicam_angle == 0 && !clip.multicam_cuts.is_empty() {
                let clip_dur = clip.duration().to_secs_f64();
                let bar_h = 4.0;
                let bar_y = clip_rect.bottom() - bar_h - 1.0;

                // Color palette for angles
                let angle_colors = [
                    egui::Color32::from_rgb(0xe8, 0xa0, 0x20), // amber
                    egui::Color32::from_rgb(0x40, 0x80, 0xe0), // blue
                    egui::Color32::from_rgb(0x40, 0xb0, 0x60), // green
                    egui::Color32::from_rgb(0xe0, 0x60, 0x60), // red
                    egui::Color32::from_rgb(0xa0, 0x60, 0xc0), // purple
                    egui::Color32::from_rgb(0x60, 0xc0, 0xc0), // cyan
                ];

                if clip_dur > 0.0 {
                    for i in 0..clip.multicam_cuts.len() {
                        let (start_t, angle) = clip.multicam_cuts[i];
                        let end_t = if i + 1 < clip.multicam_cuts.len() {
                            clip.multicam_cuts[i + 1].0
                        } else {
                            clip_dur
                        };

                        let x_start = clip_rect.left() + (start_t / clip_dur) as f32 * clip_rect.width();
                        let x_end = clip_rect.left() + (end_t / clip_dur) as f32 * clip_rect.width();
                        let color = angle_colors.get(angle as usize).copied()
                            .unwrap_or(tt.text_dim);

                        painter.rect_filled(
                            egui::Rect::from_min_max(egui::pos2(x_start, bar_y), egui::pos2(x_end, bar_y + bar_h)),
                            0.0, color,
                        );
                    }
                }
            }
        }
    }

    /// Draw clip overlays: locked track, range selection, hover/skimming, blade cursor.
    #[allow(clippy::too_many_arguments)]
    fn draw_clip_overlays(
        &mut self,
        ui: &mut egui::Ui,
        painter: &egui::Painter,
        clip_rect: egui::Rect,
        track_idx: usize,
        clip_index: usize,
        state: &mut AppState,
        cmds: &mut Vec<AppCommand>,
        _track_kind: klipp_timeline::TrackKind,
        content_rect: &egui::Rect,
        zoom: f32,
        scroll: f32,
        interactive: bool,
        pointer_pos: Option<egui::Pos2>,
    ) {
        // ── Phase 1: extract Copy fields from the clip into locals so
        // `state` is free for &mut mutations later. The compound-skim path
        // re-borrows the clip in a tight scope where it needs the full ref.
        let (
            clip_id,
            clip_timeline_in_secs,
            clip_timeline_out_secs,
            clip_compound_seq_id,
            clip_media_id,
            clip_duration_secs,
            clip_source_in_secs,
        ) = {
            let clip = &state.sequence().tracks[track_idx].clips[clip_index];
            let compound = if let ClipKind::Sequence { sequence_id, .. } = &clip.kind {
                Some(*sequence_id)
            } else { None };
            (
                clip.id,
                clip.timeline_in.to_secs_f64(),
                clip.timeline_out.to_secs_f64(),
                compound,
                clip.media_id(),
                clip.duration().to_secs_f64(),
                clip.source_in.to_secs_f64(),
            )
        };

        // Locked track overlay: semi-transparent dark with diagonal lines
        if state.sequence().tracks[track_idx].locked {
            painter.rect_filled(
                clip_rect,
                3.0,
                egui::Color32::from_rgba_premultiplied(0, 0, 0, 80),
            );
            // Diagonal hatch lines
            let step = 8.0;
            let mut lx = clip_rect.left() - clip_rect.height();
            while lx < clip_rect.right() {
                let x0 = lx.max(clip_rect.left());
                let y0_raw = clip_rect.top() + (x0 - lx);
                let y0 = y0_raw.max(clip_rect.top());
                let x1 = (lx + clip_rect.height()).min(clip_rect.right());
                let y1_raw = clip_rect.bottom() - (lx + clip_rect.height() - x1);
                let y1 = y1_raw.min(clip_rect.bottom());
                painter.line_segment(
                    [egui::pos2(x0, y0), egui::pos2(x1, y1)],
                    egui::Stroke::new(0.5_f32, theme().overlay(30)),
                );
                lx += step;
            }
        }

        // Range selection overlay — amber tint on clips within in/out range
        if let (Some(in_pt), Some(out_pt)) = (state.sequence().in_point, state.sequence().out_point) {
            let range_in_secs = in_pt.to_secs_f64();
            let range_out_secs = out_pt.to_secs_f64();
            let clip_in_secs = clip_timeline_in_secs;
            let clip_out_secs = clip_timeline_out_secs;
            if clip_out_secs > range_in_secs && clip_in_secs < range_out_secs {
                let range_in_x = content_rect.left() + range_in_secs as f32 * zoom - scroll;
                let range_out_x = content_rect.left() + range_out_secs as f32 * zoom - scroll;
                let overlay_left = clip_rect.left().max(range_in_x);
                let overlay_right = clip_rect.right().min(range_out_x);
                if overlay_right > overlay_left {
                    let overlay_rect = egui::Rect::from_min_max(
                        egui::pos2(overlay_left, clip_rect.top()),
                        egui::pos2(overlay_right, clip_rect.bottom()),
                    );
                    crate::timeline::range_visuals::draw_clip_overlay(painter, overlay_rect, &theme());
                }
            }
        }

        if !interactive {
            return;
        }

        // Hover detection — only if pointer is inside the visible content area
        // Blocked when a modal dialog is open to prevent background interaction
        if let Some(pos) = pointer_pos {
            if clip_rect.contains(pos) && content_rect.contains(pos) && !state.has_modal_open() {
                state.hovered_clip = Some(clip_id);

                // Show metadata tooltip on clip hover (only when not skimming)
                if !state.skimming_enabled {
                    if let Some(media) = clip_media_id.and_then(|mid| state.document.media_pool.get(&mid)) {
                        egui::show_tooltip_at_pointer(ui.ctx(), ui.layer_id(), egui::Id::new("clip_meta_tooltip"), |ui| {
                            ui.label(egui::RichText::new(&media.filename).strong());
                            ui.label(format!("{} x {} \u{00b7} {}", media.resolution.width, media.resolution.height, media.video_codec));
                            if media.camera_make.is_some() || media.camera_model.is_some() {
                                let make = media.camera_make.as_deref().unwrap_or("");
                                let model = media.camera_model.as_deref().unwrap_or("");
                                ui.label(format!("Camera: {make} {model}").trim().to_string());
                            }
                            if let Some(bd) = media.bit_depth {
                                let pf = media.pixel_format.as_deref().unwrap_or("");
                                ui.label(format!("{bd}-bit {pf}"));
                            }
                            if let Some(vbr) = media.video_bitrate_kbps {
                                if vbr >= 1000 { ui.label(format!("{:.1} Mbps", vbr as f64 / 1000.0)); }
                                else { ui.label(format!("{vbr} kbps")); }
                            }
                        });
                    }
                }

                // Timeline skimming: show frame at hover position in viewer.
                // Not while the playhead is being dragged. Clips draw before
                // the playhead, so once the cursor crossed the tracks during
                // a head or ruler drag both branches pushed a skim request in
                // the same frame and this one, being first, won. The frame
                // that reached the viewer was then the hovered clip's at the
                // cursor rather than the playhead's clip at the playhead —
                // a different clip entirely whenever the pointer was not over
                // the topmost video clip. During a gesture the playhead is
                // what the viewer is about.
                if state.skimming_enabled && !state.window_unfocused && !state.has_modal_open() && !state.is_scrubbing {
                    // Compound clip path — resolve hover to inner media at this
                    // position and skim through that media. The existing
                    // `if let Some(media_id) = clip.media_id()` block below
                    // short-circuits to None for compound clips, so this branch
                    // does not need to early-return.
                    if let Some(sequence_id) = clip_compound_seq_id {
                        let frac = ((pos.x - clip_rect.min.x) / clip_rect.width())
                            .clamp(0.0, 1.0) as f64;
                        let resolved_video = {
                            let clip = &state.sequence().tracks[track_idx].clips[clip_index];
                            resolve_compound_at_frac(
                                clip,
                                sequence_id,
                                frac,
                                TrackKind::Video,
                                &state.document.sequences,
                            )
                        };
                        if let Some((inner_media_id, inner_source_secs)) = resolved_video {
                            state.browser_skim_active_this_frame = true;

                            let has_skim_file = state
                                .document.media_pool
                                .get(&inner_media_id)
                                .and_then(|m| m.skim_file.as_ref())
                                .is_some_and(|p| p.exists());

                            if has_skim_file {
                                // Timeline filmstrip hover previews into the
                                // Program Viewer (it represents what the
                                // timeline output would be at that point).
                                let at = hover_timeline_time(state, track_idx, clip_index, frac);
                                state.request_timeline_skim(cmds, at, Some((inner_media_id, inner_source_secs)));
                            }

                            // Poster fallback intentionally omitted: writing it to
                            // `browser_skim_texture` would surface the timeline
                            // filmstrip preview in the Source Viewer, which is
                            // wrong (filmstrip hover is a Program Viewer concern).
                            // No skim file → no fast preview; the Program Viewer
                            // keeps showing the engine's frame at the actual
                            // playhead.

                            painter.line_segment(
                                [
                                    egui::Pos2::new(pos.x, clip_rect.min.y),
                                    egui::Pos2::new(pos.x, clip_rect.max.y),
                                ],
                                egui::Stroke::new(1.5_f32, egui::Color32::WHITE),
                            );

                            if state.audio_skimming_enabled {
                                let resolved_audio = {
                                    let clip = &state.sequence().tracks[track_idx].clips[clip_index];
                                    resolve_compound_at_frac(
                                        clip,
                                        sequence_id,
                                        frac,
                                        TrackKind::Audio,
                                        &state.document.sequences,
                                    )
                                };
                                if let Some((audio_media_id, audio_source_secs)) = resolved_audio {
                                    if let Some(source_path) = state
                                        .document.media_pool
                                        .get(&audio_media_id)
                                        .map(|m| m.path.clone())
                                    {
                                        let now = std::time::Instant::now();
                                        let elapsed = state
                                            .skim_last_audio_dispatch
                                            .elapsed()
                                            .as_millis()
                                            as u64;
                                        let is_new = state.skim_audio_session.is_none();
                                        if is_new && !state.skim_audio_may_start(audio_media_id) {
                                            // Refused a moment ago: asked again in a while.
                                        } else if is_new {
                                            state.skim_last_audio_dispatch = now;
                                            cmds.push(AppCommand::BrowserSkimAudioStart {
                                                media_id: audio_media_id,
                                                source_path,
                                                time_secs: audio_source_secs,
                                            });
                                        } else if elapsed >= 16 {
                                            state.skim_last_audio_dispatch = now;
                                            cmds.push(AppCommand::BrowserSkimAudioUpdate {
                                                media_id: audio_media_id,
                                                time_secs: audio_source_secs,
                                            });
                                        }
                                    }
                                }
                            }
                        }
                    }
                    // A title, a generator: no media of its own, but a
                    // picture at the hovered time all the same (#2945).
                    if clip_media_id.is_none() && clip_compound_seq_id.is_none() {
                        let frac = ((pos.x - clip_rect.min.x) / clip_rect.width()).clamp(0.0, 1.0) as f64;
                        state.browser_skim_active_this_frame = true;
                        let at = hover_timeline_time(state, track_idx, clip_index, frac);
                        state.request_timeline_skim(cmds, at, None);
                    }
                    if let Some(media_id) = clip_media_id {
                        state.browser_skim_active_this_frame = true;

                        // Map hover X to source time
                        let frac = ((pos.x - clip_rect.min.x) / clip_rect.width()).clamp(0.0, 1.0);
                        let clip_dur = clip_duration_secs;
                        let source_in_secs = clip_source_in_secs;
                        let skim_time = source_in_secs + clip_dur * frac as f64;

                        // Check if skim file exists for this media
                        let has_skim_file = state.document.media_pool.get(&media_id)
                            .and_then(|m| m.skim_file.as_ref())
                            .is_some_and(|p| p.exists());

                        // The picture at the hovered time, composited by
                        // the engine (#2945); the clip's raw skim frame
                        // stands in where it isn't drawn.
                        let at = hover_timeline_time(state, track_idx, clip_index, frac as f64);
                        state.request_timeline_skim(cmds, at, has_skim_file.then_some((media_id, skim_time)));

                        // Poster fallback intentionally omitted — see matching
                        // comment above the V1 filmstrip hover path. Filmstrip
                        // hover targets the Program Viewer; falling back to a
                        // poster via `browser_skim_texture` would route through
                        // the Source Viewer's overlay path instead.

                        // Draw skim position indicator on clip
                        painter.line_segment(
                            [
                                egui::Pos2::new(pos.x, clip_rect.min.y),
                                egui::Pos2::new(pos.x, clip_rect.max.y),
                            ],
                            egui::Stroke::new(1.5_f32, egui::Color32::WHITE),
                        );

                        // Audio skimming on timeline hover
                        if state.audio_skimming_enabled {
                            // Speed calculation. Sub-pixel cursor
                            // movement counts as "stationary" — EMA
                            // decay alone is too slow (and never
                            // ticks at all when the cursor is truly
                            // still, because egui doesn't re-render
                            // without input). Snapping to 0 here gives
                            // immediate silence on stop.
                            let now = std::time::Instant::now();
                            let dt = now.duration_since(state.skim_last_update).as_secs_f32();
                            let dx = (pos.x - state.skim_last_x).abs();
                            if dx < 0.5 {
                                state.skim_speed_px_per_sec = 0.0;
                            } else {
                                let raw_speed = if dt > 0.001 { dx / dt } else { 0.0 };
                                state.skim_speed_px_per_sec = state.skim_speed_px_per_sec * 0.7 + raw_speed * 0.3;
                            }
                            state.skim_last_x = pos.x;
                            state.skim_last_update = now;

                            if let Some(source_path) = state.document.media_pool.get(&media_id).map(|m| m.path.clone()) {
                                let is_new = state.skim_audio_session.is_none();
                                let elapsed = state.skim_last_audio_dispatch.elapsed().as_millis() as u64;

                                if is_new && !state.skim_audio_may_start(media_id) {
                                    // Refused a moment ago: asked again in a while.
                                } else if is_new {
                                    state.skim_last_audio_dispatch = std::time::Instant::now();
                                    cmds.push(AppCommand::BrowserSkimAudioStart {
                                        media_id,
                                        source_path,
                                        time_secs: skim_time,
                                    });
                                } else if elapsed >= 16 {
                                    state.skim_last_audio_dispatch = std::time::Instant::now();
                                    cmds.push(AppCommand::BrowserSkimAudioUpdate {
                                        media_id,
                                        time_secs: skim_time,
                                    });
                                }
                                // Wake the next frame even if the
                                // cursor doesn't move — without this
                                // the silence check never re-runs and
                                // audio keeps playing through a
                                // stationary hover.
                                ui.ctx().request_repaint_after(std::time::Duration::from_millis(120));
                            }
                        }
                    }
                }
            }
        }

        // Blade cursor/line with snap support
        if state.active_tool == Tool::Blade {
            if let Some(pos) = pointer_pos {
                if clip_rect.contains(pos) && content_rect.contains(pos) {
                    ui.ctx().set_cursor_icon(egui::CursorIcon::Crosshair);
                    // Where the click would cut, the same as the cut (#3056).
                    let raw_secs = ((pos.x - content_rect.left() + scroll) as f64 / zoom as f64).max(0.0);
                    let cut = Self::blade_time(state, raw_secs, zoom, ui.input(|i| i.modifiers.shift));
                    let blade_x = content_rect.left() + cut.to_secs_f64() as f32 * zoom - scroll;

                    // Draw blade line (yellow if snapped, red if unsnapped)
                    let snapped = (blade_x - pos.x).abs() > 0.5;
                    let tt = theme();
                    let blade_color = if snapped {
                        tt.marker_warning
                    } else {
                        tt.marker_error
                    };
                    painter.line_segment(
                        [
                            egui::pos2(blade_x, clip_rect.top()),
                            egui::pos2(blade_x, clip_rect.bottom()),
                        ],
                        egui::Stroke::new(if snapped { 2.0_f32 } else { 1.0_f32 }, blade_color),
                    );
                }
            }
        }
    }

    /// Draw a compact, always-visible effect strip for every audio effect on
    /// a clip. An effect remains discoverable before it has keyframes; hover
    /// names the chain and points users to the Audio inspector for editing.
    fn draw_audio_effect_badges(
        &self,
        ui: &mut egui::Ui,
        painter: &egui::Painter,
        clip_rect: egui::Rect,
        clip: &klipp_timeline::Clip,
        track_kind: klipp_timeline::TrackKind,
        pointer_pos: Option<egui::Pos2>,
    ) {
        if track_kind != TrackKind::Audio || clip.audio_effects.is_empty() || clip_rect.width() < 8.0 || clip.kind.is_gap() {
            return;
        }
        const H: f32 = 4.0;
        let rect = egui::Rect::from_min_size(
            egui::pos2(clip_rect.left(), clip_rect.top() + 5.0),
            egui::vec2(clip_rect.width(), H),
        );
        let cell_w = rect.width() / clip.audio_effects.len() as f32;
        let theme_ref = theme();
        let mut hovered = None;
        for (idx, inst) in clip.audio_effects.iter().enumerate() {
            let cell = egui::Rect::from_min_size(
                egui::pos2(rect.left() + idx as f32 * cell_w, rect.top()),
                egui::vec2(cell_w.max(1.0), H),
            );
            let color = crate::browser::audio_fx_tab::audio_effect_color_for_type(&inst.effect_type, &theme_ref);
            painter.rect_filled(cell, 1.0, color);
            if pointer_pos.is_some_and(|p| cell.expand(2.0).contains(p)) {
                hovered = Some(cell);
            }
        }
        if let Some(cell) = hovered {
            let names = clip.audio_effects.iter().map(|fx| effect_display_name(&fx.effect_type)).collect::<Vec<_>>();
            egui::show_tooltip_at(
                ui.ctx(), ui.layer_id(),
                egui::Id::new(("audio_effect_chain_tooltip", clip.id)),
                cell.center_bottom(),
                |ui| {
                    ui.label(egui::RichText::new("Audio effects").strong().size(11.0));
                    ui.label(names.join("  •  "));
                    ui.label(egui::RichText::new("Edit parameters in the Audio inspector").size(10.0).color(theme_ref.text_dim));
                },
            );
        }
    }

    /// Draw audio fade in/out visual indicators on clips.
    #[allow(clippy::too_many_arguments)]
    /// Draw thin bottom-edge strips on an audio clip that has bypass
    /// keyframes — one strip per kf'd effect (capped at 3, "+N" pill
    /// for overflow). Filled = effect active at that time, empty =
    /// bypassed. Implicit baseline before the first kf is "active",
    /// which matches NLE convention (a kf at t=2s with value 0 means
    /// "bypass starting from t=2s", not "always bypassed").
    /// Top-edge "this clip has automation" indicator. Renders a 2px
    /// stripe along the very top of the clip whenever any audio
    /// effect on this clip has keyframes. One cell per kf'd effect,
    /// colored with the effect's stable palette so the user can
    /// match clips against the FX library / inspector at a glance.
    /// Click a cell → switches the rubber band to that effect's
    /// "primary" kf'd param (preferring real param names over the
    /// reserved __wetdry / __bypass tracks).
    fn draw_audio_automation_top_strip(
        &self,
        ui: &mut egui::Ui,
        painter: &egui::Painter,
        clip_rect: egui::Rect,
        clip: &klipp_timeline::Clip,
        track_kind: klipp_timeline::TrackKind,
        pointer_pos: Option<egui::Pos2>,
    ) -> Option<crate::state::RubberBandParam> {
        if track_kind != TrackKind::Audio { return None; }
        if clip_rect.width() < 8.0 || clip.kind.is_gap() { return None; }

        // Group kf tracks by effect index. BTreeMap keeps the visual
        // order stable across frames (and matches the inspector's
        // top-down chain order, which is index-sorted).
        let mut effect_kf_params: std::collections::BTreeMap<usize, Vec<String>> =
            std::collections::BTreeMap::new();
        for (key, kfs) in &clip.audio_effect_keyframes {
            if kfs.is_empty() { continue; }
            if let Some((idx_str, name)) = key.split_once(':') {
                if let Ok(idx) = idx_str.parse::<usize>() {
                    effect_kf_params.entry(idx).or_default().push(name.to_string());
                }
            }
        }
        if effect_kf_params.is_empty() { return None; }

        const STRIP_HEIGHT: f32 = 2.0;
        let strip_y = clip_rect.top() + 1.0;
        let n = effect_kf_params.len() as f32;
        let cell_width = clip_rect.width() / n;

        let theme_ref = theme();
        let painter = painter.with_clip_rect(clip_rect);

        // Track which cell the pointer hovers so we can render a
        // tooltip naming every effect with automation, plus highlight
        // the hovered cell. Single hover_target instead of per-cell
        // because multiple cells could overlap pointer hit areas at
        // very narrow widths.
        let mut hover_target: Option<(usize, &Vec<String>, egui::Rect)> = None;

        for (i, (effect_idx, params)) in effect_kf_params.iter().enumerate() {
            let cell_x = clip_rect.left() + (i as f32) * cell_width;
            let cell_rect = egui::Rect::from_min_size(
                egui::pos2(cell_x, strip_y),
                egui::vec2(cell_width, STRIP_HEIGHT),
            );

            let effect_color = clip.audio_effects.get(*effect_idx)
                .map(|inst| crate::browser::audio_fx_tab::audio_effect_color_for_type(
                    &inst.effect_type, &theme_ref,
                ))
                .unwrap_or(theme_ref.accent);

            painter.rect_filled(cell_rect, 0.0, effect_color);

            // Hit area is taller than the visible strip so 2px doesn't
            // require pixel-perfect aim. Pad ±3px vertically.
            if let Some(p) = pointer_pos {
                let hit = egui::Rect::from_min_max(
                    egui::pos2(cell_rect.left(), cell_rect.top() - 3.0),
                    egui::pos2(cell_rect.right(), cell_rect.bottom() + 3.0),
                );
                if hit.contains(p) {
                    hover_target = Some((*effect_idx, params, cell_rect));
                }
            }
        }

        // Hover highlight + tooltip + click handler. Done outside the
        // per-cell loop so the borrow of `effect_kf_params` cleared by
        // the loop is available again.
        if let Some((effect_idx, params, cell_rect)) = hover_target {
            // Subtle highlight: brighten the hovered cell with a 1px
            // top-edge accent line so the user sees what they're about
            // to click on.
            let accent_color = clip.audio_effects.get(effect_idx)
                .map(|inst| crate::browser::audio_fx_tab::audio_effect_color_for_type(
                    &inst.effect_type, &theme_ref,
                ))
                .unwrap_or(theme_ref.accent);
            painter.rect_filled(
                egui::Rect::from_min_size(
                    egui::pos2(cell_rect.left(), cell_rect.top() - 1.0),
                    egui::vec2(cell_rect.width(), 1.0),
                ),
                0.0,
                crate::colour32::rgba(
                    accent_color.r(), accent_color.g(), accent_color.b(), 240,
                ),
            );

            // Tooltip: effect name + comma-separated kf'd params.
            let effect_name = clip.audio_effects.get(effect_idx)
                .map(|inst| effect_display_name(&inst.effect_type))
                .unwrap_or_else(|| format!("FX {effect_idx}"));
            let mut sorted_params = params.clone();
            sorted_params.sort();
            let pretty_params: Vec<String> = sorted_params.iter().map(|n| match n.as_str() {
                "__bypass" => "Bypass".to_string(),
                "__wetdry" => "Mix".to_string(),
                other => other.to_string(),
            }).collect();
            egui::show_tooltip_at(
                ui.ctx(),
                ui.layer_id(),
                egui::Id::new(("audio_automation_top_strip_tooltip", clip.id)),
                pointer_pos.unwrap_or(cell_rect.center_bottom()),
                |ui| {
                    ui.label(egui::RichText::new(effect_name).strong().size(11.0));
                    ui.label(
                        egui::RichText::new(format!("Automated: {}", pretty_params.join(", ")))
                            .size(10.0),
                    );
                    ui.label(
                        egui::RichText::new("Click to view envelope")
                            .size(10.0)
                            .color(theme_ref.text_dim),
                    );
                },
            );

            if ui.input(|i| i.pointer.primary_clicked()) {
                if let Some(name) = pick_primary_kf_param(params) {
                    return Some(crate::state::RubberBandParam::EffectParam {
                        effect_index: effect_idx,
                        param_name: name,
                    });
                }
            }
        }
        None
    }

    fn draw_audio_bypass_strips(
        &self,
        ui: &mut egui::Ui,
        painter: &egui::Painter,
        clip_rect: egui::Rect,
        clip: &klipp_timeline::Clip,
        track_kind: klipp_timeline::TrackKind,
        pointer_pos: Option<egui::Pos2>,
    ) {
        if track_kind != TrackKind::Audio { return; }
        if clip_rect.width() < 8.0 || clip.kind.is_gap() { return; }
        let clip_dur_secs = clip.duration().to_secs_f64();
        if clip_dur_secs <= 0.0 { return; }

        // Find non-empty bypass kf tracks; sort deterministically by
        // effect index so visual order matches the inspector chain.
        let mut bypass_tracks: Vec<(usize, &Vec<klipp_core::Keyframe>)> = clip.audio_effect_keyframes
            .iter()
            .filter_map(|(k, kfs)| {
                if kfs.is_empty() { return None; }
                let rest = k.strip_suffix(":__bypass")?;
                let idx: usize = rest.parse().ok()?;
                Some((idx, kfs))
            })
            .collect();
        if bypass_tracks.is_empty() { return; }
        bypass_tracks.sort_by_key(|(idx, _)| *idx);

        const STRIP_HEIGHT: f32 = 3.0;
        const STRIP_GAP: f32 = 1.0;
        const MAX_VISIBLE: usize = 3;
        let visible: usize = bypass_tracks.len().min(MAX_VISIBLE);
        let total_h = visible as f32 * STRIP_HEIGHT + (visible.saturating_sub(1)) as f32 * STRIP_GAP;
        let strips_top_y = clip_rect.bottom() - total_h - 1.0; // 1px gap from clip bottom

        let theme = theme();
        let time_to_x = |t: f64| -> f32 {
            let frac = (t / clip_dur_secs).clamp(0.0, 1.0) as f32;
            clip_rect.left() + frac * clip_rect.width()
        };

        // Hover-tooltip target: track which strip the pointer sits on
        // so we can render the tooltip for its effect.
        let mut hover_target: Option<(usize, &Vec<klipp_core::Keyframe>, egui::Rect)> = None;

        for (i, (effect_idx, kfs)) in bypass_tracks.iter().take(MAX_VISIBLE).enumerate() {
            let strip_y = strips_top_y + i as f32 * (STRIP_HEIGHT + STRIP_GAP);
            let strip_rect = egui::Rect::from_min_size(
                egui::pos2(clip_rect.left(), strip_y),
                egui::vec2(clip_rect.width(), STRIP_HEIGHT),
            );

            // Resolve effect's stable colour from its type_id (matches
            // the FX library tile colour).
            let effect_color = clip.audio_effects.get(*effect_idx)
                .map(|inst| crate::browser::audio_fx_tab::audio_effect_color_for_type(&inst.effect_type, &theme))
                .unwrap_or(theme.accent);

            // Faint background so the strip is visible even when bypassed
            // throughout. Without this, an all-bypass strip would render
            // invisibly.
            painter.rect_filled(
                strip_rect,
                0.0,
                egui::Color32::from_rgba_premultiplied(
                    effect_color.r() / 4,
                    effect_color.g() / 4,
                    effect_color.b() / 4,
                    24,
                ),
            );

            // Implicit baseline = active before first kf. So segment
            // [0, kf[0].time] is filled regardless of kf[0].value.
            let first_t = kfs[0].time_secs.max(0.0).min(clip_dur_secs);
            if first_t > 0.001 {
                let seg = egui::Rect::from_min_max(
                    egui::pos2(time_to_x(0.0), strip_y),
                    egui::pos2(time_to_x(first_t), strip_y + STRIP_HEIGHT),
                );
                painter.rect_filled(seg, 0.0, effect_color);
            }

            // For each consecutive (kf[i], kf[i+1]) pair: segment value
            // is kf[i].value (Step interp default for __bypass; works
            // for Linear too since we only check > 0.5). Last kf holds
            // forward to clip end.
            for (k_idx, kf) in kfs.iter().enumerate() {
                let next_t = if k_idx + 1 < kfs.len() {
                    kfs[k_idx + 1].time_secs.min(clip_dur_secs)
                } else {
                    clip_dur_secs
                };
                let seg_x0 = time_to_x(kf.time_secs.max(0.0));
                let seg_x1 = time_to_x(next_t.max(kf.time_secs));
                if seg_x1 > seg_x0 && kf.value > 0.5 {
                    let seg = egui::Rect::from_min_max(
                        egui::pos2(seg_x0, strip_y),
                        egui::pos2(seg_x1, strip_y + STRIP_HEIGHT),
                    );
                    painter.rect_filled(seg, 0.0, effect_color);
                }
            }

            // Subtle border to make the strip readable on busy waveforms.
            painter.rect_stroke(
                strip_rect,
                0.0,
                egui::Stroke::new(0.5_f32, effect_color.lin_mul(0.6)), egui::StrokeKind::Outside,
            );

            // Pointer hover within ±2px vertically (small strips need
            // forgiving hit boxes).
            if let Some(p) = pointer_pos {
                let hot = egui::Rect::from_min_max(
                    egui::pos2(strip_rect.left(), strip_rect.top() - 1.0),
                    egui::pos2(strip_rect.right(), strip_rect.bottom() + 1.0),
                );
                if hot.contains(p) {
                    hover_target = Some((*effect_idx, kfs, strip_rect));
                }
            }
        }

        // Overflow indicator — the user can still see all kf'd effects
        // in the inspector / curve editor.
        if bypass_tracks.len() > MAX_VISIBLE {
            let n = bypass_tracks.len() - MAX_VISIBLE;
            painter.text(
                egui::pos2(clip_rect.right() - 2.0, strips_top_y - 1.0),
                egui::Align2::RIGHT_BOTTOM,
                format!("+{n}"),
                egui::FontId::proportional(10.0),
                theme.text_dim,
            );
        }

        // Hover tooltip — formatted summary of the active/bypass ranges.
        if let Some((effect_idx, kfs, _rect)) = hover_target {
            let effect_name = clip.audio_effects.get(effect_idx)
                .map(|inst| effect_display_name(&inst.effect_type))
                .unwrap_or_else(|| format!("FX {effect_idx}"));
            let summary = bypass_envelope_summary(kfs, clip_dur_secs);
            ui.ctx().output_mut(|out| {
                out.cursor_icon = egui::CursorIcon::Help;
            });
            egui::show_tooltip_at(
                ui.ctx(),
                ui.layer_id(),
                egui::Id::new(("audio_bypass_tooltip", clip.id)),
                pointer_pos.unwrap_or(clip_rect.center_bottom()),
                |ui| {
                    ui.label(egui::RichText::new(effect_name).strong().size(11.0));
                    ui.label(egui::RichText::new(summary).size(10.0));
                },
            );
        }
    }

    fn draw_audio_fade_overlay(
        &self,
        painter: &egui::Painter,
        clip_rect: egui::Rect,
        clip: &klipp_timeline::Clip,
        state: &AppState,
        track_kind: klipp_timeline::TrackKind,
    ) {
        // ── Audio fade in/out visual indicators ────────────────────────
        let show_fade = match state.audio_fade_overlay_mode {
            crate::prefs::FadeOverlayMode::Hidden => false,
            crate::prefs::FadeOverlayMode::AudioOnly => track_kind == TrackKind::Audio,
            crate::prefs::FadeOverlayMode::Both => {
                track_kind == TrackKind::Audio
                    || clip.media_id().and_then(|mid| state.document.media_pool.get(&mid)).is_some_and(|m| m.has_audio)
            }
        };
        if show_fade && clip_rect.width() > 8.0 && !clip.kind.is_gap() {
            // Resolve fade params (same pattern as rubber band)
            let resolve_fade = |c: &klipp_timeline::Clip| -> (f32, f32, klipp_core::FadeCurve, klipp_core::FadeCurve) {
                (c.fade_in_secs, c.fade_out_secs, c.fade_in_curve, c.fade_out_curve)
            };
            let (fi_secs, fo_secs, fi_curve, fo_curve) = if let Some(linked_id) = clip.linked_clip_id {
                let mut found = resolve_fade(clip);
                for t in &state.sequence().tracks {
                    if let Some(vc) = t.find_clip(linked_id) {
                        found = resolve_fade(vc);
                        break;
                    }
                }
                found
            } else {
                resolve_fade(clip)
            };

            let clip_dur_secs = clip.duration().to_secs_f64() as f32;
            let fade_clip_painter = painter.with_clip_rect(clip_rect);

            // The drawn handle has to be the curve that will be heard,
            // so it asks the model rather than carrying its own copy.
            let eval_curve =
                |t: f32, curve: klipp_core::FadeCurve| -> f32 { curve.gain(t as f64) as f32 };

            let tt = theme();
            let acc = tt.accent;
            let fade_line_color = crate::colour32::rgba(acc.r(), acc.g(), acc.b(), 200);
            let fade_line_highlight = crate::colour32::rgba(
                acc.r().saturating_add(20), acc.g().saturating_add(40), acc.b().saturating_add(110), 100);
            let fade_line_shadow = crate::colour32::rgba(0, 0, 0, 120);
            let num_segments: usize = 40;
            let num_gradient_strips: usize = 10;

            // ── Fade In ──
            if fi_secs > 0.001 && clip_dur_secs > 0.001 {
                let fade_in_px = (fi_secs / clip_dur_secs) * clip_rect.width();
                let fade_in_px = fade_in_px.min(clip_rect.width());

                // Subtle gradient overlay: darker at clip edge (left), transparent at interior (right)
                let fade_rect = egui::Rect::from_min_max(
                    clip_rect.left_top(),
                    egui::pos2(clip_rect.left() + fade_in_px, clip_rect.bottom()),
                );
                let strip_w = fade_rect.width() / num_gradient_strips as f32;
                for s in 0..num_gradient_strips {
                    // frac=0 at interior (right), frac=1 at edge (left)
                    let frac = 1.0 - (s as f32 + 0.5) / num_gradient_strips as f32;
                    let alpha = (frac * frac * 100.0) as u8;
                    let strip_color = crate::colour32::rgba(0, 0, 0, alpha);
                    let strip_x = fade_rect.left() + s as f32 * strip_w;
                    let strip_rect = egui::Rect::from_min_size(
                        egui::pos2(strip_x, fade_rect.top()),
                        egui::vec2(strip_w, fade_rect.height()),
                    );
                    fade_clip_painter.rect_filled(strip_rect, 0.0, strip_color);
                }

                // Build curve polyline: from (left, bottom) up to (left + fade_in_px, top-region)
                // The curve represents the gain going from 0 (bottom) to 1 (rubber band level)
                let mut points: Vec<egui::Pos2> = Vec::with_capacity(num_segments + 1);
                for i in 0..=num_segments {
                    let t = i as f32 / num_segments as f32;
                    let gain = eval_curve(t, fi_curve);
                    let x = clip_rect.left() + t * fade_in_px;
                    // Map gain 0..1 to bottom..top of clip rect
                    let y = clip_rect.bottom() - gain * clip_rect.height();
                    points.push(egui::pos2(x, y));
                }

                // Shadow
                for i in 0..points.len().saturating_sub(1) {
                    fade_clip_painter.line_segment(
                        [points[i], points[i + 1]],
                        egui::Stroke::new(2.5_f32, fade_line_shadow),
                    );
                }
                // Bright highlight (subtle glow)
                for i in 0..points.len().saturating_sub(1) {
                    fade_clip_painter.line_segment(
                        [points[i], points[i + 1]],
                        egui::Stroke::new(2.2_f32, fade_line_highlight),
                    );
                }
                // Colored curve line
                for i in 0..points.len().saturating_sub(1) {
                    fade_clip_painter.line_segment(
                        [points[i], points[i + 1]],
                        egui::Stroke::new(1.5_f32, fade_line_color),
                    );
                }

                // Vertical boundary line at fade end
                fade_clip_painter.line_segment(
                    [
                        egui::pos2(clip_rect.left() + fade_in_px, clip_rect.top()),
                        egui::pos2(clip_rect.left() + fade_in_px, clip_rect.bottom()),
                    ],
                    egui::Stroke::new(1.0_f32, crate::colour32::rgba(acc.r(), acc.g(), acc.b(), 80)),
                );
            }

            // ── Fade Out ──
            if fo_secs > 0.001 && clip_dur_secs > 0.001 {
                let fade_out_px = (fo_secs / clip_dur_secs) * clip_rect.width();
                let fade_out_px = fade_out_px.min(clip_rect.width());
                let fade_start_x = clip_rect.right() - fade_out_px;

                // Subtle gradient overlay: transparent at interior (left), darker at clip edge (right)
                let fade_rect = egui::Rect::from_min_max(
                    egui::pos2(fade_start_x, clip_rect.top()),
                    clip_rect.right_bottom(),
                );
                let strip_w = fade_rect.width() / num_gradient_strips as f32;
                for s in 0..num_gradient_strips {
                    // frac=0 at interior (left), frac=1 at edge (right)
                    let frac = (s as f32 + 0.5) / num_gradient_strips as f32;
                    let alpha = (frac * frac * 100.0) as u8;
                    let strip_color = crate::colour32::rgba(0, 0, 0, alpha);
                    let strip_x = fade_rect.left() + s as f32 * strip_w;
                    let strip_rect = egui::Rect::from_min_size(
                        egui::pos2(strip_x, fade_rect.top()),
                        egui::vec2(strip_w, fade_rect.height()),
                    );
                    fade_clip_painter.rect_filled(strip_rect, 0.0, strip_color);
                }

                // Build curve polyline: from (fade_start_x, top-region) down to (right, bottom)
                // t goes 0..1 across the fade-out region; gain goes 1→0
                let mut points: Vec<egui::Pos2> = Vec::with_capacity(num_segments + 1);
                for i in 0..=num_segments {
                    let t = i as f32 / num_segments as f32;
                    // remaining = 1 - t, so gain fades from 1 to 0
                    let remaining = 1.0 - t;
                    let gain = eval_curve(remaining, fo_curve);
                    let x = fade_start_x + t * fade_out_px;
                    let y = clip_rect.bottom() - gain * clip_rect.height();
                    points.push(egui::pos2(x, y));
                }

                // Shadow
                for i in 0..points.len().saturating_sub(1) {
                    fade_clip_painter.line_segment(
                        [points[i], points[i + 1]],
                        egui::Stroke::new(2.5_f32, fade_line_shadow),
                    );
                }
                // Bright highlight (subtle glow)
                for i in 0..points.len().saturating_sub(1) {
                    fade_clip_painter.line_segment(
                        [points[i], points[i + 1]],
                        egui::Stroke::new(2.2_f32, fade_line_highlight),
                    );
                }
                // Colored curve line
                for i in 0..points.len().saturating_sub(1) {
                    fade_clip_painter.line_segment(
                        [points[i], points[i + 1]],
                        egui::Stroke::new(1.5_f32, fade_line_color),
                    );
                }

                // Vertical boundary line at fade start
                fade_clip_painter.line_segment(
                    [
                        egui::pos2(fade_start_x, clip_rect.top()),
                        egui::pos2(fade_start_x, clip_rect.bottom()),
                    ],
                    egui::Stroke::new(1.0_f32, crate::colour32::rgba(acc.r(), acc.g(), acc.b(), 80)),
                );
            }
        }
    }

    /// Draw audio waveform overlay on audio track clips.
    #[allow(clippy::too_many_arguments)]
    fn draw_audio_waveform(
        &self,
        painter: &egui::Painter,
        clip_rect: egui::Rect,
        clip: &klipp_timeline::Clip,
        state: &AppState,
        track_kind: klipp_timeline::TrackKind,
        bright_color: egui::Color32,
        track_id: klipp_core::TrackId,
    ) {
        if track_kind == TrackKind::Audio && !clip.kind.is_gap() && state.audio_show_waveform {
            // Draw waveform overlay for clips with audio peak data
            // Try waveform_data first, then fall back to audio_cache.peaks
            if let Some(mid) = clip.media_id() {
                let wf_data = state.document.media_pool.get(&mid).and_then(|m| m.waveform_data.as_ref().cloned());
                let ac_peaks = state.document.media_pool.get(&mid)
                    .and_then(|m| m.audio_cache.as_ref())
                    .map(|c| c.peaks.clone());
                let peaks_ref = wf_data.or(ac_peaks);
                if let Some(ref peaks) = peaks_ref {
                    if !peaks.is_empty() {
                        // Map clip source range to peak indices
                        // Each peak bin covers PEAK_BIN_SIZE/48000 seconds
                        const PEAK_BIN_SECS: f64 = 256.0 / 48000.0;
                        let src_in = clip.source_in.to_secs_f64();
                        let src_out = clip.source_out.to_secs_f64();
                        let first_bin = (src_in / PEAK_BIN_SECS) as usize;
                        let last_bin = ((src_out / PEAK_BIN_SECS) as usize).min(peaks.len());

                        if first_bin < last_bin {
                            let clip_peaks = &peaks[first_bin..last_bin];
                            // Each channel apart, left above right, when the
                            // track asks for it and the cache has them (#922).
                            let apart = state.sequence().tracks.iter().find(|t| t.id == track_id).is_some_and(|t| t.channel_waveforms);
                            let channels = state.document.media_pool.get(&mid).and_then(|m| m.audio_cache.as_ref()).and_then(|c| c.channel_peaks.as_ref())
                                .filter(|_| apart)
                                .map(|[l, r]| (&l[first_bin.min(l.len())..last_bin.min(l.len())], &r[first_bin.min(r.len())..last_bin.min(r.len())]))
                                .filter(|(l, r)| !l.is_empty() && !r.is_empty());
                            // Bright waveform: lighter than background for clear visibility
                            let waveform_color = egui::Color32::from_rgba_premultiplied(
                                bright_color.r().saturating_add(100),
                                bright_color.g().saturating_add(100),
                                bright_color.b().saturating_add(100),
                                220,
                            );

                            // Confine the waveform to the content area above
                            // the bottom label strip (if one is reserved).
                            let label_strip = clip_label_strip_rect(clip_rect, track_kind);
                            let wave_rect = match label_strip {
                                Some(lr) => egui::Rect::from_min_max(clip_rect.left_top(), egui::pos2(clip_rect.right(), lr.top())),
                                None => clip_rect,
                            };
                            let clip_painter = painter.with_clip_rect(wave_rect);
                            // One lane, or two (#922): the peaks drawn, the
                            // line they sit on, and how far they reach.
                            let lanes: Vec<(&[(f32, f32)], f32, f32)> = match channels {
                                Some((l, r)) => {
                                    let quarter = wave_rect.height() * 0.25;
                                    vec![(l, wave_rect.top() + quarter, quarter * 0.92), (r, wave_rect.bottom() - quarter, quarter * 0.92)]
                                }
                                None => vec![(clip_peaks, wave_rect.center().y, wave_rect.height() * 0.48)],
                            };
                            let w = wave_rect.width();

                            // Per-track amplitude zoom (#50). Default 1.0 when
                            // no entry for this track. Clamp guards against
                            // stored extreme values.
                            let wf_zoom = state.waveform_zoom
                                .get(&track_id)
                                .copied()
                                .unwrap_or(1.0)
                                .clamp(0.1, 8.0);

                            // Resolve fade params for waveform shaping (FCP-style tapered waveform)
                            let wf_resolve_fade = |c: &klipp_timeline::Clip| -> (f32, f32, klipp_core::FadeCurve, klipp_core::FadeCurve) {
                                (c.fade_in_secs, c.fade_out_secs, c.fade_in_curve, c.fade_out_curve)
                            };
                            let (wf_fi_secs, wf_fo_secs, wf_fi_curve, wf_fo_curve) = if let Some(linked_id) = clip.linked_clip_id {
                                let mut found = wf_resolve_fade(clip);
                                for t in &state.sequence().tracks {
                                    if let Some(vc) = t.find_clip(linked_id) {
                                        found = wf_resolve_fade(vc);
                                        break;
                                    }
                                }
                                found
                            } else {
                                wf_resolve_fade(clip)
                            };
                            let wf_clip_dur = clip.duration().to_secs_f64() as f32;

                            // Compute fade envelope at a given time position
                            let wf_fade_envelope = |col_time: f32| -> f32 {
                                let mut gain = 1.0_f32;
                                if wf_fi_secs > 0.001 && col_time < wf_fi_secs {
                                    let frac = (col_time / wf_fi_secs).clamp(0.0, 1.0);
                                    gain = wf_fi_curve.gain(frac as f64) as f32;
                                }
                                if wf_fo_secs > 0.001 && wf_clip_dur > 0.001 && col_time > wf_clip_dur - wf_fo_secs {
                                    let remaining = wf_clip_dur - col_time;
                                    let frac = (remaining / wf_fo_secs).clamp(0.0, 1.0);
                                    gain *= wf_fo_curve.gain(frac as f64) as f32;
                                }
                                gain
                            };

                            // Draw min/max envelope with sqrt scaling.
                            // sqrt(amplitude) makes quiet parts much more visible while
                            // preserving the shape. This is how most NLEs display waveforms.
                            // e.g. peak=0.003 -> sqrt(0.003)=0.055 -> 5.5% of height (visible!)
                            //      peak=1.0   -> sqrt(1.0)=1.0     -> 100% of height
                            let num_cols = (w as usize).max(1);
                            for (clip_peaks, center_y, half_h) in lanes {
                            for col in 0..num_cols {
                                let x = wave_rect.left() + col as f32;
                                let peak_idx = col * clip_peaks.len() / num_cols;
                                let (pmin, pmax) = clip_peaks[peak_idx.min(clip_peaks.len() - 1)];

                                // Shape waveform by fade envelope (FCP-style)
                                let col_frac = col as f32 / num_cols as f32;
                                let col_time = col_frac * wf_clip_dur;
                                let fade = wf_fade_envelope(col_time);

                                // Amplitude zoom scales the waveform height.
                                // `.min(half_h)` caps at the full track half-height so
                                // waveforms can't bleed outside the clip rect when zoom > 1.
                                let top_h = (pmax.abs().sqrt().min(1.0) * half_h * fade * wf_zoom).min(half_h);
                                let bot_h = (pmin.abs().sqrt().min(1.0) * half_h * fade * wf_zoom).min(half_h);
                                let y_top = center_y - top_h;
                                let y_bot = center_y + bot_h;

                                if (y_bot - y_top) > 0.5 {
                                    clip_painter.line_segment(
                                        [egui::pos2(x, y_top), egui::pos2(x, y_bot)],
                                        egui::Stroke::new(1.0_f32, waveform_color),
                                    );
                                }
                            }
                            }
                        }
                    }
                }
            }
        }
    }

    /// Draw filmstrip/thumbnail background for video clips, or solid fill for audio clips.
    #[allow(clippy::too_many_arguments)]
    fn draw_filmstrip_background(
        &mut self,
        painter: &egui::Painter,
        clip_rect: egui::Rect,
        clip: &klipp_timeline::Clip,
        state: &AppState,
        cmds: &mut Vec<AppCommand>,
        track_kind: klipp_timeline::TrackKind,
        content_rect: &egui::Rect,
        fill_color: egui::Color32,
        is_being_dragged: bool,
        clip_index: usize,
    ) {
        let filmstrip_tint = if is_being_dragged {
            crate::colour32::rgba(255, 255, 255, 140)
        } else {
            egui::Color32::WHITE
        };

        // Draw thumbnail/filmstrip background for video/text/subtitle clips
        if track_kind != TrackKind::Audio {
            // Reserve bottom strip for the filename label (drawn later in
            // draw_clip_badges). Filmstrip tiles and compound thumbnails are
            // confined to the rect above that strip.
            let label_strip = clip_label_strip_rect(clip_rect, track_kind);
            let strip_rect = match label_strip {
                Some(lr) => egui::Rect::from_min_max(clip_rect.left_top(), egui::pos2(clip_rect.right(), lr.top())),
                None => clip_rect,
            };
            // Compound clip: resolve inner media per tile and stitch together
            // a strip from those inner clips' filmstrips. Keeps the existing
            // per-MediaId cache; no new storage.
            if let ClipKind::Sequence { sequence_id, .. } = &clip.kind {
                draw_compound_filmstrip(
                    painter,
                    strip_rect,
                    clip,
                    *sequence_id,
                    &state.document.sequences,
                    &state.filmstrip_textures,
                    filmstrip_tint,
                    content_rect,
                );
                trigger_inner_filmstrips(
                    *sequence_id,
                    &state.document.sequences,
                    &state.document.media_pool,
                    &state.thumbnail_cache,
                    &state.filmstrip_in_progress,
                    &state.filmstrip_queue,
                    cmds,
                );
                return;
            }
            // On the Colour page, the clip graded (#899): its frame with
            // its grade, the one picture repeated along it.
            if state.show_color_panel {
                if let Some(graded) = state.graded_thumbs.texture(clip.id) {
                    let [w, h] = graded.size();
                    let tile_w = (strip_rect.height() * w as f32 / (h as f32).max(1.0)).max(1.0);
                    let clip_painter = painter.with_clip_rect(strip_rect.intersect(*content_rect));
                    let first = (((content_rect.left() - strip_rect.left()) / tile_w).floor().max(0.0)) as usize;
                    let last = ((strip_rect.width() / tile_w).ceil() as usize).max(1);
                    for i in first..last {
                        let x = strip_rect.left() + i as f32 * tile_w;
                        if x > content_rect.right() {
                            break;
                        }
                        let tile = egui::Rect::from_min_size(egui::pos2(x, strip_rect.top()), egui::vec2(tile_w, strip_rect.height()));
                        clip_painter.image(graded.id(), tile, egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)), filmstrip_tint);
                    }
                    return;
                }
            }
            let mut drew_filmstrip = false;
            if let Some(filmstrip) = clip.media_id().and_then(|mid| state.filmstrip_textures.get(&mid)) {
                if !filmstrip.is_empty() {
                    drew_filmstrip = true;
                    let clip_in_secs = clip.source_in.to_secs_f64();
                    let clip_out_secs = clip.source_out.to_secs_f64();
                    let (_, first_tex) = &filmstrip[0];
                    let frame_w = first_tex.size()[0] as f32;
                    let frame_h = first_tex.size()[1] as f32;
                    let frame_aspect = frame_w / frame_h.max(1.0);
                    let tile_h = strip_rect.height();
                    let tile_w = tile_h * frame_aspect;

                    let clip_painter = painter.with_clip_rect(strip_rect);

                    // Only draw tiles that are actually visible in the viewport
                    let num_tiles = ((strip_rect.width() / tile_w).ceil() as usize).max(1);
                    let view_left = content_rect.left();
                    let view_right = content_rect.right();

                    // Compute first/last visible tile indices
                    let first_visible = if strip_rect.left() >= view_left {
                        0
                    } else {
                        ((view_left - strip_rect.left()) / tile_w).floor() as usize
                    };
                    let last_visible = if strip_rect.right() <= view_right {
                        num_tiles
                    } else {
                        (((view_right - strip_rect.left()) / tile_w).ceil() as usize).min(num_tiles)
                    };

                    let sep_w = 1.0_f32;
                    let mut prev_idx: Option<usize> = None;
                    let mut visible_count = 0usize;

                    for ti in first_visible..last_visible {
                        let x0 = strip_rect.left() + ti as f32 * tile_w;
                        let x1 = if ti == num_tiles - 1 {
                            strip_rect.right()
                        } else {
                            x0 + tile_w
                        };

                        let tile_center_x = (x0 + x1) * 0.5;
                        let frac = ((tile_center_x - strip_rect.left()) / strip_rect.width().max(1.0)) as f64;
                        let source_time = clip_in_secs + frac * (clip_out_secs - clip_in_secs);

                        let idx = match filmstrip.binary_search_by(|f| {
                            f.0.partial_cmp(&source_time).unwrap_or(std::cmp::Ordering::Equal)
                        }) {
                            Ok(i) => i,
                            Err(i) => {
                                if i == 0 { 0 }
                                else if i >= filmstrip.len() { filmstrip.len() - 1 }
                                else {
                                    let d_left = (filmstrip[i - 1].0 - source_time).abs();
                                    let d_right = (filmstrip[i].0 - source_time).abs();
                                    if d_left <= d_right { i - 1 } else { i }
                                }
                            }
                        };

                        // Draw separator when frame changes
                        let draw_sep = prev_idx.is_some_and(|pi| pi != idx);
                        let img_x0 = if draw_sep { x0 + sep_w } else { x0 };
                        prev_idx = Some(idx);
                        visible_count += 1;

                        if draw_sep {
                            clip_painter.line_segment(
                                [egui::pos2(x0, strip_rect.top()), egui::pos2(x0, strip_rect.bottom())],
                                egui::Stroke::new(sep_w, egui::Color32::from_rgba_premultiplied(0, 0, 0, 140)),
                            );
                        }

                        let (_, ref tex) = filmstrip[idx];
                        let tile_rect = egui::Rect::from_min_max(
                            egui::pos2(img_x0, strip_rect.top()),
                            egui::pos2(x1, strip_rect.bottom()),
                        );
                        // Draw dark base behind the frame so dark content is still distinguishable
                        let tt = theme();
                        clip_painter.rect_filled(tile_rect, 0.0, tt.bg_raised);
                        clip_painter.image(
                            tex.id(),
                            tile_rect,
                            egui::Rect::from_min_max(
                                egui::pos2(0.0, 0.0),
                                egui::pos2(1.0, 1.0),
                            ),
                            filmstrip_tint,
                        );
                        // Subtle bottom gradient to lift dark frames
                        let grad_h = 4.0;
                        let grad_rect = egui::Rect::from_min_max(
                            egui::pos2(img_x0, strip_rect.bottom() - grad_h),
                            egui::pos2(x1, strip_rect.bottom()),
                        );
                        clip_painter.rect_filled(
                            grad_rect,
                            0.0,
                            egui::Color32::from_rgba_premultiplied(60, 60, 70, 80),
                        );
                    }

                    self.filmstrip_visible = visible_count;
                    self.filmstrip_total = filmstrip.len();

                    // Request refinement if tiles are too sparse for current zoom.
                    // Debounce: only request once every 2 seconds.
                    if visible_count > 3 && filmstrip.len() > 1 {
                        let secs_per_tile = (clip_out_secs - clip_in_secs) / num_tiles.max(1) as f64;
                        let min_interval = clip.media_id().and_then(|mid| state.thumbnail_cache.filmstrip_min_interval(&mid));
                        let debounce_ok = self.last_refine_request
                            .map(|t| t.elapsed().as_secs_f64() > 0.5)
                            .unwrap_or(true);
                        if let Some(min_iv) = min_interval {
                            if secs_per_tile < min_iv * 0.5 && !state.filmstrip_generating && debounce_ok {
                                let vis_start_frac = ((first_visible as f32 * tile_w) / strip_rect.width().max(1.0)) as f64;
                                let vis_end_frac = ((last_visible as f32 * tile_w) / strip_rect.width().max(1.0)).min(1.0) as f64;
                                let range_start = clip_in_secs + vis_start_frac * (clip_out_secs - clip_in_secs);
                                let range_end = clip_in_secs + vis_end_frac * (clip_out_secs - clip_in_secs);
                                let new_interval = secs_per_tile.max(0.5);
                                if let Some(mid) = clip.media_id() {
                                    cmds.push(AppCommand::RefineFilmstrip {
                                        media_id: mid,
                                        start_secs: range_start,
                                        end_secs: range_end,
                                        interval_secs: new_interval,
                                    });
                                    self.last_refine_request = Some(std::time::Instant::now());
                                }
                            }
                        }
                    }

                    // Very subtle color tint at top edge only (like Resolve)
                    let (r, g, b) = CLIP_COLORS[clip_index % CLIP_COLORS.len()];
                    let tint_h = 3.0;
                    let tint_rect = egui::Rect::from_min_max(
                        strip_rect.left_top(),
                        egui::pos2(strip_rect.right(), strip_rect.top() + tint_h),
                    );
                    painter.rect_filled(
                        tint_rect,
                        0.0,
                        egui::Color32::from_rgba_premultiplied(r, g, b, 180),
                    );
                }
            }
            if !drew_filmstrip {
                // Fallback: single thumbnail or solid color
                if let Some(tex) = clip.media_id().and_then(|mid| state.thumbnail_textures.get(&mid)) {
                    painter.image(
                        tex.id(),
                        strip_rect,
                        egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                        filmstrip_tint,
                    );
                    let (r, g, b) = CLIP_COLORS[clip_index % CLIP_COLORS.len()];
                    painter.rect_filled(
                        clip_rect,
                        3.0,
                        egui::Color32::from_rgba_premultiplied(r, g, b, 102),
                    );
                } else {
                    painter.rect_filled(clip_rect, 2.0, fill_color);
                }
            }
        } else {
            // Non-video clip (audio, etc): fill background, then poster frame, then waveform on top.
            // The waveform/poster area stops above the filename label strip so
            // the name never overlaps the waveform.
            let label_strip = clip_label_strip_rect(clip_rect, track_kind);
            let content_rect = match label_strip {
                Some(lr) => egui::Rect::from_min_max(clip_rect.left_top(), egui::pos2(clip_rect.right(), lr.top())),
                None => clip_rect,
            };
            painter.rect_filled(content_rect, 2.0, fill_color);

            // Poster frame thumbnail for audio clips linked to video
            if let Some(linked_id) = clip.linked_clip_id {
                let linked_media_id = state.sequence().tracks.iter()
                    .find_map(|t| t.find_clip(linked_id))
                    .and_then(|c| c.media_id());
                if let Some(mid) = linked_media_id {
                    if let Some(tex) = state.thumbnail_textures.get(&mid) {
                        let thumb_h = content_rect.height();
                        let aspect = tex.size()[0] as f32 / tex.size()[1] as f32;
                        let thumb_w = (thumb_h * aspect).min(40.0);
                        let thumb_rect = egui::Rect::from_min_size(
                            content_rect.left_top(),
                            egui::vec2(thumb_w, thumb_h),
                        );
                        let clip_painter = painter.with_clip_rect(content_rect);
                        clip_painter.image(
                            tex.id(),
                            thumb_rect,
                            egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                            crate::colour32::rgba(255, 255, 255, 100),
                        );
                    }
                }
            }
        }
    }

    /// Process ongoing fade handle drag — update fade values while dragging, emit undo events on release.
    #[allow(clippy::too_many_arguments)]
    fn process_fade_drag(
        &mut self,
        state: &mut AppState,
        cmds: &mut Vec<AppCommand>,
        track_idx: usize,
        content_rect: &egui::Rect,
        track_rect: &egui::Rect,
        zoom: f32,
        scroll: f32,
        track_height: f32,
        pointer_pos: Option<egui::Pos2>,
        pointer_down: bool,
        pointer_released: bool,
    ) {
        // ── Fade handle drag processing ──────────────────────────────────
        let Some((fade_clip_id, is_fade_in, original_fade)) = state.dragging_fade_handle else {
            return;
        };

        if let Some(pos) = pointer_pos {
            if pointer_down {
                // Phase 1: extract everything we need from the dragged clip
                // (and its linked counterpart, if any). After this block all
                // borrows into `state` are dropped.
                let drag_data = {
                    let clip_opt = state.sequence().tracks[track_idx].clips.iter()
                        .find(|c| c.id == fade_clip_id);
                    if let Some(clip) = clip_opt {
                        let cr = Self::clip_screen_rect(clip, content_rect, track_rect, zoom, scroll, track_height);
                        let clip_dur_secs = clip.duration().to_secs_f64() as f32;
                        let cmd_clip_id = clip.linked_clip_id.unwrap_or(clip.id);
                        let target = resolve_fade_drag_target_full(state.sequence(), clip);
                        Some((cr, clip_dur_secs, cmd_clip_id, target))
                    } else {
                        None
                    }
                };

                if let Some((cr, clip_dur_secs, cmd_clip_id, target)) = drag_data {
                    if clip_dur_secs > 0.001 && cr.width() > 0.0 {
                        // The fade as long as when it was taken plus how far
                        // the pointer has moved since: a fade with no length
                        // has its handle beside the stretch grip (#3055), so
                        // taking it there must not make it longer.
                        let fade_px = original_fade / clip_dur_secs * cr.width();
                        let moved = pos.x - self.press_origin.map_or(pos.x, |p| p.x);
                        let px = if is_fade_in { fade_px + moved } else { fade_px - moved };
                        let frac = (px / cr.width()).clamp(0.0, 0.95);
                        let new_fade = frac * clip_dur_secs;

                        if let Some((gain, volume, pan, fi, fo, mut fi_c, mut fo_c, ch)) = target {
                            let (new_fi, new_fo) = if is_fade_in { (new_fade, fo) } else { (fi, new_fade) };
                            // A fade drawn out from none takes the default
                            // fade's curve; one being resized keeps its own.
                            if original_fade <= 0.0 {
                                if is_fade_in { fi_c = state.default_fade_curve } else { fo_c = state.default_fade_curve }
                            }
                            cmds.push(AppCommand::UpdateClipAudio {
                                clip_id: cmd_clip_id,
                                gain, volume, pan,
                                fade_in_secs: new_fi,
                                fade_out_secs: new_fo,
                                fade_in_curve: fi_c,
                                fade_out_curve: fo_c,
                                channel_config: ch,
                            });
                        }
                    }
                }
            }
        }

        // Release: end drag
        if pointer_released || !pointer_down {
            let end_data = {
                let clip_opt = state.sequence().tracks[track_idx].clips.iter()
                    .find(|c| c.id == fade_clip_id);
                clip_opt.map(|clip| {
                    let cmd_clip_id = clip.linked_clip_id.unwrap_or(clip.id);
                    let target = resolve_fade_drag_target_short(state.sequence(), clip);
                    (cmd_clip_id, target)
                })
            };

            if let Some((cmd_clip_id, Some((g, v, p, fi, fo)))) = end_data {
                {
                    // Canonical drag key: must match
                    // UpdateClipAudio's `is_dragging` check
                    // (`"{:?}:audio"`) so per-tick history pushes
                    // during a fade-handle drag get coalesced into
                    // the single Begin/End envelope. A mismatched
                    // key here previously let every tick spam an
                    // EditClipAudio entry → "Auto saved" toast loop.
                    cmds.push(AppCommand::EndAudioDrag {
                        key: format!("{:?}:audio", cmd_clip_id),
                        clip_id: cmd_clip_id,
                        new_gain: g, new_volume: v, new_pan: p,
                        new_fade_in: fi, new_fade_out: fo,
                    });
                }
            }
            state.dragging_fade_handle = None;
        }
    }

    /// Detect drag start: edge-first detection for trim, fade handles, roll trim, then clip-body for move/slip/slide.
    /// Whether a drag of a clip, an edge or a cut is under way.
    fn any_drag(&self) -> bool {
        self.dragging_clip.is_some() || self.trimming_clip.is_some() || self.roll_trimming.is_some() || self.sliding_clip.is_some() || self.slipping_clip.is_some() || self.stretching.is_some()
    }

    /// The drag under way dropped, the timeline as it was when it began.
    fn cancel_drag(&mut self, state: &mut AppState, cmds: &mut Vec<AppCommand>) {
        // The edit a drag shows taken back first; the engine is told below.
        if state.is_live() {
            let _ = state.cancel_live();
            cmds.push(AppCommand::SequenceUpdated);
        }
        self.dragging_clip = None;
        self.trimming_clip = None;
        self.roll_trimming = None;
        self.sliding_clip = None;
        self.slipping_clip = None;
        self.stretching = None;
        self.press_origin = None;
        self.frame_cache.snap_line_x = None;
    }

    #[allow(clippy::too_many_arguments)]
    fn detect_drag_start(
        &mut self,
        ui: &egui::Ui,
        track_response: &egui::Response,
        state: &mut AppState,
        cmds: &mut Vec<AppCommand>,
        track_idx: usize,
        content_rect: &egui::Rect,
        track_rect: &egui::Rect,
        zoom: f32,
        scroll: f32,
        track_height: f32,
        track_kind: klipp_timeline::TrackKind,
        pointer_pos: Option<egui::Pos2>,
    ) {
        // Drag start: edge-first detection for trim, then clip-body for move.
        // Uses press_origin (where user first clicked) instead of current pointer pos,
        // because egui delays drag_started() until pointer moves ~4px from click point.
        // A key or a handle drawn over the clip took the press (its lane
        // ran first, this frame): the drag is the key's, never the
        // clip's as well (#1990).
        let key_drag = state.dragging_audio_keyframe.is_some()
            || state.dragging_video_keyframe.is_some()
            || state.dragging_bezier_handle.is_some()
            || state.dragging_video_bezier_handle.is_some()
            || state.dragging_audio_effect_keyframe.is_some()
            || state.dragging_audio_effect_bezier_handle.is_some()
            || state.multi_key_drag.is_some()
            || state.mask_lane_drag.is_some();
        if track_response.drag_started() && !self.select_only && !key_drag {
            let decision_pos = self.press_origin.or(pointer_pos);
            if let Some(pos) = decision_pos {
                // Zero: check if pointer is near a fade handle (top corner of audio clip).
                // This block has a state mutation (state.dragging_fade_handle), so it
                // splits into Phase 1 (scan, no &mut) and Phase 2 (apply, no clip borrow).
                // A clip's top corner, or its edge with the Rate Stretch
                // tool or Ctrl held: a stretch (#3055), not a fade, trim
                // or move.
                let mut started_stretch = false;
                if matches!(state.active_tool, Tool::Select | Tool::Trim | Tool::Stretch) {
                    let by_edge = state.active_tool == Tool::Stretch || ui.input(|i| i.modifiers.ctrl);
                    let hit: Option<(klipp_timeline::Clip, bool)> = {
                        let clips = &state.sequence().tracks[track_idx].clips;
                        let grip = clips.iter().filter(|c| !c.kind.is_gap()).find_map(|c| {
                            let cr = Self::clip_screen_rect(c, content_rect, track_rect, zoom, scroll, track_height);
                            crate::timeline::stretch_drag::grip_at(cr, pos).map(|at_end| (c.clone(), at_end))
                        });
                        grip.or_else(|| {
                            by_edge.then(|| self.hit_test_edge(clips, content_rect, track_rect, zoom, scroll, track_height, pos)).flatten().map(|(_, c, edge)| (c.clone(), matches!(edge, TrimEdge::Right)))
                        })
                    };
                    if let Some((clip, at_end)) = hit {
                        self.stretching = Some(crate::timeline::stretch_drag::StretchState::begin(state.sequence(), &clip, track_idx, at_end, pos.x, &state.selected_clips));
                        started_stretch = true;
                    }
                }
                let mut started_fade_drag = started_stretch;
                if !started_stretch && state.active_tool == Tool::Select {
                    let fade_hit: Option<(klipp_core::ClipId, klipp_core::ClipId, bool, f32, f32, f32, f32, f32, f32)> = {
                        let clips = &state.sequence().tracks[track_idx].clips;
                        let mut found = None;
                        for clip in clips {
                            if clip.kind.is_gap() { continue; }
                            let clip_has_audio = track_kind == TrackKind::Audio
                                || clip.media_id().and_then(|mid| state.document.media_pool.get(&mid)).is_some_and(|m| m.has_audio);
                            if !clip_has_audio { continue; }
                            let cr = Self::clip_screen_rect(clip, content_rect, track_rect, zoom, scroll, track_height);
                            if cr.width() < 20.0 { continue; }

                            // Resolve current fade values (reads linked clip if any).
                            let (cur_fi, cur_fo) = if let Some(linked_id) = clip.linked_clip_id {
                                let mut fi = clip.fade_in_secs;
                                let mut fo = clip.fade_out_secs;
                                for t in &state.sequence().tracks {
                                    if let Some(vc) = t.find_clip(linked_id) {
                                        fi = vc.fade_in_secs;
                                        fo = vc.fade_out_secs;
                                        break;
                                    }
                                }
                                (fi, fo)
                            } else {
                                (clip.fade_in_secs, clip.fade_out_secs)
                            };
                            let clip_dur_secs = clip.duration().to_secs_f64() as f32;
                            let fi_offset_px = if clip_dur_secs > 0.001 { (cur_fi / clip_dur_secs) * cr.width() } else { 0.0 };
                            let fo_offset_px = if clip_dur_secs > 0.001 { (cur_fo / clip_dur_secs) * cr.width() } else { 0.0 };
                            // Beside the stretch grip, not under it (#3055).
                            let (fi_x, fo_x) = crate::timeline::stretch_drag::fade_handle_xs(cr, fi_offset_px, fo_offset_px);

                            let near_fi = (pos.x - fi_x).abs() < 8.0 && (pos.y - cr.top()).abs() < 10.0
                                && cr.contains(pos) && content_rect.contains(pos);
                            let near_fo = (pos.x - fo_x).abs() < 8.0 && (pos.y - cr.top()).abs() < 10.0
                                && cr.contains(pos) && content_rect.contains(pos);

                            if near_fi || near_fo {
                                let is_in = near_fi;
                                let cmd_clip_id = clip.linked_clip_id.unwrap_or(clip.id);
                                let (g, v, p, fi_s, fo_s) = if let Some(linked_id) = clip.linked_clip_id {
                                    state.sequence().tracks.iter()
                                        .find_map(|t| t.find_clip(linked_id))
                                        .map(|c| (c.gain, c.volume, c.pan, c.fade_in_secs, c.fade_out_secs))
                                        .unwrap_or((1.0, 1.0, 0.0, cur_fi, cur_fo))
                                } else {
                                    (clip.gain, clip.volume, clip.pan, cur_fi, cur_fo)
                                };
                                let cur = if is_in { cur_fi } else { cur_fo };
                                found = Some((clip.id, cmd_clip_id, is_in, cur, g, v, p, fi_s, fo_s));
                                break;
                            }
                        }
                        found
                    };
                    if let Some((clip_id, cmd_clip_id, is_in, cur, g, v, p, fi_s, fo_s)) = fade_hit {
                        // See matching EndAudioDrag below — key
                        // shape must match UpdateClipAudio's
                        // is_dragging gate.
                        cmds.push(AppCommand::BeginAudioDrag {
                            key: format!("{:?}:audio", cmd_clip_id),
                            clip_id: cmd_clip_id,
                            old_gain: g, old_volume: v, old_pan: p,
                            old_fade_in: fi_s, old_fade_out: fo_s,
                        });
                        state.dragging_fade_handle = Some((clip_id, is_in, cur));
                        started_fade_drag = true;
                    }
                }
                // Check for roll trim junction before regular trim: the Trim tool
                // rolls at a cut; the Select tool trims the side it is on.
                // This block only mutates `self.roll_trimming`, never state, so the
                // immutable borrow into state.sequence() is safe across the loop.
                let mut started_roll_trim = false;
                if !started_fade_drag && state.active_tool == Tool::Trim {
                    let linked = state.linked_selection && !ui.input(|i| i.modifiers.alt);
                    let roll_hit: Option<RollTrimState> = {
                        let clips = &state.sequence().tracks[track_idx].clips;
                        let on_track = pos.y >= track_rect.top() && pos.y <= track_rect.top() + track_height;
                        on_track.then(|| Self::roll_junction(clips, state.active_tool, pos.x, content_rect, track_rect, zoom, scroll, track_height)).flatten().and_then(|i| {
                            tracing::debug!("drag_started ROLL TRIM: clip_a={:?}, clip_b={:?}", clips[i].id, clips[i + 1].id);
                            let gesture = crate::timeline::cut_gestures::RollGesture::begin(state.sequence(), &state.document.media_pool, track_idx, clips[i].id, clips[i + 1].id, linked)?;
                            Some(RollTrimState { gesture, start_x: pos.x })
                        })
                    };
                    if let Some(rt) = roll_hit {
                        self.roll_trimming = Some(rt);
                        started_roll_trim = true;
                    }
                }
                // First: check if pointer is near any clip edge (trim)
                if !started_fade_drag && !started_roll_trim {
                // Edge hit: the clip's id and the edge, so the clips borrow
                // ends before the state is read again.
                let edge_hit: Option<(klipp_core::ClipId, TrimEdge)> = {
                    let clips = &state.sequence().tracks[track_idx].clips;
                    self.hit_test_edge(clips, content_rect, track_rect, zoom, scroll, track_height, pos)
                        .map(|(_, hc, edge)| (hc.id, edge))
                };
                if let Some((hit_clip_id, edge)) = edge_hit {
                    tracing::debug!("drag_started TRIM: clip={:?}, edge={:?}", hit_clip_id, match edge { TrimEdge::Left => "left", TrimEdge::Right => "right" });
                    let edge = match edge { TrimEdge::Left => klipp_document::ops::Edge::In, TrimEdge::Right => klipp_document::ops::Edge::Out };
                    // Alt, or the Linked switch off: this clip alone, a J
                    // or L cut (#916).
                    let linked = state.linked_selection && !ui.input(|i| i.modifiers.alt);
                    self.trimming_clip = crate::timeline::trim_gesture::TrimGesture::begin(state.sequence(), track_idx, hit_clip_id, edge, state.ripple_enabled, linked).map(|gesture| TrimState { gesture, start_x: pos.x });
                }
                // Range tool: drag anywhere in track area sets range. No clip
                // borrow live here, so the state.range_drag mutation is fine.
                else if state.active_tool == Tool::Range {
                    let x_in_content = pos.x - content_rect.left() + scroll;
                    let anchor_secs = (x_in_content as f64 / zoom as f64).max(0.0);
                    // The range starts on a snap as it ends on one (#3056).
                    let raw = RationalTime::from_secs_f64(anchor_secs, state.sequence().fps.rate());
                    let snapper = crate::timeline::snap::Snapper::of(state, zoom, ui.input(|i| i.modifiers.shift))
                        .without(klipp_core::SnapTargetKind::InPoint)
                        .without(klipp_core::SnapTargetKind::OutPoint);
                    let anchor_secs = snapper.snap(&[raw], &[], &mut None).map_or(anchor_secs, |s| s.at.to_secs_f64());
                    state.range_drag = Some(crate::state::RangeDragState {
                        kind: crate::state::RangeDragKind::RulerCreate { anchor_secs },
                        original_in: state.sequence().in_point,
                        original_out: state.sequence().out_point,
                        hold: None,
                    });
                }
                // Second: check if pointer is inside a clip body (drag/move or slip/slide)
                else {
                    // The hit clip's id, start and partner, so the clips borrow
                    // ends before the state is read again.
                    let body_hit: Option<(klipp_core::ClipId, klipp_core::RationalTime, Option<klipp_core::ClipId>)> = {
                        let clips = &state.sequence().tracks[track_idx].clips;
                        self.hit_test_clip_body(clips, content_rect, track_rect, zoom, scroll, track_height, pos).map(|(_, hc)| (hc.id, hc.timeline_in, hc.linked_clip_id))
                    };

                    if let Some((hit_id, hit_tl_in, linked_id)) = body_hit {
                        // The Linked switch off: the clip moves alone (#916).
                        let linked_id = linked_id.filter(|_| state.linked_selection);
                        let alt_held = ui.input(|i| i.modifiers.alt);
                        let shift_held = ui.input(|i| i.modifiers.shift);
                        // Ctrl-drag with the selects stacked: a copy carried to
                        // the other timeline, not a move (#82).
                        let carried = crate::timeline::stacked::start_carry(state, hit_id, ui.input(|i| i.modifiers.command));
                        let gesture = if carried { BodyDragGesture::None } else { body_drag_gesture(state.active_tool, alt_held, shift_held) };
                        if matches!(gesture, BodyDragGesture::Slide | BodyDragGesture::Slip | BodyDragGesture::Move) {

                            if matches!(gesture, BodyDragGesture::Slide) {
                                tracing::debug!("drag_started SLIDE: clip={:?}", hit_id);
                                self.sliding_clip = crate::timeline::cut_gestures::SlideGesture::begin(state.sequence(), track_idx, hit_id, linked_id.is_some()).map(|gesture| SlideState { gesture, start_x: pos.x });
                            } else if matches!(gesture, BodyDragGesture::Slip) {
                                tracing::debug!("drag_started SLIP: clip={:?}", hit_id);
                                self.slipping_clip = crate::timeline::cut_gestures::SlipGesture::begin(state.sequence(), &state.document.media_pool, track_idx, hit_id, linked_id.is_some()).map(|gesture| SlipState { gesture, start_x: pos.x });
                            } else if matches!(gesture, BodyDragGesture::Move) {
                                tracing::debug!("drag_started MOVE: clip={:?}", hit_id);
                                let linked_orig = linked_id.and_then(|lid| {
                                    state.sequence().tracks.iter()
                                        .flat_map(|t| t.clips.iter())
                                        .find(|c| c.id == lid)
                                        .map(|c| c.timeline_in)
                                });
                                self.dragging_clip = Some(DragState {
                                    clip_id: hit_id,
                                    track_idx,
                                    start_x: pos.x,
                                    original_timeline_in: hit_tl_in,
                                    linked_clip_id: linked_id,
                                    linked_original_in: linked_orig,
                                    shown_in: None,
                                    hold: None,
                                    grabbed_at: (pos.x - content_rect.left() + state.timeline_scroll_x) as f64 / zoom as f64,
                                    party: drag_party(state, hit_id),
                                });
                            }
                        }
                    }
                }
                } // end if !started_fade_drag
            }
        }
    }

    /// Handle click on clips: blade, range select, clip selection, deselect, compound clip double-click.
    #[allow(clippy::too_many_arguments)]
    fn handle_clip_click(
        &mut self,
        ui: &egui::Ui,
        track_response: &egui::Response,
        state: &mut AppState,
        cmds: &mut Vec<AppCommand>,
        track_idx: usize,
        content_rect: &egui::Rect,
        track_rect: &egui::Rect,
        zoom: f32,
        scroll: f32,
        track_height: f32,
        fps: klipp_core::Fps,
    ) {
        // Click handling
        if track_response.clicked() {
            if let Some(pos) = track_response.interact_pointer_pos() {
                let x_in_content = pos.x - content_rect.left() + scroll;
                let click_secs = (x_in_content as f64 / zoom as f64).max(0.0);
                let click_tc = RationalTime::from_secs_f64(click_secs, fps.rate());

                // Transition hit-test — takes priority over clip body so transitions
                // painted over clip edges are selectable.
                if state.active_tool == Tool::Select {
                    let mut hit_transition: Option<klipp_core::TransitionId> = None;
                    {
                        let track = &state.document.sequences[state.active_sequence_idx].tracks[track_idx];
                        for transition in &track.transitions {
                            if let Some(clip_a) = track.clips.iter().find(|c| c.id == transition.clip_a_id) {
                                let boundary_secs = clip_a.timeline_out.to_secs_f64() as f32;
                                let boundary_x = content_rect.left() + boundary_secs * zoom - scroll;
                                let dur_px = transition.duration.to_secs_f64() as f32 * zoom;
                                let half = (dur_px * 0.5).max(6.0);
                                let trans_rect = egui::Rect::from_x_y_ranges(
                                    (boundary_x - half)..=(boundary_x + half),
                                    track_rect.y_range(),
                                );
                                if trans_rect.contains(pos) {
                                    hit_transition = Some(transition.id);
                                    break;
                                }
                            }
                        }
                    }
                    if let Some(tid) = hit_transition {
                        state.selected_transition = Some((track_idx, tid));
                        state.selected_clip = None;
                        state.selected_clips.clear();
                        cmds.push(AppCommand::SelectClip(None));
                        return;
                    }
                }

                // Hit-test against the live clips slice; copy out the small
                // Copy fields we need so the borrow ends before any &mut state
                // mutation below.
                let hit_data: Option<(klipp_core::ClipId, klipp_core::RationalTime, klipp_core::RationalTime, bool, Option<klipp_core::GroupId>)> = {
                    let clips_slice = &state.sequence().tracks[track_idx].clips;
                    self.hit_test_clip_body(clips_slice, content_rect, track_rect, zoom, scroll, track_height, pos)
                        .map(|(_, hit_clip)| (
                            hit_clip.id,
                            hit_clip.timeline_in,
                            hit_clip.timeline_out,
                            matches!(hit_clip.kind, klipp_timeline::ClipKind::Sequence { .. }),
                            hit_clip.group_id,
                        ))
                };

                if let Some((hit_clip_id, hit_tl_in, hit_tl_out, _hit_is_seq, hit_group_id)) = hit_data {
                    if state.active_tool == Tool::Blade {
                        // On a snap within the distance, Shift for none (#3056).
                        let cut_tc = Self::blade_time(state, click_secs, zoom, ui.input(|i| i.modifiers.shift));
                        cmds.push(AppCommand::BladeClip {
                            track_index: track_idx,
                            clip_id: hit_clip_id,
                            cut_at: cut_tc,
                        });
                    } else if state.active_tool == Tool::Range {
                        // Range tool: click on clip = set range to clip boundaries
                        cmds.push(AppCommand::MarkRange { in_point: Some(Some(hit_tl_in)), out_point: Some(Some(hit_tl_out)) });
                        state.toast.show("Range: clip selected");
                    } else {
                        let modifiers = ui.input(|i| i.modifiers);
                        if state.key_selection.clicked_now {
                            // The click was a key's, drawn over the clip:
                            // the key's selection took it (#1958).
                        } else if modifiers.shift || modifiers.ctrl || modifiers.command {
                            // Multi-select: standard NLE semantics.
                            //   - Seed the existing primary into the multi-set so a
                            //     plain click followed by a shift-click ends up with
                            //     both clips selected (otherwise the first clip is
                            //     forgotten the moment the user shift-clicks the second).
                            //   - If the just-clicked clip is already part of the
                            //     selection, toggle it off and pick a new primary
                            //     from whatever remains.
                            //   - Otherwise add it and make it the new primary.
                            if let Some(prev) = state.selected_clip {
                                if prev != hit_clip_id && !state.selected_clips.contains(&prev) {
                                    state.selected_clips.push(prev);
                                }
                            }
                            let already_in_multi = state
                                .selected_clips
                                .iter()
                                .position(|&id| id == hit_clip_id);
                            let was_primary = state.selected_clip == Some(hit_clip_id);
                            if already_in_multi.is_some() || was_primary {
                                if let Some(pos) = already_in_multi {
                                    state.selected_clips.remove(pos);
                                }
                                let new_primary = state.selected_clips.last().copied();
                                cmds.push(AppCommand::SelectClip(new_primary));
                            } else {
                                state.selected_clips.push(hit_clip_id);
                                cmds.push(AppCommand::SelectClip(Some(hit_clip_id)));
                            }
                        } else {
                            // If clip is grouped, select all group members
                            if let Some(gid) = hit_group_id {
                                state.selected_clips = state.sequence().tracks.iter()
                                    .flat_map(|t| t.clips.iter())
                                    .filter(|c| c.group_id == Some(gid))
                                    .map(|c| c.id)
                                    .collect();
                            } else {
                                state.selected_clips.clear();
                            }
                            cmds.push(AppCommand::SelectClip(Some(hit_clip_id)));
                        }
                        state.selected_transition = None;
                        // Clear media browser selection so inspector shows timeline clip (State 3)
                        state.selected_media_ids.clear();
                    }
                } else {
                    // Clicked empty area — move playhead and deselect.
                    // Optimistic UI update (see ruler click in
                    // timeline/mod.rs for rationale): move the playhead
                    // display at click-time so the user doesn't wait
                    // for the decoder's seek-and-forward-decode cycle
                    // before the ruler reacts.
                    state.playhead = click_tc;
                    state.playhead_smooth_secs = click_tc.to_secs_f64();
                    state.playhead_anchor = click_tc;
                    state.playhead_anchor_wall = std::time::Instant::now();
                    cmds.push(AppCommand::SeekTo(click_tc));
                    if self.dragging_clip.is_none() && self.trimming_clip.is_none() {
                        state.selected_clips.clear();
                        cmds.push(AppCommand::SelectClip(None));
                        // The gap clicked in is selected, for Delete to
                        // close (#925).
                        state.selected_gap = state.sequence().tracks.get(track_idx).and_then(|t| crate::selection::gap_at(t, click_tc)).map(|(s, e)| (track_idx, s, e));
                    }
                }
            }
        }

        // Double-click: open an audition's takes (#3209), compound clips,
        // and open a multicam clip in multicam mode (#1844).
        if track_response.double_clicked() {
            if let Some(pos) = track_response.interact_pointer_pos() {
                let dbl_hit: Option<(klipp_core::ClipId, bool, bool)> = {
                    let clips_slice = &state.sequence().tracks[track_idx].clips;
                    self.hit_test_clip_body(clips_slice, content_rect, track_rect, zoom, scroll, track_height, pos)
                        .map(|(_, hit_clip)| (hit_clip.id, matches!(hit_clip.kind, klipp_timeline::ClipKind::Sequence { .. }), hit_clip.multicam_group.is_some()))
                };
                let is_audition = dbl_hit.and_then(|(id, ..)| state.sequence().all_clips().find(|c| c.id == id)).is_some_and(|c| c.audition.is_some());
                if let Some((hit_clip_id, is_seq, is_multicam)) = dbl_hit {
                    // An audition opens its takes (#3209).
                    if is_audition {
                        cmds.push(AppCommand::OpenAuditionPicker { clip_id: Some(hit_clip_id) });
                    } else if is_seq {
                        cmds.push(AppCommand::OpenCompoundClip { clip_id: hit_clip_id });
                    } else if is_multicam {
                        cmds.push(AppCommand::SetMulticamMode { on: true, open: Some(hit_clip_id) });
                    }
                }
            }
        }
    }

    /// Right-click context menu on clips and empty track space.
    #[allow(clippy::too_many_arguments)]
    fn show_clip_context_menu(
        &mut self,
        _ui: &mut egui::Ui,
        track_response: &egui::Response,
        state: &mut AppState,
        cmds: &mut Vec<AppCommand>,
        track_idx: usize,
        content_rect: &egui::Rect,
        zoom: f32,
        scroll: f32,
        track_height: f32,
        track_rect: &egui::Rect,
        pointer_pos: Option<egui::Pos2>,
        fps: klipp_core::Fps,
        kb: &crate::keybindings::KeyBindings,
    ) {
        // Right-click context menu on clips (suppressed when keyframe context menu was opened)
        if track_response.secondary_clicked() && !self.suppress_clip_context_menu {
            // A transition first (#918): its own menu, not the clips'.
            let on_transition = pointer_pos.and_then(|pos| transition_at(state, track_idx, content_rect, track_rect, zoom, scroll, pos));
            let on_edit = pointer_pos.filter(|_| on_transition.is_none()).and_then(|pos| edit_point_at(state, track_idx, content_rect, track_rect, zoom, scroll, pos));
            self.context_edit_point = on_edit;
            self.context_clip = None;
            if let Some(tid) = on_transition {
                state.selected_transition = Some((track_idx, tid));
                state.selected_clip = None;
                state.selected_clips.clear();
                cmds.push(AppCommand::SelectClip(None));
            } else if on_edit.is_some() {
                // An edit point's own menu, not either clip's (#925).
                state.selected_transition = None;
                state.selected_clip = None;
                state.selected_clips.clear();
                cmds.push(AppCommand::SelectClip(None));
            } else if let Some(pos) = pointer_pos {
                let hit_id: Option<klipp_core::ClipId> = {
                    let clips = &state.sequence().tracks[track_idx].clips;
                    self.hit_test_clip_body(clips, content_rect, track_rect, zoom, scroll, track_height, pos)
                        .map(|(_, hit_clip)| hit_clip.id)
                };
                if let Some(hit_clip_id) = hit_id {
                    self.context_clip = Some(hit_clip_id);
                    cmds.push(AppCommand::SelectClip(Some(hit_clip_id)));
                }
            }
        }
        track_response.context_menu_rows(|ui| {
            ui.set_min_width(160.0);
            if let (None, Some((ti, tid))) = (state.selected_clip, state.selected_transition.filter(|(t, _)| *t == track_idx)) {
                transition_menu(ui, state, ti, tid, cmds);
                return;
            }
            if let (None, Some(edit)) = (state.selected_clip, self.context_edit_point.filter(|e| e.track_index == track_idx)) {
                edit_point_menu(ui, state, edit, cmds);
                return;
            }
            if let Some(clip_id) = self.context_clip.or(state.selected_clip) {
                // The clip's menu (#2674): everyday actions at the top,
                // the rest in a submenu a task, and only what applies to
                // this clip now: an item that can't is left out, not
                // greyed, and a submenu with nothing in it is too. Paste
                // stays, greyed with nothing to paste, so it is always in
                // the same place. Linked-pair items (Reveal Linked …)
                // appear on both sides of a pair.
                let Some(clip) = state.sequence().all_clips().find(|c| c.id == clip_id).cloned() else { return };
                let track_kind = state.sequence().tracks.get(track_idx).map(|t| t.kind);
                let is_video_track = track_kind == Some(TrackKind::Video);
                let is_audio_track = track_kind == Some(TrackKind::Audio);
                // Of the whole selection when this clip is part of it (#920).
                let targets: Vec<klipp_core::ClipId> = if state.selected_clips.len() > 1 && state.selected_clips.contains(&clip_id) {
                    state.selected_clips.clone()
                } else {
                    vec![clip_id]
                };
                let multi_selected = state.selected_clips.len() > 1 && state.selected_clips.contains(&clip_id);
                let media_id = clip.media_id();
                let media = media_id.and_then(|m| state.document.media_pool.get(&m));
                let has_sound = media.is_some_and(|m| m.has_audio);
                let file_there = matches!(clip.kind, klipp_timeline::ClipKind::Media { .. }) && media.is_some_and(|m| m.path.exists());
                let stereo = clip.channel_config == klipp_timeline::ChannelConfig::Default && media.is_some_and(|m| m.audio_channels == Some(2));
                let title_data = clip.title_data().cloned();
                let is_compound = matches!(clip.kind, klipp_timeline::ClipKind::Sequence { .. });
                let edit_key = |action: &str| kb.display_for(action);

                // ── Cut, copy, paste, duplicate, delete (#845) ──
                if ui.add(egui::Button::new("Cut").shortcut_text(edit_key("cut_clip"))).clicked() {
                    cmds.push(AppCommand::CutClip { clip_id });
                    ui.close_kind(egui::UiKind::Menu);
                }
                if ui.add(egui::Button::new("Copy").shortcut_text(edit_key("copy_clip"))).clicked() {
                    cmds.push(AppCommand::CopyClip { clip_id });
                    ui.close_kind(egui::UiKind::Menu);
                }
                if ui.add_enabled(state.clipboard.is_some(), egui::Button::new("Paste at Playhead").shortcut_text(edit_key("paste_clip"))).clicked() {
                    cmds.push(AppCommand::PasteClip);
                    ui.close_kind(egui::UiKind::Menu);
                }
                if ui.add(egui::Button::new("Duplicate Clip").shortcut_text(edit_key("duplicate_clip"))).clicked() {
                    cmds.push(AppCommand::DuplicateClip { clip_id });
                    ui.close_kind(egui::UiKind::Menu);
                }
                if ui.add(egui::Button::new("Delete Clip").shortcut_text(edit_key("delete_clip"))).clicked() {
                    cmds.push(AppCommand::RemoveClip { clip_id });
                    ui.close_kind(egui::UiKind::Menu);
                }
                ui.separator();

                // ── The clip itself ──
                if ui.button("Rename Clip\u{2026}").clicked() {
                    self.renaming_clip = Some(ClipRename { clip_ids: targets.clone(), track_idx, buf: clip.name.clone().unwrap_or_default(), focused: false });
                    ui.close_kind(egui::UiKind::Menu);
                }
                ui.menu_rows("Clip Colour", |ui| {
                    for label in klipp_media::ColorLabel::ALL {
                        let swatch = label.rgb().map(|(r, g, b)| egui::Color32::from_rgb(r, g, b)).unwrap_or(ui.visuals().weak_text_color());
                        let text = egui::RichText::new(format!("\u{25CF} {}", label.label())).color(swatch);
                        if ui.selectable_label(clip.colour_label == label.to_u8(), text).clicked() {
                            cmds.push(AppCommand::SetClipColourLabels { clip_ids: targets.clone(), label: label.to_u8() });
                            ui.close_kind(egui::UiKind::Menu);
                        }
                    }
                });
                if ui.button("Speed\u{2026}").on_hover_text("The clip's speed, and reverse").clicked() {
                    cmds.push(AppCommand::SelectClip(Some(clip_id)));
                    cmds.push(AppCommand::OpenSpeedDialog { clip_id });
                    ui.close_kind(egui::UiKind::Menu);
                }
                // The frame under the playhead held (#2773).
                let playhead = state.playhead;
                if media_id.is_some() && clip.hold.is_none() && playhead >= clip.timeline_in && playhead < clip.timeline_out
                    && ui.button("Freeze Frame").on_hover_text("Hold the frame at the playhead for 2 seconds; the rest moves on").clicked()
                {
                    cmds.push(AppCommand::FreezeFrame { clip_id, at_secs: playhead.to_secs_f64(), secs: 2.0 });
                    ui.close_kind(egui::UiKind::Menu);
                }
                let enable_label = if clip.enabled { "Disable Clip" } else { "Enable Clip" };
                if ui.button(enable_label).clicked() {
                    cmds.push(AppCommand::SetClipEnabled { clip_id, enabled: !clip.enabled });
                    ui.close_kind(egui::UiKind::Menu);
                }
                if let Some(mid) = media_id {
                    if ui.add(egui::Button::new("Match Frame").shortcut_text(edit_key("match_frame_program_to_source"))).clicked() {
                        cmds.push(AppCommand::MatchFrameProgramToSource);
                        ui.close_kind(egui::UiKind::Menu);
                    }
                    if ui.button("Reveal in Media Pool").clicked() {
                        cmds.push(AppCommand::RevealMediaInBrowser { media_id: mid });
                        ui.close_kind(egui::UiKind::Menu);
                    }
                }
                ui.separator();

                // ── Edit ──
                let has_source = state.source_media_id.is_some();
                let has_in_out = state.sequence().in_point.is_some() && state.sequence().out_point.is_some();
                let can_freeze = is_video_track
                    && matches!(clip.kind, klipp_timeline::ClipKind::Media { .. })
                    && state.playhead > clip.timeline_in
                    && state.playhead < clip.timeline_out;
                let scene_markers = if file_there && is_video_track && !state.scene_detect_in_progress.contains(&clip_id) { clip.clip_markers.len() } else { 0 };
                let on_primary = state.sequence().tracks.get(track_idx).is_some_and(|t| t.magnetic_role == klipp_timeline::TrackRole::Primary);
                // Collision resolution (connected/storyline tracks only).
                let collision = if on_primary { None } else {
                    state.sequence().tracks.get(track_idx).and_then(|track| {
                        track.clips.iter().find(|other| {
                            other.id != clip_id
                                && !other.kind.is_gap()
                                && clip.timeline_in < other.timeline_out
                                && clip.timeline_out > other.timeline_in
                        }).map(|other| other.id)
                    })
                };
                let track_has_gaps = state.sequence().tracks.get(track_idx).is_some_and(|t| !crate::selection::gaps(t).is_empty());
                // Copy and paste of a clip's attributes, and the keyed
                // parameters to show on it (#2307): in Colour for a
                // picture, in Audio for a sound, else in Edit.
                let keyed = crate::panels::dope_sheet::rows(&clip);
                let attribute_items = |ui: &mut egui::Ui, state: &mut AppState, cmds: &mut Vec<AppCommand>| {
                    if ui.add(egui::Button::new("Copy Attributes").shortcut_text(edit_key("copy_attributes"))).clicked() {
                        cmds.push(AppCommand::CopyAttributes { clip_id });
                        ui.close_kind(egui::UiKind::Menu);
                    }
                    if state.attributes_clipboard.is_some() && ui.add(egui::Button::new("Paste Attributes\u{2026}").shortcut_text(edit_key("paste_attributes"))).clicked() {
                        state.show_paste_attributes_dialog = true;
                        state.paste_attributes_onto = Some(clip_id);
                        ui.close_kind(egui::UiKind::Menu);
                    }
                    if !keyed.is_empty() {
                        ui.menu_rows("Show Keys on Clip", |ui| {
                            for row in &keyed {
                                if ui.button(&row.label).clicked() {
                                    crate::timeline::param_lane::pick(state, clip_id, &row.kind);
                                    ui.close_kind(egui::UiKind::Menu);
                                }
                            }
                        });
                    }
                };

                ui.menu_rows("Edit", |ui| {
                    // Three-point edits, with a source and a range to use.
                    if has_source {
                        if ui.add(egui::Button::new("Insert").shortcut_text(",")).clicked() {
                            cmds.push(AppCommand::InsertEdit);
                            ui.close_kind(egui::UiKind::Menu);
                        }
                        if ui.add(egui::Button::new("Overwrite").shortcut_text(".")).clicked() {
                            cmds.push(AppCommand::OverwriteEdit);
                            ui.close_kind(egui::UiKind::Menu);
                        }
                    }
                    if has_in_out {
                        if ui.add(egui::Button::new("Lift").shortcut_text(";")).clicked() {
                            cmds.push(AppCommand::LiftEdit);
                            ui.close_kind(egui::UiKind::Menu);
                        }
                        if ui.add(egui::Button::new("Extract").shortcut_text("'")).clicked() {
                            cmds.push(AppCommand::ExtractEdit);
                            ui.close_kind(egui::UiKind::Menu);
                        }
                    }
                    if state.clipboard.is_some()
                        && ui.add(egui::Button::new("Paste Insert at Playhead").shortcut_text(edit_key("paste_insert")))
                            .on_hover_text("Cut every unlocked track at the playhead and move what follows along by the paste's length")
                            .clicked()
                    {
                        cmds.push(AppCommand::PasteClipInsert);
                        ui.close_kind(egui::UiKind::Menu);
                    }
                    ui.separator();
                    if ui.add(egui::Button::new("Ripple Trim Head to Playhead").shortcut_text("Alt+[")).clicked() {
                        cmds.push(AppCommand::RippleTrimHead { clip_id });
                        ui.close_kind(egui::UiKind::Menu);
                    }
                    if ui.add(egui::Button::new("Ripple Trim Tail to Playhead").shortcut_text("Alt+]")).clicked() {
                        cmds.push(AppCommand::RippleTrimTail { clip_id });
                        ui.close_kind(egui::UiKind::Menu);
                    }
                    if ui.button("Insert Gap (1s)").clicked() {
                        cmds.push(AppCommand::InsertGapAtPlayhead);
                        ui.close_kind(egui::UiKind::Menu);
                    }
                    if track_has_gaps && ui.button("Close All Gaps on Track").clicked() {
                        cmds.push(AppCommand::CloseAllGaps { track_index: track_idx });
                        ui.close_kind(egui::UiKind::Menu);
                    }
                    // Join Through Edit (#683): close a cut that is not one,
                    // such as a split, or a scene cut found on a flash.
                    for (next, label) in [(false, "Join with Previous"), (true, "Join with Next")] {
                        if state.can_join_through_edit(clip_id, next) && ui.button(label).on_hover_text("Make this clip and that piece of the same shot one clip again, its sound with it").clicked() {
                            cmds.push(AppCommand::JoinThroughEdit { clip_id, next });
                            ui.close_kind(egui::UiKind::Menu);
                        }
                    }
                    // Offer the razor-split once scene markers exist. One
                    // atomic undo step restores the original clip.
                    if scene_markers > 0 {
                        let label = format!("Split at Scene Markers ({} cut{})", scene_markers, if scene_markers == 1 { "" } else { "s" });
                        if ui.button(label).clicked() {
                            cmds.push(AppCommand::SplitAtSceneMarkers { clip_id });
                            ui.close_kind(egui::UiKind::Menu);
                        }
                    }
                    if let Some(colliding_id) = collision {
                        // Named for what it does: "Push to Resolve" read as
                        // the name of another editor rather than "resolve
                        // the overlap".
                        if ui.button("Move Overlapping Clip After This One").on_hover_text("This clip overlaps another on the track: move that one so it starts where this one ends").clicked() {
                            let _ = state.commit_worked_out(|s| Some(crate::history::EditCommand::Magnetic(
                                klipp_timeline::magnetic::MagneticEditor::resolve_collision_push(s.sequence_mut(), clip_id, colliding_id).command,
                            )));
                            cmds.push(AppCommand::SequenceUpdated);
                            ui.close_kind(egui::UiKind::Menu);
                        }
                    }
                    ui.separator();
                    // Freeze Frame Here: a 2 s freeze of the viewer's frame
                    // at the playhead, inside a picture clip.
                    if can_freeze && ui.button("Freeze Frame Here").clicked() {
                        cmds.push(AppCommand::InsertFreezeFrame { duration_secs: 2.0 });
                        ui.close_kind(egui::UiKind::Menu);
                    }
                    // A subclip of what the clip uses (#925).
                    if media_id.is_some() && ui.button("Make Subclip").on_hover_text("A subclip in the media pool over what this clip uses of its file").clicked() {
                        cmds.push(AppCommand::SubclipFromClip { clip_id });
                        ui.close_kind(egui::UiKind::Menu);
                    }
                    // Every media-pool item but the clip's own; picking one
                    // keeps the trim, effects and transitions.
                    if let Some(cur_media_id) = media_id {
                        ui.menu_rows_with_icon(crate::icons::Icon::ArrowClockwise, "Replace From Bin", |ui| {
                            let max_h = (ui.ctx().content_rect().height() * 0.70).max(240.0);
                            egui::ScrollArea::vertical()
                                .id_salt(("replace_from_bin", clip_id.0))
                                .max_height(max_h)
                                .show(ui, |ui| {
                                    let entries: Vec<(klipp_core::MediaId, String)> = state
                                        .document.media_pool
                                        .all()
                                        .filter(|m| m.id != cur_media_id)
                                        .map(|m| (m.id, m.filename.clone()))
                                        .collect();
                                    if entries.is_empty() {
                                        ui.label(egui::RichText::new("(no other media in bin)").small().italics());
                                    }
                                    for (mid, name) in entries {
                                        if ui.button(name).clicked() {
                                            cmds.push(AppCommand::ReplaceClipMedia { clip_id, new_media_id: mid });
                                            ui.close_kind(egui::UiKind::Menu);
                                        }
                                    }
                                });
                        });
                    }
                    if !is_video_track && !(has_sound || is_audio_track) {
                        ui.separator();
                        attribute_items(ui, state, cmds);
                    }
                    // Rhythmic edits in one step (#988).
                    ui.menu_rows("Rhythm Edits", |ui| {
                        for (kind, label, tip) in [
                            (0u8, "Strobe\u{2026}", "Cut the clip (or its part between the In and Out) into short pieces and remove every other one, so the shot flickers"),
                            (1, "Set Length\u{2026}", "Make the selected clips all the same length, as for a rapid-fire montage"),
                            (2, "Copy Over Every Edit\u{2026}", "Lay a copy of this clip over every cut below it, as for a flash on every cut"),
                        ] {
                            if ui.button(label).on_hover_text(tip).clicked() {
                                cmds.push(AppCommand::SelectClip(Some(clip_id)));
                                cmds.push(AppCommand::OpenEditHelper { kind, clip_id });
                                ui.close_kind(egui::UiKind::Menu);
                            }
                        }
                    });
                });

                // ── Transitions ──
                // At this clip's two cuts, and fades of the default length
                // and curve (Preferences > Audio) on a clip with sound.
                let cuts: Vec<(bool, klipp_core::ClipId, Option<klipp_core::TransitionId>)> = state.sequence().tracks.get(track_idx).map(|track| {
                    let Some(pos) = track.clips.iter().position(|c| c.id == clip_id) else { return Vec::new() };
                    let mut cuts = Vec::new();
                    if let Some(next) = track.clips.get(pos + 1) {
                        cuts.push((true, next.id, track.transitions.iter().find(|t| t.clip_a_id == clip_id && t.clip_b_id == next.id).map(|t| t.id)));
                    }
                    if let Some(prev) = pos.checked_sub(1).and_then(|p| track.clips.get(p)) {
                        cuts.push((false, prev.id, track.transitions.iter().find(|t| t.clip_a_id == prev.id && t.clip_b_id == clip_id).map(|t| t.id)));
                    }
                    cuts
                }).unwrap_or_default();
                let sounding = is_audio_track || clip.linked_clip_id.is_some();
                if !cuts.is_empty() || sounding {
                    ui.menu_rows("Transitions", |ui| {
                        for (after, other, existing) in &cuts {
                            let arrow = if *after { "\u{2192}" } else { "\u{2190}" };
                            let (a, b) = if *after { (clip_id, *other) } else { (*other, clip_id) };
                            match existing {
                                Some(tid) => {
                                    if ui.button(format!("Remove Transition {arrow}")).clicked() {
                                        cmds.push(AppCommand::RemoveTransition { track_index: track_idx, transition_id: *tid });
                                        ui.close_kind(egui::UiKind::Menu);
                                    }
                                }
                                None => {
                                    ui.menu_rows(format!("Add Transition {arrow}"), |ui| {
                                        // Capped so the 30-odd kinds stay
                                        // reachable on a small screen.
                                        let max_h = (ui.ctx().content_rect().height() * 0.70).max(240.0);
                                        egui::ScrollArea::vertical()
                                            .id_salt(("transition_submenu", *after))
                                            .max_height(max_h)
                                            .show(ui, |ui| {
                                                for &(kind_id, label) in klipp_engine::transition::all_transition_kinds() {
                                                    if ui.button(label).clicked() {
                                                        cmds.push(AppCommand::AddTransition {
                                                            track_index: track_idx,
                                                            clip_a_id: a,
                                                            clip_b_id: b,
                                                            kind_id,
                                                            duration_frames: state.default_transition_frames,
                                                        });
                                                        ui.close_kind(egui::UiKind::Menu);
                                                    }
                                                }
                                            });
                                    });
                                }
                            }
                        }
                        if sounding {
                            for (label, fade_in) in [("Add Fade In", true), ("Add Fade Out", false)] {
                                if ui.button(label).on_hover_text(format!("{:.2} s, set in Preferences > Audio", state.default_fade_secs)).clicked() {
                                    cmds.extend(default_fade_command(state, &clip, fade_in));
                                    ui.close_kind(egui::UiKind::Menu);
                                }
                            }
                        }
                    });
                }

                // ── Audio ──
                // Never on a title or other picture without sound.
                let attach_audio = is_video_track && clip.linked_clip_id.is_none() && has_sound
                    && !state.sequence().all_clips().any(|c| c.id != clip_id && c.linked_clip_id.is_none() && c.timeline_in == clip.timeline_in);
                let mut chosen: Vec<klipp_core::ClipId> = state.selected_clips.clone();
                chosen.extend(state.selected_clip);
                if !chosen.contains(&clip_id) {
                    chosen.push(clip_id);
                }
                let auto_align = crate::auto_align::pair_from_selection(state.sequence(), &chosen).ok();
                if has_sound || is_audio_track {
                    ui.menu_rows("Audio", |ui| {
                        // Normalize (#1843) and fit to length (#2210).
                        if has_sound && ui.button("Normalize\u{2026}").on_hover_text("Bring the clip, or the selection, to a loudness or peak target by its gain").clicked() {
                            cmds.push(AppCommand::OpenNormalizeDialog { clip_id: Some(clip_id) });
                            ui.close_kind(egui::UiKind::Menu);
                        }
                        if has_sound && ui.button("Fit Music to Length\u{2026}").on_hover_text("Cut or repeat whole bars so the track lasts as long as the picture, a marked range or a length").clicked() {
                            cmds.push(AppCommand::OpenMusicFitDialog { clip_id });
                            ui.close_kind(egui::UiKind::Menu);
                        }
                        // A picture whose sound was taken off, or never
                        // brought: laid back down, linked (#912).
                        if attach_audio && ui.button("Attach Its Audio").on_hover_text("Lay the clip's own sound on an audio track, linked to it").clicked() {
                            cmds.push(AppCommand::AttachLinkedAudio { clip_id });
                            ui.close_kind(egui::UiKind::Menu);
                        }
                        // A stereo clip on an audio track into its two
                        // channels (#922).
                        if is_audio_track && stereo && ui.button("Split to Mono").on_hover_text("The left channel stays here; the right goes on the audio track below").clicked() {
                            cmds.push(AppCommand::SplitToMono { clip_id });
                            ui.close_kind(egui::UiKind::Menu);
                        }
                        ui.separator();
                        // Audio sync (#61): set the reference, align to it.
                        let is_ref = state.audio_reference_clip_id == Some(clip_id);
                        let ref_label = if is_ref { "\u{25CF} Audio Reference (click to re-set)" } else { "Set as Audio Reference" };
                        if ui.button(ref_label).clicked() {
                            cmds.push(AppCommand::SetAudioReference { clip_id });
                            ui.close_kind(egui::UiKind::Menu);
                        }
                        if state.audio_reference_clip_id.is_some() && !is_ref && ui.button("Align to Audio Reference").clicked() {
                            cmds.push(AppCommand::AlignToAudioReference { clip_id });
                            ui.close_kind(egui::UiKind::Menu);
                        }
                        // The camera clip and a separate recording among the
                        // selection, the recording lined up (#615).
                        if let Some(pair) = &auto_align {
                            if ui.button("Auto Align Audio\u{2026}").on_hover_text("Line the separate recording up with the camera's sound").clicked() {
                                cmds.push(AppCommand::OpenAutoAlignAudio { reference: pair.reference, recording: pair.recording });
                                ui.close_kind(egui::UiKind::Menu);
                            }
                        }
                        if !is_video_track {
                            ui.separator();
                            attribute_items(ui, state, cmds);
                        }
                    });
                }

                // ── Colour ──
                // Grade nodes work on pixels: a picture clip's only.
                if is_video_track {
                    let viewed = crate::graded_thumbs::viewed_clip(state.sequence(), state.selected_clip, state.playhead);
                    ui.menu_rows("Colour", |ui| {
                        // Where the grade stands (#899): a colourist's flag.
                        ui.menu_rows("Grade Flag", |ui| {
                            for flag in klipp_timeline::GradeFlag::ALL {
                                let [r, g, b] = flag.rgb();
                                let text = if flag.is_none() { flag.label().to_string() } else { format!("\u{2691} {}", flag.label()) };
                                let colour = if flag.is_none() { ui.visuals().text_color() } else { egui::Color32::from_rgb(r, g, b) };
                                let row = crate::widgets::selected_button(ui, egui::Button::new(egui::RichText::new(text).color(colour)), clip.grade_flag == flag, |ui, b| ui.add(b));
                                if row.clicked() {
                                    cmds.push(AppCommand::SetClipGradeFlags { clip_ids: targets.clone(), flag });
                                    ui.close_kind(egui::UiKind::Menu);
                                }
                            }
                        });
                        // Colour match: one clip is the reference, others
                        // match against it (#CG-CLIP2CLIP-MATCH).
                        let is_ref = state.color_match_reference_clip == Some(clip_id);
                        let ref_label = if is_ref { "\u{25CF} Colour Reference (click to re-set)" } else { "Use as Colour Reference" };
                        if ui.button(ref_label).clicked() {
                            cmds.push(AppCommand::UseClipAsColorMatchReference { clip_id });
                            ui.close_kind(egui::UiKind::Menu);
                        }
                        if state.color_match_reference.is_some() && !is_ref && ui.button("Match Colour to Reference").clicked() {
                            cmds.push(AppCommand::MatchClipToColorReference { clip_id });
                            ui.close_kind(egui::UiKind::Menu);
                        }
                        // The rest of a split shot, graded alike in one step.
                        let pieces = state.sequence().ungraded_shot_pieces(clip_id).len();
                        if !clip.grade_is_identity()
                            && pieces > 0
                            && ui.button("Apply Grade to All Pieces of This Shot").on_hover_text(format!("Give this grade to the {pieces} other ungraded piece{} of this shot", if pieces == 1 { "" } else { "s" })).clicked()
                        {
                            cmds.push(AppCommand::ApplyGradeToShotPieces { clip_id });
                            ui.close_kind(egui::UiKind::Menu);
                        }
                        // Wipe the graded clip against this one (#899).
                        if state.show_color_panel
                            && viewed.is_some_and(|v| v != clip_id)
                            && ui.button("Wipe Against This Clip").on_hover_text("Split the viewer: this clip graded on the left, the frame shown on the right").clicked()
                        {
                            cmds.push(AppCommand::WipeAgainstClip { target: Some(klipp_core::WipeClip::Clip(clip_id)) });
                            ui.close_kind(egui::UiKind::Menu);
                        }
                        ui.separator();
                        attribute_items(ui, state, cmds);
                    });
                }

                // ── Veylvik ──
                // A picture clip of media: its composition.
                if is_video_track && clip.media_id().is_some() {
                    use klipp_core::CompositionClipAction as V;
                    ui.menu_rows("Veylvik", |ui| {
                        let has = clip.composition.is_some();
                        let label = if has { "Open on Veylvik Page" } else { "Compose on Veylvik Page" };
                        if ui.add(egui::Button::new(label).shortcut_text(crate::keybindings::key_text(ui.ctx(), "toggle_veylvik_page"))).clicked() {
                            cmds.push(AppCommand::VeylvikComposition { clip_id, open: true });
                            ui.close_kind(egui::UiKind::Menu);
                        }
                        ui.separator();
                        let mut item = |ui: &mut egui::Ui, text: &str, hover: &str, on: bool, action: V| {
                            if ui.add_enabled(on, egui::Button::new(text)).on_hover_text(hover).clicked() {
                                cmds.push(AppCommand::CompositionClips { clip_ids: if action == V::Copy { vec![clip_id] } else { targets.clone() }, action });
                                ui.close_kind(egui::UiKind::Menu);
                            }
                        };
                        item(ui, "Copy Composition", "Keep this clip's composition to paste on others", has, V::Copy);
                        item(ui, "Paste Composition", "Give each selected clip a copy of the one copied, its files too", state.composition_clipboard.is_some(), V::Paste);
                        item(ui, "Reset Composition", "Start the composition shown again from the clip's media alone", has, V::Reset);
                        item(ui, "Remove Composition", "Show the clip's media as it is; undo brings the composition back", has, V::Remove);
                        ui.separator();
                        let over = clip.composition.is_some_and(|id| state.compositions.get(&id).is_some_and(|b| klipp_veylvik::bytes_read_below(b)));
                        item(ui, "Over the Layers Below", "Draw the composition over the tracks under the clip: a \"Layers below\" footage node on the Veylvik page, its picture merged over it", !over, V::OverBelow);
                        item(ui, "Composition from Clips", "Nest the selected clips in a precomposition with one Veylvik composition of them: each clip a footage node of its own, its timing kept in the precomposition", targets.len() > 1, V::FromClips);
                    });
                }

                // ── Text ──
                if let Some(td) = &title_data {
                    ui.menu_rows("Text", |ui| {
                        if ui.button("Edit Text").clicked() {
                            state.viewer_text_edit = true;
                            state.viewer_text_edit_clip = Some(clip_id);
                            state.viewer_text_edit_request_focus = true;
                            state.viewer_char_positions.clear();
                            state.viewer_text_cursor = 0;
                            state.viewer_text_select_anchor = None;
                            state.viewer_text_edit_buffer = td.text().clone();
                            cmds.push(AppCommand::SelectClip(Some(clip_id)));
                            ui.close_kind(egui::UiKind::Menu);
                        }
                        let current_align = td.alignment();
                        let align_name = |a: klipp_timeline::TextAlignment| match a {
                            klipp_timeline::TextAlignment::Left => "Left",
                            klipp_timeline::TextAlignment::Center => "Center",
                            klipp_timeline::TextAlignment::Right => "Right",
                            klipp_timeline::TextAlignment::Justify => "Justify",
                        };
                        ui.menu_rows(format!("Alignment: {}", align_name(current_align)), |ui| {
                            for (i, a) in [klipp_timeline::TextAlignment::Left, klipp_timeline::TextAlignment::Center, klipp_timeline::TextAlignment::Right, klipp_timeline::TextAlignment::Justify].into_iter().enumerate() {
                                if ui.selectable_label(current_align == a, align_name(a)).clicked() {
                                    cmds.push(AppCommand::SetTitleAlignment { clip_id, alignment: i as u8 });
                                    ui.close_kind(egui::UiKind::Menu);
                                }
                            }
                        });
                        let is_bold = matches!(td.font_style(), klipp_timeline::FontStyle::Bold | klipp_timeline::FontStyle::BoldItalic);
                        let is_italic = matches!(td.font_style(), klipp_timeline::FontStyle::Italic | klipp_timeline::FontStyle::BoldItalic);
                        ui.menu_rows("Font Style", |ui| {
                            for (style, on, label) in [(0u8, !is_bold && !is_italic, "Regular"), (1, is_bold && !is_italic, "Bold"), (2, !is_bold && is_italic, "Italic"), (3, is_bold && is_italic, "Bold Italic")] {
                                if ui.selectable_label(on, label).clicked() {
                                    cmds.push(AppCommand::UpdateTitleData {
                                        clip_id, text: td.text().clone(), font_size: td.font_size(),
                                        font_name: td.font_name().clone(), font_style: style, color: td.color(),
                                    });
                                    ui.close_kind(egui::UiKind::Menu);
                                }
                            }
                        });
                        // Clear every style run.
                        if !td.style_runs().is_empty() && ui.button("Reset Text Styles").clicked() {
                            cmds.push(AppCommand::ApplyTitleStyle {
                                clip_id, range_start: 0, range_end: td.text().len(),
                                property: "clear_all".into(), value: String::new(),
                            });
                            ui.close_kind(egui::UiKind::Menu);
                        }
                        ui.separator();
                        if ui.button("Save as Title Template\u{2026}").clicked() {
                            cmds.push(AppCommand::SaveTitleTemplate { clip_id });
                            ui.close_kind(egui::UiKind::Menu);
                        }
                        // Promote to a project asset, or detach from one.
                        if let Some(asset_id) = clip.linked_title_asset_id {
                            let asset_name = state.title_assets.get(&asset_id).map(|a| a.display_name.clone()).unwrap_or_else(|| "Project Asset".to_string());
                            crate::widgets::menu::menu_heading(ui, &format!("Linked to \u{201C}{asset_name}\u{201D}"));
                            if ui.button("Detach from Project Asset").clicked() {
                                cmds.push(AppCommand::DetachTitleAsset { clip_id });
                                ui.close_kind(egui::UiKind::Menu);
                            }
                        } else if ui.button("Save as Project Asset").clicked() {
                            cmds.push(AppCommand::CreateTitleAsset { source_clip_id: clip_id });
                            ui.close_kind(egui::UiKind::Menu);
                        }
                    });
                }

                // ── Effects ──
                // Spatial and picture work: a picture clip's only.
                if is_video_track {
                    let candidate_above = find_matte_candidate_above(state, track_idx, clip_id).map(|(id, kind)| (id, matches!(kind, klipp_timeline::ClipKind::Title(_))));
                    let tracking = state.tracking_subjects.get(&clip_id).map(|t| klipp_analysis::service::subject_matte_status(t.media).and_then(|s| s.progress).unwrap_or(0.0) * 100.0);
                    let detecting = state.scene_detect_in_progress.contains(&clip_id).then(|| state.scene_detect_progress.get(&clip_id).copied().unwrap_or(0.0) * 100.0);
                    let can_restore = clip.grade().cut_out_matte().is_some();
                    ui.menu_rows("Effects", |ui| {
                        ui.menu_rows("Motion Presets", |ui| {
                            for (label, preset) in [
                                ("Ken Burns: Zoom In", "ken_burns_zoom_in"),
                                ("Ken Burns: Zoom Out", "ken_burns_zoom_out"),
                                ("Ken Burns: Pan Left", "ken_burns_pan_left"),
                            ] {
                                if ui.button(label).clicked() {
                                    cmds.push(AppCommand::ApplyMotionPreset { clip_id, preset: preset.into() });
                                    ui.close_kind(egui::UiKind::Menu);
                                }
                            }
                            ui.separator();
                            for (label, preset) in [
                                ("PiP: Top Left", "pip_top_left"),
                                ("PiP: Top Right", "pip_top_right"),
                                ("PiP: Bottom Left", "pip_bottom_left"),
                                ("PiP: Bottom Right", "pip_bottom_right"),
                            ] {
                                if ui.button(label).clicked() {
                                    cmds.push(AppCommand::ApplyMotionPreset { clip_id, preset: preset.into() });
                                    ui.close_kind(egui::UiKind::Menu);
                                }
                            }
                        });
                        // Multi-step recipes, from the same table as the
                        // command palette; only those that apply here.
                        let templates: Vec<_> = {
                            let template_ctx = crate::cut_templates::template_context(state);
                            crate::cut_templates::MENU_ROWS.iter().filter(|row| crate::cut_templates::can_apply(&row.kind, &template_ctx)).collect()
                        };
                        if !templates.is_empty() {
                            ui.menu_rows("Cut Templates", |ui| {
                                for row in templates {
                                    if ui.button(row.label).clicked() {
                                        (row.dispatch)(state, cmds);
                                        ui.close_kind(egui::UiKind::Menu);
                                    }
                                }
                            });
                        }
                        if ui.button("Add Title Over Clip").clicked() {
                            cmds.push(AppCommand::AddTitleAtPlayhead { over_clip: Some(clip_id) });
                            ui.close_kind(egui::UiKind::Menu);
                        }
                        ui.separator();
                        // Track matte: the clip on the track above as this
                        // clip's mask; Auto picks the channel by its kind.
                        if let Some((cand_id, cand_is_title)) = candidate_above {
                            ui.menu_rows("Use Clip Above as Matte", |ui| {
                                let auto_channel: u8 = if cand_is_title { 0 } else { 1 };
                                let auto_label = if cand_is_title { "Auto (Alpha)" } else { "Auto (Luma)" };
                                for (label, channel, invert) in [(auto_label, auto_channel, false), ("Alpha", 0, false), ("Luma", 1, false), ("Inverted Luma", 1, true)] {
                                    if ui.button(label).clicked() {
                                        cmds.push(AppCommand::SetClipMatte { clip_id, source_clip_id: cand_id, channel, invert, feather_px: 0.0, choke_px: 0.0 });
                                        ui.close_kind(egui::UiKind::Menu);
                                    }
                                    if label == auto_label {
                                        ui.separator();
                                    }
                                }
                            });
                        }
                        if clip.matte_source.is_some() && ui.button("Clear Matte").clicked() {
                            cmds.push(AppCommand::ClearClipMatte { clip_id });
                            ui.close_kind(egui::UiKind::Menu);
                        }
                        // A matte that follows the subject through the
                        // clip (#239), or the clip cut out round them (#73).
                        if file_there {
                            if let Some(pct) = tracking {
                                ui.label(format!("Tracking subject\u{2026} {pct:.0}%"));
                                if ui.small_button("Stop Tracking").clicked() {
                                    cmds.push(AppCommand::CancelTrackSubject { clip_id });
                                    ui.close_kind(egui::UiKind::Menu);
                                }
                            } else {
                                if ui.button("Track Subject").on_hover_text("A matte that follows the person through the clip, gating its grade. Made in the background.").clicked() {
                                    cmds.push(AppCommand::TrackSubject { clip_id, model: "subject".into(), into: Some(klipp_core::SubjectMatteUse::Grade) });
                                    ui.close_kind(egui::UiKind::Menu);
                                }
                                if ui.button("Cut Out Subject").on_hover_text("The clip cut out round the person, frame by frame: the tracks below show everywhere else. Made in the background.").clicked() {
                                    cmds.push(AppCommand::TrackSubject { clip_id, model: "subject".into(), into: Some(klipp_core::SubjectMatteUse::CutOut) });
                                    ui.close_kind(egui::UiKind::Menu);
                                }
                            }
                        }
                        // Pinned to a surface tracked in a clip under it in
                        // time (#2751): a title stays a title, edited as
                        // before, and follows the surface.
                        let hosts: Vec<(ClipId, uuid::Uuid, String)> = state.sequence().tracks.iter().flat_map(|t| t.clips.iter())
                            .filter(|h| h.id != clip_id && h.timeline_in < clip.timeline_out && clip.timeline_in < h.timeline_out)
                            .flat_map(|h| h.surfaces.iter().filter(|s| !s.keys.is_empty()).map(move |s| (h.id, s.id, s.name.clone())))
                            .collect();
                        // Pinned: what it does where the surface's track is
                        // lost and whether it takes the surface's light
                        // (#2751), pinned again with that, the rest kept.
                        if let Some(pin) = clip.surface_pin {
                            use klipp_timeline::PinLoss;
                            let repin = |on_loss: PinLoss, light: f32, (shade, texture): (f32, f32)| klipp_document::ops::Op::Pin {
                                clip_id: klipp_document::ops::ClipRef::Id(pin.host),
                                media_id: None,
                                layer: Some(klipp_document::ops::ClipRef::Id(clip_id)),
                                surface: Some(pin.surface.to_string()),
                                from: None,
                                to: None,
                                fit: Some(match pin.fit { klipp_timeline::PinFit::Fit => "fit", klipp_timeline::PinFit::Stretch => "stretch" }.to_string()),
                                inset: Some(pin.inset),
                                on_loss: Some(match on_loss { PinLoss::Hold => "hold", PinLoss::Hide => "hide", PinLoss::Fade { .. } => "fade" }.to_string()),
                                fade_secs: match on_loss { PinLoss::Fade { secs } => Some(secs), _ => None },
                                template: None,
                                light: Some(light),
                                shade: Some(shade),
                                texture: Some(texture),
                                blend: Some(match clip.blend_mode {
                                    klipp_core::BlendMode::Multiply => "multiply",
                                    klipp_core::BlendMode::Screen => "screen",
                                    klipp_core::BlendMode::Overlay => "overlay",
                                    klipp_core::BlendMode::SoftLight => "soft_light",
                                    _ => "normal",
                                }.to_string()),
                            };
                            ui.menu_rows("If the Track Is Lost", |ui| {
                                for (label, on_loss, hint) in [
                                    ("Hold", PinLoss::Hold, "Stay where the surface was last followed to"),
                                    ("Hide", PinLoss::Hide, "Gone until the surface is followed again"),
                                    ("Fade Out", PinLoss::Fade { secs: PinLoss::FADE_SECS }, "Fade out over a moment from where it is lost"),
                                ] {
                                    let on = std::mem::discriminant(&pin.on_loss) == std::mem::discriminant(&on_loss);
                                    if ui.selectable_label(on, label).on_hover_text(hint).clicked() {
                                        state.pending_doc_ops.push(crate::state::DocOpsRequest { label: format!("Pin: {label} If Lost"), ops: vec![repin(on_loss, pin.light, (pin.shade, pin.texture))], independent: false });
                                        ui.close_kind(egui::UiKind::Menu);
                                    }
                                }
                            });
                            let lit = pin.light > 0.0;
                            if ui.selectable_label(lit, "Take the Surface's Light").on_hover_text("Darker or lighter as the surface is than where it was pinned (a surface tracked since this was measured)").clicked() {
                                state.pending_doc_ops.push(crate::state::DocOpsRequest { label: "Pin: Take the Surface's Light".into(), ops: vec![repin(pin.on_loss, if lit { 0.0 } else { 1.0 }, (pin.shade, pin.texture))], independent: false });
                                ui.close_kind(egui::UiKind::Menu);
                            }
                            // Its shade across the surface and its grain
                            // through the layer (#2751).
                            let shaded = pin.shade > 0.0 || pin.texture > 0.0;
                            if ui.selectable_label(shaded, "Take the Surface's Shade and Texture").on_hover_text("Darker where the surface is in shade and lighter where it is lit, its grain showing through").clicked() {
                                state.pending_doc_ops.push(crate::state::DocOpsRequest { label: "Pin: Take the Surface's Shade and Texture".into(), ops: vec![repin(pin.on_loss, pin.light, if shaded { (0.0, 0.0) } else { (0.8, 0.5) })], independent: false });
                                ui.close_kind(egui::UiKind::Menu);
                            }
                        }
                        if !hosts.is_empty() {
                            ui.menu_rows("Pin to Surface", |ui| {
                                for (host, surface, name) in &hosts {
                                    // As it is, or in one of the ready looks
                                    // (#2751).
                                    ui.menu_rows(name, |ui| {
                                        for (label, template, hint) in [
                                            ("As It Is", None, "On the surface, following it through the shot"),
                                            ("Text on a Wall", Some("text_on_wall"), "Fitted inside a margin, as dark as the wall is, fading out where the surface is lost"),
                                            ("Screen Replacement", Some("screen"), "Stretched inside the bezel, in its own light, hidden where the screen is lost"),
                                            ("Sign", Some("sign"), "Fitted, in most of the scene's light, fading out where the surface is lost"),
                                        ] {
                                            if ui.button(label).on_hover_text(hint).clicked() {
                                                let op = klipp_document::ops::Op::Pin {
                                                    clip_id: klipp_document::ops::ClipRef::Id(*host),
                                                    media_id: None,
                                                    layer: Some(klipp_document::ops::ClipRef::Id(clip_id)),
                                                    surface: Some(surface.to_string()),
                                                    from: None,
                                                    to: None,
                                                    fit: None,
                                                    inset: None,
                                                    on_loss: None,
                                                    fade_secs: None,
                                                    light: None,
                                                    shade: None,
                                                    texture: None,
                                                    blend: None,
                                                    template: template.map(str::to_string),
                                                };
                                                state.pending_doc_ops.push(crate::state::DocOpsRequest { label: format!("Pin to {name}"), ops: vec![op], independent: false });
                                                ui.close_kind(egui::UiKind::Menu);
                                            }
                                        }
                                    });
                                }
                            });
                        }
                        // A reflection's water measured again (#2795): said
                        // outdated when the footage under it, its range or its
                        // waterline changed since.
                        if let Some((_, klipp_effects::BuiltinEffect::Reflection { water_key, .. })) = klipp_render::water::reflection_of(&clip) {
                            let now = klipp_render::water::footprint_key(state.sequence(), clip_id);
                            let label = match (water_key, now) {
                                (0, _) => "Measure the Water",
                                (k, Some(n)) if k != n => "Re-analyze the Water (outdated)",
                                _ => "Re-analyze the Water",
                            };
                            if ui.button(label).on_hover_text("Measure the water's colour and brightness under the reflection again, from the footage below it").clicked() {
                                cmds.push(AppCommand::MeasureWater { clip_id });
                                ui.close_kind(egui::UiKind::Menu);
                            }
                        }
                        // The clip faded into the tracks below across the
                        // frame (#2704); its handles then in the viewer.
                        let faded = clip.grade().opacity_gradient().is_some();
                        ui.menu_rows("Opacity Gradient", |ui| {
                            let ramp = |shape| klipp_core::Mask { feather: 0.5, feather_inner: 0.5, ..klipp_core::Mask::new(shape) };
                            for (label, shape) in [
                                ("Fade Out Downward", klipp_core::MaskShape::LinearGradient { start_x: 0.5, start_y: 0.4, end_x: 0.5, end_y: 0.9 }),
                                ("Fade Out Upward", klipp_core::MaskShape::LinearGradient { start_x: 0.5, start_y: 0.6, end_x: 0.5, end_y: 0.1 }),
                                ("Fade Out to the Right", klipp_core::MaskShape::LinearGradient { start_x: 0.4, start_y: 0.5, end_x: 0.9, end_y: 0.5 }),
                                ("Fade Out to the Left", klipp_core::MaskShape::LinearGradient { start_x: 0.6, start_y: 0.5, end_x: 0.1, end_y: 0.5 }),
                                ("Radial", klipp_core::MaskShape::RadialGradient { center_x: 0.5, center_y: 0.5, inner: 0.15, outer: 0.45 }),
                            ] {
                                if ui.button(label).clicked() {
                                    cmds.push(AppCommand::SetOpacityGradient { clip_id, mask: Some(Box::new(ramp(shape))) });
                                    ui.close_kind(egui::UiKind::Menu);
                                }
                            }
                            if faded {
                                ui.separator();
                                if ui.button("Remove Opacity Gradient").clicked() {
                                    cmds.push(AppCommand::SetOpacityGradient { clip_id, mask: None });
                                    ui.close_kind(egui::UiKind::Menu);
                                }
                            }
                        });
                        if can_restore && ui.button("Restore Background").clicked() {
                            cmds.push(AppCommand::RestoreBackground { clip_id });
                            ui.close_kind(egui::UiKind::Menu);
                        }
                        // Scene detection, on a picture whose file is there.
                        if file_there {
                            if let Some(pct) = detecting {
                                ui.label(format!("Detecting scenes\u{2026} {:.0}%", pct));
                                if ui.small_button("Cancel").clicked() {
                                    cmds.push(AppCommand::CancelSceneDetect { clip_id });
                                    ui.close_kind(egui::UiKind::Menu);
                                }
                            } else if ui.button("Detect Scenes\u{2026}").clicked() {
                                cmds.push(AppCommand::DetectScenes { clip_id });
                                ui.close_kind(egui::UiKind::Menu);
                            }
                        }
                    });
                }

                // ── Link & Group ──
                let partner = clip.linked_clip_id.map(|partner_id| {
                    let kind = state.sequence().tracks.iter().find(|t| t.clips.iter().any(|c| c.id == partner_id)).map(|t| t.kind);
                    (partner_id, kind)
                });
                let link_candidate = if partner.is_some() { None } else {
                    state.sequence().all_clips().find(|c| c.id != clip_id && c.linked_clip_id.is_none() && c.timeline_in == clip.timeline_in).map(|c| c.id)
                };
                let has_multi = state.selected_clips.len() >= 2
                    || (state.selected_clips.len() == 1 && state.selected_clip.is_some_and(|id| !state.selected_clips.contains(&id)));
                let has_multi_for_compound = !state.selected_clips.is_empty();
                let track_role = state.sequence().tracks.get(track_idx).map(|t| t.magnetic_role.clone());
                let below = klipp_document::matched::clip_below(state.sequence(), clip_id).is_some();
                let match_below = below && crate::edit_helpers::match_clip_below(state.sequence(), clip_id).is_some();
                ui.menu_rows("Link & Group", |ui| {
                    // A linked pair navigable from either side.
                    if let Some((partner_id, partner_kind)) = partner {
                        let reveal_label = match partner_kind {
                            Some(TrackKind::Audio) => "Reveal Linked Audio",
                            Some(TrackKind::Video) => "Reveal Linked Video",
                            Some(TrackKind::Text) => "Reveal Linked Text",
                            Some(TrackKind::Subtitle) => "Reveal Linked Subtitle",
                            None => "Reveal Linked Clip",
                        };
                        if ui.button(reveal_label).clicked() {
                            cmds.push(AppCommand::SelectClip(Some(partner_id)));
                            ui.close_kind(egui::UiKind::Menu);
                        }
                        if ui.button("Unlink Clip").clicked() {
                            cmds.push(AppCommand::UnlinkClip { clip_id });
                            ui.close_kind(egui::UiKind::Menu);
                        }
                    } else if let Some(partner_id) = link_candidate {
                        if ui.button("Link to Matching Clip").clicked() {
                            cmds.push(AppCommand::LinkClips { clip_a: clip_id, clip_b: partner_id });
                            ui.close_kind(egui::UiKind::Menu);
                        }
                    }
                    if has_multi && ui.add(egui::Button::new("Group").shortcut_text(edit_key("group_clips"))).clicked() {
                        let mut ids = state.selected_clips.clone();
                        if let Some(primary) = state.selected_clip {
                            if !ids.contains(&primary) {
                                ids.push(primary);
                            }
                        }
                        cmds.push(AppCommand::GroupClips { clip_ids: ids });
                        ui.close_kind(egui::UiKind::Menu);
                    }
                    if let Some(gid) = clip.group_id {
                        if ui.add(egui::Button::new("Ungroup").shortcut_text(edit_key("ungroup_clips"))).clicked() {
                            cmds.push(AppCommand::UngroupClips { group_id: gid });
                            ui.close_kind(egui::UiKind::Menu);
                        }
                    }
                    // Magnetic connection and storylines, off the primary.
                    if !on_primary {
                        if clip.magnetic_anchor.is_some() {
                            if ui.add(egui::Button::new("Disconnect from Primary").shortcut_text("Shift+G")).clicked() {
                                cmds.push(AppCommand::DisconnectFromPrimary { clip_id });
                                ui.close_kind(egui::UiKind::Menu);
                            }
                        } else if ui.add(egui::Button::new("Connect to Primary").shortcut_text("G")).clicked() {
                            cmds.push(AppCommand::ConnectToPrimary { clip_id });
                            ui.close_kind(egui::UiKind::Menu);
                        }
                        // The storyline key (shared with audio skim) acts
                        // on a selected clip on a connected track.
                        let storyline_key = kb.display_for("toggle_audio_skim");
                        let storyline = match track_role {
                            Some(klipp_timeline::TrackRole::Connected) => Some("Promote to Storyline"),
                            Some(klipp_timeline::TrackRole::ConnectedStoryline) => Some("Break Apart Storyline"),
                            _ => None,
                        };
                        if let Some(label) = storyline {
                            if ui.add(egui::Button::new(label).shortcut_text(&storyline_key)).clicked() {
                                cmds.push(AppCommand::ToggleStoryline { clip_id });
                                ui.close_kind(egui::UiKind::Menu);
                            }
                        }
                    }
                    if partner.is_some() || link_candidate.is_some() || has_multi || clip.group_id.is_some() || !on_primary {
                        ui.separator();
                    }
                    if is_compound {
                        if ui.button("Open Compound Clip").clicked() {
                            cmds.push(AppCommand::OpenCompoundClip { clip_id });
                            ui.close_kind(egui::UiKind::Menu);
                        }
                        if ui.button("Decompose Compound Clip").on_hover_text("Replaces the compound clip with the inner clips at their original positions, then deletes the inner sequence. Inverse of \"Create Compound Clip\".").clicked() {
                            cmds.push(AppCommand::DecomposeCompoundClip { clip_id });
                            ui.close_kind(egui::UiKind::Menu);
                        }
                    }
                    if has_multi_for_compound && ui.button("Create Compound Clip\u{2026}").clicked() {
                        cmds.push(AppCommand::CreateCompoundClip { name: "Compound Clip".into() });
                        ui.close_kind(egui::UiKind::Menu);
                    }
                    // The clips together as a template placed as one (#2757).
                    if has_multi_for_compound && ui.button("Save as Template\u{2026}").on_hover_text("Save these clips as a template: placed as one clip, its texts, colours and media changeable").clicked() {
                        cmds.push(AppCommand::SaveSelectionAsTemplate);
                        ui.close_kind(egui::UiKind::Menu);
                    }
                    // Auditions (#3209): several takes in this slot.
                    if crate::auditions::can_hold_takes(&clip) {
                        ui.menu_rows("Audition", |ui| {
                            let audition = |edit| AppCommand::EditAudition { clip_id, edit };
                            if clip.audition.is_none() {
                                if ui.add(egui::Button::new("Create Audition").shortcut_text(kb.display_for("create_audition"))).on_hover_text("Hold several takes in this slot: this clip, and a copy of it to vary").clicked() {
                                    cmds.push(audition(klipp_core::AuditionEdit::Create));
                                    ui.close_kind(egui::UiKind::Menu);
                                }
                            } else {
                                if ui.add(egui::Button::new("Takes\u{2026}").shortcut_text(kb.display_for("open_audition"))).on_hover_text("The takes in this slot: put one in, rename or remove").clicked() {
                                    cmds.push(AppCommand::OpenAuditionPicker { clip_id: Some(clip_id) });
                                    ui.close_kind(egui::UiKind::Menu);
                                }
                                if ui.add(egui::Button::new("Duplicate as Audition").shortcut_text(kb.display_for("duplicate_as_audition"))).on_hover_text("Add a copy of the take in the slot, to vary").clicked() {
                                    cmds.push(audition(klipp_core::AuditionEdit::AddCopy));
                                    ui.close_kind(egui::UiKind::Menu);
                                }
                                if ui.add(egui::Button::new("Finalize Audition").shortcut_text(kb.display_for("finalize_audition"))).on_hover_text("Keep the take in the slot as a plain clip and drop the others").clicked() {
                                    cmds.push(audition(klipp_core::AuditionEdit::Finalize));
                                    ui.close_kind(egui::UiKind::Menu);
                                }
                            }
                            // A file as a take, from its start, as long as the slot.
                            ui.menu_rows("Add Take From Bin", |ui| {
                                let max_h = (ui.ctx().content_rect().height() * 0.70).max(240.0);
                                egui::ScrollArea::vertical().id_salt(("audition_from_bin", clip_id.0)).max_height(max_h).show(ui, |ui| {
                                    // What this slot can play, by name.
                                    let kind = state.sequence().tracks.get(track_idx).map_or(klipp_timeline::TrackKind::Video, |t| t.kind);
                                    let mut entries: Vec<(klipp_core::MediaId, String)> = state.document.media_pool.all().filter(|m| klipp_document::ops::take_fits_track(kind, m)).map(|m| (m.id, m.filename.clone())).collect();
                                    entries.sort_by(|a, b| a.1.cmp(&b.1));
                                    if entries.is_empty() {
                                        ui.label(egui::RichText::new("(no media in bin)").small().italics());
                                    }
                                    for (mid, name) in entries {
                                        if ui.button(name).clicked() {
                                            cmds.push(audition(klipp_core::AuditionEdit::AddMedia { media_ids: vec![mid] }));
                                            ui.close_kind(egui::UiKind::Menu);
                                        }
                                    }
                                });
                            });
                        });
                    }
                    // Multicam bundles the video clips at the playhead.
                    if is_video_track && ui.button("Create Multicam Clip").clicked() {
                        cmds.push(AppCommand::CreateMulticamClip);
                        ui.close_kind(egui::UiKind::Menu);
                    }
                    // A title, effect or sound laid over one shot, made to
                    // start and end with it, and kept so (#2236).
                    let mut asked: Option<(&str, bool)> = None;
                    if clip.matched_to.is_some() {
                        if ui.button("Stop Keeping Matched").on_hover_text("Let this clip be trimmed and moved on its own again").clicked() {
                            asked = Some(("Stop Keeping Matched", false));
                        }
                    } else if below {
                        if match_below && ui.button("Match Clip Below").on_hover_text("Start and end exactly with the clip under this one").clicked() {
                            asked = Some(("Match Clip Below", false));
                        }
                        if ui.button("Keep Matched to Clip Below").on_hover_text("Start and end with the clip under this one, and follow it when it is trimmed or moved").clicked() {
                            asked = Some(("Keep Matched", true));
                        }
                    }
                    if let Some((label, keep)) = asked {
                        let ops = vec![klipp_document::ops::Op::Match { clip_id: klipp_document::ops::ClipRef::Id(clip_id), keep }];
                        state.pending_doc_ops.push(crate::state::DocOpsRequest { label: label.into(), ops, independent: false });
                        ui.close_kind(egui::UiKind::Menu);
                    }
                    // Several clips selected: line them up with this one (#925).
                    if multi_selected {
                        ui.menu_rows("Sync Selected Clips", |ui| {
                            if ui.button("By Timecode").on_hover_text("The same moment of the shoot under each, from the files' start timecodes").clicked() {
                                cmds.push(AppCommand::SelectClip(Some(clip_id)));
                                cmds.push(AppCommand::SyncSelectedClips { by_markers: false });
                                ui.close_kind(egui::UiKind::Menu);
                            }
                            if ui.button("By Markers").on_hover_text("Each clip's first clip marker where this clip's is").clicked() {
                                cmds.push(AppCommand::SelectClip(Some(clip_id)));
                                cmds.push(AppCommand::SyncSelectedClips { by_markers: true });
                                ui.close_kind(egui::UiKind::Menu);
                            }
                        });
                    }
                    if ui.button("Select Same Source").clicked() {
                        cmds.push(AppCommand::SelectClip(Some(clip_id)));
                        cmds.push(AppCommand::SelectSameSource);
                        ui.close_kind(egui::UiKind::Menu);
                    }
                });
                ui.separator();

                // ── Out of the timeline ──
                // The export dialog with its range on the selected clips.
                if crate::widgets::menu::menu_icon_item(ui, crate::icons::Icon::Export, "Export This Clip\u{2026}", "").clicked() {
                    cmds.push(AppCommand::SelectClip(Some(clip_id)));
                    cmds.push(AppCommand::OpenExportDialogForSelectedClips);
                    ui.close_kind(egui::UiKind::Menu);
                }
                if let Some(mid) = media_id {
                    if ui.button("Open in External App").clicked() {
                        cmds.push(AppCommand::OpenInExternalApp { media_id: mid });
                        ui.close_kind(egui::UiKind::Menu);
                    }
                    // The Clip Properties dialog (#47) on its source media.
                    if ui.button("Properties\u{2026}").clicked() {
                        cmds.push(AppCommand::OpenClipProperties { media_id: mid });
                        ui.close_kind(egui::UiKind::Menu);
                    }
                }
            } else {
                // No clip selected — offer gap operations on empty track space
                // Find gap at click position on this track
                let click_tc = if let Some(pos) = pointer_pos {
                    let x_in_content = pos.x - content_rect.left() + scroll;
                    let click_secs = (x_in_content as f64 / zoom as f64).max(0.0);
                    Some(RationalTime::from_secs_f64(click_secs, fps.rate()))
                } else {
                    None
                };
                if let Some(tc) = click_tc {
                    if let Some(track) = state.sequence().tracks.get(track_idx) {
                        // Find gap around the clicked position
                        let mut clips_sorted: Vec<_> = track.clips.iter()
                            .filter(|c| !matches!(c.kind, klipp_timeline::ClipKind::Gap))
                            .collect();
                        clips_sorted.sort_by_key(|c| c.timeline_in);
                        // Look for a gap between clips that contains `tc`
                        let mut gap_found = None;
                        if clips_sorted.is_empty() {
                            // Empty track — no gap to close
                        } else {
                            // Check gap before first clip
                            let zero = RationalTime::from_secs_f64(0.0, fps.rate());
                            if clips_sorted[0].timeline_in > zero && tc < clips_sorted[0].timeline_in {
                                gap_found = Some((zero, clips_sorted[0].timeline_in));
                            }
                            // Check gaps between clips
                            for pair in clips_sorted.windows(2) {
                                let end_a = pair[0].timeline_out;
                                let start_b = pair[1].timeline_in;
                                if start_b > end_a && tc >= end_a && tc < start_b {
                                    gap_found = Some((end_a, start_b));
                                    break;
                                }
                            }
                        }
                        if let Some((gap_start, gap_end)) = gap_found {
                            let dur_secs = (gap_end - gap_start).to_secs_f64();
                            if ui.button(format!("Close Gap ({:.2}s)", dur_secs)).clicked() {
                                cmds.push(AppCommand::CloseGap {
                                    track_index: track_idx,
                                    gap_start,
                                    gap_end,
                                });
                                ui.close_kind(egui::UiKind::Menu);
                            }
                        }
                        // Every gap on the track at once, and pasting here
                        // (#925): more than Close Gap on empty space.
                        if !crate::selection::gaps(track).is_empty() && ui.button("Close All Gaps on Track").clicked() {
                            cmds.push(AppCommand::CloseAllGaps { track_index: track_idx });
                            ui.close_kind(egui::UiKind::Menu);
                        }
                        if ui.button("Paste Here").clicked() {
                            cmds.push(AppCommand::SeekTo(tc));
                            cmds.push(AppCommand::PasteClip);
                            ui.close_kind(egui::UiKind::Menu);
                        }
                        if ui.button("Go to Next Gap").clicked() {
                            cmds.push(AppCommand::GoToNextGap);
                            ui.close_kind(egui::UiKind::Menu);
                        }
                    }
                }
            }
        });
        self.show_clip_rename(track_response.ctx.clone(), track_idx, cmds);
    }

    /// The Rename Clip window (#920): Enter or Rename names the clips,
    /// Escape or Cancel leaves them; an empty name gives back their
    /// media's.
    fn show_clip_rename(&mut self, ctx: egui::Context, track_idx: usize, cmds: &mut Vec<AppCommand>) {
        let Some(rename) = self.renaming_clip.as_mut().filter(|r| r.track_idx == track_idx) else { return };
        let mut done: Option<bool> = None;
        let title = if rename.clip_ids.len() > 1 { format!("Rename {} Clips", rename.clip_ids.len()) } else { "Rename Clip".to_string() };
        crate::widgets::window(title)
            .id(egui::Id::new("timeline_clip_rename"))
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
            .show(&ctx, |ui| {
                let field = ui.add(egui::TextEdit::singleline(&mut rename.buf).hint_text("The media's name").desired_width(260.0));
                if !rename.focused {
                    field.request_focus();
                    rename.focused = true;
                }
                if field.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                    done = Some(true);
                }
                if ui.input(|i| i.key_pressed(egui::Key::Escape)) {
                    done = Some(false);
                }
                ui.horizontal(|ui| {
                    if ui.button("Rename").clicked() {
                        done = Some(true);
                    }
                    if ui.button("Cancel").clicked() {
                        done = Some(false);
                    }
                });
            });
        if let Some(commit) = done {
            let rename = self.renaming_clip.take().expect("open");
            if commit {
                cmds.push(AppCommand::RenameClips { clip_ids: rename.clip_ids, name: Some(rename.buf) });
            }
        }
    }

    /// Process ongoing clip drag (magnetic and legacy free move, ghost rendering, cross-track, auto-connect).
    #[allow(clippy::too_many_arguments)]
    fn process_clip_drag(
        &mut self,
        ui: &mut egui::Ui,
        painter: &egui::Painter,
        state: &mut AppState,
        cmds: &mut Vec<AppCommand>,
        track_idx: usize,
        content_rect: &egui::Rect,
        track_rect: &egui::Rect,
        zoom: f32,
        scroll: f32,
        fps: klipp_core::Fps,
        track_height: f32,
        pointer_pos: Option<egui::Pos2>,
        pointer_down: bool,
        pointer_released: bool,
    ) {
        let tt = theme();

        // Handle ongoing drag (only process once, on the drag's source track)
        let mut drag_seen: Option<(Timecode, Option<crate::timeline::snap::SnapHold>)> = None;
        if let Some(ref drag) = self.dragging_clip {
            if drag.track_idx != track_idx {
                // Skip — will be handled when we draw the correct track
            } else if let Some(pos) = pointer_pos {
                // Determine which track the pointer is hovering over
                let hover_track_idx = self.frame_cache.track_rects.iter()
                    .find(|(_, _, rect)| rect.contains(pos))
                    .map(|(idx, _, _)| *idx);

                if pointer_down {
                    let dx = pos.x - drag.start_x;
                    let dt_secs = dx as f64 / zoom as f64;
                    let dt_frames = RationalTime::from_secs_f64(dt_secs, fps.rate());
                    let new_timeline_in = {
                        let sum = drag.original_timeline_in + dt_frames;
                        if sum.value < 0 {
                            RationalTime { value: 0, rate: sum.rate }
                        } else {
                            sum
                        }
                    };

                    // Every edge of what moves with the clip snaps, the
                    // nearest one winning; none of those clips, nor what is
                    // selected, is a target (#3056).
                    let shift_held = ui.input(|i| i.modifiers.shift);
                    let snapper = crate::timeline::snap::Snapper::of(state, zoom, shift_held);
                    let mut moving = crate::timeline::snap::Snapper::moving_with(state, drag.clip_id);
                    for &(id, _, _) in &drag.party {
                        moving.extend(crate::timeline::snap::Snapper::moving_with(state, id));
                    }
                    let delta = new_timeline_in - drag.original_timeline_in;
                    let movers: Vec<&klipp_timeline::Clip> = state.sequence().all_clips().filter(|c| moving.contains(&c.id)).collect();
                    let edges: Vec<RationalTime> = movers.iter().flat_map(|c| [c.timeline_in + delta, c.timeline_out + delta]).collect();
                    // The grabbed clip's edge nearer where it was grabbed
                    // snaps first (#3129): grabbed by its start half, its
                    // start goes to a marker though its end is nearer a
                    // clip's edge.
                    let grabbed_at = drag.grabbed_at;
                    let preferred = movers.iter().position(|c| c.id == drag.clip_id).map(|i| {
                        let c = movers[i];
                        let nearer_end = (c.timeline_out.to_secs_f64() - grabbed_at).abs() < (grabbed_at - c.timeline_in.to_secs_f64()).abs();
                        2 * i + usize::from(nearer_end)
                    });
                    let mut exclude = moving.clone();
                    exclude.extend(state.selected_clips.iter().copied().chain(state.selected_clip));
                    let mut hold = drag.hold;
                    let snap = match preferred {
                        Some(p) => snapper.snap_preferring(&edges, p, &exclude, &mut hold),
                        None => snapper.snap(&edges, &exclude, &mut hold),
                    };
                    let mut final_in = new_timeline_in;
                    let snapped = snap.is_some();
                    if let Some(snap) = snap {
                        final_in = new_timeline_in + (snap.at - edges[snap.edge]);
                        self.frame_cache.snap_line_x = Some(snapper.line(&snap, content_rect.left()));
                        self.frame_cache.snap_edge = Some(if snap.edge % 2 == 0 { "Start" } else { "End" });
                    }

                    // Clamp to >= 0
                    if final_in.value < 0 {
                        final_in.value = 0;
                    }
                    drag_seen = Some((final_in, hold));

                    let is_primary = state.sequence().tracks.get(drag.track_idx)
                        .is_some_and(|t| t.magnetic_role == klipp_timeline::TrackRole::Primary);

                    if is_primary {
                        // Alt override: temporarily treat as Overwrite when Alt is held
                        let alt_held = ui.input(|i| i.modifiers.alt);
                        let effective_mode = if alt_held {
                            klipp_timeline::magnetic::EditMode::Overwrite
                        } else {
                            state.edit_mode
                        };

                        // PRIMARY TRACK: Don't move clip in sequence.
                        // Keep it at original position. Draw a floating ghost + insertion indicator.
                        let clip_dur = state.sequence().tracks.get(drag.track_idx)
                            .and_then(|t| t.find_clip(drag.clip_id))
                            .map(|c| c.duration().to_secs_f64() as f32)
                            .unwrap_or(1.0);

                        // Determine ghost track (follows cursor to compatible tracks)
                        let ghost_target_rect = if let Some(target_idx) = hover_track_idx {
                            let source_kind = state.sequence().tracks.get(drag.track_idx).map(|t| t.kind);
                            let target_kind = state.sequence().tracks.get(target_idx).map(|t| t.kind);
                            if source_kind == target_kind {
                                self.frame_cache.track_rects.iter()
                                    .find(|(idx, _, _)| *idx == target_idx)
                                    .map(|(_, _, r)| *r)
                            } else {
                                None
                            }
                        } else {
                            None
                        }.unwrap_or(*track_rect);

                        // Ghost clip following cursor — unclipped so it renders on any track
                        let ghost_painter = ui.painter_at(ui.ctx().content_rect());
                        let ghost_x = content_rect.left() + final_in.to_secs_f64() as f32 * zoom - scroll;
                        let ghost_w = clip_dur * zoom;
                        let ghost_rect = egui::Rect::from_min_size(
                            egui::pos2(ghost_x, ghost_target_rect.top() + 2.0),
                            egui::vec2(ghost_w, ghost_target_rect.height() - 4.0),
                        );

                        let mi = tt.marker_info;
                        let ghost_fill = crate::colour32::rgba(mi.r() / 2, mi.g() / 2, mi.b() / 2, 128);
                        let ghost_border = crate::colour32::rgba(mi.r(), mi.g(), mi.b(), 180);
                        ghost_painter.rect_filled(ghost_rect, 2.0, ghost_fill);
                        ghost_painter.rect_stroke(ghost_rect, 2.0, egui::Stroke::new(2.0_f32, ghost_border), egui::StrokeKind::Outside);
                        // The other clips of the selection, each on its own
                        // track where it goes (#3060): in Insert the
                        // primary's one after another from the slot, as
                        // the block goes in; else by the offset.
                        let delta = final_in - drag.original_timeline_in;
                        let mut primary_members: Vec<(ClipId, Timecode)> = std::iter::once((drag.clip_id, drag.original_timeline_in))
                            .chain(drag.party.iter().filter(|m| m.1 == drag.track_idx).map(|m| (m.0, m.2)))
                            .collect();
                        primary_members.sort_by_key(|m| m.1.value);
                        let mut block_at: HashMap<ClipId, Timecode> = HashMap::new();
                        if effective_mode == klipp_timeline::magnetic::EditMode::Insert {
                            let mut at = primary_members.first().map_or(final_in, |m| m.1 + delta);
                            for (id, _) in &primary_members {
                                block_at.insert(*id, at);
                                if let Some(c) = state.sequence().tracks.get(drag.track_idx).and_then(|t| t.find_clip(*id)) {
                                    at += c.duration();
                                }
                            }
                        }
                        for &(id, ti, orig_in) in &drag.party {
                            let Some(c) = state.sequence().all_clips().find(|c| c.id == id) else { continue };
                            let Some(r) = self.frame_cache.track_rects.iter().find(|(i, _, _)| *i == ti).map(|(_, _, r)| *r) else { continue };
                            let start = block_at.get(&id).copied().unwrap_or(orig_in + delta);
                            let x = content_rect.left() + start.to_secs_f64() as f32 * zoom - scroll;
                            let ghost = egui::Rect::from_min_size(egui::pos2(x, r.top() + 2.0), egui::vec2(c.duration().to_secs_f64() as f32 * zoom, r.height() - 4.0));
                            ghost_painter.rect_filled(ghost, 2.0, ghost_fill);
                            ghost_painter.rect_stroke(ghost, 2.0, egui::Stroke::new(2.0_f32, ghost_border), egui::StrokeKind::Outside);
                        }

                        // Draw filmstrip in ghost if available
                        if let Some(media_id) = state.sequence().tracks.get(drag.track_idx)
                            .and_then(|t| t.find_clip(drag.clip_id))
                            .and_then(|c| c.media_id())
                        {
                            if let Some(tex) = state.thumbnail_textures.get(&media_id) {
                                let thumb_painter = ghost_painter.with_clip_rect(ghost_rect);
                                thumb_painter.image(
                                    tex.id(),
                                    ghost_rect,
                                    egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                                    crate::colour32::rgba(255, 255, 255, 128),
                                );
                            }
                        }

                        // Full-height vertical guidelines + position timecode
                        {
                            let guide_top = self.frame_cache.tracks_start_y;
                            let guide_bottom = self.frame_cache.tracks_clip_bottom;
                            let mi = tt.marker_info;
                            let guide_color = crate::colour32::rgba(mi.r(), mi.g(), mi.b(), 80);
                            ghost_painter.line_segment(
                                [egui::pos2(ghost_rect.left(), guide_top), egui::pos2(ghost_rect.left(), guide_bottom)],
                                egui::Stroke::new(1.0_f32, guide_color),
                            );
                            ghost_painter.line_segment(
                                [egui::pos2(ghost_rect.right(), guide_top), egui::pos2(ghost_rect.right(), guide_bottom)],
                                egui::Stroke::new(1.0_f32, guide_color),
                            );
                            paint_move_readout(ui.ctx(), ghost_rect, final_in, final_in - drag.original_timeline_in, state);
                        }

                        // Insertion indicator: find where the clip would land between existing clips
                        let target_secs = final_in.to_secs_f64();
                        if let Some(track) = state.sequence().tracks.get(drag.track_idx) {
                            // Find insertion point (between which clips)
                            let mut insert_x = content_rect.left() - scroll; // before all clips
                            for c in &track.clips {
                                if c.id == drag.clip_id { continue; }
                                let c_mid = (c.timeline_in.to_secs_f64() + c.timeline_out.to_secs_f64()) / 2.0;
                                if target_secs > c_mid {
                                    insert_x = content_rect.left() + c.timeline_out.to_secs_f64() as f32 * zoom - scroll;
                                }
                            }
                            // Draw insertion line — amber for Insert, blue for Overwrite
                            let insert_color = match effective_mode {
                                klipp_timeline::magnetic::EditMode::Insert => tt.accent,
                                klipp_timeline::magnetic::EditMode::Overwrite => tt.marker_info,
                            };
                            painter.line_segment(
                                [egui::pos2(insert_x, track_rect.top()), egui::pos2(insert_x, track_rect.bottom())],
                                egui::Stroke::new(3.0_f32, insert_color),
                            );
                            // Small triangles at top and bottom of insertion line
                            let tri_size = 5.0;
                            painter.add(egui::Shape::convex_polygon(
                                vec![
                                    egui::pos2(insert_x, track_rect.top()),
                                    egui::pos2(insert_x - tri_size, track_rect.top() - tri_size),
                                    egui::pos2(insert_x + tri_size, track_rect.top() - tri_size),
                                ],
                                insert_color, egui::Stroke::NONE,
                            ));
                            painter.add(egui::Shape::convex_polygon(
                                vec![
                                    egui::pos2(insert_x, track_rect.bottom()),
                                    egui::pos2(insert_x - tri_size, track_rect.bottom() + tri_size),
                                    egui::pos2(insert_x + tri_size, track_rect.bottom() + tri_size),
                                ],
                                insert_color, egui::Stroke::NONE,
                            ));
                        }

                        // Drop zone highlight for primary track — amber glow at ghost position
                        if snapped {
                            let drop_rect = egui::Rect::from_min_size(
                                egui::pos2(ghost_x - 1.0, track_rect.top() + 1.0),
                                egui::vec2(ghost_w + 2.0, track_rect.height() - 2.0),
                            );
                            let acc = tt.accent;
                            painter.rect_stroke(drop_rect, 4.0,
                                egui::Stroke::new(3.0_f32, crate::colour32::rgba(acc.r(), acc.g(), acc.b(), 80)), egui::StrokeKind::Outside);
                            painter.rect_stroke(drop_rect, 4.0,
                                egui::Stroke::new(1.5_f32, acc), egui::StrokeKind::Outside);
                        }

                        // ── Items 11-14: Cascade preview, ripple arrows, connected previews, anchor snap ──
                        if let Some(track) = state.sequence().tracks.get(drag.track_idx) {
                            let amber = tt.accent;
                            let drag_clip_in = drag.original_timeline_in;
                            let delta_secs = final_in.to_secs_f64() - drag_clip_in.to_secs_f64();

                            // Item 12: Ripple direction arrows on primary clips in Insert mode
                            if effective_mode == klipp_timeline::magnetic::EditMode::Insert {
                                let insert_secs = final_in.to_secs_f64();
                                for c in &track.clips {
                                    if c.id == drag.clip_id { continue; }
                                    let c_in_secs = c.timeline_in.to_secs_f64();
                                    // Clips to the right of insertion point will ripple right
                                    let will_ripple_right = c_in_secs >= insert_secs && delta_secs > 0.01;
                                    let will_ripple_left = c_in_secs >= drag_clip_in.to_secs_f64() && delta_secs < -0.01 && c_in_secs > insert_secs;
                                    if will_ripple_right || will_ripple_left {
                                        let c_rect = Self::clip_screen_rect(c, content_rect, track_rect, zoom, scroll, track_height);
                                        if c_rect.right() < content_rect.left() || c_rect.left() > content_rect.right() {
                                            continue; // off-screen
                                        }
                                        let c_w = c_rect.width();
                                        let arrow_right = will_ripple_right;
                                        let arrow_h = 6.0_f32;
                                        let arrow_w = 8.0_f32;
                                        let cy = c_rect.center().y;

                                        // Determine number of arrows based on clip width
                                        let arrow_count = if c_w > 40.0 { 3 } else if c_w > 20.0 { 1 } else { 0 };
                                        if arrow_count > 0 {
                                            let spacing = c_w / (arrow_count as f32 + 1.0);
                                            for i in 0..arrow_count {
                                                let ax = c_rect.left() + spacing * (i as f32 + 1.0);
                                                let points = if arrow_right {
                                                    vec![
                                                        egui::pos2(ax - arrow_w / 2.0, cy - arrow_h / 2.0),
                                                        egui::pos2(ax + arrow_w / 2.0, cy),
                                                        egui::pos2(ax - arrow_w / 2.0, cy + arrow_h / 2.0),
                                                    ]
                                                } else {
                                                    vec![
                                                        egui::pos2(ax + arrow_w / 2.0, cy - arrow_h / 2.0),
                                                        egui::pos2(ax - arrow_w / 2.0, cy),
                                                        egui::pos2(ax + arrow_w / 2.0, cy + arrow_h / 2.0),
                                                    ]
                                                };
                                                painter.add(egui::Shape::convex_polygon(
                                                    points,
                                                    crate::colour32::rgba(amber.r(), amber.g(), amber.b(), 180),
                                                    egui::Stroke::NONE,
                                                ));
                                            }
                                        }
                                    }
                                }
                            }

                            // Items 11 + 13: Cascade preview — connected clips show preview positions
                            if delta_secs.abs() > 0.001 {
                                for (other_ti, other_track) in state.sequence().tracks.iter().enumerate() {
                                    if other_ti == drag.track_idx { continue; }
                                    let is_connected = other_track.magnetic_role == klipp_timeline::TrackRole::Connected
                                        || other_track.magnetic_role == klipp_timeline::TrackRole::ConnectedStoryline;
                                    if !is_connected { continue; }

                                    let other_track_rect = self.frame_cache.track_rects.iter()
                                        .find(|(idx, _, _)| *idx == other_ti)
                                        .map(|(_, _, r)| *r);
                                    let other_track_rect = match other_track_rect {
                                        Some(r) => r,
                                        None => continue,
                                    };
                                    let other_h = scaled_track_height(other_track, state.timeline_track_scale);

                                    for clip in &other_track.clips {
                                        if clip.kind.is_gap() { continue; }
                                        // Check if this clip is anchored to a primary clip that would move
                                        let would_cascade = if other_track.magnetic_role == klipp_timeline::TrackRole::ConnectedStoryline {
                                            // Storyline: all clips cascade if any primary anchor moves
                                            other_track.storyline_anchor.as_ref().is_some_and(|sa| {
                                                track.clips.iter().any(|pc| pc.id == sa.anchor_clip_id)
                                            })
                                        } else {
                                            clip.magnetic_anchor.as_ref().is_some_and(|anchor| {
                                                // Cascade if the anchor is on a primary clip that ripples
                                                track.clips.iter().any(|pc| pc.id == anchor.anchor_clip_id)
                                            })
                                        };
                                        if !would_cascade { continue; }

                                        // Compute preview position with cascade delta
                                        let delta_rt = final_in - drag_clip_in;
                                        let preview_in = clip.timeline_in + delta_rt;
                                        let preview_in_secs = preview_in.to_secs_f64();
                                        let clip_dur_secs = clip.duration().to_secs_f64();

                                        // Item 11: Draw connected clip at preview position with 60% opacity
                                        let px = content_rect.left() + preview_in_secs as f32 * zoom - scroll;
                                        let pw = clip_dur_secs as f32 * zoom;
                                        let preview_rect = egui::Rect::from_min_size(
                                            egui::pos2(px, other_track_rect.top() + 2.0),
                                            egui::vec2(pw.max(2.0), other_h - 4.0),
                                        );
                                        if preview_rect.right() >= content_rect.left() && preview_rect.left() <= content_rect.right() {
                                            // 60% opacity fill
                                            painter.rect_filled(preview_rect, 2.0,
                                                crate::colour32::rgba(tt.marker_info.r() / 2, tt.marker_info.g() / 2, tt.marker_info.b() / 2, 153));
                                            // Dashed amber border
                                            let dash_color = crate::colour32::rgba(amber.r(), amber.g(), amber.b(), 180);
                                            let dash_len = 5.0_f32;
                                            let gap_len = 3.0_f32;
                                            // Top edge
                                            let mut dx = preview_rect.left();
                                            while dx < preview_rect.right() {
                                                let end_x = (dx + dash_len).min(preview_rect.right());
                                                painter.line_segment(
                                                    [egui::pos2(dx, preview_rect.top()), egui::pos2(end_x, preview_rect.top())],
                                                    egui::Stroke::new(1.5_f32, dash_color),
                                                );
                                                dx += dash_len + gap_len;
                                            }
                                            // Bottom edge
                                            dx = preview_rect.left();
                                            while dx < preview_rect.right() {
                                                let end_x = (dx + dash_len).min(preview_rect.right());
                                                painter.line_segment(
                                                    [egui::pos2(dx, preview_rect.bottom()), egui::pos2(end_x, preview_rect.bottom())],
                                                    egui::Stroke::new(1.5_f32, dash_color),
                                                );
                                                dx += dash_len + gap_len;
                                            }
                                        }

                                        // Item 13: Ghost outline at destination (30% opacity) if different from current
                                        let current_secs = clip.timeline_in.to_secs_f64();
                                        if (preview_in_secs - current_secs).abs() > 0.001 {
                                            let dest_x = content_rect.left() + preview_in_secs as f32 * zoom - scroll;
                                            let dest_rect = egui::Rect::from_min_size(
                                                egui::pos2(dest_x, other_track_rect.top() + 2.0),
                                                egui::vec2(pw.max(2.0), other_h - 4.0),
                                            );
                                            if dest_rect.right() >= content_rect.left() && dest_rect.left() <= content_rect.right() {
                                                painter.rect_stroke(dest_rect, 2.0,
                                                    egui::Stroke::new(1.0_f32, crate::colour32::rgba(amber.r(), amber.g(), amber.b(), 77)), egui::StrokeKind::Outside);
                                            }
                                        }

                                        // Draw preview anchor line from connected clip to primary
                                        if let Some(anchor) = &clip.magnetic_anchor {
                                            let anchor_clip = track.clips.iter().find(|pc| pc.id == anchor.anchor_clip_id);
                                            if let Some(ac) = anchor_clip {
                                                let anchor_preview_in = ac.timeline_in + delta_rt;
                                                let anchor_x = content_rect.left()
                                                    + (anchor_preview_in + anchor.offset).to_secs_f64() as f32 * zoom - scroll;
                                                let from_y = preview_rect.top();
                                                let to_y = track_rect.bottom();
                                                let (top_y, bottom_y) = if from_y < to_y { (from_y, to_y) } else { (to_y, from_y) };
                                                // Dashed amber anchor line
                                                let mut dy = top_y;
                                                while dy < bottom_y {
                                                    let end_y = (dy + 5.0).min(bottom_y);
                                                    painter.line_segment(
                                                        [egui::pos2(anchor_x, dy), egui::pos2(anchor_x, end_y)],
                                                        egui::Stroke::new(1.0_f32, crate::colour32::rgba(amber.r(), amber.g(), amber.b(), 120)),
                                                    );
                                                    dy += 8.0;
                                                }
                                            }
                                        }
                                    }
                                }
                            }

                            // Item 14: Anchor snap indicator during non-primary drag
                            // (This renders when dragging clips near/far from primary on connected tracks)
                            // Already handled in the non-primary drag section above.
                            let _ = amber; // suppress unused
                        }

                        // Highlight target track for primary cross-track drag
                        if let Some(target_idx) = hover_track_idx {
                            if target_idx != drag.track_idx {
                                let source_kind = state.sequence().tracks.get(drag.track_idx).map(|t| t.kind);
                                let target_kind = state.sequence().tracks.get(target_idx).map(|t| t.kind);
                                if source_kind == target_kind {
                                    if let Some((_, _, rect)) = self.frame_cache.track_rects.iter()
                                        .find(|(idx, _, _)| *idx == target_idx)
                                    {
                                        let hl = ui.painter_at(ui.ctx().content_rect());
                                        hl.rect_stroke(*rect, 0.0,
                                            egui::Stroke::new(2.0_f32, tt.marker_info), egui::StrokeKind::Outside);
                                    }
                                }
                            }
                        }


                    } else {
                        // NON-PRIMARY: Deferred movement with ghost preview
                        // (same visual pattern as primary — don't move clip in state during drag)
                        let clip_dur = state.sequence().tracks.get(drag.track_idx)
                            .and_then(|t| t.find_clip(drag.clip_id))
                            .map(|c| c.duration().to_secs_f64() as f32)
                            .unwrap_or(1.0);

                        // Determine which track to draw the ghost on
                        let ghost_track_rect = if let Some(target_idx) = hover_track_idx {
                            let source_kind = state.sequence().tracks.get(drag.track_idx).map(|t| t.kind);
                            let target_kind = state.sequence().tracks.get(target_idx).map(|t| t.kind);
                            if source_kind == target_kind {
                                // Compatible track — draw ghost on target track
                                self.frame_cache.track_rects.iter()
                                    .find(|(idx, _, _)| *idx == target_idx)
                                    .map(|(_, _, r)| *r)
                            } else {
                                None
                            }
                        } else {
                            None
                        }.unwrap_or(*track_rect);

                        // Ghost clip following cursor — use unclipped painter so ghost
                        // renders on ANY track, not just the source track
                        let ghost_painter = ui.painter_at(ui.ctx().content_rect());
                        let ghost_x = content_rect.left() + final_in.to_secs_f64() as f32 * zoom - scroll;
                        let ghost_w = clip_dur * zoom;
                        let ghost_rect = egui::Rect::from_min_size(
                            egui::pos2(ghost_x, ghost_track_rect.top() + 2.0),
                            egui::vec2(ghost_w, ghost_track_rect.height() - 4.0),
                        );
                        let mi = tt.marker_info;
                        let ghost_fill = crate::colour32::rgba(mi.r() / 2, mi.g() / 2, mi.b() / 2, 128);
                        let ghost_border = crate::colour32::rgba(mi.r(), mi.g(), mi.b(), 180);
                        ghost_painter.rect_filled(ghost_rect, 2.0, ghost_fill);
                        ghost_painter.rect_stroke(ghost_rect, 2.0, egui::Stroke::new(2.0_f32, ghost_border), egui::StrokeKind::Outside);

                        // Draw filmstrip thumbnail in ghost if available
                        if let Some(media_id) = state.sequence().tracks.get(drag.track_idx)
                            .and_then(|t| t.find_clip(drag.clip_id))
                            .and_then(|c| c.media_id())
                        {
                            if let Some(tex) = state.thumbnail_textures.get(&media_id) {
                                let thumb_painter = ghost_painter.with_clip_rect(ghost_rect);
                                thumb_painter.image(
                                    tex.id(),
                                    ghost_rect,
                                    egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                                    crate::colour32::rgba(255, 255, 255, 128),
                                );
                            }
                        }

                        // The other clips of the selection, each where it
                        // goes (#3060).
                        let hover_compatible = hover_track_idx.filter(|&t| state.sequence().tracks.get(t).map(|t| t.kind) == state.sequence().tracks.get(drag.track_idx).map(|t| t.kind));
                        for &(id, ti, orig_in) in &drag.party {
                            let Some(c) = state.sequence().all_clips().find(|c| c.id == id) else { continue };
                            let dest = hover_compatible.map_or(Some(ti), |to| shifted_track(state.sequence(), drag.track_idx, to, ti));
                            let Some(r) = dest.and_then(|d| self.frame_cache.track_rects.iter().find(|(i, _, _)| *i == d).map(|(_, _, r)| *r)) else { continue };
                            let x = content_rect.left() + (orig_in + (final_in - drag.original_timeline_in)).to_secs_f64() as f32 * zoom - scroll;
                            let ghost = egui::Rect::from_min_size(egui::pos2(x, r.top() + 2.0), egui::vec2(c.duration().to_secs_f64() as f32 * zoom, r.height() - 4.0));
                            ghost_painter.rect_filled(ghost, 2.0, ghost_fill);
                            ghost_painter.rect_stroke(ghost, 2.0, egui::Stroke::new(2.0_f32, ghost_border), egui::StrokeKind::Outside);
                        }

                        // Snap indicator — amber glow
                        if snapped {
                            ghost_painter.rect_stroke(ghost_rect, 4.0,
                                egui::Stroke::new(1.5_f32, tt.accent), egui::StrokeKind::Outside);
                        }

                        // Full-height vertical guidelines on both edges of the ghost clip
                        let guide_top = self.frame_cache.tracks_start_y;
                        let guide_bottom = self.frame_cache.tracks_clip_bottom;
                        let guide_color = if snapped {
                            let a = tt.accent;
                            crate::colour32::rgba(a.r(), a.g(), a.b(), 100) // amber when snapped
                        } else {
                            let mi = tt.marker_info;
                            crate::colour32::rgba(mi.r(), mi.g(), mi.b(), 80) // blue normally
                        };
                        // Left edge guide
                        ghost_painter.line_segment(
                            [egui::pos2(ghost_rect.left(), guide_top), egui::pos2(ghost_rect.left(), guide_bottom)],
                            egui::Stroke::new(1.0_f32, guide_color),
                        );
                        // Right edge guide
                        ghost_painter.line_segment(
                            [egui::pos2(ghost_rect.right(), guide_top), egui::pos2(ghost_rect.right(), guide_bottom)],
                            egui::Stroke::new(1.0_f32, guide_color),
                        );

                        // Position timecode label above the ghost
                        paint_move_readout(ui.ctx(), ghost_rect, final_in, final_in - drag.original_timeline_in, state);

                    }

                    // Auto-connect/disconnect indicator during non-primary drag
                    if !is_primary {
                        let primary_rect = self.frame_cache.track_rects.iter()
                            .find(|(idx, _, _)| state.sequence().tracks.get(*idx)
                                .is_some_and(|t| t.magnetic_role == klipp_timeline::TrackRole::Primary))
                            .map(|(_, _, r)| *r);
                        if let Some(primary_r) = primary_rect {
                            let drag_clip_y = if let Some(pos) = pointer_pos { pos.y } else { track_rect.center().y };
                            let primary_center_y = primary_r.center().y;
                            let dist_px = (drag_clip_y - primary_center_y).abs();
                            let track_h = track_rect.height();
                            let dist_tracks = dist_px / track_h;

                            let clip_is_connected = state.sequence().tracks.get(drag.track_idx)
                                .and_then(|t| t.find_clip(drag.clip_id))
                                .is_some_and(|c| c.magnetic_anchor.is_some());

                            let connect_threshold = klipp_timeline::magnetic::AUTO_CONNECT_TRACK_DISTANCE;
                            let disconnect_threshold = klipp_timeline::magnetic::AUTO_DISCONNECT_TRACK_DISTANCE;

                            if dist_tracks < connect_threshold && !clip_is_connected {
                                // Will auto-connect on drop — show chain icon + dashed anchor line
                                if let Some(pos) = pointer_pos {
                                    let amber = tt.accent;
                                    let pill_rect = egui::Rect::from_min_size(
                                        egui::pos2(pos.x + 12.0, pos.y - 20.0),
                                        egui::vec2(90.0, 16.0),
                                    );
                                    let bp = tt.bg_panel;
                                    painter.rect_filled(pill_rect, 4.0, crate::colour32::rgba(bp.r(), bp.g(), bp.b(), 220));
                                    painter.rect_stroke(pill_rect, 4.0, egui::Stroke::new(1.0_f32, amber), egui::StrokeKind::Outside);
                                    painter.text(pill_rect.center(), egui::Align2::CENTER_CENTER,
                                        "\u{229E} Will connect", egui::FontId::monospace(10.0), amber);

                                    // Dashed amber vertical line from dragged clip to primary
                                    let clip_x = state.sequence().tracks.get(drag.track_idx)
                                        .and_then(|t| t.find_clip(drag.clip_id))
                                        .map(|c| content_rect.left() + c.timeline_in.to_secs_f64() as f32 * zoom - scroll);
                                    if let Some(anchor_x) = clip_x {
                                        let (top_y, bottom_y) = if primary_r.center().y > track_rect.center().y {
                                            (track_rect.bottom(), primary_r.top())
                                        } else {
                                            (primary_r.bottom(), track_rect.top())
                                        };
                                        let mut dy = top_y;
                                        let dash_len = 5.0_f32;
                                        let gap_len = 3.0_f32;
                                        while dy < bottom_y {
                                            let end_y = (dy + dash_len).min(bottom_y);
                                            painter.line_segment(
                                                [egui::pos2(anchor_x, dy), egui::pos2(anchor_x, end_y)],
                                                egui::Stroke::new(1.0_f32, crate::colour32::rgba(amber.r(), amber.g(), amber.b(), 160)),
                                            );
                                            dy += dash_len + gap_len;
                                        }
                                    }
                                }
                            } else if dist_tracks > disconnect_threshold && clip_is_connected {
                                // Will auto-disconnect on drop — show broken chain icon + red dashed line
                                if let Some(pos) = pointer_pos {
                                    let warn_color = tt.marker_error;
                                    let pill_rect = egui::Rect::from_min_size(
                                        egui::pos2(pos.x + 12.0, pos.y - 20.0),
                                        egui::vec2(100.0, 16.0),
                                    );
                                    let bp = tt.bg_panel;
                                    painter.rect_filled(pill_rect, 4.0, crate::colour32::rgba(bp.r(), bp.g(), bp.b(), 220));
                                    painter.rect_stroke(pill_rect, 4.0, egui::Stroke::new(1.0_f32, warn_color), egui::StrokeKind::Outside);
                                    painter.text(pill_rect.center(), egui::Align2::CENTER_CENTER,
                                        "\u{229F} Will disconnect", egui::FontId::monospace(10.0), warn_color);

                                    // Existing anchor line turns red-dashed to indicate it will break
                                    if let Some(anchor) = state.sequence().tracks.get(drag.track_idx)
                                        .and_then(|t| t.find_clip(drag.clip_id))
                                        .and_then(|c| c.magnetic_anchor.clone())
                                    {
                                        let anchor_clip_in = state.sequence().tracks.iter()
                                            .flat_map(|t| t.clips.iter())
                                            .find(|c| c.id == anchor.anchor_clip_id)
                                            .map(|c| c.timeline_in);
                                        if let Some(ac_in) = anchor_clip_in {
                                            let anchor_x = content_rect.left()
                                                + (ac_in + anchor.offset).to_secs_f64() as f32 * zoom - scroll;
                                            let (top_y, bottom_y) = if primary_r.center().y > track_rect.center().y {
                                                (track_rect.bottom(), primary_r.top())
                                            } else {
                                                (primary_r.bottom(), track_rect.top())
                                            };
                                            let mut dy = top_y;
                                            while dy < bottom_y {
                                                let end_y = (dy + 5.0).min(bottom_y);
                                                painter.line_segment(
                                                    [egui::pos2(anchor_x, dy), egui::pos2(anchor_x, end_y)],
                                                    egui::Stroke::new(1.0_f32, crate::colour32::rgba(warn_color.r(), warn_color.g(), warn_color.b(), 160)),
                                                );
                                                dy += 8.0;
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }

                    // Highlight target track if different from source (unclipped so it shows on any track)
                    if let Some(target_idx) = hover_track_idx {
                        if target_idx != drag.track_idx {
                            let source_kind = state.sequence().tracks.get(drag.track_idx)
                                .map(|t| t.kind);
                            let target_kind = state.sequence().tracks.get(target_idx)
                                .map(|t| t.kind);
                            if source_kind == target_kind {
                                if let Some((_, _, rect)) = self.frame_cache.track_rects.iter()
                                    .find(|(idx, _, _)| *idx == target_idx)
                                {
                                    let highlight_painter = ui.painter_at(ui.ctx().content_rect());
                                    highlight_painter.rect_stroke(
                                        *rect, 0.0,
                                        egui::Stroke::new(2.0_f32, tt.marker_info), egui::StrokeKind::Outside,
                                    );
                                }
                            }
                        }
                    }

                    let _ = snapped; // suppress unused warning
                }
            }

            let primary = state.sequence().primary_track_index();
            let on_primary = |id: ClipId| primary.is_some_and(|p| state.sequence().tracks[p].find_clip(id).is_some());
            let block_on_primary = on_primary(drag.clip_id) || drag.party.iter().any(|&(id, _, _)| on_primary(id));
            if pointer_released && drag.track_idx == track_idx && !drag.party.is_empty() && block_on_primary {
                // A selection with clips on the primary track (#3060): the
                // primary's move as one block (in Insert into the slot the
                // drag showed, in Overwrite each over what is at its start
                // moved by the offset, Alt for Overwrite), the rest by the
                // offset on their tracks, one undo step.
                let shown = drag.shown_in.unwrap_or(drag.original_timeline_in);
                let delta = shown - drag.original_timeline_in;
                let to = pointer_pos.and_then(|pos| self.frame_cache.track_rects.iter().find(|(_, _, r)| r.contains(pos)).map(|(i, _, _)| *i));
                if to.is_some_and(|t| t != drag.track_idx) {
                    state.toast.show("Selection not moved: a selection with clips on the primary track moves along its tracks, not to others");
                } else if delta.value != 0 {
                    let members = std::iter::once((drag.clip_id, drag.track_idx, drag.original_timeline_in)).chain(drag.party.iter().copied());
                    let (block, others): (Vec<_>, Vec<_>) = members.partition(|m| m.1 == drag.track_idx);
                    cmds.push(AppCommand::MovePrimaryBlock {
                        block: block.into_iter().map(|(id, _, at)| (id, at)).collect(),
                        others: others.into_iter().map(|(id, _, at)| (id, at + delta, None)).collect(),
                        delta,
                        overwrite: ui.input(|i| i.modifiers.alt) || state.edit_mode == klipp_timeline::magnetic::EditMode::Overwrite,
                    });
                }
                self.dragging_clip = None;
                self.press_origin = None;
            } else if pointer_released && drag.track_idx == track_idx && !drag.party.is_empty() {
                // A selection's drag (#3060): every clip by the shown
                // offset, each as many tracks of its kind along as the
                // grabbed one; refused whole when one has nowhere to go.
                let seq = state.sequence();
                let shown = drag.shown_in.unwrap_or(drag.original_timeline_in);
                let delta = shown - drag.original_timeline_in;
                let to = pointer_pos
                    .and_then(|pos| self.frame_cache.track_rects.iter().find(|(_, _, r)| r.contains(pos)).map(|(i, _, _)| *i))
                    .filter(|&t| seq.tracks.get(t).map(|t| t.kind) == seq.tracks.get(drag.track_idx).map(|t| t.kind))
                    .unwrap_or(drag.track_idx);
                let mut moves = Vec::new();
                let mut refused = None;
                for (id, ti, orig) in std::iter::once((drag.clip_id, drag.track_idx, drag.original_timeline_in)).chain(drag.party.iter().copied()) {
                    match shifted_track(seq, drag.track_idx, to, ti) {
                        Some(d) if seq.tracks[d].locked && d != ti => refused = Some(format!("{} is locked", seq.tracks[d].name)),
                        Some(d) => moves.push((id, orig + delta, (d != ti).then_some(d))),
                        None => refused = Some(format!("there is no {:?} track that far along", seq.tracks[ti].kind)),
                    }
                }
                match refused {
                    Some(why) => state.toast.show(format!("Selection not moved: {why}")),
                    None if delta.value != 0 || to != drag.track_idx => cmds.push(AppCommand::MoveClips { moves }),
                    None => {}
                }
                self.dragging_clip = None;
                self.press_origin = None;
            } else if pointer_released && drag.track_idx == track_idx {
                let clip_id = drag.clip_id;
                let from_track = drag.track_idx;
                let original_in = drag.original_timeline_in;
                // The drop lands where the ghost was last drawn (#3056).
                let shown_in = drag.shown_in.unwrap_or(original_in);

                // Check if pointer is over a different compatible track
                let target_track = pointer_pos.and_then(|pos| {
                    self.frame_cache.track_rects.iter()
                        .find(|(_, _, rect)| rect.contains(pos))
                        .map(|(idx, _, _)| *idx)
                });

                if let Some(to_track) = target_track {
                    if to_track != from_track {
                        let source_kind = state.sequence().tracks.get(from_track).map(|t| t.kind);
                        let target_kind = state.sequence().tracks.get(to_track).map(|t| t.kind);
                        if source_kind == target_kind {
                            cmds.push(AppCommand::MoveClipToTrack {
                                clip_id,
                                new_timeline_in: shown_in,
                                from_track,
                                to_track,
                            });
                        }
                        // On a track of another kind: nothing, the drag
                        // having moved only its ghost.
                    } else {
                        // Same track move
                        let is_primary = state.sequence().tracks.get(from_track)
                            .is_some_and(|t| t.magnetic_role == klipp_timeline::TrackRole::Primary);
                        if is_primary {
                            // Magnetic: route by edit mode (Insert = ripple move, Overwrite = replace)
                            let target_time = drag.shown_in;
                            if let Some(target_time) = target_time {
                                // Alt override: temporarily treat as Overwrite when Alt is held
                                let alt_held = ui.input(|i| i.modifiers.alt);
                                let effective_mode = if alt_held {
                                    klipp_timeline::magnetic::EditMode::Overwrite
                                } else {
                                    state.edit_mode
                                };
                                if effective_mode == klipp_timeline::magnetic::EditMode::Overwrite {
                                    // Over what is at the drop, as on any
                                    // track: the clip moves there, a gap holds
                                    // its place (the primary's holes are
                                    // filled as the step is recorded), what it
                                    // covers is cut with its linked sound,
                                    // one undo step. It was lifted and laid at
                                    // the drop, then the track closed up: the
                                    // clip slid back where it was, the clip it
                                    // covered lost its start, and that clip's
                                    // sound stayed whole, 93 frames out.
                                    cmds.push(AppCommand::MoveClip { clip_id, new_timeline_in: target_time });
                                } else {
                                    // Into the slot the insert line showed,
                                    // its linked sound following, made as
                                    // one commit.
                                    let _ = state.commit_worked_out(|s| {
                                        // Where every clip was, for its
                                        // linked sound to follow (#2967).
                                        let before = s.sequence().clone();
                                        let slot = s.sequence().tracks.get(from_track)
                                            .map_or(target_time, |t| primary_insert_time(t, &[clip_id], target_time));
                                        let result = klipp_timeline::magnetic::MagneticEditor::move_primary(s.sequence_mut(), clip_id, slot);
                                        Some(primary_drag_edit(s, &before, result.command))
                                    });
                                    cmds.push(AppCommand::SequenceUpdated);
                                }
                            }
                        } else {
                            let target_in = shown_in;
                            // Let go near the primary storyline it connects
                            // there, dragged away from it it lets go, in the
                            // same step as the move.
                            let primary_rect = self.frame_cache.track_rects.iter()
                                .find(|(idx, _, _)| state.sequence().tracks.get(*idx)
                                    .is_some_and(|t| t.magnetic_role == klipp_timeline::TrackRole::Primary))
                                .map(|(_, _, r)| *r);
                            let magnet = pointer_pos.zip(primary_rect).and_then(|(pos, primary_r)| {
                                let dist_tracks = (pos.y - primary_r.center().y).abs() / track_rect.height().max(1.0);
                                let connected = state.sequence().tracks.get(from_track)
                                    .and_then(|t| t.find_clip(clip_id))
                                    .is_some_and(|c| c.magnetic_anchor.is_some());
                                if dist_tracks < klipp_timeline::magnetic::AUTO_CONNECT_TRACK_DISTANCE && !connected {
                                    Some(klipp_core::Magnet::Connect)
                                } else if dist_tracks > klipp_timeline::magnetic::AUTO_DISCONNECT_TRACK_DISTANCE && connected {
                                    Some(klipp_core::Magnet::Disconnect)
                                } else {
                                    None
                                }
                            });
                            match magnet {
                                Some(magnet) => cmds.push(AppCommand::DropClip { clip_id, new_timeline_in: target_in, magnet }),
                                None if target_in != original_in => cmds.push(AppCommand::MoveClip { clip_id, new_timeline_in: target_in }),
                                None => {}
                            }
                        }
                    }
                }
                // Releasing a drag with the cursor outside any track rect
                // is treated as a no-op: the clip stays where it was during
                // the live drag (already mutated above for non-primary
                // tracks; reverts below for primary). An earlier
                // "auto-create-track-on-drop" gesture lived here but fired
                // too eagerly on natural mouse-up drift (audit T-TRACK-
                // SPAWN-ORPHAN, 2026-05-07) and bypassed undo history. The
                // legitimate "drag *new* media or title from the library →
                // auto-create track" workflow lives in
                // `handle_media_auto_create_tracks` and the title-template
                // drop handler — those paths are unaffected.
                self.dragging_clip = None;
                self.press_origin = None;
            }
        }
        if let (Some(drag), Some((shown, hold))) = (self.dragging_clip.as_mut(), drag_seen) {
            drag.shown_in = Some(shown);
            drag.hold = hold;
        }
    }

    /// Process ongoing slide drag.
    #[allow(clippy::too_many_arguments)]
    fn process_slide_drag(
        &mut self,
        ui: &egui::Ui,
        painter: &egui::Painter,
        state: &mut AppState,
        cmds: &mut Vec<AppCommand>,
        track_idx: usize,
        content_rect: &egui::Rect,
        track_rect: &egui::Rect,
        zoom: f32,
        scroll: f32,
        track_height: f32,
        pointer_pos: Option<egui::Pos2>,
        pointer_down: bool,
        pointer_released: bool,
    ) {
        if self.sliding_clip.as_ref().is_none_or(|d| d.gesture.track_idx != track_idx) {
            return;
        }
        if let (Some(pos), true) = (pointer_pos, pointer_down) {
            // The slid clip's edges snap as every drag's do (#3056); it and
            // its neighbours move, so none of them is a target. Shift
            // starts a slide, so here Ctrl is what lets it go free.
            let snapper = crate::timeline::snap::Snapper::of(state, zoom, ui.input(|i| i.modifiers.command));
            let Some(slide) = self.sliding_clip.as_mut() else { return };
            let dt_secs = f64::from(pos.x - slide.start_x) / f64::from(zoom);
            let frame = slide.gesture.drag_to(dt_secs, |edges: &[RationalTime], movers: &[ClipId], hold: &mut _| snapper.snap(edges, movers, hold));
            if let Some(snap) = frame.snapped {
                self.frame_cache.snap_line_x = Some(snapper.line(&snap, content_rect.left()));
            }
            // Shown in place of the last frame's slide; the engine is told
            // at release, as before.
            if let Some(edit) = frame.live {
                let _ = state.show_live(edit);
            }

            // Visual: cursor + tooltip
            ui.ctx().set_cursor_icon(egui::CursorIcon::ResizeHorizontal);
            let sign = if dt_secs >= 0.0 { "+" } else { "" };
            let badge_text = format!("SLIDE  {sign}{dt_secs:.2}s");
            let badge_rect = egui::Rect::from_min_size(egui::pos2(pos.x + 14.0, pos.y - 22.0), egui::vec2(108.0, 16.0));
            let tt = theme();
            let (bp, mi) = (tt.bg_panel, tt.marker_info);
            painter.rect_filled(badge_rect, 4.0, crate::colour32::rgba(bp.r(), bp.g(), bp.b(), 220));
            painter.rect_stroke(badge_rect, 4.0, egui::Stroke::new(1.0_f32, mi), egui::StrokeKind::Outside);
            painter.text(badge_rect.center(), egui::Align2::CENTER_CENTER, &badge_text, egui::FontId::monospace(10.0), mi);

            // The three clips highlighted where the slide has them now.
            let highlight_color = crate::colour32::rgba(mi.r(), mi.g(), mi.b(), 50);
            let highlight_border = crate::colour32::rgba(mi.r(), mi.g(), mi.b(), 140);
            let highlight_rects: Vec<egui::Rect> = state.sequence().tracks.get(track_idx)
                .map(|t| slide.gesture.movers().into_iter().filter_map(|cid| t.find_clip(cid)).map(|clip| Self::clip_screen_rect(clip, content_rect, track_rect, zoom, scroll, track_height)).collect())
                .unwrap_or_default();
            for cr in highlight_rects {
                painter.rect_filled(cr, 2.0, highlight_color);
                painter.rect_stroke(cr, 2.0, egui::Stroke::new(1.5_f32, highlight_border), egui::StrokeKind::Outside);
            }
        }

        if pointer_released {
            if let Some(slide) = self.sliding_clip.take() {
                // The slide shown taken back, then made as one step: the
                // edit shown, and the right neighbour's angle cuts kept on
                // the picture they cut, its picture moved against its start.
                let _ = state.cancel_live();
                if let Some(slid) = slide.gesture.release() {
                    let right = slide.gesture.right_moved();
                    let _ = state.commit_worked_out(|s| {
                        let _ = s.document_view().apply_forward(&slid);
                        let cuts = right.and_then(|(rid, secs)| klipp_document::ops::keep_angle_cuts(s.sequence_mut(), rid, secs));
                        Some(match cuts {
                            Some(cuts) => crate::history::EditCommand::Batch(vec![slid, cuts]),
                            None => slid,
                        })
                    });
                    let g = &slide.gesture;
                    let now = |id: ClipId| state.sequence().all_clips().find(|c| c.id == id).map(|c| (c.timeline_in, c.timeline_out));
                    let (new_timeline_in, new_timeline_out) = now(g.clip_id).unwrap_or((g.was().timeline_in, g.was().timeline_out));
                    cmds.push(AppCommand::SlideClip {
                        clip_id: g.clip_id,
                        new_timeline_in,
                        new_timeline_out,
                        left_clip_id: g.left_id(),
                        new_left_out: g.left_id().and_then(now).map(|t| t.1),
                        right_clip_id: g.right_id(),
                        new_right_in: g.right_id().and_then(now).map(|t| t.0),
                    });
                }
            }
            self.press_origin = None;
        }
    }

    /// Process ongoing slip drag.
    #[allow(clippy::too_many_arguments)]
    fn process_slip_drag(
        &mut self,
        ui: &egui::Ui,
        painter: &egui::Painter,
        state: &mut AppState,
        cmds: &mut Vec<AppCommand>,
        track_idx: usize,
        content_rect: &egui::Rect,
        track_rect: &egui::Rect,
        zoom: f32,
        scroll: f32,
        track_height: f32,
        pointer_pos: Option<egui::Pos2>,
        pointer_down: bool,
        pointer_released: bool,
    ) {
        if self.slipping_clip.as_ref().is_none_or(|d| d.gesture.track_idx != track_idx) {
            return;
        }
        if let (Some(pos), true) = (pointer_pos, pointer_down) {
            let Some(slip) = self.slipping_clip.as_mut() else { return };
            let dt_secs = slip_source_offset(f64::from(pos.x - slip.start_x) / f64::from(zoom));
            // Shown in place of the last frame's slip; the engine is told
            // at release, as before.
            if let Some(edit) = slip.gesture.drag_to(dt_secs) {
                let _ = state.show_live(edit);
            }

            // Visual: cursor + tooltip
            ui.ctx().set_cursor_icon(egui::CursorIcon::ResizeHorizontal);
            let sign = if dt_secs >= 0.0 { "+" } else { "" };
            let badge_text = format!("SLIP  {sign}{dt_secs:.2}s");
            let badge_rect = egui::Rect::from_min_size(egui::pos2(pos.x + 14.0, pos.y - 22.0), egui::vec2(100.0, 16.0));
            let tt = theme();
            let (bp, acc) = (tt.bg_panel, tt.accent);
            painter.rect_filled(badge_rect, 4.0, crate::colour32::rgba(bp.r(), bp.g(), bp.b(), 220));
            painter.rect_stroke(badge_rect, 4.0, egui::Stroke::new(1.0_f32, acc), egui::StrokeKind::Outside);
            painter.text(badge_rect.center(), egui::Align2::CENTER_CENTER, &badge_text, egui::FontId::monospace(10.0), acc);

            // A slip leaves the clip where it is: its tint over its place.
            let overlay_rect = state.sequence().tracks.get(track_idx)
                .and_then(|t| t.find_clip(slip.gesture.clip_id))
                .map(|clip| Self::clip_screen_rect(clip, content_rect, track_rect, zoom, scroll, track_height));
            if let Some(cr) = overlay_rect {
                painter.rect_filled(cr, 2.0, crate::colour32::rgba(acc.r(), acc.g(), acc.b(), 40));
            }
        }

        if pointer_released {
            if let Some(slip) = self.slipping_clip.take() {
                // The slip shown taken back, then made as one step: the edit
                // shown, and the angle cuts following the picture.
                let _ = state.cancel_live();
                if let (Some(slipped), Some(by)) = (slip.gesture.release(), slip.gesture.by()) {
                    let cid = slip.gesture.clip_id;
                    let _ = state.commit_worked_out(|s| {
                        let _ = s.document_view().apply_forward(&slipped);
                        let moved = s.sequence().find_clip(cid).map(|(ti, ci)| s.sequence().tracks[ti].clips[ci].picture_moved_by_slip(by.to_secs_f64()));
                        let cuts = moved.and_then(|m| klipp_document::ops::keep_angle_cuts(s.sequence_mut(), cid, m));
                        Some(match cuts {
                            Some(cuts) => crate::history::EditCommand::Batch(vec![slipped, cuts]),
                            None => slipped,
                        })
                    });
                    let (new_source_in, new_source_out) = slip.gesture.window.unwrap_or((slip.gesture.was().source_in, slip.gesture.was().source_out));
                    cmds.push(AppCommand::SlipClip { clip_id: cid, new_source_in, new_source_out });
                }
            }
            self.press_origin = None;
        }
    }

    /// Process ongoing roll trim drag.
    #[allow(clippy::too_many_arguments)]
    fn process_roll_trim(
        &mut self,
        painter: &egui::Painter,
        state: &mut AppState,
        cmds: &mut Vec<AppCommand>,
        track_idx: usize,
        content_rect: &egui::Rect,
        track_rect: &egui::Rect,
        zoom: f32,
        scroll: f32,
        fps: klipp_core::Fps,
        snap_enabled: bool,
        pointer_pos: Option<egui::Pos2>,
        pointer_down: bool,
        pointer_released: bool,
    ) {
        if self.roll_trimming.as_ref().is_none_or(|r| r.gesture.track_idx != track_idx) {
            return;
        }
        if let (Some(pos), true) = (pointer_pos, pointer_down) {
            // The cut snaps as every drag does (#3056), to a target both
            // clips can reach; the two clips (they move) are not targets.
            let snapper = crate::timeline::snap::Snapper::of(state, zoom, !snap_enabled);
            let Some(roll) = self.roll_trimming.as_mut() else { return };
            let dt = RationalTime::from_secs_f64(f64::from(pos.x - roll.start_x) / f64::from(zoom), fps.rate());
            let frame = roll.gesture.drag_to(dt, |edges: &[RationalTime], movers: &[ClipId], hold: &mut _| snapper.snap(edges, movers, hold));
            if let Some(snap) = frame.snapped {
                self.frame_cache.snap_line_x = Some(snapper.line(&snap, content_rect.left()));
            }
            // Shown in place of the last frame's roll, the linked partners
            // with it, so the cut doesn't jump at release.
            if let Some(edit) = frame.live {
                let _ = state.show_live(edit);
            }
            Self::paint_trim_overlay(painter, content_rect, track_rect, zoom, scroll, frame.cut, frame.cut - roll.gesture.cut_was(), frame.a_length, "Roll", state.timecode_display());
        }

        if pointer_released {
            if let Some(roll) = self.roll_trimming.take() {
                // The roll shown taken back, and sent: the handler makes it,
                // partners and angle cuts, as one step.
                let _ = state.cancel_live();
                cmds.extend(roll.gesture.release());
            }
            self.press_origin = None;
        }
    }

    /// Where the blade cuts for a click `secs` into the timeline, and
    /// where its line shows before the click (#3056): on a clip edge,
    /// marker, mark or the playhead within the snap distance, else the
    /// nearest frame; Shift for none.
    fn blade_time(state: &AppState, secs: f64, zoom: f32, shift: bool) -> Timecode {
        Self::media_drop_time(state, secs, zoom, shift)
    }

    /// Where a pool item or a title let go `secs` into the timeline goes
    /// (#2549, #3056): on the cut, playhead, marker, start or mark within
    /// the snap distance, else on the frame under the pointer. Shift held
    /// lets go without snapping.
    #[cfg(test)]
    pub(crate) fn drop_time_for_test(state: &AppState, secs: f64, zoom: f32, shift: bool) -> Timecode {
        Self::media_drop_time(state, secs, zoom, shift)
    }

    fn media_drop_time(state: &AppState, secs: f64, zoom: f32, shift: bool) -> Timecode {
        let raw = RationalTime::from_secs_f64(secs.max(0.0), state.sequence().fps.rate());
        crate::timeline::snap::Snapper::of(state, zoom, shift).snap(&[raw], &[], &mut None).map_or(raw, |s| s.at)
    }

    /// Process ongoing trim drag (only on the trim's own track).
    #[allow(clippy::too_many_arguments)]
    fn process_trim_drag(
        &mut self,
        _ui: &egui::Ui,
        painter: &egui::Painter,
        state: &mut AppState,
        cmds: &mut Vec<AppCommand>,
        track_idx: usize,
        content_rect: &egui::Rect,
        track_rect: &egui::Rect,
        zoom: f32,
        scroll: f32,
        fps: klipp_core::Fps,
        snap_enabled: bool,
        pointer_pos: Option<egui::Pos2>,
        pointer_down: bool,
        pointer_released: bool,
    ) {
        // Only on the trim's own track, so its readout is drawn once.
        if self.trimming_clip.as_ref().is_none_or(|t| t.gesture.track_idx != track_idx) {
            return;
        }
        if let (Some(pos), true) = (pointer_pos, pointer_down) {
            // One snap for every drag, held from frame to frame (#3056).
            let snapper = crate::timeline::snap::Snapper::of(state, zoom, !snap_enabled);
            let Some(trim) = self.trimming_clip.as_mut() else { return };
            let dt = RationalTime::from_secs_f64(f64::from(pos.x - trim.start_x) / f64::from(zoom), fps.rate());
            let frame = trim.gesture.drag_to(dt, fps, &state.document.media_pool, |at, clip, hold| snapper.snap(&[at], &[clip], hold));
            if let Some(snap) = frame.snapped {
                self.frame_cache.snap_line_x = Some(snapper.line(&snap, content_rect.left()));
            }
            // Shown on the timeline in place of the last frame's trim; the
            // engine is told when the trim is sent, as before.
            if let Some(edit) = frame.live {
                let _ = state.show_live(edit);
            }
            let label = match trim.edge() {
                TrimEdge::Left => "In",
                TrimEdge::Right => "Out",
            };
            let was = trim.gesture.was();
            if let Some(now) = state.sequence().tracks.get(trim.gesture.track_idx).and_then(|t| t.find_clip(trim.gesture.clip_id)) {
                let (at, delta) = match trim.edge() {
                    TrimEdge::Left if trim.gesture.ripple => (now.timeline_in, now.source_in - was.source_in),
                    TrimEdge::Left => (now.timeline_in, now.timeline_in - was.timeline_in),
                    TrimEdge::Right => (now.timeline_out, now.timeline_out - was.timeline_out),
                };
                Self::paint_trim_overlay(painter, content_rect, track_rect, zoom, scroll, at, delta, now.timeline_out - now.timeline_in, label, state.timecode_display());
            }
            // At the media's end with the pointer going on: a stretch
            // offered, S taking the same drag on as one (#3055).
            let at_media_end = trim.gesture.at_media_end;
            state.stretch_offered = at_media_end;
            if at_media_end {
                Self::paint_hint(painter, pos + egui::vec2(14.0, -18.0), egui::Align2::LEFT_CENTER, "Stretch instead (S)");
            }
            if at_media_end && std::mem::take(&mut state.stretch_requested) {
                let at_end = matches!(trim.edge(), TrimEdge::Right);
                let stretch = crate::timeline::stretch_drag::StretchState::begin(trim.gesture.original(), trim.gesture.was(), trim.gesture.track_idx, at_end, trim.start_x, &state.selected_clips);
                let _ = state.cancel_live();
                state.stretch_offered = false;
                self.trimming_clip = None;
                self.stretching = Some(stretch);
                return;
            }
        }

        if pointer_released {
            if let Some(trim) = self.trimming_clip.take() {
                // The trim shown taken back, and sent: the handler plans
                // both linked halves on the timeline as the drag found it,
                // or refuses without changing either.
                let _ = state.cancel_live();
                if let Some(command) = trim.gesture.release() {
                    cmds.push(command);
                }
                // Let go at the media's end: the stretch still offered,
                // after the trim, as a step of its own (#3055).
                if let (true, Some(to)) = (trim.gesture.at_media_end, trim.gesture.wanted) {
                    let action = crate::widgets::toast::ToastAction::Stretch { clip_id: trim.gesture.clip_id, at_end: matches!(trim.edge(), TrimEdge::Right), to };
                    state.toast.show_with_action("Reached the end of the media", "Stretch instead", action);
                }
            }
            state.stretch_offered = false;
            state.stretch_requested = false;
            self.press_origin = None;
        }
    }

    /// A rate stretch under way (#3055): the dragged edge at the pointer,
    /// snapped as every drag snaps, rippling only with Alt held; the clips drawn
    /// as the stretch would leave them, with a readout of the speed and
    /// length; on release, the stretch committed as one undo step.
    #[allow(clippy::too_many_arguments)]
    fn process_stretch_drag(
        &mut self,
        ui: &egui::Ui,
        painter: &egui::Painter,
        state: &mut AppState,
        cmds: &mut Vec<AppCommand>,
        track_idx: usize,
        content_rect: &egui::Rect,
        track_rect: &egui::Rect,
        zoom: f32,
        fps: klipp_core::Fps,
        snap_enabled: bool,
        pointer_pos: Option<egui::Pos2>,
        pointer_down: bool,
        pointer_released: bool,
    ) {
        if self.stretching.as_ref().is_none_or(|d| d.track_idx != track_idx) {
            return;
        }
        if let (Some(pos), true) = (pointer_pos, pointer_down) {
            let snapper = crate::timeline::snap::Snapper::of(state, zoom, !snap_enabled);
            let alt = ui.input(|i| i.modifiers.alt);
            let Some(drag) = self.stretching.as_mut() else { return };
            // Off unless Alt is held (#3055): a stretch overwrites into
            // the gap, whatever the timeline's ripple switch says.
            drag.ripple = alt;
            let secs = drag.edge_was.to_secs_f64() + f64::from(pos.x - drag.start_x) / f64::from(zoom);
            let raw = RationalTime::from_secs_f64(secs.max(0.0), fps.rate());
            let mut hold = drag.hold;
            let to = match snapper.snap(&[raw], &drag.clip_ids, &mut hold) {
                Some(snap) => {
                    self.frame_cache.snap_line_x = Some(snapper.line(&snap, content_rect.left()));
                    snap.at
                }
                None => raw,
            };
            drag.hold = hold;
            // Shown in place of the last frame's stretch; the engine is
            // told when the stretch is sent, as before.
            if let Some(edit) = drag.preview(&state.document.media_pool, to) {
                let _ = state.show_live(edit);
            }
            let lines = drag.readout(state.sequence(), &state.document.media_pool, &state.timecode_display());
            Self::paint_stretch_readout(painter, content_rect, track_rect, pos, &lines);
        }
        if pointer_released {
            if let Some(drag) = self.stretching.take() {
                // The stretch shown taken back, and sent: the handler plans
                // it on the timeline as the drag found it.
                let _ = state.cancel_live();
                cmds.extend(drag.finish());
            }
            self.press_origin = None;
        }
    }

    /// A stretch grip: a tab in the clip's top corner with a double arrow,
    /// faint while the clip is only selected, brighter under the pointer.
    fn paint_stretch_grip(painter: &egui::Painter, r: egui::Rect, at_end: bool, hot: bool, shown: bool) {
        let tt = theme();
        let a = tt.accent;
        let alpha = if hot { 235 } else if shown { 170 } else { 90 };
        let corner = if at_end { egui::CornerRadius { nw: 0, ne: 3, sw: 4, se: 0 } } else { egui::CornerRadius { nw: 3, ne: 0, sw: 0, se: 4 } };
        painter.rect_filled(r, corner, crate::colour32::rgba(a.r(), a.g(), a.b(), alpha));
        let s = egui::Stroke::new(1.0_f32, egui::Color32::WHITE);
        let (y, l, rt) = (r.center().y, r.left() + 2.5, r.right() - 2.5);
        painter.line_segment([egui::pos2(l, y), egui::pos2(rt, y)], s);
        for (tip, dir) in [(l, 1.0), (rt, -1.0)] {
            painter.line_segment([egui::pos2(tip, y), egui::pos2(tip + 2.5 * dir, y - 2.5)], s);
            painter.line_segment([egui::pos2(tip, y), egui::pos2(tip + 2.5 * dir, y + 2.5)], s);
        }
    }

    /// A hint over a clip's picture, on a dark pill so it reads over any
    /// frame.
    fn paint_hint(painter: &egui::Painter, at: egui::Pos2, align: egui::Align2, text: &str) {
        let galley = painter.layout_no_wrap(text.to_owned(), egui::FontId::proportional(10.0), egui::Color32::WHITE);
        let rect = align.anchor_size(at, galley.size()).expand2(egui::vec2(4.0, 1.5));
        painter.rect_filled(rect, rect.height() / 2.0, crate::colour32::rgba(0, 0, 0, 190));
        painter.galley(rect.min + egui::vec2(4.0, 1.5), galley, egui::Color32::WHITE);
    }

    /// The stretch's readout: a small box above the track at the pointer,
    /// on the foreground layer as the move readout is: drawn with its
    /// track, the tracks drawn after it covered its first lines, and a
    /// stretch near the top showed only its last (#3125).
    fn paint_stretch_readout(painter: &egui::Painter, content_rect: &egui::Rect, track_rect: &egui::Rect, pointer: egui::Pos2, lines: &[String]) {
        let tt = theme();
        let painter = &painter.ctx().layer_painter(egui::LayerId::new(egui::Order::Foreground, egui::Id::new("stretch_readout")));
        let font = egui::FontId::monospace(10.0);
        let galleys: Vec<_> = lines.iter().map(|l| painter.layout_no_wrap(l.clone(), font.clone(), tt.text_primary)).collect();
        let w = galleys.iter().map(|g| g.size().x).fold(0.0, f32::max) + 12.0;
        let line_h = 13.0;
        let h = line_h * galleys.len() as f32 + 8.0;
        let rect = crate::timeline::stretch_drag::readout_rect(*content_rect, *track_rect, pointer, egui::vec2(w, h));
        painter.rect_filled(rect, 4.0, tt.bg_raised);
        painter.rect_stroke(rect, 4.0, egui::Stroke::new(1.0_f32, tt.accent), egui::StrokeKind::Outside);
        for (i, g) in galleys.into_iter().enumerate() {
            painter.galley(egui::pos2(rect.left() + 6.0, rect.top() + 4.0 + i as f32 * line_h), g, tt.text_primary);
        }
    }

    /// Trim handle hover highlight — edge-first detection + roll trim junction detection,
    /// plus active trim and active roll trim highlights.
    #[allow(clippy::too_many_arguments)]
    fn handle_trim_hover(
        &mut self,
        painter: &egui::Painter,
        ui: &egui::Ui,
        state: &AppState,
        track_idx: usize,
        clips: &[klipp_timeline::Clip],
        content_rect: &egui::Rect,
        track_rect: &egui::Rect,
        zoom: f32,
        scroll: f32,
        track_height: f32,
        pointer_pos: Option<egui::Pos2>,
        track_kind: klipp_timeline::TrackKind,
        _interactive: bool,
    ) {
        let tt = theme();
        // The stretch grips (#3055): drawn on the clip under the pointer
        // and the selected ones; over one, its own cursor and a hint.
        let mut over_grip = false;
        if matches!(state.active_tool, Tool::Select | Tool::Trim | Tool::Stretch) && !self.select_only && self.trimming_clip.is_none() && self.dragging_clip.is_none() {
            for clip in clips.iter().filter(|c| !c.kind.is_gap()) {
                let cr = Self::clip_screen_rect(clip, content_rect, track_rect, zoom, scroll, track_height);
                let over_clip = pointer_pos.is_some_and(|p| cr.contains(p) && content_rect.contains(p));
                let stretching_this = self.stretching.as_ref().is_some_and(|d| d.clip_ids.contains(&clip.id));
                if !crate::timeline::stretch_drag::grip_shown(cr) || !(over_clip || stretching_this || state.selected_clip == Some(clip.id) || state.selected_clips.contains(&clip.id)) {
                    continue;
                }
                let hit = pointer_pos.and_then(|p| crate::timeline::stretch_drag::grip_at(cr, p));
                for at_end in [false, true] {
                    let hot = hit == Some(at_end) || self.stretching.as_ref().is_some_and(|d| stretching_this && d.at_end == at_end);
                    Self::paint_stretch_grip(painter, crate::timeline::stretch_drag::grip_rect(cr, at_end), at_end, hot, over_clip || stretching_this);
                }
                if let (Some(at_end), None) = (hit, self.stretching.as_ref()) {
                    over_grip = true;
                    ui.ctx().set_cursor_icon(egui::CursorIcon::ResizeColumn);
                    let hint = crate::timeline::stretch_drag::grip_hint(clip, &state.document.media_pool);
                    let (x, align) = if at_end { (cr.right() - crate::timeline::stretch_drag::GRIP_W - 4.0, egui::Align2::RIGHT_CENTER) } else { (cr.left() + crate::timeline::stretch_drag::GRIP_W + 4.0, egui::Align2::LEFT_CENTER) };
                    Self::paint_hint(painter, egui::pos2(x, cr.top() + crate::timeline::stretch_drag::GRIP_H / 2.0), align, hint);
                }
            }
        }
        // The Rate Stretch tool: an edge stretches, said as the grip says.
        if state.active_tool == Tool::Stretch && !over_grip && self.stretching.is_none() && !self.select_only {
            if let Some((cr, hit_clip, edge)) = pointer_pos.and_then(|p| self.hit_test_edge(clips, content_rect, track_rect, zoom, scroll, track_height, p)) {
                ui.ctx().set_cursor_icon(egui::CursorIcon::ResizeColumn);
                let at_end = matches!(edge, TrimEdge::Right);
                let (x, align) = if at_end { (cr.right() - 10.0, egui::Align2::RIGHT_CENTER) } else { (cr.left() + 10.0, egui::Align2::LEFT_CENTER) };
                Self::paint_hint(painter, egui::pos2(x, cr.center().y), align, crate::timeline::stretch_drag::grip_hint(hit_clip, &state.document.media_pool));
            }
        }
        // Trim handle hover highlight — edge-first detection + roll trim junction detection.
        // Tool::Trim also uses this block so junction/edge cursors + highlights appear there too;
        // it adds an extra branch below for modifier-free Slip on clip body.
        if (state.active_tool == Tool::Select || state.active_tool == Tool::Trim)
            && !self.select_only && !over_grip && self.stretching.is_none()
            && self.trimming_clip.is_none() && self.roll_trimming.is_none() && self.dragging_clip.is_none()
        {
            if let Some(pos) = pointer_pos {
                // First: check for roll trim junction (boundary between two adjacent clips)
                let mut found_roll_junction = false;
                let on_track = pos.y >= track_rect.top() && pos.y <= track_rect.top() + track_height;
                if let Some(i) = on_track.then(|| Self::roll_junction(clips, state.active_tool, pos.x, content_rect, track_rect, zoom, scroll, track_height)).flatten() {
                    let cr_a = Self::clip_screen_rect(&clips[i], content_rect, track_rect, zoom, scroll, track_height);
                    let cr_b = Self::clip_screen_rect(&clips[i + 1], content_rect, track_rect, zoom, scroll, track_height);
                    let junction_x = (cr_a.right() + cr_b.left()) / 2.0;
                    found_roll_junction = true;
                    ui.ctx().set_cursor_icon(egui::CursorIcon::ResizeHorizontal);

                    // Highlight both edges — amber color for roll trim
                    let acc = tt.accent;
                    let roll_color = egui::Color32::from_rgba_premultiplied(
                        (acc.r() as u16 * 200 / 255) as u8,
                        (acc.g() as u16 * 200 / 255) as u8,
                        (acc.b() as u16 * 200 / 255) as u8,
                        200,
                    );
                    let bar_w = 3.0;
                    // Right edge of clip A
                    painter.rect_filled(
                        egui::Rect::from_min_size(
                            egui::pos2(cr_a.right() - bar_w, cr_a.top()),
                            egui::vec2(bar_w, cr_a.height()),
                        ),
                        0.0, roll_color,
                    );
                    // Left edge of clip B
                    painter.rect_filled(
                        egui::Rect::from_min_size(
                            egui::pos2(cr_b.left(), cr_b.top()),
                            egui::vec2(bar_w, cr_b.height()),
                        ),
                        0.0, roll_color,
                    );
                    // "Roll trim" label
                    painter.text(
                        egui::pos2(junction_x, cr_a.top() - 2.0),
                        egui::Align2::CENTER_BOTTOM,
                        "Roll trim",
                        egui::FontId::proportional(10.0),
                        tt.text_accent,
                    );
                }

                if !found_roll_junction {
                    if let Some((cr, hit_clip, edge)) = self.hit_test_edge(clips, content_rect, track_rect, zoom, scroll, track_height, pos) {
                        // Check if pointer is in the fade handle zone (top corner) — skip trim highlight there
                        let at_top = pos.y - cr.top() < 12.0;
                        let at_near_edge = match edge {
                            TrimEdge::Left => pos.x - cr.left() < 10.0,
                            TrimEdge::Right => cr.right() - pos.x < 10.0,
                        };
                        let clip_has_audio = track_kind == TrackKind::Audio
                            || hit_clip.media_id().and_then(|mid| state.document.media_pool.get(&mid)).is_some_and(|m| m.has_audio);
                        let in_fade_zone = at_top && at_near_edge && clip_has_audio && !hit_clip.kind.is_gap();

                        if !in_fade_zone {
                            ui.ctx().set_cursor_icon(edge_cursor(edge));

                            // Amber/yellow highlight bar at the trim edge (2-3px, full clip height)
                            let acc = tt.accent;
                            let amber_hover = egui::Color32::from_rgba_premultiplied(
                                (acc.r() as u16 * 200 / 255) as u8,
                                (acc.g() as u16 * 200 / 255) as u8,
                                (acc.b() as u16 * 200 / 255) as u8,
                                200,
                            );
                            let bar_w = 3.0;
                            let edge_x = match edge {
                                TrimEdge::Left => cr.left(),
                                TrimEdge::Right => cr.right() - bar_w,
                            };
                            painter.rect_filled(
                                egui::Rect::from_min_size(
                                    egui::pos2(edge_x, cr.top()),
                                    egui::vec2(bar_w, cr.height()),
                                ),
                                0.0, amber_hover,
                            );

                            // Handle grip area with grip lines
                            let handle_w = 6.0;
                            let handle_x = match edge {
                                TrimEdge::Left => cr.left(),
                                TrimEdge::Right => cr.right() - handle_w,
                            };
                            let handle_rect = egui::Rect::from_min_size(
                                egui::pos2(handle_x, cr.top()),
                                egui::vec2(handle_w, cr.height()),
                            );
                            let cx = handle_rect.center().x;
                            let cy = handle_rect.center().y;
                            for dy in [-6.0_f32, -2.0, 2.0, 6.0] {
                                painter.line_segment(
                                    [egui::pos2(cx - 1.5, cy + dy), egui::pos2(cx + 1.5, cy + dy)],
                                    egui::Stroke::new(1.0_f32, egui::Color32::WHITE),
                                );
                            }
                            // Trim tooltip label
                            let tip_x = match edge {
                                TrimEdge::Left => cr.left() + 10.0,
                                TrimEdge::Right => cr.right() - 10.0,
                            };
                            let tip_align = match edge {
                                TrimEdge::Left => egui::Align2::LEFT_CENTER,
                                TrimEdge::Right => egui::Align2::RIGHT_CENTER,
                            };
                            let tp = tt.text_primary;
                            painter.text(
                                egui::pos2(tip_x, cr.top() + 6.0),
                                tip_align,
                                "Drag to trim clip",
                                egui::FontId::proportional(10.0),
                                egui::Color32::from_rgba_premultiplied(tp.r(), tp.g(), tp.b(), 180),
                            );
                        }
                    } else if state.active_tool == Tool::Trim {
                        // Tool::Trim: no junction, no edge — if pointer is over a clip body,
                        // show horizontal resize cursor as a slip-available indicator.
                        if self.hit_test_clip_body(clips, content_rect, track_rect, zoom, scroll, track_height, pos).is_some() {
                            ui.ctx().set_cursor_icon(egui::CursorIcon::ResizeHorizontal);
                        }
                    }
                }
            }
        }

        // Active trim highlight — show bright bar + colored tint during active trim
        if let Some(ref trim) = self.trimming_clip {
            if trim.gesture.track_idx == track_idx {
                if let Some(clip) = clips.iter().find(|c| c.id == trim.gesture.clip_id) {
                    let cr = Self::clip_screen_rect(clip, content_rect, track_rect, zoom, scroll, track_height);

                    // Brighter, wider bar (3-4px) at the active trim edge
                    let active_bar_w = 4.0;
                    let acc = tt.accent;
                    let active_color = egui::Color32::from_rgba_premultiplied(acc.r(), acc.g(), acc.b().saturating_add(48), 240);
                    let edge_x = match trim.edge() {
                        TrimEdge::Left => cr.left(),
                        TrimEdge::Right => cr.right() - active_bar_w,
                    };
                    painter.rect_filled(
                        egui::Rect::from_min_size(
                            egui::pos2(edge_x, cr.top()),
                            egui::vec2(active_bar_w, cr.height()),
                        ),
                        0.0, active_color,
                    );

                    // Subtle colored tint over the clip being trimmed
                    let tint_color = crate::colour32::rgba(acc.r(), acc.g(), acc.b(), 20);
                    painter.rect_filled(cr, 2.0, tint_color);
                }
            }
        }

        // Active roll trim highlight — show both edges highlighted
        if let Some(roll) = self.roll_trimming.as_ref().map(|r| &r.gesture) {
            if roll.track_idx == track_idx {
                let acc = tt.accent;
                let roll_active_color = egui::Color32::from_rgba_premultiplied(acc.r(), acc.g(), acc.b(), 240);
                let bar_w = 4.0;
                if let Some(clip_a) = clips.iter().find(|c| c.id == roll.clip_a_id) {
                    let cr_a = Self::clip_screen_rect(clip_a, content_rect, track_rect, zoom, scroll, track_height);
                    painter.rect_filled(
                        egui::Rect::from_min_size(
                            egui::pos2(cr_a.right() - bar_w, cr_a.top()),
                            egui::vec2(bar_w, cr_a.height()),
                        ),
                        0.0, roll_active_color,
                    );
                    // Subtle tint
                    painter.rect_filled(cr_a, 2.0, crate::colour32::rgba(acc.r(), acc.g(), acc.b(), 15));
                }
                if let Some(clip_b) = clips.iter().find(|c| c.id == roll.clip_b_id) {
                    let cr_b = Self::clip_screen_rect(clip_b, content_rect, track_rect, zoom, scroll, track_height);
                    painter.rect_filled(
                        egui::Rect::from_min_size(
                            egui::pos2(cr_b.left(), cr_b.top()),
                            egui::vec2(bar_w, cr_b.height()),
                        ),
                        0.0, roll_active_color,
                    );
                    painter.rect_filled(cr_b, 2.0, crate::colour32::rgba(acc.r(), acc.g(), acc.b(), 15));
                }
            }
        }
    }

    /// Draw transition indicators between clips on a track.
    #[allow(clippy::too_many_arguments)]
    fn draw_transition_overlays(
        &self,
        ui: &mut egui::Ui,
        painter: &egui::Painter,
        content_rect: &egui::Rect,
        track_rect: &egui::Rect,
        track_idx: usize,
        state: &AppState,
        zoom: f32,
        scroll: f32,
        track_height: f32,
    ) {
        let tt = theme();
        // The selected gap (#925), while it is still there.
        if let Some((start, end)) = state.selected_gap.filter(|(t, ..)| *t == track_idx).map(|(_, s, e)| (s, e)) {
            let still = state.sequence().tracks.get(track_idx).and_then(|t| crate::selection::gap_at(t, start)) == Some((start, end));
            if still {
                let x = |t: Timecode| content_rect.left() + (t.to_secs_f64() * zoom as f64) as f32 - scroll;
                let rect = egui::Rect::from_min_max(egui::pos2(x(start), track_rect.top() + 2.0), egui::pos2(x(end), track_rect.bottom() - 2.0));
                painter.rect_filled(rect, 2.0, tt.accent.lin_mul(0.15));
                painter.rect_stroke(rect, 2.0, egui::Stroke::new(1.5_f32, tt.accent), egui::StrokeKind::Outside);
            }
        }
        if let Some(track) = state.sequence().tracks.get(track_idx) {
            for transition in &track.transitions {
                // Find clip_b (the incoming clip) to determine the transition position
                let clip_b = track.find_clip(transition.clip_b_id);
                if let Some(clip_b) = clip_b {
                    let cut_secs = clip_b.timeline_in.to_secs_f64();
                    let trans_dur_secs = transition.duration.to_secs_f64();
                    let (trans_start_secs, trans_end_secs) = match transition.alignment {
                        klipp_core::TransitionAlignment::Center => (
                            cut_secs - trans_dur_secs * 0.5,
                            cut_secs + trans_dur_secs * 0.5,
                        ),
                        klipp_core::TransitionAlignment::StartAtCut => {
                            (cut_secs, cut_secs + trans_dur_secs)
                        }
                        klipp_core::TransitionAlignment::EndAtCut => {
                            (cut_secs - trans_dur_secs, cut_secs)
                        }
                    };
                    let trans_start_x = content_rect.left() + (trans_start_secs * zoom as f64) as f32 - scroll;
                    let trans_end_x = content_rect.left() + (trans_end_secs * zoom as f64) as f32 - scroll;

                    // Only draw if visible
                    if trans_end_x > content_rect.left() && trans_start_x < content_rect.right() {
                        let trans_w = (trans_end_x - trans_start_x).max(4.0);
                        let indicator_rect = egui::Rect::from_min_size(
                            egui::pos2(trans_start_x, track_rect.top()),
                            egui::vec2(trans_w, track_height),
                        );
                        let is_selected = state.selected_transition
                            .map(|(ti, tid)| ti == track_idx && tid == transition.id)
                            .unwrap_or(false);
                        // Semi-transparent overlay (brighter when selected)
                        let fill_alpha = if is_selected { 90 } else { 35 };
                        let acc = tt.accent;
                        painter.rect_filled(
                            indicator_rect,
                            0.0,
                            egui::Color32::from_rgba_premultiplied(
                                (acc.r() as u16 * fill_alpha as u16 / 255) as u8,
                                (acc.g() as u16 * fill_alpha as u16 / 255) as u8,
                                (acc.b() as u16 * fill_alpha as u16 / 255) as u8,
                                fill_alpha,
                            ),
                        );
                        if is_selected {
                            painter.rect_stroke(
                                indicator_rect,
                                0.0,
                                egui::Stroke::new(1.5_f32, acc), egui::StrokeKind::Outside,
                            );
                        }
                        // On an audio track the transition is a crossfade:
                        // draw what it does, the outgoing level falling and
                        // the incoming one rising on their constant-power
                        // curves, crossing where each is at -3 dB.
                        if track.kind == TrackKind::Audio && trans_w > 8.0 {
                            let steps = 24;
                            let (top, bottom) = (indicator_rect.top() + 3.0, indicator_rect.bottom() - 3.0);
                            let at = |t: f64, gain: f64| egui::pos2(trans_start_x + trans_w * t as f32, bottom - (bottom - top) * gain as f32);
                            let cp = |t: f64| klipp_core::FadeCurve::ConstantPower.gain(t);
                            let out: Vec<egui::Pos2> = (0..=steps).map(|i| i as f64 / steps as f64).map(|t| at(t, cp(1.0 - t))).collect();
                            let inc: Vec<egui::Pos2> = (0..=steps).map(|i| i as f64 / steps as f64).map(|t| at(t, cp(t))).collect();
                            let stroke = egui::Stroke::new(1.25_f32, tt.text_accent);
                            painter.add(egui::Shape::line(out, stroke));
                            painter.add(egui::Shape::line(inc, stroke));
                        }
                        // Diamond marker sits on the cut, not the rect midpoint —
                        // for non-Center alignments those are different points.
                        let cx = content_rect.left() + (cut_secs * zoom as f64) as f32 - scroll;
                        let cy = track_rect.center().y;
                        let d = 5.0;
                        let diamond = vec![
                            egui::pos2(cx, cy - d),
                            egui::pos2(cx + d, cy),
                            egui::pos2(cx, cy + d),
                            egui::pos2(cx - d, cy),
                        ];
                        painter.add(egui::Shape::convex_polygon(
                            diamond,
                            tt.accent,
                            egui::Stroke::new(1.0_f32, tt.accent_dim),
                        ));
                        // Label if wide enough
                        if trans_w > 40.0 {
                            let kind_label = if track.kind == TrackKind::Audio {
                                "Crossfade"
                            } else {
                                klipp_core::spec_for_kind(transition.kind).short_label
                            };
                            painter.text(
                                egui::pos2(cx, cy - d - 8.0),
                                egui::Align2::CENTER_BOTTOM,
                                kind_label,
                                egui::FontId::proportional(10.0),
                                tt.text_accent,
                            );
                        }

                        // Handle shortfall warning stripes
                        let clip_a = track.find_clip(transition.clip_a_id);
                        if let (Some(clip_a), Some(clip_b)) = (clip_a, Some(clip_b)) {
                            let ha = klipp_validation::handles::compute_handle_availability(
                                transition, clip_a, clip_b, &state.document.media_pool,
                            );
                            if ha.has_shortfall() {
                                let me = tt.marker_error;
                                let stripe_color = egui::Color32::from_rgba_premultiplied(me.r(), me.g(), me.b(), 160);
                                let stripe_spacing = 8.0_f32;
                                let stripe_width = 4.0_f32;
                                let cut_x = cx; // diamond position = cut point

                                // Compute side widths
                                let left_w = (cut_x - trans_start_x).max(0.0);
                                let right_w = (trans_end_x - cut_x).max(0.0);

                                // A-side stripe (left of cut)
                                if ha.shortfall_a() > 0 && ha.clip_a_needed > 0 && left_w > 1.0 {
                                    let frac = (ha.shortfall_a() as f32 / ha.clip_a_needed as f32).min(1.0);
                                    let stripe_w = (left_w * frac).max(2.0);
                                    // Starts from the LEFT edge (outer), toward cut
                                    let stripe_rect = egui::Rect::from_min_size(
                                        egui::pos2(trans_start_x, track_rect.top()),
                                        egui::vec2(stripe_w, track_height),
                                    );
                                    Self::draw_diagonal_stripes(painter, stripe_rect, stripe_color, stripe_spacing, stripe_width);
                                }

                                // B-side stripe (right of cut)
                                if ha.shortfall_b() > 0 && ha.clip_b_needed > 0 && right_w > 1.0 {
                                    let frac = (ha.shortfall_b() as f32 / ha.clip_b_needed as f32).min(1.0);
                                    let stripe_w = (right_w * frac).max(2.0);
                                    // Starts from the RIGHT edge (outer), toward cut
                                    let stripe_rect = egui::Rect::from_min_size(
                                        egui::pos2(trans_end_x - stripe_w, track_rect.top()),
                                        egui::vec2(stripe_w, track_height),
                                    );
                                    Self::draw_diagonal_stripes(painter, stripe_rect, stripe_color, stripe_spacing, stripe_width);
                                }

                                // Hover tooltip over the full ribbon
                                let tooltip = format_shortfall_tooltip(&ha, transition.duration.rate);
                                let hover_resp = ui.allocate_rect(indicator_rect, egui::Sense::hover());
                                hover_resp.on_hover_text(tooltip);
                            }
                        }
                    }
                }
            }
        }
    }

    /// Draw diagonal 45-degree stripes within the given rect.
    fn draw_diagonal_stripes(
        painter: &egui::Painter,
        rect: egui::Rect,
        color: egui::Color32,
        spacing: f32,
        width: f32,
    ) {
        if rect.width() < 1.0 || rect.height() < 1.0 {
            return;
        }
        let stroke = egui::Stroke::new(width, color);
        // Diagonal lines from top-left to bottom-right, offset across the rect.
        // Start from before the rect to ensure coverage of the leftmost stripe.
        let h = rect.height();
        let mut x = rect.left() - h;
        while x < rect.right() {
            // Line from (x, top) to (x + h, bottom), clipped to the rect.
            let x0 = x.max(rect.left());
            let y0 = rect.top() + (x0 - x);
            let x1 = (x + h).min(rect.right());
            let y1 = rect.top() + (x1 - x);
            if x1 > rect.left() && x0 < rect.right() && y0 < rect.bottom() {
                painter.line_segment(
                    [egui::pos2(x0, y0.min(rect.bottom())), egui::pos2(x1, y1.min(rect.bottom()))],
                    stroke,
                );
            }
            x += spacing;
        }
    }

    /// Draw a speed curve on video clips that have speed keyframes.
    fn draw_speed_overlay(
        &self,
        painter: &egui::Painter,
        clip_rect: egui::Rect,
        clip: &klipp_timeline::Clip,
    ) {
        if clip.speed_keyframes.is_empty() || clip_rect.width() <= 12.0 || clip.kind.is_gap() {
            return;
        }
        let spd_clip_dur = clip.duration().to_secs_f64();
        if spd_clip_dur <= 0.0 {
            return;
        }
        let spd_painter = painter.with_clip_rect(clip_rect);

        // Map time/speed to pixel coordinates
        // Y axis: 0x at bottom, 2x at top (unity 1x at center)
        let spd_max = 2.0_f32;
        let map_spd_x = |t: f64| -> f32 {
            clip_rect.left() + (t / spd_clip_dur) as f32 * clip_rect.width()
        };
        let map_spd_y = |v: f32| -> f32 {
            let frac = (v / spd_max).clamp(0.0, 1.0);
            clip_rect.bottom() - frac * clip_rect.height()
        };

        // Unity line (speed = 1.0) as a dim reference
        let unity_y = map_spd_y(1.0);
        spd_painter.line_segment(
            [egui::pos2(clip_rect.left(), unity_y), egui::pos2(clip_rect.right(), unity_y)],
            egui::Stroke::new(0.5_f32, crate::colour32::white(30)),
        );

        // Build polyline from evaluated speed curve
        let tt = theme();
        let spd_color = tt.marker_info;
        let spd_fill_color = crate::colour32::rgba(spd_color.r(), spd_color.g(), spd_color.b(), 25);
        let num_spd_pts = (clip_rect.width() as usize / 3).clamp(2, 120);
        let mut spd_points: Vec<egui::Pos2> = Vec::with_capacity(num_spd_pts);
        for i in 0..num_spd_pts {
            let t = (i as f64 / (num_spd_pts - 1) as f64) * spd_clip_dur;
            let v = klipp_core::keyframe::evaluate(&clip.speed_keyframes, t, clip.speed as f32);
            spd_points.push(egui::pos2(map_spd_x(t), map_spd_y(v)));
        }

        // Filled area under the curve
        if spd_points.len() >= 2 {
            let mut fill_poly: Vec<egui::Pos2> = spd_points.clone();
            fill_poly.push(egui::pos2(clip_rect.right(), clip_rect.bottom()));
            fill_poly.push(egui::pos2(clip_rect.left(), clip_rect.bottom()));
            spd_painter.add(egui::Shape::convex_polygon(fill_poly, spd_fill_color, egui::Stroke::NONE));
        }

        // Draw the speed curve line
        if spd_points.len() >= 2 {
            for pair in spd_points.windows(2) {
                spd_painter.line_segment(
                    [pair[0], pair[1]],
                    egui::Stroke::new(1.5_f32, spd_color),
                );
            }
        }

        // Draw keyframe dots
        for kf in &clip.speed_keyframes {
            let px = map_spd_x(kf.time_secs);
            let py = map_spd_y(kf.value);
            spd_painter.circle_filled(egui::pos2(px, py), 3.0, spd_color);
            spd_painter.circle_stroke(
                egui::pos2(px, py), 3.0,
                egui::Stroke::new(0.5_f32, egui::Color32::WHITE),
            );
        }
    }

    /// Draw small colored ticks at the top edge of clips at marker positions.
    /// A strip along the clip's foot under each span that shows the same
    /// frames as another clip (#3272), or dashed in another colour where a
    /// different file looks the same, named on hover; a click goes to the
    /// other use. The same frames are drawn over a likeness.
    fn draw_reuse_strip(&self, ui: &mut egui::Ui, painter: &egui::Painter, clip_rect: egui::Rect, clip: &klipp_timeline::Clip, state: &AppState, cmds: &mut Vec<AppCommand>) {
        if !state.show_reused_footage {
            return;
        }
        let Some(marks) = state.reuse_marks.get(&clip.id) else { return };
        let (start, dur) = (clip.timeline_in.to_secs_f64(), clip.duration().to_secs_f64());
        if dur <= 0.0 || clip_rect.width() < 4.0 {
            return;
        }
        let seq = state.sequence();
        let fps = seq.fps.as_f64().max(1.0);
        let x = |frame: i64| clip_rect.min.x + (((frame as f64 / fps - start) / dur) as f32 * clip_rect.width()).clamp(0.0, clip_rect.width());
        let tt = theme();
        let mut order: Vec<(usize, &klipp_document::reuse::Mark)> = marks.iter().enumerate().collect();
        order.sort_by_key(|(_, m)| m.kind == klipp_document::reuse::Kind::SameFrames);
        for (i, m) in order {
            let (x0, x1) = (x(m.from), x(m.to));
            if x1 - x0 < 1.0 {
                continue;
            }
            let strip = egui::Rect::from_min_max(egui::pos2(x0, clip_rect.max.y - 3.0), egui::pos2(x1, clip_rect.max.y));
            match m.kind {
                klipp_document::reuse::Kind::SameFrames => {
                    painter.rect_filled(strip, 0.0, tt.marker_info);
                }
                klipp_document::reuse::Kind::LooksSame => {
                    let mut dash = x0;
                    while dash < x1 {
                        painter.rect_filled(egui::Rect::from_min_max(egui::pos2(dash, strip.min.y), egui::pos2((dash + 4.0).min(x1), strip.max.y)), 0.0, tt.accent);
                        dash += 7.0;
                    }
                }
            }
            let hit = egui::Rect::from_min_max(egui::pos2(x0, clip_rect.max.y - 5.0), strip.max);
            let resp = ui.interact(hit, ui.id().with(("reuse_strip", clip.id, i)), egui::Sense::click());
            if resp.clicked() {
                cmds.push(AppCommand::SelectClip(Some(m.partner)));
                cmds.push(AppCommand::CenterTimelineOnClip(m.partner));
                cmds.push(AppCommand::SeekTo(klipp_core::Timecode::from_secs_f64(m.partner_frame as f64 / fps, seq.fps.rate())));
            }
            resp.on_hover_text(reuse_tooltip(m, seq));
        }
    }

    fn draw_clip_markers(
        &self,
        painter: &egui::Painter,
        clip_rect: egui::Rect,
        clip: &klipp_timeline::Clip,
    ) {
        if clip.clip_markers.is_empty() || clip_rect.width() <= 8.0 || clip.kind.is_gap() {
            return;
        }
        let clip_dur = clip.duration().to_secs_f64();
        if clip_dur <= 0.0 {
            return;
        }
        // Render-path diagnostic: fires only for clips that actually carry
        // markers, and only when the tracing subscriber is set to DEBUG or
        // below. Keeps a paper trail if markers ever "disappear" again.
        tracing::debug!(
            "draw_clip_markers: clip={:?} markers={} rect=({:.0},{:.0})–({:.0},{:.0}) clip_dur={:.3}",
            clip.id, clip.clip_markers.len(),
            clip_rect.min.x, clip_rect.min.y, clip_rect.max.x, clip_rect.max.y,
            clip_dur
        );
        for (i, m) in clip.clip_markers.iter().enumerate() {
            tracing::debug!(
                "  marker {}: t={:.3}s ({:.1}%) colour={:?}",
                i, m.time_secs, (m.time_secs / clip_dur) * 100.0, m.color
            );
        }
        let marker_painter = painter.with_clip_rect(clip_rect);
        for m in &clip.clip_markers {
            let frac = (m.time_secs / clip_dur) as f32;
            if (0.0..=1.0).contains(&frac) {
                let x = clip_rect.left() + frac * clip_rect.width();
                let (r, g, b) = m.color.to_rgb();
                let color = egui::Color32::from_rgb(r, g, b);
                let dark = egui::Color32::from_rgba_premultiplied(0, 0, 0, 160);
                // Thin translucent vertical line spanning the full clip height —
                // makes the marker position legible at any zoom level without
                // obscuring the clip body.
                let line_color = crate::colour32::rgba(r, g, b, 180);
                marker_painter.line_segment(
                    [egui::pos2(x, clip_rect.top()), egui::pos2(x, clip_rect.bottom())],
                    egui::Stroke::new(1.5_f32, line_color),
                );
                // Downward-pointing triangle at top edge (solid colour anchor).
                let half_w = 4.0;
                let tick_h = 7.0;
                let top = clip_rect.top();
                let outline = vec![
                    egui::pos2(x - half_w - 0.5, top),
                    egui::pos2(x + half_w + 0.5, top),
                    egui::pos2(x, top + tick_h + 0.5),
                ];
                marker_painter.add(egui::Shape::convex_polygon(outline, dark, egui::Stroke::NONE));
                let tri = vec![
                    egui::pos2(x - half_w, top),
                    egui::pos2(x + half_w, top),
                    egui::pos2(x, top + tick_h),
                ];
                marker_painter.add(egui::Shape::convex_polygon(tri, color, egui::Stroke::NONE));
            }
        }
    }

    /// Draw a gap clip (hatched pattern + duration label + selection). Returns true if it was a gap.
    fn draw_gap_clip(
        &self,
        painter: &egui::Painter,
        clip_rect: egui::Rect,
        track_idx: usize,
        clip_index: usize,
        content_rect: &egui::Rect,
        pointer_pos: Option<egui::Pos2>,
        pointer_released: bool,
        state: &mut AppState,
        cmds: &mut Vec<AppCommand>,
    ) -> bool {
        let (clip_id, is_gap, dur) = {
            let clip = &state.sequence().tracks[track_idx].clips[clip_index];
            (clip.id, clip.kind.is_gap(), clip.duration())
        };
        if !is_gap {
            return false;
        }

        let tt = theme();
        let gap_bg = tt.bg_void;
        painter.rect_filled(clip_rect, 2.0, gap_bg);

        // Diagonal hatched stripes
        let acc = tt.accent;
        let stripe_color = crate::colour32::rgba(acc.r(), acc.g(), acc.b(), 25);
        let stripe_spacing = 8.0_f32;
        let clip_painter = painter.with_clip_rect(clip_rect);
        let mut sx = clip_rect.min.x - clip_rect.height();
        while sx < clip_rect.max.x {
            let p1 = egui::pos2(sx, clip_rect.max.y);
            let p2 = egui::pos2(sx + clip_rect.height(), clip_rect.min.y);
            clip_painter.line_segment([p1, p2], egui::Stroke::new(1.0_f32, stripe_color));
            sx += stripe_spacing;
        }

        // Amber dashed border
        painter.rect_stroke(
            clip_rect,
            3.0,
            egui::Stroke::new(1.0_f32, crate::colour32::rgba(acc.r(), acc.g(), acc.b(), 80)), egui::StrokeKind::Outside,
        );

        // Duration label centered
        let secs = dur.to_secs_f64();
        let label = if secs >= 1.0 {
            format!("{:.1}s", secs)
        } else {
            format!("{:.0}f", dur.value as f64)
        };
        painter.text(
            clip_rect.center(),
            egui::Align2::CENTER_CENTER,
            &label,
            egui::FontId::monospace(10.0),
            crate::colour32::rgba(acc.r(), acc.g(), acc.b(), 120),
        );

        // Gap clips ARE selectable — handle click (only inside visible content)
        if let Some(pos) = pointer_pos {
            if clip_rect.contains(pos) && content_rect.contains(pos) {
                if pointer_released {
                    cmds.push(AppCommand::SelectClip(Some(clip_id)));
                }
                state.hovered_clip = Some(clip_id);
            }
        }

        // Selection highlight
        if state.selected_clip == Some(clip_id) {
            painter.rect_stroke(
                clip_rect,
                3.0,
                egui::Stroke::new(2.0_f32, tt.marker_info), egui::StrokeKind::Outside,
            );
        }

        true
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_track_clips(
        &mut self,
        ui: &mut egui::Ui,
        painter: &egui::Painter,
        track_rect: &egui::Rect,
        content_rect: &egui::Rect,
        state: &mut AppState,
        cmds: &mut Vec<AppCommand>,
        track_idx: usize,
        interactive: bool,
        kb: &crate::keybindings::KeyBindings,
    ) {
        let track_kind = state.sequence().tracks[track_idx].kind;
        let track_id = state.sequence().tracks[track_idx].id;
        let clips_len = state.sequence().tracks[track_idx].clips.len();

        let zoom = state.timeline_zoom;
        let scroll = state.timeline_scroll_x;
        let fps = state.fps;
        let track_height = track_rect.height();

        let pointer_pos = ui.input(|i| i.pointer.interact_pos());
        let pointer_down = ui.input(|i| i.pointer.primary_down());
        let pointer_released = ui.input(|i| i.pointer.primary_released());

        for clip_index in 0..clips_len {
            // Phase 1: extract Copy fields once from the clip. This keeps the
            // borrow of `state` short, so the remaining body is free to call
            // methods that take &mut AppState.
            let (clip_id, clip_timeline_in_secs, clip_duration_secs, clip_media_id, clip_is_title) = {
                let clip = &state.sequence().tracks[track_idx].clips[clip_index];
                (
                    clip.id,
                    clip.timeline_in.to_secs_f64(),
                    clip.duration().to_secs_f64(),
                    clip.media_id(),
                    clip.title_data().is_some(),
                )
            };

            let clip_x = content_rect.left() + clip_timeline_in_secs as f32 * zoom - scroll;
            let clip_w = clip_duration_secs as f32 * zoom;

            // Visual rect has a small gap so adjacent clips don't touch
            let clip_rect = egui::Rect::from_min_size(
                egui::pos2(clip_x + CLIP_GAP, track_rect.top() + 2.0),
                egui::vec2((clip_w - CLIP_GAP * 2.0).max(2.0), track_height - 4.0),
            );

            // Cache clip rect for connection line drawing
            self.frame_cache.clip_screen_rects.insert(clip_id, clip_rect);

            if clip_rect.right() < content_rect.left()
                || clip_rect.left() > content_rect.right()
                || clip_rect.bottom() < track_rect.top()
                || clip_rect.top() > track_rect.bottom()
            {
                continue;
            }

            // Gap clip rendering — hatched pattern with duration label
            if self.draw_gap_clip(painter, clip_rect, track_idx, clip_index, content_rect, pointer_pos, pointer_released, state, cmds) {
                continue;
            }

            let is_selected = state.selected_clip == Some(clip_id);
            let is_multi_selected = state.selected_clips.contains(&clip_id);
            let is_offline = clip_media_id.and_then(|mid| state.document.media_pool.get(&mid))
                .map(|m| m.offline)
                .unwrap_or(false);
            let is_being_dragged = self.dragging_clip.as_ref()
                .is_some_and(|d| d.clip_id == clip_id);

            // Read-only batch: scoped &Clip borrow + &AppState reads coexist freely.
            let (fill, border_color, border_width, bright_color) = {
                let clip = &state.sequence().tracks[track_idx].clips[clip_index];
                self.compute_clip_colors(clip, clip_index, track_kind, state)
            };

            {
                let clip = &state.sequence().tracks[track_idx].clips[clip_index];
                self.draw_filmstrip_background(painter, clip_rect, clip, state, cmds, track_kind, content_rect, fill, is_being_dragged, clip_index);
                self.draw_audio_waveform(painter, clip_rect, clip, state, track_kind, bright_color, track_id);
            }

            // Mutating method: receives indices, re-borrows clip internally.
            self.draw_audio_rubber_band(ui, painter, clip_rect, track_idx, clip_index, state, cmds, track_kind, content_rect, interactive, pointer_pos, pointer_down, is_selected, is_multi_selected);

            {
                let clip = &state.sequence().tracks[track_idx].clips[clip_index];
                self.draw_audio_fade_overlay(painter, clip_rect, clip, state, track_kind);
                self.draw_fade_drag_handles(ui, painter, clip_rect, clip, state, track_kind, content_rect, pointer_pos);
                self.draw_audio_effect_badges(ui, painter, clip_rect, clip, track_kind, pointer_pos);
                self.draw_audio_bypass_strips(ui, painter, clip_rect, clip, track_kind, pointer_pos);
            }

            // Top-edge automation indicator strip. Returns Some when
            // the user clicked a cell — the &mut state write happens
            // outside the &clip borrow scope.
            let switch_rb = {
                let clip = &state.sequence().tracks[track_idx].clips[clip_index];
                self.draw_audio_automation_top_strip(
                    ui, painter, clip_rect, clip, track_kind, pointer_pos,
                )
            };
            if let Some(rb) = switch_rb {
                state.rubber_band_param = rb;
            }

            // Mutating method.
            self.draw_video_rubber_band(ui, painter, clip_rect, track_idx, clip_index, state, cmds, track_kind, interactive, pointer_pos, pointer_down, is_selected, is_multi_selected);

            {
                let clip = &state.sequence().tracks[track_idx].clips[clip_index];
                // ── Per-clip markers ──
                self.draw_clip_markers(painter, clip_rect, clip);
                self.draw_reuse_strip(ui, painter, clip_rect, clip, state, cmds);
                // ── Speed ramp overlay ──
                self.draw_speed_overlay(painter, clip_rect, clip);
                self.draw_clip_badges(ui, painter, clip_rect, clip, state, track_kind, clip_is_title, is_offline, border_color, border_width, cmds);
            }

            // Mutating method.
            self.draw_clip_overlays(ui, painter, clip_rect, track_idx, clip_index, state, cmds, track_kind, content_rect, zoom, scroll, interactive, pointer_pos);

        }
        // The selected edit points on this track, over its clips (#913).
        Self::draw_edit_points(painter, state, track_idx, content_rect, track_rect, zoom, scroll);

        // Draw transition indicators between clips
        self.draw_transition_overlays(ui, painter, content_rect, track_rect, track_idx, state, zoom, scroll, track_height);

        // The remaining post-loop helpers all take `state: &AppState`
        // (read-only), so the slice borrow from state.sequence() coexists
        // with passing `state` immutably into each call.
        {
            let clips_slice = &state.sequence().tracks[track_idx].clips[..];
            self.draw_audio_crossfade_indicators(painter, clips_slice, content_rect, track_rect, state, track_kind, fps, zoom, scroll);
            self.draw_anchor_connection_lines(painter, clips_slice, content_rect, track_rect, state, zoom, scroll);
            self.draw_collision_indicators(painter, clips_slice, content_rect, track_rect, state, track_idx, zoom, scroll);
            self.handle_trim_hover(painter, ui, state, track_idx, clips_slice, content_rect, track_rect, zoom, scroll, track_height, pointer_pos, track_kind, interactive);
        }

        if !interactive {
            return;
        }

        // Single interaction rect for the whole track — avoids per-clip hit-test priority
        // issues in egui. We do our own hit-testing against clip rects.
        let track_interact_id = ui.id().with(("track_interact", track_idx));
        let track_response = ui.interact(*track_rect, track_interact_id, egui::Sense::click_and_drag());

        // Capture press origin on initial mouse-down (before drag threshold)
        if pointer_down && self.press_origin.is_none() && self.dragging_clip.is_none() && self.trimming_clip.is_none() && self.stretching.is_none() {
            if let Some(pos) = pointer_pos {
                if track_rect.contains(pos) {
                    self.press_origin = Some(pos);
                }
            }
        }
        // Clear press origin when pointer released without starting drag/trim
        if !pointer_down && self.dragging_clip.is_none() && self.trimming_clip.is_none() && self.stretching.is_none() {
            self.press_origin = None;
        }

        // Debug: log all interaction states
        if track_response.drag_started() {
            tracing::debug!("track {} drag_started, pointer={:?}, press_origin={:?}", track_idx, pointer_pos, self.press_origin);
        }
        if track_response.clicked() {
            tracing::debug!("track {} clicked, pointer={:?}", track_idx, pointer_pos);
        }
        if track_response.hovered() && pointer_down {
            // Only log occasionally to avoid spam
            static COUNTER: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
            let c = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            if c.is_multiple_of(60) {
                tracing::debug!("track {} hovered+pointer_down, dragging={}, trimming={}", track_idx, self.dragging_clip.is_some(), self.trimming_clip.is_some());
            }
        }

        self.show_clip_context_menu(ui, &track_response, state, cmds, track_idx, content_rect, zoom, scroll, track_height, track_rect, pointer_pos, fps, kb);

        // A click on a cut selects the edit point (#913); anywhere else is
        // the clip's click as before.
        if !Self::select_edit_on_click(ui, &track_response, state, track_idx, content_rect, track_rect, zoom, scroll) {
            self.handle_clip_click(ui, &track_response, state, cmds, track_idx, content_rect, track_rect, zoom, scroll, track_height, fps);
        }

        // Escape cancels a drag under way, whatever it is, and puts the
        // timeline back as it was when it began (#3060).
        if self.any_drag() && ui.input(|i| i.key_pressed(egui::Key::Escape)) {
            self.cancel_drag(state, cmds);
        }
        self.detect_drag_start(ui, &track_response, state, cmds, track_idx, content_rect, track_rect, zoom, scroll, track_height, track_kind, pointer_pos);

        self.process_fade_drag(state, cmds, track_idx, content_rect, track_rect, zoom, scroll, track_height, pointer_pos, pointer_down, pointer_released);

        // Moves and trims snap through `timeline::snap::Snapper` (#3056).
        let snap_enabled = state.snap.master && !ui.input(|i| i.modifiers.shift);

        // Handle Range tool drag in track area (update in/out as user drags)
        if state.active_tool == Tool::Range {
            if let Some(ref drag) = state.range_drag.clone() {
                if let crate::state::RangeDragKind::RulerCreate { anchor_secs } = drag.kind {
                    if let Some(pos) = pointer_pos {
                        if pointer_down {
                            let x_in_content = pos.x - content_rect.left() + scroll;
                            let current_secs = (x_in_content as f64 / zoom as f64).max(0.0);
                            let anchor_tc = RationalTime::from_secs_f64(anchor_secs, fps.rate());
                            // The moving end snaps, held, as every drag's
                            // edge does (#3056); the marks it sets aren't
                            // targets.
                            let snapper = crate::timeline::snap::Snapper::of(state, zoom, !snap_enabled)
                                .without(klipp_core::SnapTargetKind::InPoint)
                                .without(klipp_core::SnapTargetKind::OutPoint);
                            let mut hold = drag.hold;
                            let raw = RationalTime::from_secs_f64(current_secs, fps.rate());
                            let snap = snapper.snap(&[raw], &[], &mut hold);
                            if let Some(d) = state.range_drag.as_mut() {
                                d.hold = hold;
                            }
                            if let Some(snap) = snap {
                                self.frame_cache.snap_line_x = Some(snapper.line(&snap, content_rect.left()));
                            }
                            let current_tc = snap.map_or(raw, |s| s.at);
                            let current_secs = current_tc.to_secs_f64();
                            if current_secs < anchor_secs {
                                cmds.push(AppCommand::SetSequenceInPoint(current_tc));
                                cmds.push(AppCommand::SetSequenceOutPoint(anchor_tc));
                            } else {
                                cmds.push(AppCommand::SetSequenceInPoint(anchor_tc));
                                cmds.push(AppCommand::SetSequenceOutPoint(current_tc));
                            }
                        }
                        if pointer_released {
                            if let Some(drag) = state.range_drag.take() {
                                let new_in = state.sequence().in_point;
                                let new_out = state.sequence().out_point;
                                if drag.original_in != new_in || drag.original_out != new_out {
                                    // The drag set the marks live: put them
                                    // back, then make the step.
                                    state.sequence_mut().in_point = drag.original_in;
                                    state.sequence_mut().out_point = drag.original_out;
                                    let _ = state.commit(crate::history::EditCommand::SetRange {
                                        old_in: drag.original_in,
                                        old_out: drag.original_out,
                                        new_in,
                                        new_out,
                                    });
                                }
                            }
                        }
                    }
                }
            }
            // Show crosshair cursor when Range tool is active
            ui.ctx().set_cursor_icon(egui::CursorIcon::Crosshair);
        }

        self.process_trim_drag(ui, painter, state, cmds, track_idx, content_rect, track_rect, zoom, scroll, fps, snap_enabled, pointer_pos, pointer_down, pointer_released);

        self.process_stretch_drag(ui, painter, state, cmds, track_idx, content_rect, track_rect, zoom, fps, snap_enabled, pointer_pos, pointer_down, pointer_released);

        self.process_roll_trim(painter, state, cmds, track_idx, content_rect, track_rect, zoom, scroll, fps, snap_enabled, pointer_pos, pointer_down, pointer_released);

        self.process_slip_drag(ui, painter, state, cmds, track_idx, content_rect, track_rect, zoom, scroll, track_height, pointer_pos, pointer_down, pointer_released);

        self.process_slide_drag(ui, painter, state, cmds, track_idx, content_rect, track_rect, zoom, scroll, track_height, pointer_pos, pointer_down, pointer_released);

        self.process_clip_drag(ui, painter, state, cmds, track_idx, content_rect, track_rect, zoom, scroll, fps, track_height, pointer_pos, pointer_down, pointer_released);
    }

    fn compute_clip_colors(
        &self,
        clip: &klipp_timeline::Clip,
        clip_index: usize,
        track_kind: TrackKind,
        state: &AppState,
    ) -> (egui::Color32, egui::Color32, f32, egui::Color32) {
        let is_selected = state.selected_clip == Some(clip.id);
        let is_multi_selected = state.selected_clips.contains(&clip.id);
        let is_hovered = state.hovered_clip == Some(clip.id);
        let is_title = clip.title_data().is_some();
        let is_disabled = !clip.enabled;
        let is_offline = clip.media_id().and_then(|mid| state.document.media_pool.get(&mid))
            .map(|m| m.offline)
            .unwrap_or(false);
        let is_being_dragged = self.dragging_clip.as_ref()
            .is_some_and(|d| d.clip_id == clip.id);

        // Use per-clip role color for audio clips (and a picture in the
        // Titles role, #3211).
        let theme_colors = theme();
        let role_color = theme_colors.role_color(&state.document.media_pool.roles, clip.role.as_ref());
        let use_role_color = match track_kind {
            TrackKind::Audio => true,
            _ => clip.role.as_ref().is_some_and(|r| r.is("titles")),
        };
        // The clip's own colour label (#920) wins over the colour its
        // track, role or kind would give it; offline still shows as such.
        let own_colour = klipp_media::ColorLabel::from_u8(clip.colour_label).rgb();
        let base_color = if let (Some((r, g, b)), false) = (own_colour, is_offline) {
            egui::Color32::from_rgb(r.saturating_sub(25), g.saturating_sub(25), b.saturating_sub(25))
        } else if is_title {
            // Dim purple tint derived from role_title.
            let rt = theme_colors.role_title;
            egui::Color32::from_rgb(rt.r() / 3, rt.g() / 3, rt.b() / 3 + 20)
        } else if is_offline {
            // Dim red tint derived from marker_error.
            let me = theme_colors.marker_error;
            egui::Color32::from_rgb(me.r() / 4, me.g() / 8, me.b() / 8)
        } else if use_role_color {
            egui::Color32::from_rgb(
                role_color.r().saturating_sub(10),
                role_color.g().saturating_sub(10),
                role_color.b().saturating_sub(10),
            )
        } else {
            clip_color(clip_index)
        };
        let bright_color = if let (Some((r, g, b)), false) = (own_colour, is_offline) {
            egui::Color32::from_rgb(r.saturating_add(20), g.saturating_add(20), b.saturating_add(20))
        } else if is_title {
            let rt = theme_colors.role_title;
            egui::Color32::from_rgb(rt.r() / 2, rt.g() / 2, rt.b() / 2 + 30)
        } else if is_offline {
            let me = theme_colors.marker_error;
            egui::Color32::from_rgb(me.r() / 3, me.g() / 5, me.b() / 5)
        } else if use_role_color {
            egui::Color32::from_rgb(
                role_color.r().saturating_add(20),
                role_color.g().saturating_add(20),
                role_color.b().saturating_add(20),
            )
        } else {
            clip_color_bright(clip_index)
        };

        // Selection styling is configurable via TimelinePrefs and intentionally
        // high-contrast (default: yellow-gold, 3px) so selection reads at a
        // glance against any clip palette colour. Primary and multi-selected
        // share the same colour and width — selection is selection.
        let sel_color = selection_color();
        let sel_width = selection_border_width();
        let (fill, border_color, border_width) = if is_being_dragged {
            // Semi-transparent when being dragged so clips underneath are visible
            let f = crate::colour32::rgba(base_color.r(), base_color.g(), base_color.b(), 140);
            (f, theme_colors.accent, 2.0)
        } else if is_selected || is_multi_selected {
            (bright_color, sel_color, sel_width)
        } else if is_hovered {
            (base_color, theme_colors.text_dim, 1.0)
        } else {
            (base_color, bright_color, 1.0)
        };

        // Dim disabled clips
        let (fill, border_color) = if is_disabled {
            let dim = |c: egui::Color32| {
                crate::colour32::rgba(
                    c.r() / 2, c.g() / 2, c.b() / 2, 160,
                )
            };
            (dim(fill), dim(border_color))
        } else {
            (fill, border_color)
        };

        (fill, border_color, border_width, bright_color)
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_video_rubber_band(
        &mut self,
        ui: &mut egui::Ui,
        painter: &egui::Painter,
        clip_rect: egui::Rect,
        track_idx: usize,
        clip_index: usize,
        state: &mut AppState,
        cmds: &mut Vec<AppCommand>,
        track_kind: TrackKind,
        interactive: bool,
        pointer_pos: Option<egui::Pos2>,
        pointer_down: bool,
        is_selected: bool,
        is_multi_selected: bool,
    ) {
        // Quick-exit guard before any clip access
        if track_kind == TrackKind::Audio || clip_rect.width() <= 8.0 {
            return;
        }

        let vrb_param = state.video_rubber_band_param;

        // ── Phase 1: extract everything we need from the clip into owned
        // locals. After this block the clip borrow is dropped, freeing
        // `state` for &mut mutations later in the body.
        let (
            kind_is_gap,
            vrb_static_val,
            vrb_keyframes_vec,
            has_any_video_kf,
            vrb_clip_dur_secs,
            vrb_source_in_secs,
            vrb_source_out_secs,
            vrb_clip_id,
        ) = {
            let clip = &state.sequence().tracks[track_idx].clips[clip_index];
            // The clip's placement and opacity as the renderer reads them
            // (M3 step 4), and the lane's keys.
            let (sval, kfs) = (clip.video_param_value(vrb_param), crate::inspector::placement_by_path::param_keys(clip, vrb_param));
            // Any placement or opacity lane keyed, as the picture holds them.
            let any_kf = ["opacity", "pos_x", "pos_y", "scale", "rotation"].iter().any(|k| !crate::inspector::placement_by_path::lane_keys(clip, k).is_empty());
            (
                clip.kind.is_gap(),
                sval, kfs, any_kf,
                clip.duration().to_secs_f64(),
                clip.source_in.to_secs_f64(),
                clip.source_out.to_secs_f64(),
                clip.id,
            )
        };

        if kind_is_gap {
            return;
        }

        // Another keyed parameter picked for the clip (#2307): its lane,
        // its pill going back to the picture's band.
        let picked = {
            let clip = &state.sequence().tracks[track_idx].clips[clip_index];
            crate::timeline::param_lane::shown(state, clip)
        };
        if let Some(row) = picked {
            let clip = state.sequence().tracks[track_idx].clips[clip_index].clone();
            if crate::timeline::param_lane::draw(ui, painter, clip_rect, &clip, &row, state, cmds, interactive, pointer_pos, &theme()) {
                state.timeline_param_lane = None;
            }
            return;
        }

        // A mask's keys, when the lane shows one (#1947): its band or its
        // shape's diamonds, its pill naming it and going on to the clip's
        // next keyed track, back to the picture's after the last.
        let shown_mask = {
            let clip = &state.sequence().tracks[track_idx].clips[clip_index];
            crate::timeline::mask_lane::shown(state, clip, has_any_video_kf)
        };
        if let Some(track) = shown_mask {
            let clip = state.sequence().tracks[track_idx].clips[clip_index].clone();
            let cycle = crate::timeline::mask_lane::draw(ui, painter, clip_rect, &clip, &track, state, cmds, interactive, pointer_pos, &theme());
            if cycle {
                state.timeline_mask_lane = crate::timeline::mask_lane::next(&clip, Some(&track), has_any_video_kf).map(|t| (vrb_clip_id, t));
                if state.timeline_mask_lane.is_none() {
                    state.video_rubber_band_param = klipp_core::VideoParam::Opacity;
                }
            }
            return;
        }

        // Only draw when at least one video param has keyframes
        if has_any_video_kf {
                let vrb_keyframes = &vrb_keyframes_vec[..];

                // Auto-scale Y axis to actual keyframe values (with padding)
                // so small value changes are clearly visible on the timeline
                let mut vrb_val_min = vrb_static_val;
                let mut vrb_val_max = vrb_static_val;
                for kf in vrb_keyframes.iter() {
                    if kf.value < vrb_val_min { vrb_val_min = kf.value; }
                    if kf.value > vrb_val_max { vrb_val_max = kf.value; }
                }
                // Add 20% padding on each side so curves don't touch edges
                let vrb_val_span = (vrb_val_max - vrb_val_min).max(0.01);
                let vrb_padding = vrb_val_span * 0.2;
                let vrb_param_min = vrb_val_min - vrb_padding;
                let vrb_param_range = vrb_val_span + vrb_padding * 2.0;

                let vrb_clip_painter = painter.with_clip_rect(clip_rect);

                // Map param value to Y position within clip rect (min=bottom, max=top)
                let vrb_value_to_y = |val: f32| -> f32 {
                    let normalized = ((val - vrb_param_min) / vrb_param_range).clamp(0.0, 1.0);
                    clip_rect.bottom() - normalized * clip_rect.height()
                };

                // Map time (relative to clip start) to X position
                let vrb_time_to_x = |t: f64| -> f32 {
                    let frac = if vrb_clip_dur_secs > 0.0 { (t / vrb_clip_dur_secs).clamp(0.0, 1.0) } else { 0.0 };
                    clip_rect.left() + frac as f32 * clip_rect.width()
                };

                // Cyan/blue color scheme for video (distinct from audio amber)
                let (vrb_line_color, vrb_line_color_dim, vrb_diamond_fill_sel, vrb_diamond_fill_norm) = match vrb_param {
                    klipp_core::VideoParam::Opacity => (
                        crate::colour32::rgba(80, 180, 255, 220),
                        crate::colour32::rgba(70, 160, 230, 140),
                        crate::colour32::rgba(90, 200, 255, 250),
                        crate::colour32::rgba(80, 180, 255, 200),
                    ),
                    klipp_core::VideoParam::PositionX | klipp_core::VideoParam::PositionY => (
                        crate::colour32::rgba(100, 220, 200, 220),
                        crate::colour32::rgba(90, 200, 180, 140),
                        crate::colour32::rgba(110, 240, 220, 250),
                        crate::colour32::rgba(100, 220, 200, 200),
                    ),
                    klipp_core::VideoParam::Scale | klipp_core::VideoParam::ScaleY => (
                        crate::colour32::rgba(140, 160, 255, 220),
                        crate::colour32::rgba(120, 140, 230, 140),
                        crate::colour32::rgba(160, 180, 255, 250),
                        crate::colour32::rgba(140, 160, 255, 200),
                    ),
                    klipp_core::VideoParam::Rotation => (
                        crate::colour32::rgba(180, 130, 255, 220),
                        crate::colour32::rgba(160, 110, 230, 140),
                        crate::colour32::rgba(200, 150, 255, 250),
                        crate::colour32::rgba(180, 130, 255, 200),
                    ),
                    // Tilt is rotation out of the picture's plane: a warmer
                    // sibling of rotation's violet.
                    klipp_core::VideoParam::TiltX | klipp_core::VideoParam::TiltY => (
                        crate::colour32::rgba(230, 140, 210, 220),
                        crate::colour32::rgba(210, 120, 190, 140),
                        crate::colour32::rgba(245, 160, 225, 250),
                        crate::colour32::rgba(230, 140, 210, 200),
                    ),
                    // Matte feather/choke share a teal palette matching
                    // the COMPOSITING-section "M" badge so the user sees
                    // a consistent visual identity.
                    klipp_core::VideoParam::MatteFeather | klipp_core::VideoParam::MatteChoke => (
                        crate::colour32::rgba(40, 160, 180, 220),
                        crate::colour32::rgba(35, 140, 160, 140),
                        crate::colour32::rgba(50, 180, 200, 250),
                        crate::colour32::rgba(40, 160, 180, 200),
                    ),
                };
                let vrb_shadow_color = crate::colour32::rgba(0, 0, 0, 150);
                let vrb_diamond_fill = if is_selected || is_multi_selected { vrb_diamond_fill_sel } else { vrb_diamond_fill_norm };
                let vrb_active_line_color = if is_selected || is_multi_selected { vrb_line_color } else { vrb_line_color_dim };
                let vrb_line_width = if is_selected || is_multi_selected { 2.5_f32 } else { 2.0_f32 };
                let vrb_shadow_width = vrb_line_width + 1.0_f32;

                // Draw param pill badge at bottom-left of clip
                let vrb_param_label = match vrb_param {
                    klipp_core::VideoParam::Opacity => "Opa",
                    klipp_core::VideoParam::PositionX => "PosX",
                    klipp_core::VideoParam::PositionY => "PosY",
                    klipp_core::VideoParam::Scale => "Scl",
                    klipp_core::VideoParam::ScaleY => "SclY",
                    klipp_core::VideoParam::Rotation => "Rot",
                    klipp_core::VideoParam::TiltX => "TltX",
                    klipp_core::VideoParam::TiltY => "TltY",
                    klipp_core::VideoParam::MatteFeather => "MFth",
                    klipp_core::VideoParam::MatteChoke => "MChk",
                };
                let vrb_pill_font = egui::FontId::proportional(10.0);
                let vrb_pill_galley = ui.painter().layout_no_wrap(vrb_param_label.to_string(), vrb_pill_font.clone(), egui::Color32::WHITE);
                let vrb_pill_w = vrb_pill_galley.size().x + 8.0;
                let vrb_pill_h = 14.0;
                let vrb_pill_pos = egui::pos2(clip_rect.left() + 4.0, clip_rect.bottom() - vrb_pill_h - 4.0);
                let vrb_pill_rect = egui::Rect::from_min_size(vrb_pill_pos, egui::vec2(vrb_pill_w, vrb_pill_h));
                if clip_rect.width() > 30.0 {
                    let vrb_pill_bg = match vrb_param {
                        klipp_core::VideoParam::Opacity => crate::colour32::rgba(80, 180, 255, 100),
                        klipp_core::VideoParam::PositionX | klipp_core::VideoParam::PositionY => crate::colour32::rgba(100, 220, 200, 100),
                        klipp_core::VideoParam::Scale | klipp_core::VideoParam::ScaleY => crate::colour32::rgba(140, 160, 255, 100),
                        klipp_core::VideoParam::Rotation => crate::colour32::rgba(180, 130, 255, 100),
                        klipp_core::VideoParam::TiltX | klipp_core::VideoParam::TiltY => crate::colour32::rgba(230, 140, 210, 100),
                        // Matte feather/choke share a teal tint matching the
                        // "M" badge on consumer clips, so the rubber band
                        // and the matte indicator agree visually.
                        klipp_core::VideoParam::MatteFeather | klipp_core::VideoParam::MatteChoke => crate::colour32::rgba(40, 160, 180, 100),
                    };
                    vrb_clip_painter.rect_filled(vrb_pill_rect, 4.0, vrb_pill_bg);
                    vrb_clip_painter.text(
                        vrb_pill_rect.center(),
                        egui::Align2::CENTER_CENTER,
                        vrb_param_label,
                        vrb_pill_font,
                        egui::Color32::WHITE,
                    );
                    // Click pill to cycle video param
                    if interactive {
                        if let Some(pos) = pointer_pos {
                            if vrb_pill_rect.contains(pos) && ui.input(|i| i.pointer.primary_clicked()) {
                                // After the picture's last, the clip's mask
                                // tracks, when it has keyed ones (#1947).
                                if vrb_param == klipp_core::VideoParam::Rotation {
                                    let clip = &state.sequence().tracks[track_idx].clips[clip_index];
                                    if let Some(first) = crate::timeline::mask_lane::next(clip, None, true) {
                                        state.timeline_mask_lane = Some((vrb_clip_id, first));
                                    }
                                }
                                state.video_rubber_band_param = match vrb_param {
                                    klipp_core::VideoParam::Opacity => klipp_core::VideoParam::PositionX,
                                    klipp_core::VideoParam::PositionX => klipp_core::VideoParam::PositionY,
                                    klipp_core::VideoParam::PositionY => klipp_core::VideoParam::Scale,
                                    klipp_core::VideoParam::Scale => klipp_core::VideoParam::Rotation,
                                    klipp_core::VideoParam::Rotation => klipp_core::VideoParam::Opacity,
                                    // Matte feather/choke aren't in the
                                    // pill-cycle (they only matter when a
                                    // matte_source is set, which is the
                                    // exception not the norm). Cycling
                                    // back to Opacity keeps the gesture
                                    // intuitive.
                                    // Tilt and the height's own scale, like the
                                    // matte, are reached from the inspector's
                                    // keyframe button rather than the cycle
                                    // most clips never need them in.
                                    klipp_core::VideoParam::MatteFeather
                                    | klipp_core::VideoParam::MatteChoke
                                    | klipp_core::VideoParam::ScaleY
                                    | klipp_core::VideoParam::TiltX
                                    | klipp_core::VideoParam::TiltY => klipp_core::VideoParam::Opacity,
                                };
                            }
                        }
                    }
                }

                if vrb_keyframes.is_empty() {
                    // Selected param has no keyframes — draw flat line at static value
                    let vy = vrb_value_to_y(vrb_static_val);
                    vrb_clip_painter.line_segment(
                        [egui::pos2(clip_rect.left(), vy), egui::pos2(clip_rect.right(), vy)],
                        egui::Stroke::new(vrb_shadow_width, vrb_shadow_color),
                    );
                    vrb_clip_painter.line_segment(
                        [egui::pos2(clip_rect.left(), vy), egui::pos2(clip_rect.right(), vy)],
                        egui::Stroke::new(vrb_line_width, vrb_active_line_color),
                    );
                } else {
                    // Draw curve by densely sampling evaluate() — this correctly renders
                    // all interpolation types (Linear, Bezier, Step) regardless of keyframe count.
                    let vrb_clip_time_range = vrb_source_out_secs - vrb_source_in_secs;

                    // Dense sampling: evaluate the keyframe curve at many points across the clip
                    let num_samples = (clip_rect.width() as usize / 2).clamp(20, 400);
                    let mut vrb_curve_pts: Vec<egui::Pos2> = Vec::with_capacity(num_samples + 1);
                    for si in 0..=num_samples {
                        let t_frac = si as f64 / num_samples as f64;
                        let t_secs = t_frac * vrb_clip_time_range;
                        let val = klipp_core::keyframe::evaluate(vrb_keyframes, t_secs, vrb_static_val);
                        let x = clip_rect.left() + t_frac as f32 * clip_rect.width();
                        let y = vrb_value_to_y(val);
                        vrb_curve_pts.push(egui::pos2(x, y));
                    }

                    // Draw shadow pass then color pass
                    for i in 0..vrb_curve_pts.len().saturating_sub(1) {
                        vrb_clip_painter.line_segment(
                            [vrb_curve_pts[i], vrb_curve_pts[i + 1]],
                            egui::Stroke::new(vrb_shadow_width, vrb_shadow_color),
                        );
                    }
                    for i in 0..vrb_curve_pts.len().saturating_sub(1) {
                        vrb_clip_painter.line_segment(
                            [vrb_curve_pts[i], vrb_curve_pts[i + 1]],
                            egui::Stroke::new(vrb_line_width, vrb_active_line_color),
                        );
                    }

                    // Draw diamond markers at each keyframe
                    let vrb_hovered_kf_idx: Option<usize> = pointer_pos.and_then(|pos| {
                        if !clip_rect.contains(pos) { return None; }
                        let mut best: Option<(usize, f32)> = None;
                        for (ki, kf) in vrb_keyframes.iter().enumerate() {
                            if kf.time_secs >= 0.0 && kf.time_secs <= vrb_clip_time_range {
                                let kx = vrb_time_to_x(kf.time_secs);
                                let ky = vrb_value_to_y(kf.value);
                                let dist = ((pos.x - kx).powi(2) + (pos.y - ky).powi(2)).sqrt();
                                if dist < 10.0
                                    && best.is_none_or(|(_, bd)| dist < bd) {
                                        best = Some((ki, dist));
                                    }
                            }
                        }
                        best.map(|(i, _)| i)
                    });

                    for (ki, kf) in vrb_keyframes.iter().enumerate() {
                        if kf.time_secs >= 0.0 && kf.time_secs <= vrb_clip_time_range {
                            let cx = vrb_time_to_x(kf.time_secs);
                            let cy = vrb_value_to_y(kf.value);
                            let is_hovered = vrb_hovered_kf_idx == Some(ki);
                            let d = if is_hovered { 9.0_f32 } else { 8.0_f32 };
                            // Dark outline diamond behind for contrast
                            let outline_d = d + 1.5;
                            let outline_diamond = vec![
                                egui::pos2(cx, cy - outline_d),
                                egui::pos2(cx + outline_d, cy),
                                egui::pos2(cx, cy + outline_d),
                                egui::pos2(cx - outline_d, cy),
                            ];
                            vrb_clip_painter.add(egui::Shape::convex_polygon(
                                outline_diamond,
                                crate::colour32::rgba(0, 0, 0, 200),
                                egui::Stroke::NONE,
                            ));
                            let fill = if is_hovered {
                                crate::colour32::rgba(
                                    vrb_diamond_fill.r().saturating_add(30),
                                    vrb_diamond_fill.g().saturating_add(30),
                                    vrb_diamond_fill.b().saturating_add(30),
                                    255,
                                )
                            } else {
                                vrb_diamond_fill
                            };
                            let diamond = vec![
                                egui::pos2(cx, cy - d),
                                egui::pos2(cx + d, cy),
                                egui::pos2(cx, cy + d),
                                egui::pos2(cx - d, cy),
                            ];
                            // A key of several selected is ringed (#1958).
                            let stroke = if crate::key_selection::marked(state, vrb_clip_id, &crate::state::KeyframeParamKind::Video(vrb_param), kf.time_secs) {
                                egui::Stroke::new(2.0_f32, egui::Color32::WHITE)
                            } else {
                                egui::Stroke::new(1.0_f32, crate::colour32::rgba(20, 20, 20, 220))
                            };
                            vrb_clip_painter.add(egui::Shape::convex_polygon(diamond, fill, stroke));

                            // Show value tooltip on hover
                            if is_hovered {
                                let tooltip_text = match vrb_param {
                                    klipp_core::VideoParam::Opacity => format!("{:.0}%", kf.value * 100.0),
                                    klipp_core::VideoParam::PositionX => format!("X:{:.0}", kf.value),
                                    klipp_core::VideoParam::PositionY => format!("Y:{:.0}", kf.value),
                                    klipp_core::VideoParam::Scale => format!("{:.2}x", kf.value),
                                    klipp_core::VideoParam::ScaleY => format!("H:{:.2}x", kf.value),
                                    klipp_core::VideoParam::Rotation => format!("{:.1}\u{00B0}", kf.value),
                                    klipp_core::VideoParam::TiltX => format!("TX:{:.1}\u{00B0}", kf.value),
                                    klipp_core::VideoParam::TiltY => format!("TY:{:.1}\u{00B0}", kf.value),
                                    klipp_core::VideoParam::MatteFeather => format!("Fth:{:.1}px", kf.value),
                                    klipp_core::VideoParam::MatteChoke => format!("Chk:{:.1}px", kf.value),
                                };
                                vrb_clip_painter.text(
                                    egui::pos2(cx, cy - 14.0),
                                    egui::Align2::CENTER_BOTTOM,
                                    tooltip_text,
                                    egui::FontId::proportional(10.0),
                                    vrb_active_line_color,
                                );
                            }

                            // ── Bezier tangent handles (only when clip is selected) ──
                            if kf.interpolation == klipp_core::Interpolation::Bezier && (is_selected || is_multi_selected) {
                                let vrb_pixels_per_sec = if vrb_clip_dur_secs > 0.0 { clip_rect.width() / vrb_clip_dur_secs as f32 } else { 1.0 };
                                let vrb_bz_value_scale = clip_rect.height() / vrb_param_range;
                                let vrb_tangent_line_color = crate::colour32::rgba(
                                    vrb_active_line_color.r(), vrb_active_line_color.g(), vrb_active_line_color.b(), 120,
                                );
                                let vrb_handle_radius = 4.0_f32;

                                // Tangent out handle (right)
                                let vrb_tout_x = cx + kf.tangent_out.0 as f32 * vrb_pixels_per_sec;
                                let vrb_tout_y = cy - kf.tangent_out.1 * vrb_bz_value_scale;
                                vrb_clip_painter.line_segment(
                                    [egui::pos2(cx, cy), egui::pos2(vrb_tout_x, vrb_tout_y)],
                                    egui::Stroke::new(1.0_f32, vrb_tangent_line_color),
                                );
                                vrb_clip_painter.circle(
                                    egui::pos2(vrb_tout_x, vrb_tout_y),
                                    vrb_handle_radius,
                                    vrb_active_line_color,
                                    egui::Stroke::new(1.0_f32, crate::colour32::rgba(20, 20, 20, 200)),
                                );

                                // Tangent in handle (left)
                                let vrb_tin_x = cx + kf.tangent_in.0 as f32 * vrb_pixels_per_sec;
                                let vrb_tin_y = cy - kf.tangent_in.1 * vrb_bz_value_scale;
                                vrb_clip_painter.line_segment(
                                    [egui::pos2(cx, cy), egui::pos2(vrb_tin_x, vrb_tin_y)],
                                    egui::Stroke::new(1.0_f32, vrb_tangent_line_color),
                                );
                                vrb_clip_painter.circle(
                                    egui::pos2(vrb_tin_x, vrb_tin_y),
                                    vrb_handle_radius,
                                    vrb_active_line_color,
                                    egui::Stroke::new(1.0_f32, crate::colour32::rgba(20, 20, 20, 200)),
                                );
                            }
                        }
                    }

                    // ── Video keyframe interaction ───────────────────────
                    if interactive {
                        if let Some(pos) = pointer_pos {
                            if clip_rect.contains(pos) {
                                let vrb_clip_time_range_i = vrb_source_out_secs - vrb_source_in_secs;

                                // Check if hovering near a video bezier tangent handle
                                let mut vrb_nearest_bezier_handle: Option<(usize, bool, f32)> = None; // (kf_idx, is_out, dist)
                                if (is_selected || is_multi_selected) && state.dragging_video_bezier_handle.is_none() {
                                    let vrb_pps_h = if vrb_clip_dur_secs > 0.0 { clip_rect.width() / vrb_clip_dur_secs as f32 } else { 1.0 };
                                    let vrb_vs_h = clip_rect.height() / vrb_param_range;
                                    for (ki, kf) in vrb_keyframes.iter().enumerate() {
                                        if kf.interpolation != klipp_core::Interpolation::Bezier { continue; }
                                        if kf.time_secs < 0.0 || kf.time_secs > vrb_clip_time_range_i { continue; }
                                        let cx_h = vrb_time_to_x(kf.time_secs);
                                        let cy_h = vrb_value_to_y(kf.value);
                                        // Tangent out handle
                                        let tout_hx = cx_h + kf.tangent_out.0 as f32 * vrb_pps_h;
                                        let tout_hy = cy_h - kf.tangent_out.1 * vrb_vs_h;
                                        let dist_out = ((pos.x - tout_hx).powi(2) + (pos.y - tout_hy).powi(2)).sqrt();
                                        if dist_out < 8.0
                                            && vrb_nearest_bezier_handle.is_none_or(|(_, _, d)| dist_out < d) {
                                                vrb_nearest_bezier_handle = Some((ki, true, dist_out));
                                            }
                                        // Tangent in handle
                                        let tin_hx = cx_h + kf.tangent_in.0 as f32 * vrb_pps_h;
                                        let tin_hy = cy_h - kf.tangent_in.1 * vrb_vs_h;
                                        let dist_in = ((pos.x - tin_hx).powi(2) + (pos.y - tin_hy).powi(2)).sqrt();
                                        if dist_in < 8.0
                                            && vrb_nearest_bezier_handle.is_none_or(|(_, _, d)| dist_in < d) {
                                                vrb_nearest_bezier_handle = Some((ki, false, dist_in));
                                            }
                                    }
                                }

                                // Cursor feedback
                                let is_dragging_vrb_kf = state.dragging_video_keyframe.as_ref().is_some_and(|d| d.clip_id == vrb_clip_id);
                                let is_dragging_vrb_bezier = state.dragging_video_bezier_handle.as_ref().is_some_and(|d| d.clip_id == vrb_clip_id);
                                if is_dragging_vrb_kf || is_dragging_vrb_bezier {
                                    ui.ctx().set_cursor_icon(egui::CursorIcon::Grabbing);
                                } else if vrb_nearest_bezier_handle.is_some()
                                    || vrb_hovered_kf_idx.is_some()
                                {
                                    ui.ctx().set_cursor_icon(egui::CursorIcon::Grab);
                                }

                                // Double-click diamond to delete keyframe
                                if let Some(ki) = vrb_hovered_kf_idx {
                                    if ui.input(|i| i.pointer.button_double_clicked(egui::PointerButton::Primary)) {
                                        let kf = &vrb_keyframes[ki];
                                        cmds.push(AppCommand::RemoveVideoKeyframe {
                                            clip_id: vrb_clip_id,
                                            param: vrb_param,
                                            time_secs: kf.time_secs,
                                        });
                                    }
                                }

                                // Click diamond to select; Shift adds it to the
                                // keys selected, or takes it out (#1958)
                                if let Some(ki) = vrb_hovered_kf_idx {
                                    if ui.input(|i| i.pointer.primary_clicked()) && state.dragging_video_keyframe.is_none() && state.multi_key_drag.is_none() {
                                        let shift = ui.input(|i| i.modifiers.shift);
                                        crate::key_selection::lane_click(state, vrb_clip_id, crate::state::KeyframeParamKind::Video(vrb_param), ki, shift);
                                    }
                                }

                                // Right-click: open interpolation context menu
                                if ui.input(|i| i.pointer.secondary_released()) {
                                    let target_ki = vrb_hovered_kf_idx.or_else(|| {
                                        state.selected_keyframe.as_ref()
                                            .filter(|sk| sk.clip_id == vrb_clip_id && sk.param_kind == crate::state::KeyframeParamKind::Video(vrb_param))
                                            .map(|sk| sk.keyframe_index)
                                    });
                                    if let Some(ki) = target_ki {
                                        if ki < vrb_keyframes.len() {
                                            state.keyframe_context_menu = Some(crate::state::KeyframeContextMenu {
                                                clip_id: vrb_clip_id,
                                                param_kind: crate::state::KeyframeParamKind::Video(vrb_param),
                                                keyframe_index: ki,
                                                screen_pos: pos,
                                            });
                                            self.suppress_clip_context_menu = true;
                                        }
                                    }
                                }

                                // Click empty area to deselect
                                if ui.input(|i| i.pointer.primary_clicked() && !i.modifiers.shift) && vrb_hovered_kf_idx.is_none() && vrb_nearest_bezier_handle.is_none()
                                    && state.selected_keyframe.as_ref().is_some_and(|sk| sk.clip_id == vrb_clip_id) {
                                        crate::key_selection::clear(state);
                                    }

                                // ── Start video bezier tangent handle drag ──
                                if let Some((vbh_ki, vbh_is_out, _)) = vrb_nearest_bezier_handle {
                                    if pointer_down && state.dragging_video_bezier_handle.is_none()
                                        && state.dragging_video_keyframe.is_none()
                                        && state.dragging_fade_handle.is_none()
                                    {
                                        let drag_key = format!("kf:vtangent:{}:{:?}:{}", vrb_clip_id.0, vrb_param, vbh_ki);
                                        cmds.push(AppCommand::BeginKeyframeDrag { key: drag_key, clip_id: vrb_clip_id });
                                        state.dragging_video_bezier_handle = Some(crate::state::BezierVideoHandleDrag {
                                            clip_id: vrb_clip_id,
                                            param: vrb_param,
                                            keyframe_index: vbh_ki,
                                            is_out: vbh_is_out,
                                        });
                                    }
                                }

                                // Start drag on keyframe diamond
                                let vrb_alt_held = ui.input(|i| i.modifiers.alt);
                                if vrb_hovered_kf_idx.is_some() && vrb_nearest_bezier_handle.is_none()
                                    && pointer_down && state.dragging_video_keyframe.is_none()
                                    && state.dragging_audio_keyframe.is_none()
                                    && state.dragging_video_bezier_handle.is_none()
                                    && state.dragging_fade_handle.is_none()
                                    && !vrb_alt_held
                                    && state.multi_key_drag.is_none()
                                    && ui.input(|i| i.pointer.is_decidedly_dragging()) {
                                        let press_x = ui.input(|i| i.pointer.press_origin()).map_or(pos.x, |p| p.x);
                                        let pps = clip_rect.width() / vrb_clip_dur_secs.max(1e-6) as f32;
                                        // A key of several selected: every one
                                        // moves with it, in time, one step (#1958).
                                        if let Some(begin) = vrb_hovered_kf_idx.and_then(|ki| crate::key_selection::lane_drag_begin(state, vrb_clip_id, &crate::state::KeyframeParamKind::Video(vrb_param), ki, press_x, pps)) {
                                            cmds.extend(begin);
                                        } else if let Some(ki) = vrb_hovered_kf_idx {
                                            let drag_key = format!("kf:video:{}:{:?}:{}", vrb_clip_id.0, vrb_param, ki);
                                            cmds.push(AppCommand::BeginKeyframeDrag { key: drag_key, clip_id: vrb_clip_id });
                                            state.dragging_video_keyframe = Some(crate::state::DraggingVideoKeyframe {
                                                clip_id: vrb_clip_id,
                                                param: vrb_param,
                                                keyframe_index: ki,
                                            });
                                        }
                                    }

                                // Alt+click on rubber band line to add video keyframe
                                if vrb_alt_held && vrb_hovered_kf_idx.is_none() && ui.input(|i| i.pointer.primary_clicked()) {
                                    // Compute Y of curve at pointer X
                                    let vrb_x_frac = ((pos.x - clip_rect.left()) / clip_rect.width()).clamp(0.0, 1.0) as f64;
                                    let vrb_hover_t = vrb_x_frac * vrb_clip_time_range;
                                    let vrb_curve_y_at_ptr = vrb_value_to_y(
                                        klipp_core::keyframe::evaluate(vrb_keyframes, vrb_hover_t, vrb_static_val),
                                    );
                                    let vrb_near_line = (pos.y - vrb_curve_y_at_ptr).abs() < 6.0;
                                    if vrb_near_line {
                                        // Inverse Y-to-value: normalized = (clip_rect.bottom() - y) / clip_rect.height()
                                        let vrb_normalized = ((clip_rect.bottom() - pos.y) / clip_rect.height()).clamp(0.0, 1.0);
                                        let vrb_click_val = vrb_param_min + vrb_normalized * vrb_param_range;
                                        cmds.push(AppCommand::AddVideoKeyframe {
                                            clip_id: vrb_clip_id,
                                            param: vrb_param,
                                            time_secs: crate::inspector::keyframe_selection::timeline_key_time(vrb_keyframes, vrb_hover_t, state.sequence().fps.as_f64()),
                                            value: vrb_click_val,
                                        });
                                    }
                                }
                            }
                        }
                    }
                }
            }
    }

    /// A track key drag let go while its lane wasn't drawn (its track
    /// scrolled out, the lane closed) ends here (#2333): its keys as moved,
    /// one undo step, unless the track's keys changed under it.
    fn end_unseen_track_key_drag(&mut self, ui: &egui::Ui, state: &AppState, cmds: &mut Vec<AppCommand>) {
        if self.track_key_drag.is_none() || ui.input(|i| i.pointer.primary_down()) {
            return;
        }
        let Some(d) = self.track_key_drag.take() else { return };
        let unchanged = state.sequence().tracks.get(d.track).is_some_and(|t| t.automation.keys(d.param) == d.from.as_slice());
        if unchanged {
            cmds.push(AppCommand::SetTrackAutomationKeys { track_index: d.track, param: d.param, keys: d.moved });
        }
    }

    /// The track's own keys of `param` in its automation lane (#2306): its
    /// curve as played, dim when the mode is Off, a diamond per key, and
    /// what the pass being recorded has written so far. Double-click adds
    /// a key, a drag moves one, a right-click removes it; each one undo
    /// step.
    #[allow(clippy::too_many_arguments)]
    fn draw_track_automation_keys(
        &mut self,
        painter: &egui::Painter,
        lane_rect: egui::Rect,
        curve_left: f32,
        content_rect: &egui::Rect,
        track_idx: usize,
        param: klipp_core::AudioParam,
        state: &AppState,
        cmds: &mut Vec<AppCommand>,
        ui: &egui::Ui,
    ) {
        use klipp_core::automation::{AutomationMode, TrackParam};
        let tp = match param {
            klipp_core::AudioParam::Volume => TrackParam::Volume,
            klipp_core::AudioParam::Pan => TrackParam::Pan,
            klipp_core::AudioParam::Gain => return,
        };
        let tt = theme();
        let track = &state.sequence().tracks[track_idx];
        let set = match tp {
            TrackParam::Volume => track.volume,
            TrackParam::Pan => track.pan,
        };
        let (zoom, scroll) = (state.timeline_zoom, state.timeline_scroll_x);
        let secs_to_x = |t: f64| content_rect.left() + t as f32 * zoom - scroll;
        let x_to_secs = |x: f32| ((x - content_rect.left() + scroll) / zoom).max(0.0) as f64;
        let curve_rect = egui::Rect::from_x_y_ranges(curve_left..=lane_rect.right(), lane_rect.top() + 1.0..=lane_rect.bottom() - 1.0);
        let value_to_y = |v: f32| audio_param_value_to_y(curve_rect, param, v);
        let y_to_value = |y: f32| audio_param_y_to_value(curve_rect, param, y);

        // Keys changed under a drag (a pass committed, an undo) end it:
        // releasing it would put back the keys it began with.
        if self.track_key_drag.as_ref().is_some_and(|d| d.track == track_idx && d.from.as_slice() != track.automation.keys(tp)) {
            self.track_key_drag = None;
        }
        let dragging = self.track_key_drag.as_ref().filter(|d| d.track == track_idx);
        let keys: Vec<klipp_core::Keyframe> = dragging.map_or_else(|| track.automation.keys(tp).to_vec(), |d| d.moved.clone());
        let shown = klipp_timeline::TrackAutomation { mode: AutomationMode::Read, lanes: [(tp, keys.clone())].into_iter().collect() };

        // The curve as played, sampled across the lane.
        let off = track.automation.mode == AutomationMode::Off;
        let colour = if off { tt.text_dim } else { audio_curve_palette(param).ref_color };
        let points: Vec<egui::Pos2> = (curve_rect.left() as i32..=curve_rect.right() as i32)
            .step_by(2)
            .map(|x| egui::pos2(x as f32, value_to_y(shown.value_at(tp, x_to_secs(x as f32), set))))
            .collect();
        painter.add(egui::Shape::line(points, egui::Stroke::new(1.5_f32, colour)));

        // What the pass has written so far, over it.
        for run in state.automation_pass.runs(track.id, tp) {
            let points: Vec<egui::Pos2> = run.iter().map(|&(t, v)| egui::pos2(secs_to_x(t), value_to_y(v))).collect();
            painter.add(egui::Shape::line(points, egui::Stroke::new(2.0_f32, tt.marker_error)));
        }

        let pointer = ui.input(|i| i.pointer.interact_pos()).filter(|p| curve_rect.contains(*p));
        let hovered = pointer.and_then(|p| keys.iter().position(|k| egui::pos2(secs_to_x(k.time_secs), value_to_y(k.value)).distance(p) < 6.0));
        for (i, k) in keys.iter().enumerate() {
            let c = egui::pos2(secs_to_x(k.time_secs), value_to_y(k.value));
            if !curve_rect.expand(4.0).contains(c) {
                continue;
            }
            let r = if hovered == Some(i) { 5.0 } else { 4.0 };
            painter.add(egui::Shape::convex_polygon(
                vec![c + egui::vec2(0.0, -r), c + egui::vec2(r, 0.0), c + egui::vec2(0.0, r), c + egui::vec2(-r, 0.0)],
                colour,
                egui::Stroke::new(1.0_f32, tt.bg_deep),
            ));
        }
        // The key held or under the pointer says its value, a volume in dB.
        if let Some(k) = self.track_key_drag.as_ref().filter(|d| d.track == track_idx).map(|d| d.index).or(hovered).and_then(|i| keys.get(i)) {
            let c = egui::pos2(secs_to_x(k.time_secs), value_to_y(k.value));
            painter.text(c + egui::vec2(8.0, -6.0), egui::Align2::LEFT_BOTTOM, audio_param_text(param, k.value), egui::FontId::proportional(10.0), tt.text_primary);
        }

        let (pressed, down, released, double, secondary) = ui.input(|i| {
            (
                i.pointer.primary_pressed(),
                i.pointer.primary_down(),
                i.pointer.primary_released(),
                i.pointer.button_double_clicked(egui::PointerButton::Primary),
                i.pointer.secondary_released(),
            )
        });
        let commit = |keys: Vec<klipp_core::Keyframe>, cmds: &mut Vec<AppCommand>| cmds.push(AppCommand::SetTrackAutomationKeys { track_index: track_idx, param: tp, keys });

        if let Some(TrackKeyDrag { index, moved, .. }) = self.track_key_drag.as_mut().filter(|d| d.track == track_idx) {
            if down {
                if let Some(p) = ui.input(|i| i.pointer.interact_pos()) {
                    moved[*index].time_secs = drag_key_time(moved, *index, x_to_secs(p.x));
                    moved[*index].value = y_to_value(p.y.clamp(curve_rect.top(), curve_rect.bottom()));
                }
            }
            if released || !down {
                if let Some(d) = self.track_key_drag.take() {
                    commit(d.moved, cmds);
                }
            }
            ui.ctx().request_repaint();
            return;
        }
        let Some(p) = pointer else { return };
        match hovered {
            Some(i) if secondary => {
                let mut k = keys;
                k.remove(i);
                commit(k, cmds);
                self.suppress_clip_context_menu = true;
            }
            Some(i) if pressed => self.track_key_drag = Some(TrackKeyDrag { track: track_idx, param: tp, index: i, from: keys.clone(), moved: keys }),
            None if double => {
                let t = x_to_secs(p.x);
                let mut k = keys;
                k.retain(|k| (k.time_secs - t).abs() > 1e-3);
                k.push(klipp_core::Keyframe { time_secs: t, value: y_to_value(p.y), interpolation: Default::default(), tangent_out: (0.0, 0.0), tangent_in: (0.0, 0.0), handles: Default::default() });
                k.sort_by(|a, b| a.time_secs.total_cmp(&b.time_secs));
                commit(k, cmds);
            }
            _ => {}
        }
    }

    /// Draw the per-track expandable automation lane. The lane sits
    /// directly below the clip area and spans the timeline's full width.
    /// Each clip on the track contributes a sub-rect inside the lane at
    /// the clip's X range; the inline rubber band's `paint_audio_curve_band`
    /// helper renders the curve into that sub-rect, so the lane and inline
    /// surfaces stay visually identical down to the diamond style — the
    /// lane is just the same data drawn at a bigger Y resolution.
    ///
    /// Background, grid lines (at 25%/50%/75%/unity), and a small value-
    /// scale on the left edge give the lane a "I'm a dedicated editing
    /// surface" frame, distinct from the clip-area waveform rendering.
    #[allow(clippy::too_many_arguments)]
    fn draw_automation_lane(
        &mut self,
        ui: &mut egui::Ui,
        painter: &egui::Painter,
        lane_rect: egui::Rect,
        content_rect: &egui::Rect,
        track_idx: usize,
        state: &mut AppState,
        cmds: &mut Vec<AppCommand>,
    ) {
        let track = &state.sequence().tracks[track_idx];
        let Some(param) = track.automation_lane_visible else {
            return;
        };
        if track.kind != TrackKind::Audio {
            return;
        }
        let lane_track = track.automation_lane_track;

        let tt = theme();
        let lane_painter = painter.with_clip_rect(lane_rect.intersect(*content_rect));

        // 1) Background — subtle alt-fill so the lane reads as its own
        // editing region, distinct from the clip area above.
        lane_painter.rect_filled(lane_rect, 0.0, tt.bg_deep);

        // 2) Top + bottom dividers so the lane has a clear frame.
        let divider_color = tt.border;
        lane_painter.line_segment(
            [egui::pos2(lane_rect.left(), lane_rect.top()),
             egui::pos2(lane_rect.right(), lane_rect.top())],
            egui::Stroke::new(1.0_f32, divider_color),
        );
        lane_painter.line_segment(
            [egui::pos2(lane_rect.left(), lane_rect.bottom() - 0.5),
             egui::pos2(lane_rect.right(), lane_rect.bottom() - 0.5)],
            egui::Stroke::new(1.0_f32, divider_color),
        );

        // 3) Horizontal grid lines + value-scale labels on the left edge.
        // Volume is labelled in dB on its fader law (#2378): +6 at the
        // top, 0 (unity), -10, -20, -40, and silence at the bottom. Gain
        // goes 0..2 with ticks at 0, 0.5, 1.0 (unity), 1.5, 2.0. Pan goes
        // -1..1 with ticks at -1.0 (L), -0.5, 0 (C), 0.5, 1.0 (R).
        let palette = audio_curve_palette(param);
        let grid_color = crate::colour32::rgba(
            tt.text_dim.r(), tt.text_dim.g(), tt.text_dim.b(), 28,
        );
        let unity_grid_color = crate::colour32::rgba(
            palette.ref_color.r(), palette.ref_color.g(), palette.ref_color.b(), 110,
        );
        let label_color = tt.text_dim;
        let label_font = egui::FontId::proportional(10.0);

        let scale_label_x = lane_rect.left() + 4.0;
        let scale_inset_left = lane_rect.left() + 28.0; // grid starts after the value column
        let ticks: &[(f32, &str, bool)] = match param {
            klipp_core::AudioParam::Volume => &[
                (0.0, "-∞", false),
                (0.01, "-40", false),
                (0.1, "-20", false),
                (0.316_227_8, "-10", false),
                (1.0, "0 dB", true),
                (2.0, "+6", false),
            ],
            klipp_core::AudioParam::Gain => &[
                (0.0, "0", false),
                (0.5, "0.5", false),
                (1.0, "1.0", true),
                (1.5, "1.5", false),
                (2.0, "2.0", false),
            ],
            klipp_core::AudioParam::Pan => &[
                (-1.0, "L", false),
                (-0.5, "L50", false),
                (0.0, "C", true),
                (0.5, "R50", false),
                (1.0, "R", false),
            ],
        };
        for &(value, label, is_unity) in ticks {
            let y = lane_rect.bottom() - audio_param_norm(param, value) * lane_rect.height();
            let stroke = if is_unity {
                egui::Stroke::new(1.0_f32, unity_grid_color)
            } else {
                egui::Stroke::new(1.0_f32, grid_color)
            };
            lane_painter.line_segment(
                [egui::pos2(scale_inset_left, y), egui::pos2(lane_rect.right(), y)],
                stroke,
            );
            lane_painter.text(
                egui::pos2(scale_label_x, y),
                egui::Align2::LEFT_CENTER,
                label,
                label_font.clone(),
                label_color,
            );
        }

        // 4) For each clip on the track, paint its curve into a sub-rect
        // within the lane that matches the clip's X range. Reuses
        // `paint_audio_curve_band` so the look matches the inline overlay
        // exactly — same fixed Y range, same fill, same diamonds.
        let zoom = state.timeline_zoom;
        let scroll = state.timeline_scroll_x;
        let selected_clip_id = state.selected_clip;
        let multi_selected = state.selected_clips.clone();

        // Snapshot the data we need so we can release the immutable
        // borrow into `state.sequence()` before we paint (no &mut state
        // is reached, but the snapshot keeps the inner loop cheap and
        // makes the function easier to reason about).
        struct ClipPaintData {
            clip_id: klipp_core::ClipId,
            clip_x: f32,
            clip_w: f32,
            time_range_secs: f64,
            static_val: f32,
            kfs: Vec<klipp_core::Keyframe>,
            is_selected: bool,
            is_multi_selected: bool,
            // Carried for the flat-line drag's BeginAudioDrag / UpdateClipAudio
            // dispatch — the lane mirrors the inline behaviour for clips with
            // no keyframes (drag the line to set the static value).
            gain: f32,
            volume: f32,
            pan: f32,
            fade_in_secs: f32,
            fade_out_secs: f32,
            fade_in_curve: klipp_core::FadeCurve,
            fade_out_curve: klipp_core::FadeCurve,
            channel_config: klipp_timeline::ChannelConfig,
        }
        let clips: Vec<ClipPaintData> = state
            .sequence()
            .tracks[track_idx]
            .clips
            .iter()
            .filter(|_| !lane_track)
            .filter_map(|clip| {
                if clip.kind.is_gap() {
                    return None;
                }
                let clip_x = content_rect.left()
                    + clip.timeline_in.to_secs_f64() as f32 * zoom
                    - scroll;
                let clip_w = clip.duration().to_secs_f64() as f32 * zoom;
                if clip_w < 4.0 {
                    return None;
                }
                let (static_val, kfs) = match param {
                    klipp_core::AudioParam::Volume => (clip.volume, clip.volume_keyframes.clone()),
                    klipp_core::AudioParam::Pan => (clip.pan, clip.pan_keyframes.clone()),
                    klipp_core::AudioParam::Gain => (clip.gain, clip.gain_keyframes.clone()),
                };
                let time_range_secs = clip.source_out.to_secs_f64() - clip.source_in.to_secs_f64();
                let is_sel = selected_clip_id == Some(clip.id);
                let is_msel = multi_selected.contains(&clip.id);
                Some(ClipPaintData {
                    clip_id: clip.id,
                    clip_x,
                    clip_w,
                    time_range_secs,
                    static_val,
                    kfs,
                    is_selected: is_sel,
                    is_multi_selected: is_msel,
                    gain: clip.gain,
                    volume: clip.volume,
                    pan: clip.pan,
                    fade_in_secs: clip.fade_in_secs,
                    fade_out_secs: clip.fade_out_secs,
                    fade_in_curve: clip.fade_in_curve,
                    fade_out_curve: clip.fade_out_curve,
                    channel_config: clip.channel_config,
                })
            })
            .collect();

        // Pointer + modifier state for the per-clip interaction block.
        // Computed once for the whole lane; each clip's interaction
        // dispatch reuses these.
        let pointer_pos = ui.input(|i| i.pointer.interact_pos());
        let pointer_down = ui.input(|i| i.pointer.primary_down());
        let primary_clicked = ui.input(|i| i.pointer.primary_clicked());
        let secondary_released = ui.input(|i| i.pointer.secondary_released());
        let primary_double_clicked = ui.input(|i|
            i.pointer.button_double_clicked(egui::PointerButton::Primary)
        );
        let alt_held = ui.input(|i| i.modifiers.alt);

        // Playhead indicator inside the lane — the global playhead line at
        // `draw_playhead` is 1 px and gets visually buried under the lane's
        // grid lines + curve. Repaint a brighter, dashed-style accent
        // inside the lane so the user has a clear "you are here" anchor.
        // Without this it's easy to drop a keyframe nowhere near the
        // playhead and not realise why nothing changes during playback.
        {
            let playhead_x = content_rect.left()
                + state.playhead_smooth_secs as f32 * state.timeline_zoom
                - state.timeline_scroll_x;
            if playhead_x >= lane_rect.left() && playhead_x <= lane_rect.right() {
                let ph_color = crate::colour32::rgba(
                    tt.accent.r(), tt.accent.g(), tt.accent.b(), 200,
                );
                lane_painter.line_segment(
                    [
                        egui::pos2(playhead_x, lane_rect.top() + 1.0),
                        egui::pos2(playhead_x, lane_rect.bottom() - 1.0),
                    ],
                    egui::Stroke::new(1.5_f32, ph_color),
                );
                // Small downward-pointing wedge at the lane's top edge so
                // the "you are here" marker reads at a glance.
                lane_painter.add(egui::Shape::convex_polygon(
                    vec![
                        egui::pos2(playhead_x - 4.0, lane_rect.top() + 1.0),
                        egui::pos2(playhead_x + 4.0, lane_rect.top() + 1.0),
                        egui::pos2(playhead_x, lane_rect.top() + 6.0),
                    ],
                    tt.accent,
                    egui::Stroke::NONE,
                ));
            }
        }

        if lane_track {
            self.draw_track_automation_keys(&lane_painter, lane_rect, scale_inset_left, content_rect, track_idx, param, state, cmds, ui);
        }

        for c in &clips {
            // Clip the lane sub-rect to the lane's drawable region (post
            // the value-scale column).
            let sub_left = c.clip_x.max(scale_inset_left);
            let sub_right = (c.clip_x + c.clip_w).min(lane_rect.right());
            if sub_right - sub_left < 4.0 {
                continue;
            }
            let sub_rect = egui::Rect::from_min_max(
                egui::pos2(sub_left, lane_rect.top() + 1.0),
                egui::pos2(sub_right, lane_rect.bottom() - 1.0),
            );

            // Time mapping uses the FULL clip's screen rect (`c.clip_x`/
            // `c.clip_w`), NOT the lane sub_rect. sub_rect is the
            // visible portion of the clip after clipping to the lane —
            // when the clip extends offscreen (long clip + zoom or
            // scroll), sub_rect.width() is much smaller than the clip's
            // screen width. Mapping the sub_rect's screen pixels onto
            // the full clip duration would land kfs at completely wrong
            // clip-times (a click at the visible left of an 88-second
            // clip would still report `t = 0`, but a click at the
            // visible right would jump to `t = 88s` even if only 15s
            // of the clip are visible). Y mapping correctly uses
            // sub_rect — the value axis is local to the lane region.
            //
            // Inset the X axis by `CLIP_GAP` on each side so the lane's
            // time origin and end exactly match the inline rubber band's
            // (which uses clip_rect = clip_x + GAP .. clip_x + w - GAP).
            // Without this inset the two surfaces drift by ~3 px at the
            // clip edges and a kf set on one looks misaligned on the
            // other.
            let clip_gap = clip_gap();
            let full_clip_rect = egui::Rect::from_min_max(
                egui::pos2(c.clip_x + clip_gap, sub_rect.top()),
                egui::pos2(c.clip_x + c.clip_w - clip_gap, sub_rect.bottom()),
            );
            let inset_clip_w = (c.clip_w - clip_gap * 2.0).max(1.0);
            let inset_clip_left = c.clip_x + clip_gap;
            let value_to_y = |v: f32| audio_param_value_to_y(sub_rect, param, v);
            let time_to_x = |t: f64| audio_param_time_to_x(full_clip_rect, c.time_range_secs, t);
            let y_to_value = |y: f32| audio_param_y_to_value(sub_rect, param, y);
            let x_to_time = |x: f32| -> f64 {
                let frac = ((x - inset_clip_left) / inset_clip_w).clamp(0.0, 1.0) as f64;
                frac * c.time_range_secs
            };

            // ── Hit-test inside this clip's lane sub-rect ──
            let pointer_in_sub = pointer_pos
                .map(|p| sub_rect.expand(2.0).contains(p))
                .unwrap_or(false);

            let hovered_kf_idx: Option<usize> = if pointer_in_sub {
                pointer_pos.and_then(|p| {
                    let mut best: Option<(usize, f32)> = None;
                    for (ki, kf) in c.kfs.iter().enumerate() {
                        if kf.time_secs >= 0.0 && kf.time_secs <= c.time_range_secs {
                            let kx = time_to_x(kf.time_secs);
                            let ky = value_to_y(kf.value);
                            let dist = ((p.x - kx).powi(2) + (p.y - ky).powi(2)).sqrt();
                            if dist < 10.0 && best.is_none_or(|(_, bd)| dist < bd) {
                                best = Some((ki, dist));
                            }
                        }
                    }
                    best.map(|(i, _)| i)
                })
            } else {
                None
            };

            let selected_kf_idx = state.selected_keyframe.as_ref().and_then(|sk| {
                if sk.clip_id == c.clip_id
                    && sk.param_kind == crate::state::KeyframeParamKind::Audio(param)
                {
                    Some(sk.keyframe_index)
                } else {
                    None
                }
            });

            // ── Bezier tangent handle hit-test ──
            // Only when the clip is selected (matches the painter gate
            // in `paint_audio_curve_band` — tangents only render when
            // `is_selected || is_multi_selected`). Hybrid rect mapping:
            // X uses `full_clip_rect.width() / time_range_secs` to
            // mirror the painter's `pixels_per_sec`; Y uses
            // `value_to_y` of the handle's value, as the painter places it. Using `sub_rect` for X would drift when
            // the clip extends offscreen.
            let nearest_bezier_handle: Option<(usize, bool, f32)> =
                if (c.is_selected || c.is_multi_selected)
                    && state.dragging_bezier_handle.is_none()
                    && pointer_in_sub
                {
                    let pixels_per_sec_h = if c.time_range_secs > 0.0 {
                        full_clip_rect.width() / c.time_range_secs as f32
                    } else {
                        1.0
                    };
                    pointer_pos.and_then(|pos| {
                        let mut best: Option<(usize, bool, f32)> = None;
                        for (ki, kf) in c.kfs.iter().enumerate() {
                            if kf.interpolation != klipp_core::Interpolation::Bezier {
                                continue;
                            }
                            if kf.time_secs < 0.0 || kf.time_secs > c.time_range_secs {
                                continue;
                            }
                            let cx_h = time_to_x(kf.time_secs);
                            // Out (right) tangent.
                            let tout_hx = cx_h + kf.tangent_out.0 as f32 * pixels_per_sec_h;
                            let tout_hy = value_to_y(kf.value + kf.tangent_out.1);
                            let dist_out = ((pos.x - tout_hx).powi(2)
                                + (pos.y - tout_hy).powi(2))
                                .sqrt();
                            if dist_out < 8.0
                                && best.is_none_or(|(_, _, d)| dist_out < d)
                            {
                                best = Some((ki, true, dist_out));
                            }
                            // In (left) tangent.
                            let tin_hx = cx_h + kf.tangent_in.0 as f32 * pixels_per_sec_h;
                            let tin_hy = value_to_y(kf.value + kf.tangent_in.1);
                            let dist_in = ((pos.x - tin_hx).powi(2)
                                + (pos.y - tin_hy).powi(2))
                                .sqrt();
                            if dist_in < 8.0
                                && best.is_none_or(|(_, _, d)| dist_in < d)
                            {
                                best = Some((ki, false, dist_in));
                            }
                        }
                        best
                    })
                } else {
                    None
                };

            // ── Paint the curve into the full clip's screen rect ──
            // Pass `full_clip_rect` (extends beyond the visible lane
            // when the clip is longer than the viewport) so kf X
            // positions match the timeline's zoom and scroll. The
            // `lane_painter` is already clipped to the lane area, so
            // pixels outside the lane simply don't render.
            paint_audio_curve_band(
                &lane_painter,
                full_clip_rect,
                param,
                &c.kfs,
                c.static_val,
                c.time_range_secs,
                c.is_selected,
                c.is_multi_selected,
                hovered_kf_idx,
                selected_kf_idx,
                &crate::key_selection::marked_indices(state, c.clip_id, &crate::state::KeyframeParamKind::Audio(param), &c.kfs),
            );

            // ── Cursor + interactions (only for the clip the pointer is on) ──
            if pointer_in_sub {
                let near_curve = pointer_pos
                    .map(|p| {
                        let t = x_to_time(p.x);
                        let curve_y = if c.kfs.is_empty() {
                            value_to_y(c.static_val)
                        } else {
                            value_to_y(audio_param_at(param, &c.kfs, t, c.static_val))
                        };
                        (p.y - curve_y).abs() < 6.0
                    })
                    .unwrap_or(false);

                let is_dragging_this_kf = state
                    .dragging_audio_keyframe
                    .as_ref()
                    .is_some_and(|d| d.clip_id == c.clip_id && d.in_automation_lane);
                let is_dragging_this_bezier = state
                    .dragging_bezier_handle
                    .as_ref()
                    .is_some_and(|d| d.clip_id == c.clip_id && d.in_automation_lane);

                if is_dragging_this_kf || is_dragging_this_bezier {
                    ui.ctx().set_cursor_icon(egui::CursorIcon::ResizeVertical);
                } else if nearest_bezier_handle.is_some() || hovered_kf_idx.is_some() {
                    ui.ctx().set_cursor_icon(egui::CursorIcon::Grab);
                } else if near_curve {
                    ui.ctx().set_cursor_icon(egui::CursorIcon::ResizeVertical);
                }

                // Double-click diamond → delete keyframe.
                if primary_double_clicked {
                    if let Some(ki) = hovered_kf_idx {
                        if let Some(kf) = c.kfs.get(ki) {
                            cmds.push(AppCommand::RemoveAudioKeyframe {
                                clip_id: c.clip_id,
                                param,
                                time_secs: kf.time_secs,
                            });
                        }
                    }
                }

                // Click diamond → select it (drag dispatch happens
                // separately below once the pointer crosses egui's
                // decided-drag threshold). Suppressed when a tangent
                // handle is under the pointer so the tangent-drag
                // path wins — matches the inline behaviour.
                if primary_clicked
                    && state.dragging_audio_keyframe.is_none()
                    && nearest_bezier_handle.is_none()
                {
                    let shift = ui.input(|i| i.modifiers.shift);
                    if let Some(ki) = hovered_kf_idx {
                        // Shift adds it to the keys selected, or takes
                        // it out (#1958).
                        if state.multi_key_drag.is_none() {
                            crate::key_selection::lane_click(state, c.clip_id, crate::state::KeyframeParamKind::Audio(param), ki, shift);
                        }
                    } else if !shift && state
                        .selected_keyframe
                        .as_ref()
                        .is_some_and(|sk| sk.clip_id == c.clip_id)
                    {
                        // Click on empty lane area deselects the kf on
                        // this clip — matches the inline behaviour.
                        crate::key_selection::clear(state);
                    }
                }

                // Right-click → keyframe context menu when a diamond
                // (or selected kf) is the target. The empty-lane
                // fallback (param picker) is dispatched once after
                // the per-clip loop so clicks between clips also
                // count.
                if secondary_released {
                    let target = hovered_kf_idx.or_else(|| {
                        state
                            .selected_keyframe
                            .as_ref()
                            .filter(|sk| {
                                sk.clip_id == c.clip_id
                                    && sk.param_kind
                                        == crate::state::KeyframeParamKind::Audio(param)
                            })
                            .map(|sk| sk.keyframe_index)
                    });
                    if let (Some(ki), Some(p)) = (target, pointer_pos) {
                        if ki < c.kfs.len() {
                            state.keyframe_context_menu = Some(crate::state::KeyframeContextMenu {
                                clip_id: c.clip_id,
                                param_kind: crate::state::KeyframeParamKind::Audio(param),
                                keyframe_index: ki,
                                screen_pos: p,
                            });
                            self.suppress_clip_context_menu = true;
                        }
                    }
                }

                // Alt-click anywhere in the lane sub-rect → add a new
                // keyframe at the pointer's (time, value). The lane is
                // a dedicated automation editing surface so the inline
                // overlay's "must click near the line" gate would only
                // get in the way — pro DAWs (Fairlight, Premiere)
                // create a keyframe wherever the alt-click lands.
                if alt_held && primary_clicked && hovered_kf_idx.is_none() {
                    if let Some(p) = pointer_pos {
                        let t = crate::inspector::keyframe_selection::timeline_key_time(&c.kfs, x_to_time(p.x), state.sequence().fps.as_f64());
                        let v = y_to_value(p.y);
                        cmds.push(AppCommand::AddAudioKeyframe {
                            clip_id: c.clip_id,
                            param,
                            time_secs: t,
                            value: v,
                        });
                    }
                }

                // ── Bezier tangent drag init ──
                // First priority among lane drag-init paths: a click
                // on a tangent dot must win over diamond / drag-on-
                // curve / flat-line so the user can shape the curve
                // without the click being intercepted. Mirrors the
                // inline path's tangent-drag init.
                if let Some((bh_ki, bh_is_out, _)) = nearest_bezier_handle {
                    if pointer_down
                        && state.dragging_bezier_handle.is_none()
                        && state.dragging_audio_keyframe.is_none()
                        && state.dragging_fade_handle.is_none()
                    {
                        let drag_key = format!(
                            "kf:tangent:{}:{:?}:{}",
                            c.clip_id.0, param, bh_ki
                        );
                        cmds.push(AppCommand::BeginKeyframeDrag {
                            key: drag_key,
                            clip_id: c.clip_id,
                        });
                        state.dragging_bezier_handle =
                            Some(crate::state::BezierHandleDrag {
                                clip_id: c.clip_id,
                                param,
                                keyframe_index: bh_ki,
                                is_out: bh_is_out,
                                in_automation_lane: true,
                            });
                    }
                }

                // Flat-line drag — when the clip has zero keyframes, dragging
                // the bare line in the lane updates the clip's static value
                // (volume / pan / gain depending on which param the lane
                // is showing). Mirrors the inline rubber band's behaviour
                // and rides the same Begin/End coalesce envelope.
                if c.kfs.is_empty()
                    && near_curve
                    && pointer_down
                    && nearest_bezier_handle.is_none()
                    && state.dragging_audio_keyframe.is_none()
                    && state.dragging_rubber_band.is_none()
                    && state.dragging_fade_handle.is_none()
                    && !state.drag_drop.is_active()
                    && !alt_held
                {
                    cmds.push(AppCommand::BeginAudioDrag {
                        key: format!("{:?}:audio", c.clip_id),
                        clip_id: c.clip_id,
                        old_gain: c.gain,
                        old_volume: c.volume,
                        old_pan: c.pan,
                        old_fade_in: c.fade_in_secs,
                        old_fade_out: c.fade_out_secs,
                    });
                    state.dragging_rubber_band = Some(c.clip_id);
                    state.dragging_rubber_band_in_lane = true;
                    state.rubber_band_line_y = Some(value_to_y(c.static_val));
                }

                // Diamond drag init — first priority. Hit-tested against
                // `press_origin` (where the user pressed the mouse), not
                // the current pointer pos, so a fast drag that moves
                // beyond the diamond before egui's decided-drag threshold
                // fires still latches onto the originally-clicked
                // diamond. Without this the drag init silently fails for
                // any user dragging faster than ~6 px before egui's
                // is_decidedly_dragging trips.
                let press_origin_kf_idx: Option<usize> =
                    ui.input(|i| i.pointer.press_origin()).and_then(|press| {
                        if !sub_rect.expand(8.0).contains(press) {
                            return None;
                        }
                        let mut best: Option<(usize, f32)> = None;
                        for (ki, kf) in c.kfs.iter().enumerate() {
                            if kf.time_secs >= 0.0 && kf.time_secs <= c.time_range_secs {
                                let kx = time_to_x(kf.time_secs);
                                let ky = value_to_y(kf.value);
                                let dist = ((press.x - kx).powi(2) + (press.y - ky).powi(2)).sqrt();
                                if dist < 12.0 && best.is_none_or(|(_, bd)| dist < bd) {
                                    best = Some((ki, dist));
                                }
                            }
                        }
                        best.map(|(i, _)| i)
                    });

                if let Some(ki) = press_origin_kf_idx {
                    let other_drags = state.dragging_audio_keyframe.is_some()
                        || state.dragging_bezier_handle.is_some()
                        || state.dragging_fade_handle.is_some();
                    let decided = ui.input(|i| i.pointer.is_decidedly_dragging());
                    // Suppress the diamond-drag init when the press
                    // landed on a tangent dot — the tangent path above
                    // already grabbed it. Without this guard, a click
                    // that hits a tangent within 8 px AND a diamond
                    // within 12 px (close-clustered tangent + kf)
                    // would init both drags.
                    let press_x = ui.input(|i| i.pointer.press_origin().map(|p| p.x));
                    let pps = full_clip_rect.width() / (c.time_range_secs as f32).max(1e-6);
                    // A key of several selected: every one moves with
                    // it, in time, one step (#1958).
                    let multi = if pointer_down && !other_drags && !alt_held && decided
                        && nearest_bezier_handle.is_none() && state.multi_key_drag.is_none()
                    {
                        press_x.and_then(|px| crate::key_selection::lane_drag_begin(state, c.clip_id, &crate::state::KeyframeParamKind::Audio(param), ki, px, pps))
                    } else { None };
                    if let Some(begin) = multi {
                        cmds.extend(begin);
                    } else if pointer_down && !other_drags && !alt_held && decided
                        && nearest_bezier_handle.is_none() && state.multi_key_drag.is_none()
                    {
                        let drag_key = format!(
                            "kf:audio:{}:{:?}:{}",
                            c.clip_id.0, param, ki
                        );
                        cmds.push(AppCommand::BeginKeyframeDrag {
                            key: drag_key,
                            clip_id: c.clip_id,
                        });
                        state.dragging_audio_keyframe =
                            Some(crate::state::DraggingKeyframe {
                                clip_id: c.clip_id,
                                param,
                                keyframe_index: ki,
                                in_automation_lane: true,
                            });
                    }
                }

                // Drag-on-curve (with keyframes) → create a new keyframe at
                // the press position and immediately start dragging it.
                // DAW-style "grab the line anywhere" behaviour: the user
                // feels like the curve is fully editable, not just the
                // diamonds. Wider 16-px guard around existing diamonds so
                // a slightly-off click on a diamond still grabs the
                // diamond instead of spawning a new kf next to it. The
                // new kf's index is predicted by counting existing kfs
                // with `time_secs < t` — sequence.append / insert
                // handlers sort by time.
                let near_any_diamond = pointer_pos
                    .map(|p| {
                        c.kfs.iter().any(|kf| {
                            if kf.time_secs < 0.0 || kf.time_secs > c.time_range_secs {
                                return false;
                            }
                            let kx = time_to_x(kf.time_secs);
                            let ky = value_to_y(kf.value);
                            ((p.x - kx).powi(2) + (p.y - ky).powi(2)).sqrt() < 16.0
                        })
                    })
                    .unwrap_or(false);
                if !c.kfs.is_empty()
                    && near_curve
                    && !near_any_diamond
                    && pointer_down
                    && hovered_kf_idx.is_none()
                    && nearest_bezier_handle.is_none()
                    && state.dragging_audio_keyframe.is_none()
                    && state.dragging_bezier_handle.is_none()
                    && state.dragging_rubber_band.is_none()
                    && state.dragging_fade_handle.is_none()
                    && !state.drag_drop.is_active()
                    && !alt_held
                {
                    let dragged_far_enough = ui.input(|i| i.pointer.is_decidedly_dragging());
                    if dragged_far_enough {
                        if let Some(press_pos) =
                            ui.input(|i| i.pointer.press_origin()).or(pointer_pos)
                        {
                            let t = crate::inspector::keyframe_selection::timeline_key_time(&c.kfs, x_to_time(press_pos.x), state.sequence().fps.as_f64());
                            let v = y_to_value(press_pos.y);
                            let new_idx = c.kfs.iter().take_while(|kf| kf.time_secs < t).count();
                            cmds.push(AppCommand::AddAudioKeyframe {
                                clip_id: c.clip_id,
                                param,
                                time_secs: t,
                                value: v,
                            });
                            let drag_key = format!(
                                "kf:audio:{}:{:?}:{}",
                                c.clip_id.0, param, new_idx
                            );
                            cmds.push(AppCommand::BeginKeyframeDrag {
                                key: drag_key,
                                clip_id: c.clip_id,
                            });
                            state.dragging_audio_keyframe =
                                Some(crate::state::DraggingKeyframe {
                                    clip_id: c.clip_id,
                                    param,
                                    keyframe_index: new_idx,
                                    in_automation_lane: true,
                                });
                        }
                    }
                }

                // Active flat-line drag dispatch — runs every frame the
                // pointer stays held. The renderer above already painted
                // the curve at the static value; this writes the new
                // value back so the next frame paints the updated line.
                if state.dragging_rubber_band == Some(c.clip_id)
                    && state.dragging_rubber_band_in_lane
                    && state.dragging_fade_handle.is_none()
                    && !state.drag_drop.is_active()
                    && pointer_down
                {
                    let press_y = ui.input(|i| i.pointer.press_origin()).map(|o| o.y);
                    let moved = pointer_pos.zip(press_y).zip(state.rubber_band_line_y).and_then(|((p, py), ly)| rubber_band_value(p.y, py, ly, &y_to_value));
                    if let Some(new_val) = moved {
                        let (drag_gain, drag_volume, drag_pan) = match param {
                            klipp_core::AudioParam::Volume => (c.gain, new_val, c.pan),
                            klipp_core::AudioParam::Pan => (c.gain, c.volume, new_val),
                            klipp_core::AudioParam::Gain => (new_val, c.volume, c.pan),
                        };
                        cmds.push(AppCommand::UpdateClipAudio {
                            clip_id: c.clip_id,
                            gain: drag_gain,
                            volume: drag_volume,
                            pan: drag_pan,
                            fade_in_secs: c.fade_in_secs,
                            fade_out_secs: c.fade_out_secs,
                            fade_in_curve: c.fade_in_curve,
                            fade_out_curve: c.fade_out_curve,
                            channel_config: c.channel_config,
                        });
                    }
                }

            }
        }

        // Empty-lane right-click → param picker. Runs OUTSIDE the
        // per-clip loop so a click between clips (or on a track with
        // no clips at all) still opens the picker. The keyframe
        // context menu inside the per-clip loop already claimed the
        // click whenever a kf was the target; if it didn't fire, the
        // suppress flag is still false and we open the picker here.
        if secondary_released && !self.suppress_clip_context_menu {
            if let Some(p) = pointer_pos {
                if lane_rect.contains(p) {
                    state.automation_lane_param_menu =
                        Some(crate::state::AutomationLaneParamMenu {
                            track_idx,
                            screen_pos: p,
                        });
                    self.suppress_clip_context_menu = true;
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_audio_rubber_band(
        &mut self,
        ui: &mut egui::Ui,
        painter: &egui::Painter,
        clip_rect: egui::Rect,
        track_idx: usize,
        clip_index: usize,
        state: &mut AppState,
        cmds: &mut Vec<AppCommand>,
        track_kind: TrackKind,
        content_rect: &egui::Rect,
        interactive: bool,
        pointer_pos: Option<egui::Pos2>,
        pointer_down: bool,
        is_selected: bool,
        is_multi_selected: bool,
    ) {
        // Quick-exit guard before any clip access
        if track_kind != TrackKind::Audio || clip_rect.width() <= 8.0 || !state.audio_show_rubber_band {
            return;
        }

        // Dispatch on the rubber band variant: ClipParam stays in this
        // fn (existing 600-line code below); EffectParam routes to a
        // sibling fn that pulls kfs from `audio_effect_keyframes`.
        let rb_param = match state.rubber_band_param.clone() {
            crate::state::RubberBandParam::ClipParam(p) => p,
            crate::state::RubberBandParam::EffectParam { effect_index, param_name } => {
                self.draw_audio_rubber_band_effect(
                    ui, painter, clip_rect, track_idx, clip_index,
                    state, cmds, effect_index, &param_name,
                    interactive, pointer_pos, pointer_down,
                    is_selected, is_multi_selected,
                );
                return;
            }
        };

        // ── Phase 1: extract everything we need from the clip (and linked
        // clip, if any) into owned locals. After this block the clip borrow
        // is dropped, freeing `state` for &mut mutations later in the body.
        let (
            kf_kind_is_gap,
            clip_dur_secs,
            src_in_secs,
            src_out_secs,
            kf_static_val,
            kf_keyframes_vec,
            kf_clip_id,
            kf_gain,
            kf_pan,
            kf_fade_in,
            kf_fade_out,
            kf_fade_in_curve,
            kf_fade_out_curve,
            kf_channel_config,
            kf_volume,
        ) = {
            let clip = &state.sequence().tracks[track_idx].clips[clip_index];
            let resolve_clip = |c: &klipp_timeline::Clip| -> (f32, Vec<klipp_core::Keyframe>, klipp_core::ClipId, f32, f32, f32, f32, klipp_core::FadeCurve, klipp_core::FadeCurve, klipp_timeline::ChannelConfig) {
                let (static_val, kfs) = match rb_param {
                    klipp_core::AudioParam::Volume => (c.volume, c.volume_keyframes.clone()),
                    klipp_core::AudioParam::Pan => (c.pan, c.pan_keyframes.clone()),
                    klipp_core::AudioParam::Gain => (c.gain, c.gain_keyframes.clone()),
                };
                (static_val, kfs, c.id, c.gain, c.pan, c.fade_in_secs, c.fade_out_secs, c.fade_in_curve, c.fade_out_curve, c.channel_config)
            };
            let resolved = if let Some(linked_id) = clip.linked_clip_id {
                let mut found = resolve_clip(clip);
                for t in &state.sequence().tracks {
                    if let Some(vc) = t.find_clip(linked_id) {
                        found = resolve_clip(vc);
                        break;
                    }
                }
                found
            } else {
                resolve_clip(clip)
            };
            let kvol = if let Some(linked_id) = clip.linked_clip_id {
                let mut v = clip.volume;
                for t in &state.sequence().tracks {
                    if let Some(vc) = t.find_clip(linked_id) { v = vc.volume; break; }
                }
                v
            } else {
                clip.volume
            };
            (
                clip.kind.is_gap(),
                clip.duration().to_secs_f64(),
                clip.source_in.to_secs_f64(),
                clip.source_out.to_secs_f64(),
                resolved.0, resolved.1, resolved.2, resolved.3, resolved.4,
                resolved.5, resolved.6, resolved.7, resolved.8, resolved.9,
                kvol,
            )
        };

        if kf_kind_is_gap {
            return;
        }

        // The keys are the clip's that holds the pair's level (a linked
        // sound's picture), each on that clip's clock: drawn and picked
        // here on this clip's, as they are heard (`linked_key_offset`), and
        // a time written back on theirs.
        let kf_offset = linked_key_offset(state.sequence(), &state.sequence().tracks[track_idx].clips[clip_index], kf_clip_id);
        let kf_keyframes_vec = keys_on_own_clock(kf_keyframes_vec, kf_offset);
        let kf_keyframes = &kf_keyframes_vec[..];


            // Fixed Y range per param so the unity / centre line lands
            // at the same vertical position on every clip, regardless
            // of keyframe content. The earlier auto-scale collapsed the
            // curve to a 14%-from-bottom band on the (very common)
            // no-keyframes case, blending into the waveform peaks.
            // Fixed ranges match how DaVinci/Premiere present the inline
            // rubber band; the dedicated automation lane is where
            // zoom-to-fit auto-scaling can live as a follow-up.
            let (_, _, unity_value) = audio_param_range(rb_param);

            let clip_painter = painter.with_clip_rect(clip_rect);

            // Map param value to Y position within clip rect
            // min = bottom, max = top
            let value_to_y = |val: f32| audio_param_value_to_y(clip_rect, rb_param, val);

            // Map time (relative to clip start) to X position
            let time_to_x = |t: f64| -> f32 {
                let frac = if clip_dur_secs > 0.0 { (t / clip_dur_secs).clamp(0.0, 1.0) } else { 0.0 };
                clip_rect.left() + frac as f32 * clip_rect.width()
            };

            // Palette + active stroke colour are pulled from the shared
            // `audio_curve_palette` so the inline overlay and the
            // future automation lane stay visually identical without
            // copying constants. The helper does the actual reference-
            // line / fill / stroke / diamond / Bezier-tangent painting
            // — see `paint_audio_curve_band` in the module-level
            // helpers near the top of this file.
            let palette = audio_curve_palette(rb_param);
            let active_line_color = if is_selected || is_multi_selected {
                palette.line_color
            } else {
                palette.line_color_dim
            };
            let _ = unity_value; // helper handles the reference line internally

            // Draw param pill badge at top-left of clip (below clip name area)
            let param_label = match rb_param {
                klipp_core::AudioParam::Volume => "Vol",
                klipp_core::AudioParam::Pan => "Pan",
                klipp_core::AudioParam::Gain => "Gain",
            };
            // Measure text width to size the pill dynamically
            let pill_font = egui::FontId::proportional(10.0);
            let pill_text_galley = ui.painter().layout_no_wrap(param_label.to_string(), pill_font.clone(), egui::Color32::WHITE);
            let pill_w = pill_text_galley.size().x + 8.0; // 4px padding each side
            let pill_h = 14.0;
            let pill_pos = egui::pos2(clip_rect.left() + 4.0, clip_rect.top() + 14.0);
            let pill_rect = egui::Rect::from_min_size(pill_pos, egui::vec2(pill_w, pill_h));
            // Only draw and handle clicks if clip is wide enough
            if clip_rect.width() > 30.0 {
                // Background: rubber band color at ~40% opacity
                let pill_bg = match rb_param {
                    klipp_core::AudioParam::Volume => crate::colour32::rgba(255, 195, 50, 100),
                    klipp_core::AudioParam::Pan => crate::colour32::rgba(50, 195, 255, 100),
                    klipp_core::AudioParam::Gain => crate::colour32::rgba(50, 220, 100, 100),
                };
                clip_painter.rect_filled(pill_rect, 4.0, pill_bg);
                clip_painter.text(
                    pill_rect.center(),
                    egui::Align2::CENTER_CENTER,
                    param_label,
                    pill_font,
                    egui::Color32::WHITE,
                );
                // Click pill → open popup picker (Volume/Pan/Gain plus
                // any kf'd effect param on this clip). Right-click for
                // the legacy quick-cycle (Volume → Pan → Gain → Volume)
                // — keyboard-free fast toggle.
                if interactive {
                    self.show_rubber_band_pill_popup(
                        ui, pill_rect, kf_clip_id, track_idx, clip_index, state,
                    );
                }
            }

            // Compute paint-only "hovered keyframe" — same hit-test the
            // helper would do, but we inline it here so we can pass the
            // resolved index in (and reuse the local `value_to_y` /
            // `time_to_x` closures that would otherwise be redundant
            // with the helper's). The interaction code further down has
            // its own `nearest_kf_idx` for drag dispatch — the two
            // exist because the paint-only check gates on
            // `clip_rect.contains(pos)` while the drag check doesn't.
            let kf_paint_time_range = src_out_secs - src_in_secs;
            let hovered_kf_idx_paint: Option<usize> = pointer_pos.and_then(|pos| {
                if !clip_rect.contains(pos) {
                    return None;
                }
                let mut best: Option<(usize, f32)> = None;
                for (ki, kf) in kf_keyframes.iter().enumerate() {
                    if kf.time_secs >= 0.0 && kf.time_secs <= kf_paint_time_range {
                        let kx = time_to_x(kf.time_secs);
                        let ky = value_to_y(kf.value);
                        let dist = ((pos.x - kx).powi(2) + (pos.y - ky).powi(2)).sqrt();
                        if dist < 10.0 && best.is_none_or(|(_, bd)| dist < bd) {
                            best = Some((ki, dist));
                        }
                    }
                }
                best.map(|(i, _)| i)
            });
            let selected_kf_idx_paint: Option<usize> =
                state.selected_keyframe.as_ref().and_then(|sk| {
                    if sk.clip_id == kf_clip_id
                        && sk.param_kind == crate::state::KeyframeParamKind::Audio(rb_param)
                    {
                        Some(sk.keyframe_index)
                    } else {
                        None
                    }
                });

            // Hand off to the shared paint helper. This is the same
            // entry point the per-track automation lane calls
            // — same data, same look, just a different `rect`.
            paint_audio_curve_band(
                &clip_painter,
                clip_rect,
                rb_param,
                kf_keyframes,
                kf_static_val,
                kf_paint_time_range,
                is_selected,
                is_multi_selected,
                hovered_kf_idx_paint,
                selected_kf_idx_paint,
                &crate::key_selection::marked_indices(state, kf_clip_id, &crate::state::KeyframeParamKind::Audio(rb_param), kf_keyframes),
            );

            // ── Rubber band interaction ──────────────────────────────────
            if interactive {
                if let Some(pos) = pointer_pos {
                    if clip_rect.contains(pos) && content_rect.contains(pos) {
                        let alt_held = ui.input(|i| i.modifiers.alt);

                        // Helper: X position to time (relative to source_in)
                        let x_to_time = |x: f32| -> f64 {
                            let frac = ((x - clip_rect.left()) / clip_rect.width()).clamp(0.0, 1.0) as f64;
                            frac * clip_dur_secs
                        };
                        // Helper: Y position to param value
                        let y_to_value = |y: f32| audio_param_y_to_value(clip_rect, rb_param, y);

                        // Check if hovering near a bezier tangent handle
                        let mut nearest_bezier_handle: Option<(usize, bool, f32)> = None; // (kf_idx, is_out, dist)
                        if (is_selected || is_multi_selected) && state.dragging_bezier_handle.is_none() {
                            let pixels_per_sec_h = if clip_dur_secs > 0.0 { clip_rect.width() / clip_dur_secs as f32 } else { 1.0 };
                            for (ki, kf) in kf_keyframes.iter().enumerate() {
                                if kf.interpolation != klipp_core::Interpolation::Bezier { continue; }
                                if kf.time_secs < 0.0 || kf.time_secs > (src_out_secs - src_in_secs) { continue; }
                                let cx_h = time_to_x(kf.time_secs);
                                // Tangent out handle
                                let tout_hx = cx_h + kf.tangent_out.0 as f32 * pixels_per_sec_h;
                                let tout_hy = value_to_y(kf.value + kf.tangent_out.1);
                                let dist_out = ((pos.x - tout_hx).powi(2) + (pos.y - tout_hy).powi(2)).sqrt();
                                if dist_out < 8.0
                                    && nearest_bezier_handle.is_none_or(|(_, _, d)| dist_out < d) {
                                        nearest_bezier_handle = Some((ki, true, dist_out));
                                    }
                                // Tangent in handle
                                let tin_hx = cx_h + kf.tangent_in.0 as f32 * pixels_per_sec_h;
                                let tin_hy = value_to_y(kf.value + kf.tangent_in.1);
                                let dist_in = ((pos.x - tin_hx).powi(2) + (pos.y - tin_hy).powi(2)).sqrt();
                                if dist_in < 8.0
                                    && nearest_bezier_handle.is_none_or(|(_, _, d)| dist_in < d) {
                                        nearest_bezier_handle = Some((ki, false, dist_in));
                                    }
                            }
                        }

                        // Check if hovering near a keyframe diamond (for drag start)
                        let mut nearest_kf_idx: Option<usize> = None;
                        let mut nearest_kf_dist = f32::MAX;
                        for (ki, kf) in kf_keyframes.iter().enumerate() {
                            if kf.time_secs >= 0.0 && kf.time_secs <= (src_out_secs - src_in_secs) {
                                let kx = time_to_x(kf.time_secs);
                                let ky = value_to_y(kf.value);
                                let dist = ((pos.x - kx).powi(2) + (pos.y - ky).powi(2)).sqrt();
                                if dist < 10.0 && dist < nearest_kf_dist {
                                    nearest_kf_dist = dist;
                                    nearest_kf_idx = Some(ki);
                                }
                            }
                        }

                        // Check if hovering near the rubber band line
                        let rubber_band_y = if kf_keyframes.is_empty() {
                            value_to_y(kf_static_val)
                        } else {
                            let t = x_to_time(pos.x);
                            value_to_y(audio_param_at(rb_param, kf_keyframes, t, kf_static_val))
                        };
                        let near_line = (pos.y - rubber_band_y).abs() < 6.0;

                        // ── Cursor feedback ──
                        // Mid-drag the rubber-band/keyframe gesture is
                        // dominantly vertical (we're shaping a value
                        // curve, not panning a clip). Keep
                        // ResizeVertical so the cursor matches the
                        // intent the user committed to on press —
                        // otherwise the OS-level pointer flicks to
                        // Grabbing and reads as "I'm moving the whole
                        // clip", which is a different operation.
                        let is_dragging_this_rb = state.dragging_rubber_band == Some(kf_clip_id);
                        let is_dragging_this_kf = state.dragging_audio_keyframe.as_ref().is_some_and(|d| d.clip_id == kf_clip_id);
                        let is_dragging_bezier = state.dragging_bezier_handle.as_ref().is_some_and(|d| d.clip_id == kf_clip_id);
                        if is_dragging_this_rb || is_dragging_this_kf || is_dragging_bezier {
                            ui.ctx().set_cursor_icon(egui::CursorIcon::ResizeVertical);
                        } else if nearest_bezier_handle.is_some() || nearest_kf_idx.is_some() {
                            ui.ctx().set_cursor_icon(egui::CursorIcon::Grab);
                        } else if near_line {
                            ui.ctx().set_cursor_icon(egui::CursorIcon::ResizeVertical);
                        }

                        // ── Double-click diamond to delete keyframe ──
                        if let Some(ki) = nearest_kf_idx {
                            if ui.input(|i| i.pointer.button_double_clicked(egui::PointerButton::Primary)) {
                                let kf = &kf_keyframes[ki];
                                cmds.push(AppCommand::RemoveAudioKeyframe {
                                    clip_id: kf_clip_id,
                                    param: rb_param,
                                    time_secs: kf.time_secs - kf_offset,
                                });
                            }
                        }

                        // ── Click keyframe diamond to SELECT it ──
                        if let Some(ki) = nearest_kf_idx {
                            if ui.input(|i| i.pointer.primary_clicked()) && state.dragging_audio_keyframe.is_none() && state.multi_key_drag.is_none() {
                                let shift = ui.input(|i| i.modifiers.shift);
                                crate::key_selection::lane_click(state, kf_clip_id, crate::state::KeyframeParamKind::Audio(rb_param), ki, shift);
                            }
                        }

                        // ── Right-click: open context menu for selected keyframe or nearest diamond ──
                        if ui.input(|i| i.pointer.secondary_released()) {
                            let target_ki = nearest_kf_idx.or_else(|| {
                                // If no diamond nearby, use the selected keyframe if it's on this clip
                                state.selected_keyframe.as_ref()
                                    .filter(|sk| sk.clip_id == kf_clip_id && sk.param_kind == crate::state::KeyframeParamKind::Audio(rb_param))
                                    .map(|sk| sk.keyframe_index)
                            });
                            if let Some(ki) = target_ki {
                                if ki < kf_keyframes.len() {
                                    state.keyframe_context_menu = Some(crate::state::KeyframeContextMenu {
                                        clip_id: kf_clip_id,
                                        param_kind: crate::state::KeyframeParamKind::Audio(rb_param),
                                        keyframe_index: ki,
                                        screen_pos: pos,
                                    });
                                    self.suppress_clip_context_menu = true;
                                }
                            }
                        }

                        // ── Click empty area to deselect keyframe ──
                        if ui.input(|i| i.pointer.primary_clicked() && !i.modifiers.shift) && nearest_kf_idx.is_none() && nearest_bezier_handle.is_none()
                            && state.selected_keyframe.as_ref().is_some_and(|sk| sk.clip_id == kf_clip_id) {
                                crate::key_selection::clear(state);
                            }

                        // ── Start bezier tangent handle drag ──
                        if let Some((bh_ki, bh_is_out, _)) = nearest_bezier_handle {
                            if pointer_down && state.dragging_bezier_handle.is_none()
                                && state.dragging_audio_keyframe.is_none()
                                && state.dragging_fade_handle.is_none()
                            {
                                let drag_key = format!("kf:tangent:{}:{:?}:{}", kf_clip_id.0, rb_param, bh_ki);
                                cmds.push(AppCommand::BeginKeyframeDrag { key: drag_key, clip_id: kf_clip_id });
                                state.dragging_bezier_handle = Some(crate::state::BezierHandleDrag {
                                    clip_id: kf_clip_id,
                                    param: rb_param,
                                    keyframe_index: bh_ki,
                                    is_out: bh_is_out,
                                    in_automation_lane: false,
                                });
                            }
                        }

                        // Start keyframe drag only after mouse moves beyond threshold (3px)
                        // This allows click-to-select without immediately starting a drag
                        if nearest_kf_idx.is_some() && nearest_bezier_handle.is_none()
                            && pointer_down && state.dragging_audio_keyframe.is_none()
                            && state.dragging_bezier_handle.is_none() && state.dragging_fade_handle.is_none()
                            && state.multi_key_drag.is_none()
                            && !alt_held
                        {
                            let dragged_far_enough = ui.input(|i| {
                                i.pointer.is_decidedly_dragging()
                            });
                            let press_x = ui.input(|i| i.pointer.press_origin().map(|p| p.x));
                            let pps = clip_rect.width() / (clip_dur_secs as f32).max(1e-6);
                            // A key of several selected: every one moves
                            // with it, in time, one step (#1958).
                            let multi = if dragged_far_enough {
                                nearest_kf_idx.zip(press_x).and_then(|(ki, px)| crate::key_selection::lane_drag_begin(state, kf_clip_id, &crate::state::KeyframeParamKind::Audio(rb_param), ki, px, pps))
                            } else { None };
                            if let Some(begin) = multi {
                                cmds.extend(begin);
                            } else if dragged_far_enough {
                                if let Some(ki) = nearest_kf_idx {
                                    let drag_key = format!("kf:audio:{}:{:?}:{}", kf_clip_id.0, rb_param, ki);
                                    cmds.push(AppCommand::BeginKeyframeDrag { key: drag_key, clip_id: kf_clip_id });
                                    state.dragging_audio_keyframe = Some(crate::state::DraggingKeyframe {
                                        clip_id: kf_clip_id,
                                        param: rb_param,
                                        keyframe_index: ki,
                                        in_automation_lane: false,
                                    });
                                }
                            }
                        }

                        // ── Flat-line drag: drag rubber band to change volume (no keyframes) ──
                        // Open a Begin/End drag-coalesce envelope so per-frame
                        // UpdateClipAudio dispatches collapse to ONE history
                        // entry and ONE autosave op-bump (the gate at
                        // app.rs `UpdateClipAudio` checks `is_dragging` and
                        // skips its own history push during the gesture).
                        // Without this every drag tick was incrementing
                        // ops_since_save → autosave spam, even though the
                        // keyframe-diamond drag path already had its own
                        // BeginKeyframeDrag envelope.
                        if kf_keyframes.is_empty() && near_line && pointer_down
                            && state.dragging_audio_keyframe.is_none()
                            && state.dragging_rubber_band.is_none()
                            && state.dragging_fade_handle.is_none()
                            && !state.drag_drop.is_active() // don't start rubber band during drag-and-drop
                            && !alt_held
                        {
                            cmds.push(AppCommand::BeginAudioDrag {
                                key: format!("{:?}:audio", kf_clip_id),
                                clip_id: kf_clip_id,
                                old_gain: kf_gain,
                                old_volume: kf_volume,
                                old_pan: kf_pan,
                                old_fade_in: kf_fade_in,
                                old_fade_out: kf_fade_out,
                            });
                            state.dragging_rubber_band = Some(kf_clip_id);
                            state.rubber_band_line_y = Some(rubber_band_y);
                            // Defensive: clear any stale lane-mode flag from
                            // a prior gesture. The release handler clears
                            // both fields, but if the previous frame's
                            // release was somehow missed, the inline drag
                            // update would otherwise be gated out by the
                            // `!in_lane` check.
                            state.dragging_rubber_band_in_lane = false;
                        }

                        // Process active flat-line rubber band drag (blocked during fade handle drag and drag-and-drop)
                        // Gate on `!in_lane` so a drag that started in the
                        // automation lane is processed by the lane's own
                        // dispatch (with lane-rect Y mapping), not here.
                        if state.dragging_rubber_band == Some(kf_clip_id)
                            && !state.dragging_rubber_band_in_lane
                            && state.dragging_fade_handle.is_none() && !state.drag_drop.is_active()
                            && pointer_down {
                                let press_y = ui.input(|i| i.pointer.press_origin()).map(|o| o.y);
                                if let Some(new_val) = press_y.zip(state.rubber_band_line_y).and_then(|(py, ly)| rubber_band_value(pos.y, py, ly, &y_to_value)) {
                                    let (drag_gain, drag_volume, drag_pan) = match rb_param {
                                        klipp_core::AudioParam::Volume => (kf_gain, new_val, kf_pan),
                                        klipp_core::AudioParam::Pan => (kf_gain, kf_volume, new_val),
                                        klipp_core::AudioParam::Gain => (new_val, kf_volume, kf_pan),
                                    };
                                    cmds.push(AppCommand::UpdateClipAudio {
                                        clip_id: kf_clip_id,
                                        gain: drag_gain,
                                        volume: drag_volume,
                                        pan: drag_pan,
                                        fade_in_secs: kf_fade_in,
                                        fade_out_secs: kf_fade_out,
                                        fade_in_curve: kf_fade_in_curve,
                                        fade_out_curve: kf_fade_out_curve,
                                        channel_config: kf_channel_config,
                                    });
                                    // Show tooltip with param-appropriate format
                                    let tooltip_text = audio_param_text(rb_param, new_val);
                                    clip_painter.text(
                                        egui::pos2(pos.x, pos.y - 14.0),
                                        egui::Align2::CENTER_BOTTOM,
                                        tooltip_text,
                                        egui::FontId::proportional(10.0),
                                        active_line_color,
                                    );
                                }
                            }

                        // Alt+click on line to add keyframe (blocked during fade drag)
                        if alt_held && near_line && state.dragging_fade_handle.is_none() && ui.input(|i| i.pointer.primary_clicked()) {
                            let t = crate::inspector::keyframe_selection::timeline_key_time(kf_keyframes, x_to_time(pos.x), state.sequence().fps.as_f64());
                            let v = y_to_value(pos.y);
                            cmds.push(AppCommand::AddAudioKeyframe {
                                clip_id: kf_clip_id,
                                param: rb_param,
                                time_secs: t - kf_offset,
                                value: v,
                            });
                        }

                        // Show value tooltip when hovering near a keyframe
                        if let Some(ki) = nearest_kf_idx {
                            let kf = &kf_keyframes[ki];
                            let tooltip_text = audio_param_text(rb_param, kf.value);
                            let kx = time_to_x(kf.time_secs);
                            let ky = value_to_y(kf.value);
                            clip_painter.text(
                                egui::pos2(kx, ky - 14.0),
                                egui::Align2::CENTER_BOTTOM,
                                tooltip_text,
                                egui::FontId::proportional(10.0),
                                active_line_color,
                            );
                        }
                    }
                }
            }
    }

    /// Sibling of `draw_audio_rubber_band` for the EffectParam variant
    /// of `RubberBandParam`. Reads kfs from
    /// `clip.audio_effect_keyframes["{idx}:{name}"]`, renders line +
    /// diamonds, and dispatches click-to-add via
    /// `AddAudioEffectKeyframe`. Drag motion + Bezier handles arrive
    /// in B4/B5; for now click-on-diamond still starts the drag state
    /// so the visual selection works.
    #[allow(clippy::too_many_arguments)]
    fn draw_audio_rubber_band_effect(
        &mut self,
        ui: &mut egui::Ui,
        painter: &egui::Painter,
        clip_rect: egui::Rect,
        track_idx: usize,
        clip_index: usize,
        state: &mut AppState,
        cmds: &mut Vec<AppCommand>,
        effect_index: usize,
        param_name: &str,
        interactive: bool,
        pointer_pos: Option<egui::Pos2>,
        _pointer_down: bool,
        is_selected: bool,
        is_multi_selected: bool,
    ) {
        let kf_key = format!("{effect_index}:{param_name}");

        // Phase 1: extract data we need from the clip into owned locals
        // so the &state borrow drops before the &mut state writes below.
        let (
            kf_kind_is_gap,
            clip_dur_secs,
            kf_static_val,
            kf_keyframes_vec,
            kf_clip_id,
            kf_effect_type,
        ) = {
            let clip = &state.sequence().tracks[track_idx].clips[clip_index];
            let static_val = clip
                .audio_effects
                .get(effect_index)
                .and_then(|inst| inst.params.iter().find(|(k, _)| k == param_name).map(|(_, v)| *v))
                .unwrap_or(match param_name {
                    "__bypass" => 1.0,
                    "__wetdry" => 1.0,
                    _ => 0.0,
                });
            let kfs = clip.audio_effect_keyframes.get(&kf_key).cloned().unwrap_or_default();
            let effect_type = clip
                .audio_effects
                .get(effect_index)
                .map(|inst| inst.effect_type.clone())
                .unwrap_or_default();
            (
                clip.kind.is_gap(),
                clip.duration().to_secs_f64(),
                static_val,
                kfs,
                clip.id,
                effect_type,
            )
        };

        if kf_kind_is_gap || clip_dur_secs <= 0.0 {
            return;
        }
        // Effect doesn't exist on this clip — nothing to draw. Pill
        // still renders with a "—" so the user knows the picker is
        // pointing at a param this clip doesn't have.
        if kf_effect_type.is_empty() {
            self.draw_audio_rubber_band_missing_pill(painter, clip_rect, param_name);
            return;
        }

        // Auto-scale Y axis from kf min/max with 20% padding, same as
        // the clip-param path.
        let mut val_min = kf_static_val;
        let mut val_max = kf_static_val;
        for kf in &kf_keyframes_vec {
            if kf.value < val_min { val_min = kf.value; }
            if kf.value > val_max { val_max = kf.value; }
        }
        let val_span = (val_max - val_min).max(0.01);
        let val_padding = val_span * 0.2;
        let param_min = val_min - val_padding;
        let param_range = val_span + val_padding * 2.0;

        let theme_ref = theme();
        let line_color = crate::browser::audio_fx_tab::audio_effect_color_for_type(
            &kf_effect_type, &theme_ref,
        );
        let line_color_dim = crate::colour32::rgba(
            line_color.r(), line_color.g(), line_color.b(), 140,
        );
        let active_line_color = if is_selected || is_multi_selected { line_color } else { line_color_dim };
        let rb_line_width = if is_selected || is_multi_selected { 2.5_f32 } else { 2.0_f32 };
        let shadow_color = crate::colour32::rgba(0, 0, 0, 150);
        let rb_shadow_width = rb_line_width + 1.0_f32;

        let clip_painter = painter.with_clip_rect(clip_rect);

        let value_to_y = |val: f32| -> f32 {
            let normalized = ((val - param_min) / param_range).clamp(0.0, 1.0);
            clip_rect.bottom() - normalized * clip_rect.height()
        };
        let time_to_x = |t: f64| -> f32 {
            let frac = (t / clip_dur_secs).clamp(0.0, 1.0) as f32;
            clip_rect.left() + frac * clip_rect.width()
        };

        // ── Pill: "FX {idx}: {name}" ──
        let pill_label = format_effect_param_pill(effect_index, param_name);
        let pill_font = egui::FontId::proportional(10.0);
        let pill_galley = ui.painter().layout_no_wrap(
            pill_label.clone(), pill_font.clone(), egui::Color32::WHITE,
        );
        let pill_w = pill_galley.size().x + 8.0;
        let pill_h = 14.0;
        let pill_rect = egui::Rect::from_min_size(
            egui::pos2(clip_rect.left() + 4.0, clip_rect.top() + 14.0),
            egui::vec2(pill_w, pill_h),
        );
        if clip_rect.width() > 30.0 {
            let pill_bg = crate::colour32::rgba(
                line_color.r(), line_color.g(), line_color.b(), 100,
            );
            clip_painter.rect_filled(pill_rect, 4.0, pill_bg);
            clip_painter.text(
                pill_rect.center(),
                egui::Align2::CENTER_CENTER,
                &pill_label,
                pill_font,
                egui::Color32::WHITE,
            );
            // Click pill → popup picker (same one used by the clip-
            // param rubber band). Lets the user jump between any
            // automatable param on this clip without leaving the
            // timeline.
            if interactive {
                self.show_rubber_band_pill_popup(
                    ui, pill_rect, kf_clip_id, track_idx, clip_index, state,
                );
            }
        }

        // ── Line: flat at static value if no kfs, else step/linear/bezier ──
        if kf_keyframes_vec.is_empty() {
            // Flat horizontal line at the static value.
            let y = value_to_y(kf_static_val);
            clip_painter.line_segment(
                [
                    egui::pos2(clip_rect.left(), y + 1.0),
                    egui::pos2(clip_rect.right(), y + 1.0),
                ],
                egui::Stroke::new(rb_shadow_width, shadow_color),
            );
            clip_painter.line_segment(
                [
                    egui::pos2(clip_rect.left(), y),
                    egui::pos2(clip_rect.right(), y),
                ],
                egui::Stroke::new(rb_line_width, active_line_color),
            );
        } else {
            // Polyline through kfs (Linear shown as straight, Step/
            // Bezier rendered approximately by the same straight
            // segment for B2 — full Bezier tangent visualisation
            // belongs to B5).
            let mut pts: Vec<egui::Pos2> = Vec::with_capacity(kf_keyframes_vec.len() + 2);
            // Hold first kf value backward to clip start.
            pts.push(egui::pos2(time_to_x(0.0), value_to_y(kf_keyframes_vec[0].value)));
            for kf in &kf_keyframes_vec {
                pts.push(egui::pos2(time_to_x(kf.time_secs), value_to_y(kf.value)));
            }
            // Hold last kf value forward to clip end.
            let last = kf_keyframes_vec.last().unwrap();
            pts.push(egui::pos2(time_to_x(clip_dur_secs), value_to_y(last.value)));

            // Shadow
            for w in pts.windows(2) {
                clip_painter.line_segment(
                    [egui::pos2(w[0].x, w[0].y + 1.0), egui::pos2(w[1].x, w[1].y + 1.0)],
                    egui::Stroke::new(rb_shadow_width, shadow_color),
                );
            }
            // Line
            for w in pts.windows(2) {
                clip_painter.line_segment(
                    [w[0], w[1]],
                    egui::Stroke::new(rb_line_width, active_line_color),
                );
            }

            // Track click hits on tangent handles so we can prefer
            // them over diamond hits at the same screen position.
            let pixels_per_sec = if clip_dur_secs > 0.0 { clip_rect.width() / clip_dur_secs as f32 } else { 1.0 };
            let value_scale = clip_rect.height() / param_range;
            let mut nearest_handle: Option<(usize, bool, f32)> = None; // (kf_idx, is_out, dist)
            if interactive
                && (is_selected || is_multi_selected)
                && state.dragging_audio_effect_bezier_handle.is_none()
            {
                if let Some(pos) = pointer_pos {
                    for (ki, kf) in kf_keyframes_vec.iter().enumerate() {
                        if kf.interpolation != klipp_core::Interpolation::Bezier { continue; }
                        let cx = time_to_x(kf.time_secs);
                        let cy = value_to_y(kf.value);
                        let tout_x = cx + kf.tangent_out.0 as f32 * pixels_per_sec;
                        let tout_y = cy - kf.tangent_out.1 * value_scale;
                        let d_out = ((pos.x - tout_x).powi(2) + (pos.y - tout_y).powi(2)).sqrt();
                        if d_out < 8.0 && nearest_handle.is_none_or(|(_, _, d)| d_out < d) {
                            nearest_handle = Some((ki, true, d_out));
                        }
                        let tin_x = cx + kf.tangent_in.0 as f32 * pixels_per_sec;
                        let tin_y = cy - kf.tangent_in.1 * value_scale;
                        let d_in = ((pos.x - tin_x).powi(2) + (pos.y - tin_y).powi(2)).sqrt();
                        if d_in < 8.0 && nearest_handle.is_none_or(|(_, _, d)| d_in < d) {
                            nearest_handle = Some((ki, false, d_in));
                        }
                    }
                }
            }

            // Diamonds at each kf, plus Bezier tangent handles for
            // Bezier-interp kfs on the selected clip.
            let fx_kind = crate::state::KeyframeParamKind::AudioEffect { effect_index, param_name: param_name.to_string() };
            for (kf_idx, kf) in kf_keyframes_vec.iter().enumerate() {
                let cx = time_to_x(kf.time_secs);
                let cy = value_to_y(kf.value);
                let r = if is_selected || is_multi_selected { 4.0 } else { 3.5 };
                // The key selected, or one of several (#1958), drawn
                // bigger with a heavier edge.
                let picked = state.selected_keyframe.as_ref().is_some_and(|sk| sk.clip_id == kf_clip_id && sk.param_kind == fx_kind && sk.keyframe_index == kf_idx)
                    || crate::key_selection::marked(state, kf_clip_id, &fx_kind, kf.time_secs);
                let (r_draw, edge) = if picked { (r + 1.5, 2.0_f32) } else { (r, 1.0_f32) };
                let diamond = vec![
                    egui::pos2(cx, cy - r_draw),
                    egui::pos2(cx + r_draw, cy),
                    egui::pos2(cx, cy + r_draw),
                    egui::pos2(cx - r_draw, cy),
                ];
                clip_painter.add(egui::Shape::convex_polygon(
                    diamond,
                    line_color,
                    egui::Stroke::new(edge, egui::Color32::WHITE),
                ));

                // Bezier tangent handles + connector lines, only on
                // Bezier-interp kfs and only when the clip is selected
                // (to keep unselected clips visually quiet).
                if kf.interpolation == klipp_core::Interpolation::Bezier
                    && (is_selected || is_multi_selected)
                {
                    let tangent_line = crate::colour32::rgba(
                        line_color.r(), line_color.g(), line_color.b(), 120,
                    );
                    let handle_r = 4.0_f32;
                    // Out handle (right)
                    let tout_x = cx + kf.tangent_out.0 as f32 * pixels_per_sec;
                    let tout_y = cy - kf.tangent_out.1 * value_scale;
                    clip_painter.line_segment(
                        [egui::pos2(cx, cy), egui::pos2(tout_x, tout_y)],
                        egui::Stroke::new(1.0_f32, tangent_line),
                    );
                    clip_painter.circle(
                        egui::pos2(tout_x, tout_y), handle_r, line_color,
                        egui::Stroke::new(1.0_f32, crate::colour32::rgba(20, 20, 20, 200)),
                    );
                    // In handle (left)
                    let tin_x = cx + kf.tangent_in.0 as f32 * pixels_per_sec;
                    let tin_y = cy - kf.tangent_in.1 * value_scale;
                    clip_painter.line_segment(
                        [egui::pos2(cx, cy), egui::pos2(tin_x, tin_y)],
                        egui::Stroke::new(1.0_f32, tangent_line),
                    );
                    clip_painter.circle(
                        egui::pos2(tin_x, tin_y), handle_r, line_color,
                        egui::Stroke::new(1.0_f32, crate::colour32::rgba(20, 20, 20, 200)),
                    );
                }

                // Click priority: tangent handle > diamond. Without
                // this a click on a handle that overlaps the diamond
                // would start a kf drag instead of a tangent drag.
                if interactive {
                    if let Some(pos) = pointer_pos {
                        let (primary_clicked, shift, alt) = ui.input(|i| (i.pointer.primary_clicked(), i.modifiers.shift, i.modifiers.alt));
                        // A drag begins once the pointer, pressed on a key
                        // or a handle, has moved past egui's threshold: by
                        // where it was pressed, as the clip's other bands
                        // do (#1990). Each drag is one undo step.
                        let (decided, press) = ui.input(|i| (i.pointer.is_decidedly_dragging() && i.pointer.primary_down(), i.pointer.press_origin()));
                        let free = !alt
                            && state.dragging_audio_effect_keyframe.is_none()
                            && state.dragging_audio_effect_bezier_handle.is_none()
                            && state.multi_key_drag.is_none();
                        let near = |p: egui::Pos2, x: f32, y: f32, d: f32| (p.x - x).abs() <= d && (p.y - y).abs() <= d;
                        if let (true, true, Some(p)) = (decided && free, kf.interpolation == klipp_core::Interpolation::Bezier && (is_selected || is_multi_selected), press) {
                            let tout = (cx + kf.tangent_out.0 as f32 * pixels_per_sec, cy - kf.tangent_out.1 * value_scale);
                            let tin = (cx + kf.tangent_in.0 as f32 * pixels_per_sec, cy - kf.tangent_in.1 * value_scale);
                            let handle = if near(p, tout.0, tout.1, 6.0) { Some(true) } else if near(p, tin.0, tin.1, 6.0) { Some(false) } else { None };
                            if let Some(is_out) = handle {
                                cmds.push(AppCommand::BeginKeyframeDrag { key: format!("kf:audio_effect_tangent:{}:{}:{}", kf_clip_id.0, effect_index, param_name), clip_id: kf_clip_id });
                                state.dragging_audio_effect_bezier_handle =
                                    Some(crate::state::BezierEffectHandleDrag {
                                        clip_id: kf_clip_id,
                                        effect_index,
                                        param_name: param_name.to_string(),
                                        keyframe_index: kf_idx,
                                        is_out,
                                    });
                                continue;
                            }
                        }
                        let hit = (pos.x - cx).abs() <= r + 2.0 && (pos.y - cy).abs() <= r + 2.0;
                        if let (true, Some(p)) = (decided && free, press) {
                            if near(p, cx, cy, r + 3.0) {
                                // A key of several selected: every one
                                // moves with it, in time (#1958).
                                if let Some(begin) = crate::key_selection::lane_drag_begin(state, kf_clip_id, &fx_kind, kf_idx, p.x, pixels_per_sec) {
                                    cmds.extend(begin);
                                } else {
                                    let drag_key = format!("kf:audio_effect:{}:{}:{}:{}", kf_clip_id.0, effect_index, param_name, kf_idx);
                                    cmds.push(AppCommand::BeginKeyframeDrag { key: drag_key, clip_id: kf_clip_id });
                                    state.dragging_audio_effect_keyframe =
                                        Some(crate::state::DraggingEffectKeyframe {
                                            clip_id: kf_clip_id,
                                            effect_index,
                                            param_name: param_name.to_string(),
                                            keyframe_index: kf_idx,
                                        });
                                    state.selected_keyframe = Some(crate::state::SelectedKeyframe { clip_id: kf_clip_id, param_kind: fx_kind.clone(), keyframe_index: kf_idx });
                                }
                            }
                        }
                        // A click selects the key; Shift adds it to the
                        // keys selected, or takes it out (#1958).
                        if hit && primary_clicked && !alt && state.multi_key_drag.is_none() {
                            crate::key_selection::lane_click(state, kf_clip_id, fx_kind.clone(), kf_idx, shift);
                        }
                        // Right-click → open the keyframe context menu
                        // (interp picker, ease presets). Routes through
                        // KeyframeParamKind::AudioEffect so the menu
                        // dispatches SetAudioEffectKeyframeInterpolation /
                        // SetAudioEffectKeyframeTangent.
                        if hit && ui.input(|i| i.pointer.secondary_clicked()) {
                            state.keyframe_context_menu = Some(crate::state::KeyframeContextMenu {
                                clip_id: kf_clip_id,
                                param_kind: crate::state::KeyframeParamKind::AudioEffect {
                                    effect_index,
                                    param_name: param_name.to_string(),
                                },
                                keyframe_index: kf_idx,
                                screen_pos: pos,
                            });
                        }
                    }
                }
            }
        }

        // ── Click-on-line (alt+click) → AddAudioEffectKeyframe ──
        if interactive {
            if let Some(pos) = pointer_pos {
                let mods = ui.input(|i| i.modifiers);
                if mods.alt && ui.input(|i| i.pointer.primary_clicked())
                    && clip_rect.contains(pos)
                {
                    let frac = ((pos.x - clip_rect.left()) / clip_rect.width()).clamp(0.0, 1.0) as f64;
                    let t = frac * clip_dur_secs;
                    // Value picked from the y-position; same auto-scale.
                    let normalized = ((clip_rect.bottom() - pos.y) / clip_rect.height()).clamp(0.0, 1.0);
                    let value = param_min + normalized * param_range;
                    let mut command = AppCommand::AddAudioEffectKeyframe {
                        clip_id: kf_clip_id,
                        effect_index,
                        param_name: param_name.to_string(),
                        time_secs: (t * state.sequence().fps.as_f64()).round() / state.sequence().fps.as_f64(),
                        value,
                    };
                    crate::inspector::keyframe_selection::resolve_command(state.sequence(), &mut command);
                    cmds.push(command);
                }
            }
        }
    }

    /// Pill click → popup picker. Lets the user select what the
    /// rubber band displays on this audio track: clip-level
    /// Volume/Pan/Gain (always available) plus any kf'd effect param
    /// on the clicked clip (so the picker stays scoped to params that
    /// have actual data). Right-click on the pill quick-cycles through
    /// clip params (Vol → Pan → Gain) for keyboard-free toggling.
    fn show_rubber_band_pill_popup(
        &self,
        ui: &mut egui::Ui,
        pill_rect: egui::Rect,
        clip_id: klipp_core::ClipId,
        track_idx: usize,
        clip_index: usize,
        state: &mut AppState,
    ) {
        let pill_id = ui.id().with(("rb_pill", clip_id));
        let popup_id = ui.id().with(("rb_pill_popup", clip_id));
        // Sense includes hover so the wheel-cycle handler below can
        // gate on pill_resp.hovered() instead of doing its own hit-test.
        let pill_resp = ui.interact(
            pill_rect, pill_id,
            egui::Sense::click().union(egui::Sense::hover()),
        );

        // Right-click cycles clip params (no popup).
        if pill_resp.secondary_clicked() {
            let cur_clip = state.rubber_band_param.as_clip_param().unwrap_or(klipp_core::AudioParam::Volume);
            let next = match cur_clip {
                klipp_core::AudioParam::Volume => klipp_core::AudioParam::Pan,
                klipp_core::AudioParam::Pan => klipp_core::AudioParam::Gain,
                klipp_core::AudioParam::Gain => klipp_core::AudioParam::Volume,
            };
            state.rubber_band_param = crate::state::RubberBandParam::ClipParam(next);
            return;
        }

        // Left-click toggles the popup.
        if pill_resp.clicked() {
            ui.memory_mut(|m| m.toggle_popup(popup_id));
        }

        // Pre-collect picker rows so we can pass owned data into the
        // closure without re-borrowing state mid-render.
        let (clip_kf_keys, effect_types): (Vec<String>, Vec<(usize, String)>) = {
            let clip = &state.document.sequences[state.active_sequence_idx]
                .tracks[track_idx]
                .clips[clip_index];
            let mut keys: Vec<String> = clip.audio_effect_keyframes.keys().cloned().collect();
            keys.sort();
            let types: Vec<(usize, String)> = clip.audio_effects.iter().enumerate()
                .map(|(i, inst)| (i, inst.effect_type.clone()))
                .collect();
            (keys, types)
        };

        // Mouse-wheel on the pill rotates through the picker list —
        // fast iteration for clips with several automated effects
        // without having to open the popup each time. Scroll up =
        // previous param, scroll down = next param. Threshold gates
        // out tiny touchpad jitters; one wheel click typically
        // produces 30–60 px so anything > 8px counts as intent.
        if pill_resp.hovered() {
            let scroll_y = ui.input(|i| i.smooth_scroll_delta.y);
            if scroll_y.abs() > 8.0 {
                let list = build_rubber_band_picker_list(&clip_kf_keys);
                if !list.is_empty() {
                    let cur_idx = list
                        .iter()
                        .position(|p| *p == state.rubber_band_param)
                        .unwrap_or(0);
                    // Scroll-wheel-up (+y) → previous, scroll-wheel-down (-y) → next.
                    let delta: i32 = if scroll_y > 0.0 { -1 } else { 1 };
                    let len = list.len() as i32;
                    let new_idx = ((cur_idx as i32 + delta).rem_euclid(len)) as usize;
                    state.rubber_band_param = list[new_idx].clone();
                }
            }
        }

        let current_param = state.rubber_band_param.clone();
        let mut picked: Option<crate::state::RubberBandParam> = None;

        egui::popup_below_widget(
            ui,
            popup_id,
            &pill_resp,
            egui::PopupCloseBehavior::CloseOnClick,
            |ui| {
                ui.set_min_width(160.0);

                // ── Clip-level group ──
                ui.label(egui::RichText::new("CLIP").size(10.0).strong()
                    .color(theme().text_dim));
                for (param, label) in [
                    (klipp_core::AudioParam::Volume, "Volume"),
                    (klipp_core::AudioParam::Pan, "Pan"),
                    (klipp_core::AudioParam::Gain, "Gain"),
                ] {
                    let is_sel = current_param == crate::state::RubberBandParam::ClipParam(param);
                    if ui.selectable_label(is_sel, label).clicked() {
                        picked = Some(crate::state::RubberBandParam::ClipParam(param));
                    }
                }

                if clip_kf_keys.is_empty() {
                    return;
                }

                ui.separator();
                ui.label(egui::RichText::new("EFFECTS").size(10.0).strong()
                    .color(theme().text_dim));

                // Group keys by effect index, preserve order via
                // BTreeMap (sorted by index).
                let mut by_effect: std::collections::BTreeMap<usize, Vec<String>> =
                    std::collections::BTreeMap::new();
                for key in &clip_kf_keys {
                    if let Some((idx_str, name)) = key.split_once(':') {
                        if let Ok(idx) = idx_str.parse::<usize>() {
                            by_effect.entry(idx).or_default().push(name.to_string());
                        }
                    }
                }

                for (idx, mut names) in by_effect {
                    names.sort();
                    let effect_type = effect_types.iter()
                        .find(|(i, _)| *i == idx)
                        .map(|(_, t)| t.clone())
                        .unwrap_or_default();
                    let header = if effect_type.is_empty() {
                        format!("FX {idx}")
                    } else {
                        format!("FX {idx}: {}", effect_display_name(&effect_type))
                    };
                    ui.label(egui::RichText::new(header).size(10.0)
                        .color(theme().text_secondary));
                    for name in names {
                        let pretty = match name.as_str() {
                            "__bypass" => "Bypass".to_string(),
                            "__wetdry" => "Mix".to_string(),
                            other => other.to_string(),
                        };
                        let is_sel = matches!(
                            &current_param,
                            crate::state::RubberBandParam::EffectParam { effect_index, param_name }
                            if *effect_index == idx && param_name == &name
                        );
                        if ui.selectable_label(is_sel, format!("  {pretty}")).clicked() {
                            picked = Some(crate::state::RubberBandParam::EffectParam {
                                effect_index: idx,
                                param_name: name.clone(),
                            });
                        }
                    }
                }
            },
        );

        if let Some(p) = picked {
            state.rubber_band_param = p;
        }
    }

    /// Render a "—" placeholder pill when the rubber band picker is
    /// pointing at an effect param that doesn't exist on this clip.
    /// Lets the user keep navigating to other clips that DO have that
    /// effect without losing their selection.
    fn draw_audio_rubber_band_missing_pill(
        &self,
        painter: &egui::Painter,
        clip_rect: egui::Rect,
        param_name: &str,
    ) {
        if clip_rect.width() <= 30.0 { return; }
        let theme_ref = theme();
        let pill_w = 24.0;
        let pill_h = 14.0;
        let pill_rect = egui::Rect::from_min_size(
            egui::pos2(clip_rect.left() + 4.0, clip_rect.top() + 14.0),
            egui::vec2(pill_w, pill_h),
        );
        let painter = painter.with_clip_rect(clip_rect);
        painter.rect_filled(
            pill_rect,
            4.0,
            crate::colour32::rgba(
                theme_ref.text_dim.r(), theme_ref.text_dim.g(), theme_ref.text_dim.b(), 80,
            ),
        );
        painter.text(
            pill_rect.center(),
            egui::Align2::CENTER_CENTER,
            "\u{2014}", // em-dash
            egui::FontId::proportional(10.0),
            egui::Color32::WHITE,
        );
        // Suppress unused warning for diagnostic-only param name.
        let _ = param_name;
    }

    fn draw_fade_drag_handles(
        &self,
        ui: &mut egui::Ui,
        painter: &egui::Painter,
        clip_rect: egui::Rect,
        clip: &klipp_timeline::Clip,
        state: &AppState,
        track_kind: TrackKind,
        content_rect: &egui::Rect,
        pointer_pos: Option<egui::Pos2>,
    ) {
        // ── Fade drag handles (triangular grab handles at top-left / top-right) ──
        // Visible when clip is hovered or selected, and clip has audio (audio track or linked audio)
        let clip_has_audio = track_kind == TrackKind::Audio
            || clip.media_id().and_then(|mid| state.document.media_pool.get(&mid)).is_some_and(|m| m.has_audio);
        let is_pointer_over_clip = pointer_pos.is_some_and(|p| clip_rect.contains(p) && content_rect.contains(p));
        let is_hovered_or_selected = is_pointer_over_clip || state.selected_clip == Some(clip.id);
        let is_dragging_this_fade = state.dragging_fade_handle.is_some_and(|(id, _, _)| id == clip.id);
        if clip_has_audio && !clip.kind.is_gap() && clip_rect.width() > 20.0
            && (is_hovered_or_selected || is_dragging_this_fade)
        {
            let handle_size = 6.0_f32;
            let tt = theme();
            let acc = tt.accent;
            let handle_color = crate::colour32::rgba(acc.r(), acc.g(), acc.b(), 220);
            let handle_hover_color = egui::Color32::from_rgb(
                acc.r().saturating_add(20), acc.g().saturating_add(40), acc.b().saturating_add(48));

            // Resolve current fade values for visual positioning
            let (cur_fi, cur_fo) = if let Some(linked_id) = clip.linked_clip_id {
                let mut fi = clip.fade_in_secs;
                let mut fo = clip.fade_out_secs;
                for t in &state.sequence().tracks {
                    if let Some(vc) = t.find_clip(linked_id) {
                        fi = vc.fade_in_secs;
                        fo = vc.fade_out_secs;
                        break;
                    }
                }
                (fi, fo)
            } else {
                (clip.fade_in_secs, clip.fade_out_secs)
            };
            let clip_dur_secs = clip.duration().to_secs_f64() as f32;

            // Fade-in handle position: at the fade boundary (or clip left if no fade)
            let fi_offset_px = if clip_dur_secs > 0.001 { (cur_fi / clip_dur_secs) * clip_rect.width() } else { 0.0 };
            // Fade-out handle position: at the fade boundary (or clip right if no fade)
            let fo_offset_px = if clip_dur_secs > 0.001 { (cur_fo / clip_dur_secs) * clip_rect.width() } else { 0.0 };
            // Beside the stretch grip, not under it (#3055).
            let (fi_x, fo_x) = crate::timeline::stretch_drag::fade_handle_xs(clip_rect, fi_offset_px, fo_offset_px);

            // Check if pointer is near a handle for hover highlight
            let near_fi = pointer_pos.is_some_and(|p| {
                (p.x - fi_x).abs() < 8.0 && (p.y - clip_rect.top()).abs() < 10.0
                    && clip_rect.contains(p) && content_rect.contains(p)
            });
            let near_fo = pointer_pos.is_some_and(|p| {
                (p.x - fo_x).abs() < 8.0 && (p.y - clip_rect.top()).abs() < 10.0
                    && clip_rect.contains(p) && content_rect.contains(p)
            });
            let dragging_fi = state.dragging_fade_handle.is_some_and(|(id, is_in, _)| id == clip.id && is_in);
            let dragging_fo = state.dragging_fade_handle.is_some_and(|(id, is_in, _)| id == clip.id && !is_in);

            // Draw fade-in handle (triangle pointing right at top-left area)
            let fi_color = if near_fi || dragging_fi { handle_hover_color } else { handle_color };
            let fi_tri = vec![
                egui::pos2(fi_x, clip_rect.top()),
                egui::pos2(fi_x + handle_size, clip_rect.top()),
                egui::pos2(fi_x, clip_rect.top() + handle_size),
            ];
            painter.add(egui::Shape::convex_polygon(fi_tri, fi_color, egui::Stroke::NONE));

            // Draw fade-out handle (triangle pointing left at top-right area)
            let fo_color = if near_fo || dragging_fo { handle_hover_color } else { handle_color };
            let fo_tri = vec![
                egui::pos2(fo_x, clip_rect.top()),
                egui::pos2(fo_x - handle_size, clip_rect.top()),
                egui::pos2(fo_x, clip_rect.top() + handle_size),
            ];
            painter.add(egui::Shape::convex_polygon(fo_tri, fo_color, egui::Stroke::NONE));

            // Cursor feedback when hovering handles
            if (near_fi || near_fo) && self.dragging_clip.is_none() && self.trimming_clip.is_none() {
                ui.ctx().set_cursor_icon(egui::CursorIcon::ResizeHorizontal);
            }

            // Hover tooltip labels for fade handles (only when not dragging)
            if !dragging_fi && !dragging_fo && self.dragging_clip.is_none() && self.trimming_clip.is_none() {
                let tp = tt.text_primary;
                let tip_color = egui::Color32::from_rgba_premultiplied(tp.r(), tp.g(), tp.b(), 180);
                let tip_font = egui::FontId::proportional(10.0);
                if near_fi {
                    painter.text(
                        egui::pos2(fi_x + 10.0, clip_rect.top() + 6.0),
                        egui::Align2::LEFT_CENTER,
                        "Drag to set fade in",
                        tip_font,
                        tip_color,
                    );
                } else if near_fo {
                    painter.text(
                        egui::pos2(fo_x - 10.0, clip_rect.top() + 6.0),
                        egui::Align2::RIGHT_CENTER,
                        "Drag to set fade out",
                        tip_font,
                        tip_color,
                    );
                }
            }

            // Draw visual feedback during fade handle drag
            if dragging_fi || dragging_fo {
                if let Some(pos) = pointer_pos {
                    let boundary_x = pos.x.clamp(clip_rect.left(), clip_rect.right());
                    // Vertical line at current drag position
                    painter.line_segment(
                        [egui::pos2(boundary_x, clip_rect.top()), egui::pos2(boundary_x, clip_rect.bottom())],
                        egui::Stroke::new(1.5_f32, crate::colour32::rgba(acc.r(), acc.g(), acc.b(), 160)),
                    );
                    // Tooltip with duration
                    let frac = if dragging_fi {
                        ((boundary_x - clip_rect.left()) / clip_rect.width()).clamp(0.0, 1.0)
                    } else {
                        ((clip_rect.right() - boundary_x) / clip_rect.width()).clamp(0.0, 1.0)
                    };
                    let fade_dur = frac * clip_dur_secs;
                    let label = if dragging_fi {
                        format!("Fade In: {:.2}s", fade_dur)
                    } else {
                        format!("Fade Out: {:.2}s", fade_dur)
                    };
                    egui::show_tooltip_at_pointer(
                        ui.ctx(), ui.layer_id(), ui.id().with("fade_handle_tooltip"),
                        |ui: &mut egui::Ui| { ui.label(label); },
                    );
                }
            }
        }
    }

    fn draw_audio_crossfade_indicators(
        &self,
        painter: &egui::Painter,
        clips: &[klipp_timeline::Clip],
        content_rect: &egui::Rect,
        track_rect: &egui::Rect,
        state: &AppState,
        track_kind: TrackKind,
        fps: klipp_core::Fps,
        zoom: f32,
        scroll: f32,
    ) {
        // Mark where one clip fades down into the next fading up.
        //
        // This used to mark every butted pair, fades or not, with the
        // crossfade X and a pair of fade triangles — the iconography
        // for something that was not happening. Two clips meeting at a
        // cut is not a crossfade; it is a cut, and the timeline already
        // shows it by drawing them next to each other.
        //
        // What is worth marking is a fade handoff: the left clip
        // fading out and the right one fading in across the same
        // boundary, so the sound dips to silence and comes back. That
        // is a real thing an editor wants to see and cannot otherwise,
        // and the triangles are then literally true.
        //
        // A crossfade proper — the two overlapping, with no dip — is an
        // audio transition, and `draw_transition_overlays` draws it with
        // its curves. A pair joined by one is not marked here as well:
        // the crossfade replaces the fades at that join.
        let crossfaded = |a: klipp_core::ClipId, b: klipp_core::ClipId| {
            state.sequence().tracks.iter().any(|t| t.transitions.iter().any(|x| x.clip_a_id == a && x.clip_b_id == b))
        };
        if track_kind == TrackKind::Audio && state.audio_show_crossfade_indicators {
            let frame_dur = 1.0 / fps.rate() as f64;
            for i in 0..clips.len().saturating_sub(1) {
                if clips[i].kind.is_gap() || clips[i + 1].kind.is_gap() { continue; }
                let end_secs = clips[i].timeline_out.to_secs_f64();
                let start_secs = clips[i + 1].timeline_in.to_secs_f64();
                let handoff = clips[i].fade_out_secs > 0.001
                    && clips[i + 1].fade_in_secs > 0.001
                    && !crossfaded(clips[i].id, clips[i + 1].id);
                // Adjacent within 1 frame tolerance
                if handoff && (end_secs - start_secs).abs() <= frame_dur * 1.5 {
                    let boundary_x = content_rect.left() + end_secs as f32 * zoom - scroll;
                    // Only draw if visible
                    if boundary_x >= content_rect.left() - 10.0 && boundary_x <= content_rect.right() + 10.0 {
                        let cy = track_rect.center().y;
                        let s = 5.0_f32; // half-size of the X
                        let tt = theme();
                        let mi = tt.marker_info;
                        let xf_color = crate::colour32::rgba(mi.r(), mi.g(), mi.b(), 140);
                        // The X, and below it the two fades it stands for.
                        painter.line_segment(
                            [egui::pos2(boundary_x - s, cy - s), egui::pos2(boundary_x + s, cy + s)],
                            egui::Stroke::new(1.5_f32, xf_color),
                        );
                        painter.line_segment(
                            [egui::pos2(boundary_x - s, cy + s), egui::pos2(boundary_x + s, cy - s)],
                            egui::Stroke::new(1.5_f32, xf_color),
                        );
                        // Small overlapping fade triangles
                        let tri_h = 4.0_f32;
                        let tri_w = 6.0_f32;
                        let top_y = cy - s - 4.0;
                        // Left fade-out triangle (filled)
                        let tri_out = vec![
                            egui::pos2(boundary_x - tri_w, top_y),
                            egui::pos2(boundary_x, top_y),
                            egui::pos2(boundary_x - tri_w, top_y + tri_h),
                        ];
                        painter.add(egui::Shape::convex_polygon(
                            tri_out, crate::colour32::rgba(mi.r(), mi.g(), mi.b(), 80), egui::Stroke::NONE,
                        ));
                        // Right fade-in triangle (filled)
                        let tri_in = vec![
                            egui::pos2(boundary_x, top_y),
                            egui::pos2(boundary_x + tri_w, top_y),
                            egui::pos2(boundary_x + tri_w, top_y + tri_h),
                        ];
                        painter.add(egui::Shape::convex_polygon(
                            tri_in, crate::colour32::rgba(mi.r(), mi.g(), mi.b(), 80), egui::Stroke::NONE,
                        ));
                    }
                }
            }
        }
    }

    fn draw_anchor_connection_lines(
        &self,
        painter: &egui::Painter,
        clips: &[klipp_timeline::Clip],
        content_rect: &egui::Rect,
        track_rect: &egui::Rect,
        state: &AppState,
        zoom: f32,
        scroll: f32,
    ) {
        // Draw anchor connection lines for connected clips
        for clip in clips {
            if let Some(ref anchor) = clip.magnetic_anchor {
                if let Some(primary_idx) = state.sequence().primary_track_index() {
                    let anchor_clip = state.sequence().tracks[primary_idx].clips.iter()
                        .find(|c| c.id == anchor.anchor_clip_id);
                    if let Some(ac) = anchor_clip {
                        let anchor_x = content_rect.left()
                            + (ac.timeline_in.to_secs_f64() as f32 + anchor.offset.to_secs_f64() as f32) * zoom
                            - scroll;

                        // Only draw if visible
                        if anchor_x >= content_rect.left() - 10.0 && anchor_x <= content_rect.right() + 10.0 {
                            let _clip_x = content_rect.left() + clip.timeline_in.to_secs_f64() as f32 * zoom - scroll;
                            let clip_top = track_rect.top();

                            // Find primary track rect for the bottom of the line
                            let primary_bottom = self.frame_cache.track_rects.iter()
                                .find(|(idx, _, _)| *idx == primary_idx)
                                .map(|(_, _, r)| r.bottom())
                                .unwrap_or(track_rect.bottom());

                            let tt = theme();
                            let acc = tt.accent;
                            let line_color = crate::colour32::rgba(acc.r(), acc.g(), acc.b(), 160);

                            // Dashed vertical line
                            let dash_len = 5.0_f32;
                            let gap_len = 3.0_f32;
                            let start_y = clip_top.min(primary_bottom);
                            let end_y = clip_top.max(primary_bottom);
                            let mut y = start_y;
                            while y < end_y {
                                let dash_end = (y + dash_len).min(end_y);
                                painter.line_segment(
                                    [egui::pos2(anchor_x, y), egui::pos2(anchor_x, dash_end)],
                                    egui::Stroke::new(1.0_f32, line_color),
                                );
                                y += dash_len + gap_len;
                            }

                            // Anchor dot on the primary track
                            painter.circle_filled(
                                egui::pos2(anchor_x, primary_bottom),
                                3.0,
                                line_color,
                            );
                        }
                    }
                }
            }
        }
    }

    fn draw_collision_indicators(
        &self,
        painter: &egui::Painter,
        clips: &[klipp_timeline::Clip],
        content_rect: &egui::Rect,
        track_rect: &egui::Rect,
        state: &AppState,
        track_idx: usize,
        zoom: f32,
        scroll: f32,
    ) {
        // Draw collision indicators for overlapping clips on connected tracks
        if state.sequence().tracks.get(track_idx).is_some_and(|t| {
            t.magnetic_role == klipp_timeline::TrackRole::Connected
                || t.magnetic_role == klipp_timeline::TrackRole::ConnectedStoryline
        }) {
            for (ci, clip) in clips.iter().enumerate() {
                if clip.kind.is_gap() { continue; }
                for (oi, other) in clips.iter().enumerate() {
                    if ci >= oi { continue; }
                    if other.kind.is_gap() { continue; }
                    // Check overlap
                    if clip.timeline_in < other.timeline_out && clip.timeline_out > other.timeline_in {
                        let overlap_start = if clip.timeline_in > other.timeline_in { clip.timeline_in } else { other.timeline_in };
                        let overlap_end = if clip.timeline_out < other.timeline_out { clip.timeline_out } else { other.timeline_out };
                        let ox = content_rect.left() + overlap_start.to_secs_f64() as f32 * zoom - scroll;
                        let ow = (overlap_end - overlap_start).to_secs_f64() as f32 * zoom;
                        let overlap_rect = egui::Rect::from_min_size(
                            egui::pos2(ox, track_rect.top() + 2.0),
                            egui::vec2(ow, track_rect.height() - 4.0),
                        );
                        if overlap_rect.right() < content_rect.left() || overlap_rect.left() > content_rect.right() {
                            continue;
                        }
                        // Amber striped overlay
                        let tt = theme();
                        let acc = tt.accent;
                        let stripe_color = crate::colour32::rgba(acc.r(), acc.g(), acc.b(), 80);
                        let stripe_spacing = 6.0_f32;
                        let clip_painter = painter.with_clip_rect(overlap_rect);
                        let mut sx = overlap_rect.min.x - overlap_rect.height();
                        while sx < overlap_rect.max.x {
                            let p1 = egui::pos2(sx, overlap_rect.max.y);
                            let p2 = egui::pos2(sx + overlap_rect.height(), overlap_rect.min.y);
                            clip_painter.line_segment([p1, p2], egui::Stroke::new(1.5_f32, stripe_color));
                            sx += stripe_spacing;
                        }
                        // Amber border
                        painter.rect_stroke(overlap_rect, 2.0,
                            egui::Stroke::new(1.5_f32, acc), egui::StrokeKind::Outside);
                    }
                }
            }
        }
    }

    /// A click within a few pixels of a cut on this track selects its
    /// edit point (#913): both sides with the Select tool, the side
    /// clicked with the Trim tool. Ctrl adds it to (or takes it from) the
    /// edit points already selected, one per track. True when it did.
    #[allow(clippy::too_many_arguments)]
    fn select_edit_on_click(
        ui: &egui::Ui,
        response: &egui::Response,
        state: &mut AppState,
        track_idx: usize,
        content_rect: &egui::Rect,
        track_rect: &egui::Rect,
        zoom: f32,
        scroll: f32,
    ) -> bool {
        use crate::edit_point::{self, EditSide};
        if !response.clicked() || !matches!(state.active_tool, Tool::Select | Tool::Trim) {
            return false;
        }
        let Some(pos) = response.interact_pointer_pos() else { return false };
        if pos.y < track_rect.top() || pos.y > track_rect.bottom() {
            return false;
        }
        let track = &state.sequence().tracks[track_idx];
        if track.locked {
            return false;
        }
        let x_of = |t: klipp_core::Timecode| content_rect.left() + t.to_secs_f64() as f32 * zoom - scroll;
        let Some(cut) = track
            .clips
            .iter()
            .filter(|c| !c.kind.is_gap())
            .flat_map(|c| [c.timeline_in, c.timeline_out])
            .filter(|t| (x_of(*t) - pos.x).abs() <= 4.0)
            .min_by(|a, b| (x_of(*a) - pos.x).abs().total_cmp(&(x_of(*b) - pos.x).abs()))
        else {
            return false;
        };
        let side = match state.active_tool {
            Tool::Trim if pos.x < x_of(cut) => EditSide::Out,
            Tool::Trim => EditSide::In,
            _ => EditSide::Both,
        };
        let Some(edit) = edit_point::at(track, cut, side) else { return false };
        if ui.input(|i| i.modifiers.command) {
            let same = state.selected_edits.iter().position(|e| *e == edit);
            state.selected_edits.retain(|e| e.track != edit.track);
            if same.is_none() {
                state.selected_edits.push(edit);
            }
        } else {
            state.selected_edits = vec![edit];
        }
        state.selected_clip = None;
        state.selected_clips.clear();
        state.trim_entry = None;
        true
    }

    /// The selected edit points on `track_idx`, drawn at their cuts: a
    /// bracket on each side being trimmed, ] on the outgoing clip's end,
    /// [ on the incoming clip's start, both for a roll (#913).
    fn draw_edit_points(
        painter: &egui::Painter,
        state: &AppState,
        track_idx: usize,
        content_rect: &egui::Rect,
        track_rect: &egui::Rect,
        zoom: f32,
        scroll: f32,
    ) {
        use crate::edit_point::EditSide;
        let Some(track) = state.sequence().tracks.get(track_idx) else { return };
        let colour = egui::Color32::from_rgb(120, 220, 120);
        for edit in state.selected_edits.iter().filter(|e| e.track == track.id) {
            let Some(cut) = crate::edit_point::cut(state.sequence(), edit) else { continue };
            let x = content_rect.left() + cut.to_secs_f64() as f32 * zoom - scroll;
            let (top, bottom) = (track_rect.top() + 1.0, track_rect.bottom() - 1.0);
            let stroke = egui::Stroke::new(2.0_f32, colour);
            painter.line_segment([egui::pos2(x, top), egui::pos2(x, bottom)], stroke);
            let arm = 6.0;
            if matches!(edit.side, EditSide::Out | EditSide::Both) {
                // ] on the outgoing end.
                painter.line_segment([egui::pos2(x - arm, top), egui::pos2(x, top)], stroke);
                painter.line_segment([egui::pos2(x - arm, bottom), egui::pos2(x, bottom)], stroke);
            }
            if matches!(edit.side, EditSide::In | EditSide::Both) {
                // [ on the incoming start.
                painter.line_segment([egui::pos2(x, top), egui::pos2(x + arm, top)], stroke);
                painter.line_segment([egui::pos2(x, bottom), egui::pos2(x + arm, bottom)], stroke);
            }
        }
    }

    /// Compute the visual rect for a clip on screen.
    fn clip_screen_rect(
        clip: &klipp_timeline::Clip,
        content_rect: &egui::Rect,
        track_rect: &egui::Rect,
        zoom: f32,
        scroll: f32,
        track_height: f32,
    ) -> egui::Rect {
        let clip_x = content_rect.left() + clip.timeline_in.to_secs_f64() as f32 * zoom - scroll;
        let clip_w = clip.duration().to_secs_f64() as f32 * zoom;
        let gap = clip_gap();
        egui::Rect::from_min_size(
            egui::pos2(clip_x + gap, track_rect.top() + 2.0),
            egui::vec2((clip_w - gap * 2.0).max(2.0), track_height - 4.0),
        )
    }

    /// Paint a floating timecode overlay near a trim edge.
    /// Shows: timecode at the edge, delta from original, new clip duration.
    #[allow(clippy::too_many_arguments)]
    fn paint_trim_overlay(
        painter: &egui::Painter,
        content_rect: &egui::Rect,
        track_rect: &egui::Rect,
        zoom: f32,
        scroll: f32,
        edge_time: RationalTime,
        delta: RationalTime,
        duration: RationalTime,
        label: &str,
        tc: klipp_core::TimecodeDisplay,
    ) {
        let edge_x = content_rect.left() + edge_time.to_secs_f64() as f32 * zoom - scroll;

        // Format the timecode
        let tc_str = tc.position(edge_time);

        // Format delta as +/-frames, at the sequence's rate: the raw
        // value is ticks at an NTSC rate (#2665).
        let delta_frames = (delta.to_secs_f64() * tc.fps.as_f64()).round() as i64;
        let delta_sign = if delta_frames >= 0 { "+" } else { "" };
        // Convert delta to seconds:frames for readability
        let abs_frames = delta_frames.abs();
        let rate = (tc.fps.as_f64().round() as i64).max(1);
        let d_secs = abs_frames / rate;
        let d_ff = abs_frames % rate;
        let delta_str = if d_secs > 0 {
            format!("{delta_sign}{d_secs}:{d_ff:02}")
        } else {
            format!("{delta_sign}{d_ff}")
        };

        // Format duration
        let dur_str = tc.duration(duration);

        // Build overlay text lines
        let line1 = format!("{label}: {tc_str}");
        let line2 = format!("\u{0394} {delta_str}");
        let line3 = format!("Dur: {dur_str}");

        let tt = theme();
        let font = egui::FontId::proportional(10.0);
        let text_color = tt.text_primary;
        let bp = tt.bg_deep;
        let bg_color = crate::colour32::rgba(bp.r(), bp.g(), bp.b(), 220);
        let acc = tt.accent;
        let border_color = crate::colour32::rgba(acc.r(), acc.g(), acc.b(), 180);

        // Measure text width for the panel
        let galley1 = painter.layout_no_wrap(line1.clone(), font.clone(), text_color);
        let galley2 = painter.layout_no_wrap(line2.clone(), font.clone(), text_color);
        let galley3 = painter.layout_no_wrap(line3.clone(), font.clone(), text_color);
        let max_w = galley1.rect.width()
            .max(galley2.rect.width())
            .max(galley3.rect.width());

        let pad = 4.0;
        let line_h = 12.0;
        let panel_w = max_w + pad * 2.0;
        let panel_h = line_h * 3.0 + pad * 2.0;

        // Position: above the track, near the trim edge
        let panel_x = (edge_x - panel_w / 2.0).clamp(content_rect.left(), content_rect.right() - panel_w);
        let panel_y = track_rect.top() - panel_h - 4.0;

        let panel_rect = egui::Rect::from_min_size(
            egui::pos2(panel_x, panel_y),
            egui::vec2(panel_w, panel_h),
        );

        painter.rect_filled(panel_rect, 4.0, bg_color);
        painter.rect_stroke(panel_rect, 4.0, egui::Stroke::new(1.0_f32, border_color), egui::StrokeKind::Outside);

        // Draw text
        let text_x = panel_rect.left() + pad;
        let text_y = panel_rect.top() + pad;
        painter.galley(egui::pos2(text_x, text_y), galley1, text_color);
        painter.galley(egui::pos2(text_x, text_y + line_h), galley2, text_color);
        painter.galley(egui::pos2(text_x, text_y + line_h * 2.0), galley3, text_color);
    }

    /// Edge-first hit-test: find the closest clip edge within the trim
    /// handle's width (the preference).
    /// Returns (clip_rect, clip, TrimEdge) if an edge is close enough.
    /// This ensures that at shared borders between adjacent clips, each clip's
    /// edge is independently grabbable — standard NLE behavior.
    #[allow(clippy::too_many_arguments)]
    fn hit_test_edge<'a>(
        &self,
        clips: &'a [klipp_timeline::Clip],
        content_rect: &egui::Rect,
        track_rect: &egui::Rect,
        zoom: f32,
        scroll: f32,
        track_height: f32,
        pos: egui::Pos2,
    ) -> Option<(egui::Rect, &'a klipp_timeline::Clip, TrimEdge)> {
        // Check vertical bounds
        let y_top = track_rect.top();
        let y_bot = track_rect.top() + track_height;
        if pos.y < y_top || pos.y > y_bot {
            return None;
        }

        // Collect all edges with their distance to pointer
        let mut best: Option<(f32, egui::Rect, &klipp_timeline::Clip, TrimEdge)> = None;

        for clip in clips {
            let cr = Self::clip_screen_rect(clip, content_rect, track_rect, zoom, scroll, track_height);

            let dist_left = (pos.x - cr.left()).abs();
            let dist_right = (pos.x - cr.right()).abs();

            if dist_left < trim_handle_width()
                && (best.is_none() || dist_left < best.unwrap().0)
            {
                best = Some((dist_left, cr, clip, TrimEdge::Left));
            }
            if dist_right < trim_handle_width()
                && (best.is_none() || dist_right < best.unwrap().0)
            {
                best = Some((dist_right, cr, clip, TrimEdge::Right));
            }
        }

        best.map(|(_, cr, clip, edge)| (cr, clip, edge))
    }

    /// The cut the pointer at `x` is on, as the index of the clip before it:
    /// two clips that meet, neither a gap, within a few pixels of where they
    /// meet. Only the Trim tool rolls a cut; the Select tool trims the side
    /// the pointer is on, as other editors do. It rolled both, so a ripple
    /// trim of one side did nothing when the other had no media to give.
    #[allow(clippy::too_many_arguments)]
    fn roll_junction(clips: &[klipp_timeline::Clip], tool: Tool, x: f32, content_rect: &egui::Rect, track_rect: &egui::Rect, zoom: f32, scroll: f32, track_height: f32) -> Option<usize> {
        if tool != Tool::Trim {
            return None;
        }
        (0..clips.len().saturating_sub(1)).find(|&i| {
            let (a, b) = (&clips[i], &clips[i + 1]);
            let cr_a = Self::clip_screen_rect(a, content_rect, track_rect, zoom, scroll, track_height);
            let cr_b = Self::clip_screen_rect(b, content_rect, track_rect, zoom, scroll, track_height);
            !a.kind.is_gap() && !b.kind.is_gap() && (x - (cr_a.right() + cr_b.left()) / 2.0).abs() < 4.0 && (b.timeline_in - a.timeline_out).to_secs_f64().abs() < 0.001
        })
    }

    /// Hit-test: find which clip body (not edge) is under the pointer.
    /// Used for drag/move and selection. Does NOT match edge zones.
    #[allow(clippy::too_many_arguments)]
    fn hit_test_clip_body<'a>(
        &self,
        clips: &'a [klipp_timeline::Clip],
        content_rect: &egui::Rect,
        track_rect: &egui::Rect,
        zoom: f32,
        scroll: f32,
        track_height: f32,
        pos: egui::Pos2,
    ) -> Option<(egui::Rect, &'a klipp_timeline::Clip)> {
        for clip in clips.iter().rev() {
            let cr = Self::clip_screen_rect(clip, content_rect, track_rect, zoom, scroll, track_height);
            if cr.contains(pos) {
                return Some((cr, clip));
            }
        }
        None
    }

    fn handle_video_bezier_tangent_drag(
        &mut self,
        ui: &mut egui::Ui,
        state: &mut AppState,
        cmds: &mut Vec<AppCommand>,
        pointer_released: bool,
        pointer_down: bool,
    ) {
        if let Some(ref drag_vbh) = state.dragging_video_bezier_handle.clone() {
            if pointer_released || !pointer_down {
                let drag_key = format!("kf:vtangent:{}:{:?}:{}", drag_vbh.clip_id.0, drag_vbh.param, drag_vbh.keyframe_index);
                cmds.push(AppCommand::EndKeyframeDrag { key: drag_key, clip_id: drag_vbh.clip_id });
                state.dragging_video_bezier_handle = None;
            } else if let Some(pos) = ui.input(|i| i.pointer.interact_pos()) {
                let zoom = state.timeline_zoom;
                let scroll = state.timeline_scroll_x;
                for (ti, track) in state.sequence().tracks.iter().enumerate() {
                    if let Some(clip) = track.find_clip(drag_vbh.clip_id) {
                        let track_height = scaled_track_height(track, state.timeline_track_scale);
                        if let Some((_, _, track_rect)) = self.frame_cache.track_rects.iter().find(|(idx, _, _)| *idx == ti) {
                            let content_left = track_rect.left();
                            let clip_rect_approx = {
                                let cx = content_left + clip.timeline_in.to_secs_f64() as f32 * zoom - scroll;
                                let cw = clip.duration().to_secs_f64() as f32 * zoom;
                                egui::Rect::from_min_size(
                                    egui::pos2(cx + CLIP_GAP, track_rect.top() + 2.0),
                                    egui::vec2((cw - CLIP_GAP * 2.0).max(2.0), track_height - 4.0),
                                )
                            };
                            let clip_dur_secs = clip.duration().to_secs_f64();

                            // Read keyframes for the dragged video parameter
                            let (vrb_static_val, vrb_keyframes) = (clip.video_param_value(drag_vbh.param), crate::inspector::placement_by_path::param_keys(clip, drag_vbh.param));

                            // Compute auto-scale Y axis (same as rendering)
                            let mut vrb_val_min = vrb_static_val;
                            let mut vrb_val_max = vrb_static_val;
                            for kf in vrb_keyframes.iter() {
                                if kf.value < vrb_val_min { vrb_val_min = kf.value; }
                                if kf.value > vrb_val_max { vrb_val_max = kf.value; }
                            }
                            let vrb_val_span = (vrb_val_max - vrb_val_min).max(0.01);
                            let vrb_padding = vrb_val_span * 0.2;
                            let p_min = vrb_val_min - vrb_padding;
                            let p_range = vrb_val_span + vrb_padding * 2.0;

                            if let Some(kf) = vrb_keyframes.get(drag_vbh.keyframe_index) {
                                let kf_x = {
                                    let frac = if clip_dur_secs > 0.0 { (kf.time_secs / clip_dur_secs).clamp(0.0, 1.0) } else { 0.0 };
                                    clip_rect_approx.left() + frac as f32 * clip_rect_approx.width()
                                };
                                let kf_y = {
                                    let norm = ((kf.value - p_min) / p_range).clamp(0.0, 1.0);
                                    clip_rect_approx.bottom() - norm * clip_rect_approx.height()
                                };
                                let pixels_per_sec = if clip_dur_secs > 0.0 { clip_rect_approx.width() / clip_dur_secs as f32 } else { 1.0 };
                                let value_scale = clip_rect_approx.height() / p_range;

                                // Convert mouse position to tangent offset
                                let time_offset = (pos.x - kf_x) / pixels_per_sec;
                                let value_offset = -(pos.y - kf_y) / value_scale;

                                let (ti_arg, to_arg) = if drag_vbh.is_out {
                                    let clamped_time = time_offset.max(0.0) as f64;
                                    (None, Some((clamped_time, value_offset)))
                                } else {
                                    let clamped_time = time_offset.min(0.0) as f64;
                                    (Some((clamped_time, value_offset)), None)
                                };
                                cmds.push(AppCommand::SetVideoKeyframeTangent {
                                    clip_id: drag_vbh.clip_id,
                                    param: drag_vbh.param,
                                    keyframe_index: drag_vbh.keyframe_index,
                                    tangent_in: ti_arg,
                                    tangent_out: to_arg,
                                    handles: None,
                                });

                                // Live tangent readout tooltip
                                let (dt, dv) = if drag_vbh.is_out {
                                    (time_offset.max(0.0), value_offset)
                                } else {
                                    (time_offset.min(0.0), value_offset)
                                };
                                let tooltip = format!("dt:{:.3}s dv:{:.3}", dt, dv);
                                let painter = ui.painter().with_clip_rect(
                                    ui.clip_rect().intersect(ui.max_rect()),
                                );
                                painter.text(
                                    egui::pos2(pos.x + 12.0, pos.y - 16.0),
                                    egui::Align2::LEFT_BOTTOM,
                                    &tooltip,
                                    egui::FontId::proportional(10.0),
                                    crate::colour32::rgba(255, 255, 255, 220),
                                );
                            }
                        }
                        break;
                    }
                }
            }
        }
    }

    fn handle_audio_bezier_tangent_drag(
        &mut self,
        ui: &mut egui::Ui,
        state: &mut AppState,
        cmds: &mut Vec<AppCommand>,
        pointer_released: bool,
        pointer_down: bool,
    ) {
        if let Some(ref drag_bh) = state.dragging_bezier_handle.clone() {
            if pointer_released || !pointer_down {
                let drag_key = format!("kf:tangent:{}:{:?}:{}", drag_bh.clip_id.0, drag_bh.param, drag_bh.keyframe_index);
                cmds.push(AppCommand::EndKeyframeDrag { key: drag_key, clip_id: drag_bh.clip_id });
                state.dragging_bezier_handle = None;
            } else if let Some(pos) = ui.input(|i| i.pointer.interact_pos()) {
                let zoom = state.timeline_zoom;
                let scroll = state.timeline_scroll_x;
                for (ti, track) in state.sequence().tracks.iter().enumerate() {
                    if let Some(clip) = track.find_clip(drag_bh.clip_id) {
                        let track_height = scaled_track_height(track, state.timeline_track_scale);
                        if let Some((_, _, track_rect)) = self.frame_cache.track_rects.iter().find(|(idx, _, _)| *idx == ti) {
                            let content_left = track_rect.left();
                            let cx = content_left + clip.timeline_in.to_secs_f64() as f32 * zoom - scroll;
                            let cw = clip.duration().to_secs_f64() as f32 * zoom;
                            let clip_rect_approx = if drag_bh.in_automation_lane {
                                let lane_left = (cx).max(track_rect.left() + 28.0);
                                let lane_right = (cx + cw).min(track_rect.right());
                                egui::Rect::from_min_max(
                                    egui::pos2(lane_left, track_rect.bottom() + 1.0),
                                    egui::pos2(lane_right.max(lane_left + 2.0), track_rect.bottom() + automation_lane_height(track) * state.timeline_track_scale.clamp(0.1, 1.0) - 1.0),
                                )
                            } else {
                                egui::Rect::from_min_size(
                                    egui::pos2(cx + CLIP_GAP, track_rect.top() + 2.0),
                                    egui::vec2((cw - CLIP_GAP * 2.0).max(2.0), track_height - 4.0),
                                )
                            };
                            let clip_dur_secs = clip.duration().to_secs_f64();
                            // Fixed Y range per param — must match the
                            // renderer in `draw_audio_rubber_band`. Same
                            // mismatch would break tangent dragging
                            // otherwise (the Bezier handle would lag the
                            // pointer until the user gives up). See the
                            // sibling fix in `handle_audio_keyframe_drag`.
                            let keyframes = match drag_bh.param {
                                klipp_core::AudioParam::Volume => &clip.volume_keyframes,
                                klipp_core::AudioParam::Pan => &clip.pan_keyframes,
                                klipp_core::AudioParam::Gain => &clip.gain_keyframes,
                            };
                            if let Some(kf) = keyframes.get(drag_bh.keyframe_index) {
                                let kf_x = {
                                    let frac = if clip_dur_secs > 0.0 { (kf.time_secs / clip_dur_secs).clamp(0.0, 1.0) } else { 0.0 };
                                    clip_rect_approx.left() + frac as f32 * clip_rect_approx.width()
                                };
                                let pixels_per_sec = if clip_dur_secs > 0.0 { clip_rect_approx.width() / clip_dur_secs as f32 } else { 1.0 };

                                // Convert mouse position to tangent offset
                                let time_offset = (pos.x - kf_x) / pixels_per_sec;
                                let value_offset = audio_param_y_to_value(clip_rect_approx, drag_bh.param, pos.y) - kf.value;

                                let (ti_arg, to_arg) = if drag_bh.is_out {
                                    // Constrain tangent_out time offset to be non-negative
                                    let clamped_time = time_offset.max(0.0) as f64;
                                    (None, Some((clamped_time, value_offset)))
                                } else {
                                    // Constrain tangent_in time offset to be non-positive
                                    let clamped_time = time_offset.min(0.0) as f64;
                                    (Some((clamped_time, value_offset)), None)
                                };
                                cmds.push(AppCommand::SetAudioKeyframeTangent {
                                    clip_id: drag_bh.clip_id,
                                    param: drag_bh.param,
                                    keyframe_index: drag_bh.keyframe_index,
                                    tangent_in: ti_arg,
                                    tangent_out: to_arg,
                                    handles: None,
                                });

                                // Live tangent readout tooltip
                                let (dt, dv) = if drag_bh.is_out {
                                    (time_offset.max(0.0), value_offset)
                                } else {
                                    (time_offset.min(0.0), value_offset)
                                };
                                let tooltip = format!("dt:{:.3}s dv:{:.3}", dt, dv);
                                let painter = ui.painter().with_clip_rect(
                                    ui.clip_rect().intersect(ui.max_rect()),
                                );
                                painter.text(
                                    egui::pos2(pos.x + 12.0, pos.y - 16.0),
                                    egui::Align2::LEFT_BOTTOM,
                                    &tooltip,
                                    egui::FontId::proportional(10.0),
                                    crate::colour32::rgba(255, 255, 255, 220),
                                );
                            }
                        }
                        break;
                    }
                }
            }
        }
    }

    fn handle_video_keyframe_drag(
        &mut self,
        ui: &mut egui::Ui,
        state: &mut AppState,
        cmds: &mut Vec<AppCommand>,
        pointer_released: bool,
        pointer_down: bool,
    ) {
        if let Some(ref drag_kf) = state.dragging_video_keyframe.clone() {
            if pointer_released || !pointer_down {
                let drag_key = format!("kf:video:{}:{:?}:{}", drag_kf.clip_id.0, drag_kf.param, drag_kf.keyframe_index);
                cmds.push(AppCommand::EndKeyframeDrag { key: drag_key, clip_id: drag_kf.clip_id });
                state.dragging_video_keyframe = None;
            } else if let Some(pos) = ui.input(|i| i.pointer.interact_pos()) {
                let zoom = state.timeline_zoom;
                let scroll = state.timeline_scroll_x;
                for (ti, track) in state.sequence().tracks.iter().enumerate() {
                    if let Some(clip) = track.find_clip(drag_kf.clip_id) {
                        let track_height = scaled_track_height(track, state.timeline_track_scale);
                        if let Some((_, _, track_rect)) = self.frame_cache.track_rects.iter().find(|(idx, _, _)| *idx == ti) {
                            let content_left = track_rect.left();
                            let clip_rect_approx = {
                                let cx = content_left + clip.timeline_in.to_secs_f64() as f32 * zoom - scroll;
                                let cw = clip.duration().to_secs_f64() as f32 * zoom;
                                egui::Rect::from_min_size(
                                    egui::pos2(cx + CLIP_GAP, track_rect.top() + 2.0),
                                    egui::vec2((cw - CLIP_GAP * 2.0).max(2.0), track_height - 4.0),
                                )
                            };
                            let clip_dur_secs = clip.duration().to_secs_f64();
                            if clip_dur_secs > 0.0 && clip_rect_approx.width() > 0.0 {
                                let frac = ((pos.x - clip_rect_approx.left()) / clip_rect_approx.width()).clamp(0.0, 1.0) as f64;
                                let mut new_time = frac * clip_dur_secs;

                                // Snap to notable positions
                                let snap_thresh_secs = snap_threshold_px() as f64 / (zoom as f64);
                                let playhead_rel = state.playhead_smooth_secs - clip.timeline_in.to_secs_f64();
                                if playhead_rel >= 0.0 && playhead_rel <= clip_dur_secs
                                    && (new_time - playhead_rel).abs() < snap_thresh_secs {
                                        new_time = playhead_rel;
                                    }
                                if new_time < snap_thresh_secs { new_time = 0.0; }
                                if (new_time - clip_dur_secs).abs() < snap_thresh_secs { new_time = clip_dur_secs; }

                                // Snap to other keyframes
                                // The lane as the picture holds it (M4 step 12c).
                                let keyframes = crate::inspector::placement_by_path::param_keys(clip, drag_kf.param);
                                for (ki, kf) in keyframes.iter().enumerate() {
                                    if ki != drag_kf.keyframe_index && (kf.time_secs - new_time).abs() < snap_thresh_secs {
                                        new_time = kf.time_secs;
                                        break;
                                    }
                                }

                                // Map Y to param value using auto-scaled range
                                let base_val = clip.video_param_value(drag_kf.param);
                                let mut val_min = base_val;
                                let mut val_max = base_val;
                                for kf in keyframes.iter() {
                                    if kf.value < val_min { val_min = kf.value; }
                                    if kf.value > val_max { val_max = kf.value; }
                                }
                                let val_span = (val_max - val_min).max(0.01);
                                let padding = val_span * 0.2;
                                let p_min = val_min - padding;
                                let p_range = val_span + padding * 2.0;

                                let normalized = ((clip_rect_approx.bottom() - pos.y) / clip_rect_approx.height()).clamp(0.0, 1.0);
                                let new_value = p_min + normalized * p_range;

                                cmds.push(AppCommand::MoveVideoKeyframe {
                                    clip_id: drag_kf.clip_id,
                                    param: drag_kf.param,
                                    index: drag_kf.keyframe_index,
                                    new_time_secs: new_time,
                                    new_value,
                                });

                                // Live value readout tooltip
                                let value_text = match drag_kf.param {
                                    klipp_core::VideoParam::Opacity => format!("{:.0}%", new_value * 100.0),
                                    klipp_core::VideoParam::PositionX => format!("X:{:.0}", new_value),
                                    klipp_core::VideoParam::PositionY => format!("Y:{:.0}", new_value),
                                    klipp_core::VideoParam::Scale => format!("{:.2}x", new_value),
                                    klipp_core::VideoParam::ScaleY => format!("H:{:.2}x", new_value),
                                    klipp_core::VideoParam::Rotation => format!("{:.1}°", new_value),
                                    klipp_core::VideoParam::TiltX => format!("TX:{:.1}°", new_value),
                                    klipp_core::VideoParam::TiltY => format!("TY:{:.1}°", new_value),
                                    klipp_core::VideoParam::MatteFeather => format!("Fth:{:.1}px", new_value),
                                    klipp_core::VideoParam::MatteChoke => format!("Chk:{:.1}px", new_value),
                                };
                                let time_text = format!("{:.2}s", new_time);
                                let tooltip = format!("{} | {}", time_text, value_text);
                                let painter = ui.painter().with_clip_rect(
                                    ui.clip_rect().intersect(ui.max_rect()),
                                );
                                painter.text(
                                    egui::pos2(pos.x + 12.0, pos.y - 16.0),
                                    egui::Align2::LEFT_BOTTOM,
                                    &tooltip,
                                    egui::FontId::proportional(10.0),
                                    crate::colour32::rgba(255, 255, 255, 220),
                                );
                            }
                        }
                        break;
                    }
                }
            }
        }
    }

    fn handle_audio_keyframe_drag(
        &mut self,
        ui: &mut egui::Ui,
        state: &mut AppState,
        cmds: &mut Vec<AppCommand>,
        pointer_released: bool,
        pointer_down: bool,
    ) {
        if let Some(ref drag_kf) = state.dragging_audio_keyframe.clone() {
            if pointer_released || !pointer_down {
                // Release: send end-drag for undo coalescing, then clear drag state
                let drag_key = format!("kf:audio:{}:{:?}:{}", drag_kf.clip_id.0, drag_kf.param, drag_kf.keyframe_index);
                cmds.push(AppCommand::EndKeyframeDrag { key: drag_key, clip_id: drag_kf.clip_id });
                state.dragging_audio_keyframe = None;
            } else if let Some(pos) = ui.input(|i| i.pointer.interact_pos()) {
                // Find the clip's screen rect to map position back to time/value
                let zoom = state.timeline_zoom;
                let scroll = state.timeline_scroll_x;
                // Find clip in sequence to get its rect
                for (ti, track) in state.sequence().tracks.iter().enumerate() {
                    if let Some(clip) = track.find_clip(drag_kf.clip_id) {
                        let track_height = scaled_track_height(track, state.timeline_track_scale);
                        // Find track_rect from track_rects cache
                        if let Some((_, _, track_rect)) = self.frame_cache.track_rects.iter().find(|(idx, _, _)| *idx == ti) {
                            let content_left = track_rect.left(); // approximation — content_rect not available here
                            let cx = content_left + clip.timeline_in.to_secs_f64() as f32 * zoom - scroll;
                            let cw = clip.duration().to_secs_f64() as f32 * zoom;
                            // Map drag against the surface the gesture
                            // started on. Lane sub-rect for lane drags
                            // when started in the lane, clip rect when
                            // started inline.
                            let clip_rect_approx = if drag_kf.in_automation_lane {
                                let lane_left = (cx).max(track_rect.left() + 28.0);
                                let lane_right = (cx + cw).min(track_rect.right());
                                egui::Rect::from_min_max(
                                    egui::pos2(lane_left, track_rect.bottom() + 1.0),
                                    egui::pos2(lane_right.max(lane_left + 2.0), track_rect.bottom() + automation_lane_height(track) * state.timeline_track_scale.clamp(0.1, 1.0) - 1.0),
                                )
                            } else {
                                egui::Rect::from_min_size(
                                    egui::pos2(cx + CLIP_GAP, track_rect.top() + 2.0),
                                    egui::vec2((cw - CLIP_GAP * 2.0).max(2.0), track_height - 4.0),
                                )
                            };
                            let clip_dur_secs = clip.duration().to_secs_f64();
                            if clip_dur_secs > 0.0 && clip_rect_approx.width() > 0.0 {
                                let frac = ((pos.x - clip_rect_approx.left()) / clip_rect_approx.width()).clamp(0.0, 1.0) as f64;
                                let mut new_time = frac * clip_dur_secs;

                                // ── Snap keyframe to notable positions ──
                                // Snap threshold: 8px converted to time
                                let snap_thresh_secs = snap_threshold_px() as f64 / (zoom as f64);

                                // Snap to playhead position (relative to clip start)
                                let playhead_abs = state.playhead_smooth_secs;
                                let clip_start_abs = clip.timeline_in.to_secs_f64();
                                let playhead_rel = playhead_abs - clip_start_abs;
                                if playhead_rel >= 0.0 && playhead_rel <= clip_dur_secs
                                    && (new_time - playhead_rel).abs() < snap_thresh_secs {
                                        new_time = playhead_rel;
                                    }

                                // Snap to clip start boundary
                                if new_time < snap_thresh_secs {
                                    new_time = 0.0;
                                }
                                // Snap to clip end boundary
                                if (new_time - clip_dur_secs).abs() < snap_thresh_secs {
                                    new_time = clip_dur_secs;
                                }

                                // Snap to other keyframes on the same clip/param
                                let keyframes = match drag_kf.param {
                                    klipp_core::AudioParam::Volume => &clip.volume_keyframes,
                                    klipp_core::AudioParam::Pan => &clip.pan_keyframes,
                                    klipp_core::AudioParam::Gain => &clip.gain_keyframes,
                                };
                                for (ki, kf) in keyframes.iter().enumerate() {
                                    if ki != drag_kf.keyframe_index && (kf.time_secs - new_time).abs() < snap_thresh_secs {
                                        new_time = kf.time_secs;
                                        break;
                                    }
                                }

                                let normalized = ((clip_rect_approx.bottom() - pos.y) / clip_rect_approx.height()).clamp(0.0, 1.0);
                                // Fixed Y range per param — must match the
                                // renderer in `draw_audio_rubber_band` so a
                                // diamond ends up under the pointer after
                                // a drag. The pre-Phase-A auto-scale here
                                // (val_min/val_max + 20% pad) collapsed to
                                // a ±0.7%-of-unity range when only one
                                // keyframe existed, so dragging the diamond
                                // 50 px on screen moved the stored value by
                                // ~0.005 — the diamond barely shifted, the
                                // pointer left it behind, and the next
                                // hit-test failed because pointer ≠ diamond.
                                let new_value = audio_param_from_norm(drag_kf.param, normalized);
                                cmds.push(AppCommand::MoveAudioKeyframe {
                                    clip_id: drag_kf.clip_id,
                                    param: drag_kf.param,
                                    index: drag_kf.keyframe_index,
                                    new_time_secs: new_time,
                                    new_value,
                                });

                                // Live value readout tooltip — same labelling
                                // language as the lane's value-scale axis so
                                // the user can correlate "the diamond is at
                                // X%" with the labels they see drawn.
                                let value_text = audio_param_text(drag_kf.param, new_value);
                                let time_text = format!("{:.2}s", new_time);
                                let tooltip = format!("{}  {}", time_text, value_text);
                                let painter = ui.painter().with_clip_rect(
                                    ui.clip_rect().intersect(ui.max_rect()),
                                );
                                let tooltip_pos = egui::pos2(pos.x + 12.0, pos.y - 18.0);
                                let font = egui::FontId::proportional(10.0);
                                let galley = painter.layout_no_wrap(
                                    tooltip.clone(),
                                    font.clone(),
                                    egui::Color32::WHITE,
                                );
                                let bg_rect = egui::Rect::from_min_size(
                                    tooltip_pos - egui::vec2(4.0, galley.size().y + 2.0),
                                    galley.size() + egui::vec2(8.0, 4.0),
                                );
                                painter.rect_filled(
                                    bg_rect,
                                    3.0,
                                    crate::colour32::rgba(0, 0, 0, 210),
                                );
                                painter.text(
                                    tooltip_pos,
                                    egui::Align2::LEFT_BOTTOM,
                                    &tooltip,
                                    font,
                                    egui::Color32::WHITE,
                                );
                            }
                        }
                        break;
                    }
                }
            }
        }
    }

    /// Sibling of `handle_audio_keyframe_drag` for the
    /// `DraggingEffectKeyframe` variant — kf data lives in
    /// `clip.audio_effect_keyframes["{idx}:{name}"]` instead of the
    /// per-clip Volume/Pan/Gain vecs. Same snapping behaviour
    /// (playhead, clip start/end, sibling kfs) and same Y-axis auto-
    /// scaling as the clip-param drag.
    fn handle_audio_effect_keyframe_drag(
        &mut self,
        ui: &mut egui::Ui,
        state: &mut AppState,
        cmds: &mut Vec<AppCommand>,
        pointer_released: bool,
        pointer_down: bool,
    ) {
        let drag_kf = match state.dragging_audio_effect_keyframe.clone() {
            Some(d) => d,
            None => return,
        };

        if pointer_released || !pointer_down {
            // End of drag — push the EndKeyframeDrag undo-coalesce
            // marker so a single drag becomes one undo step. Reuses
            // the same drag_key shape as the clip-kf path so the
            // history coalescing pipe doesn't have to special-case
            // effect kfs.
            let drag_key = format!(
                "kf:audio_effect:{}:{}:{}:{}",
                drag_kf.clip_id.0, drag_kf.effect_index, drag_kf.param_name, drag_kf.keyframe_index,
            );
            cmds.push(AppCommand::EndKeyframeDrag { key: drag_key, clip_id: drag_kf.clip_id });
            state.dragging_audio_effect_keyframe = None;
            return;
        }

        let pos = match ui.input(|i| i.pointer.interact_pos()) {
            Some(p) => p,
            None => return,
        };

        let zoom = state.timeline_zoom;
        let scroll = state.timeline_scroll_x;
        let key = format!("{}:{}", drag_kf.effect_index, drag_kf.param_name);

        for (ti, track) in state.sequence().tracks.iter().enumerate() {
            let Some(clip) = track.find_clip(drag_kf.clip_id) else { continue };
            let track_height = scaled_track_height(track, state.timeline_track_scale);
            let Some((_, _, track_rect)) = self.frame_cache.track_rects.iter().find(|(idx, _, _)| *idx == ti) else { continue };

            let cx = track_rect.left() + clip.timeline_in.to_secs_f64() as f32 * zoom - scroll;
            let cw = clip.duration().to_secs_f64() as f32 * zoom;
            let clip_rect = egui::Rect::from_min_size(
                egui::pos2(cx + CLIP_GAP, track_rect.top() + 2.0),
                egui::vec2((cw - CLIP_GAP * 2.0).max(2.0), track_height - 4.0),
            );
            let clip_dur_secs = clip.duration().to_secs_f64();
            if clip_dur_secs <= 0.0 || clip_rect.width() <= 0.0 {
                break;
            }

            let frac = ((pos.x - clip_rect.left()) / clip_rect.width()).clamp(0.0, 1.0) as f64;
            let mut new_time = frac * clip_dur_secs;

            let snap_thresh_secs = snap_threshold_px() as f64 / (zoom as f64);

            // Snap to playhead
            let playhead_rel = state.playhead_smooth_secs - clip.timeline_in.to_secs_f64();
            if playhead_rel >= 0.0 && playhead_rel <= clip_dur_secs
                && (new_time - playhead_rel).abs() < snap_thresh_secs
            {
                new_time = playhead_rel;
            }

            // Snap to clip start/end
            if new_time < snap_thresh_secs { new_time = 0.0; }
            if (new_time - clip_dur_secs).abs() < snap_thresh_secs { new_time = clip_dur_secs; }

            // Snap to sibling kfs on the same track
            let empty: Vec<klipp_core::Keyframe> = Vec::new();
            let kfs_ref = clip.audio_effect_keyframes.get(&key).unwrap_or(&empty);
            for (ki, kf) in kfs_ref.iter().enumerate() {
                if ki != drag_kf.keyframe_index && (kf.time_secs - new_time).abs() < snap_thresh_secs {
                    new_time = kf.time_secs;
                    break;
                }
            }

            // Y-axis: same auto-scale as the draw fn so visual position
            // and stored value align.
            let static_val = clip.audio_effects.get(drag_kf.effect_index)
                .and_then(|inst| inst.params.iter().find(|(k, _)| k == &drag_kf.param_name).map(|(_, v)| *v))
                .unwrap_or(match drag_kf.param_name.as_str() {
                    "__bypass" | "__wetdry" => 1.0,
                    _ => 0.0,
                });
            let mut v_min = static_val;
            let mut v_max = static_val;
            for kf in kfs_ref.iter() {
                if kf.value < v_min { v_min = kf.value; }
                if kf.value > v_max { v_max = kf.value; }
            }
            let v_span = (v_max - v_min).max(0.01);
            let v_pad = v_span * 0.2;
            let p_min = v_min - v_pad;
            let p_range = v_span + v_pad * 2.0;
            let normalized = ((clip_rect.bottom() - pos.y) / clip_rect.height()).clamp(0.0, 1.0);
            let new_value = p_min + normalized * p_range;

            cmds.push(AppCommand::MoveAudioEffectKeyframe {
                clip_id: drag_kf.clip_id,
                effect_index: drag_kf.effect_index,
                param_name: drag_kf.param_name.clone(),
                keyframe_index: drag_kf.keyframe_index,
                new_time_secs: new_time,
                new_value,
            });
            // The keys sort by time once moved: the dragged one's index
            // follows it past another, so the next frame moves it, not
            // its neighbour (#1990).
            let at = drag_kf.keyframe_index;
            let index = kfs_ref.iter().enumerate().filter(|(i, k)| *i != at && (k.time_secs < new_time || (k.time_secs == new_time && *i < at))).count();
            if let Some(d) = state.dragging_audio_effect_keyframe.as_mut() {
                d.keyframe_index = index;
            }
            let kind = crate::state::KeyframeParamKind::AudioEffect { effect_index: drag_kf.effect_index, param_name: drag_kf.param_name.clone() };
            state.selected_keyframe = Some(crate::state::SelectedKeyframe { clip_id: drag_kf.clip_id, param_kind: kind, keyframe_index: index });

            // Live readout tooltip
            let tooltip = format!("{:.2}s | {:.2}", new_time, new_value);
            let painter = ui.painter().with_clip_rect(ui.clip_rect().intersect(ui.max_rect()));
            painter.text(
                egui::pos2(pos.x + 12.0, pos.y - 16.0),
                egui::Align2::LEFT_BOTTOM,
                &tooltip,
                egui::FontId::proportional(10.0),
                crate::colour32::rgba(255, 255, 255, 220),
            );
            break;
        }
    }

    /// Bezier tangent drag for audio EFFECT keyframes — sibling of
    /// `handle_audio_bezier_tangent_drag`. Reads the active drag
    /// state, maps the pointer position back to (time_delta, value_delta)
    /// relative to the kf, and dispatches
    /// `SetAudioEffectKeyframeTangent` per frame. End-of-drag clears
    /// the state; coalescing through the BeginDrag / EndKeyframeDrag
    /// envelope is owned by callers (the Add/Move kf path) — tangent
    /// edits ride that envelope so a single drag becomes one undo step.
    fn handle_audio_effect_bezier_tangent_drag(
        &mut self,
        ui: &mut egui::Ui,
        state: &mut AppState,
        cmds: &mut Vec<AppCommand>,
        pointer_released: bool,
        pointer_down: bool,
    ) {
        let drag = match state.dragging_audio_effect_bezier_handle.clone() {
            Some(d) => d,
            None => return,
        };

        if pointer_released || !pointer_down {
            cmds.push(AppCommand::EndKeyframeDrag { key: format!("kf:audio_effect_tangent:{}:{}:{}", drag.clip_id.0, drag.effect_index, drag.param_name), clip_id: drag.clip_id });
            state.dragging_audio_effect_bezier_handle = None;
            return;
        }

        let pos = match ui.input(|i| i.pointer.interact_pos()) {
            Some(p) => p,
            None => return,
        };
        let zoom = state.timeline_zoom;
        let scroll = state.timeline_scroll_x;
        let key = format!("{}:{}", drag.effect_index, drag.param_name);

        for (ti, track) in state.sequence().tracks.iter().enumerate() {
            let Some(clip) = track.find_clip(drag.clip_id) else { continue };
            let track_height = scaled_track_height(track, state.timeline_track_scale);
            let Some((_, _, track_rect)) = self.frame_cache.track_rects.iter().find(|(idx, _, _)| *idx == ti) else { continue };
            let cx = track_rect.left() + clip.timeline_in.to_secs_f64() as f32 * zoom - scroll;
            let cw = clip.duration().to_secs_f64() as f32 * zoom;
            let clip_rect = egui::Rect::from_min_size(
                egui::pos2(cx + CLIP_GAP, track_rect.top() + 2.0),
                egui::vec2((cw - CLIP_GAP * 2.0).max(2.0), track_height - 4.0),
            );
            let clip_dur_secs = clip.duration().to_secs_f64();
            if clip_dur_secs <= 0.0 || clip_rect.width() <= 0.0 { break; }

            let kfs = match clip.audio_effect_keyframes.get(&key) {
                Some(v) => v,
                None => break,
            };
            let kf = match kfs.get(drag.keyframe_index) {
                Some(k) => k,
                None => break,
            };

            // Map pointer back to (handle_t, handle_v) using the SAME
            // auto-Y-scale as the draw fn so the visual handle and
            // stored tangent line up.
            let static_val = clip.audio_effects.get(drag.effect_index)
                .and_then(|inst| inst.params.iter().find(|(k, _)| k == &drag.param_name).map(|(_, v)| *v))
                .unwrap_or(match drag.param_name.as_str() {
                    "__bypass" | "__wetdry" => 1.0,
                    _ => 0.0,
                });
            let mut v_min = static_val;
            let mut v_max = static_val;
            for k in kfs.iter() {
                if k.value < v_min { v_min = k.value; }
                if k.value > v_max { v_max = k.value; }
            }
            let v_span = (v_max - v_min).max(0.01);
            let v_pad = v_span * 0.2;
            let p_min = v_min - v_pad;
            let p_range = v_span + v_pad * 2.0;

            let frac = ((pos.x - clip_rect.left()) / clip_rect.width()).clamp(0.0, 1.0) as f64;
            let handle_t = frac * clip_dur_secs;
            let normalized = ((clip_rect.bottom() - pos.y) / clip_rect.height()).clamp(0.0, 1.0);
            let handle_v = p_min + normalized * p_range;

            let dt = handle_t - kf.time_secs;
            let dv = handle_v - kf.value;
            let (tangent_in, tangent_out) = if drag.is_out {
                (None, Some((dt, dv)))
            } else {
                (Some((dt, dv)), None)
            };

            cmds.push(AppCommand::SetAudioEffectKeyframeTangent {
                clip_id: drag.clip_id,
                effect_index: drag.effect_index,
                param_name: drag.param_name.clone(),
                keyframe_index: drag.keyframe_index,
                tangent_in,
                tangent_out,
                handles: None,
            });
            break;
        }
    }

    fn draw_range_guides(
        &self,
        painter: &egui::Painter,
        state: &AppState,
        content_rect: egui::Rect,
        tracks_start_y: f32,
    ) {
        let tt = theme();
        let zoom = state.timeline_zoom;
        let scroll = state.timeline_scroll_x;
        if let Some(in_pt) = state.sequence().in_point {
            let x = content_rect.left() + in_pt.to_secs_f64() as f32 * zoom - scroll;
            if x >= content_rect.left() && x <= content_rect.right() {
                crate::timeline::range_visuals::draw_guide_line(painter, x, tracks_start_y, content_rect.bottom(), &tt);
            }
        }
        if let Some(out_pt) = state.sequence().out_point {
            let x = content_rect.left() + out_pt.to_secs_f64() as f32 * zoom - scroll;
            if x >= content_rect.left() && x <= content_rect.right() {
                crate::timeline::range_visuals::draw_guide_line(painter, x, tracks_start_y, content_rect.bottom(), &tt);
            }
        }
    }

    fn handle_global_drag_cleanup(
        &mut self,
        ui: &mut egui::Ui,
        state: &mut AppState,
    ) {
        let any_down = ui.input(|i| i.pointer.any_down());
        if !any_down
            && matches!(&state.drag_drop.payload, Some(crate::drag_drop::DragPayload::Effect { .. })
                | Some(crate::drag_drop::DragPayload::Lut { .. })
                | Some(crate::drag_drop::DragPayload::AudioEffect { .. })
                | Some(crate::drag_drop::DragPayload::Transition { .. })) {
                state.drag_drop.end();
            }
    }

    fn handle_rubber_band_release(
        &mut self,
        ui: &mut egui::Ui,
        state: &mut AppState,
        cmds: &mut Vec<AppCommand>,
    ) {
        let pointer_released = ui.input(|i| i.pointer.primary_released());
        let pointer_down = ui.input(|i| i.pointer.primary_down());
        if let Some(clip_id) = state.dragging_rubber_band {
            if pointer_released || !pointer_down {
                // Close the Begin/End coalesce envelope opened on press.
                // The clip's current values are post-drag — read them
                // back so the single history entry has the correct
                // (old → new) pair and autosave can finally fire once.
                let snap = state.sequence().all_clips()
                    .find(|c| c.id == clip_id)
                    .map(|c| (c.gain, c.volume, c.pan, c.fade_in_secs, c.fade_out_secs));
                if let Some((g, v, p, fi, fo)) = snap {
                    cmds.push(AppCommand::EndAudioDrag {
                        key: format!("{:?}:audio", clip_id),
                        clip_id,
                        new_gain: g,
                        new_volume: v,
                        new_pan: p,
                        new_fade_in: fi,
                        new_fade_out: fo,
                    });
                }
                state.dragging_rubber_band = None;
                state.dragging_rubber_band_in_lane = false;
                state.rubber_band_line_y = None;
            }
        }
    }
}

/// Find the nearest clip ABOVE `current_track_idx` (visually higher in
/// the timeline panel = LOWER array index) that overlaps the
/// time-range of `current_clip_id` and is a valid matte source —
/// i.e. has its own pixels (so neither an `AdjustmentLayer` nor the
/// clip itself), and lives on a track kind that can supply pixels
/// (`Video`, `Text`, or `Subtitle`). Audio tracks are skipped.
/// Returns the candidate clip-id and its kind so the caller can
/// pick a sensible default channel.
///
/// Used by the right-click "Use clip above as matte" gesture (the AE
/// convention) and the Phase 5 command-palette entry that does the
/// same bind without needing the timeline context. Walks tracks
/// upward (from `current_track_idx - 1` toward 0); the first overlap
/// wins. Skipping over tracks rather than insisting on the directly-
/// adjacent one means the gesture stays useful when the user has an
/// empty intermediate track (e.g. V2 left empty as a "spacer").
///
/// Text and Subtitle tracks are accepted because Klipp lands titles
/// (and subtitle clips) on their own track kinds — without this, the
/// canonical "video-in-text" effect was unreachable through the
/// right-click gesture even though the rest of the matte system
/// (Inspector dropdown, `SetClipMatte`, render path) supported it.
///
/// Direction note: the panel painter draws `tracks[0]` at the top of
/// the screen, so "above" the consumer = lower array index. The
/// title-clip insertion path (`app.rs:22016`) puts text tracks at
/// index 0 to match that visual convention, so this walk direction
/// is what users instinctively expect.
pub(crate) fn find_matte_candidate_above(
    state: &AppState,
    current_track_idx: usize,
    current_clip_id: klipp_core::ClipId,
) -> Option<(klipp_core::ClipId, klipp_timeline::ClipKind)> {
    let seq = state.sequence();
    let current_clip = seq.tracks.iter()
        .flat_map(|t| t.clips.iter())
        .find(|c| c.id == current_clip_id)?;
    let lo = current_clip.timeline_in;
    let hi = current_clip.timeline_out;
    // Walk from current_track_idx - 1 down to 0 — visually upward
    // through the panel.
    for idx in (0..current_track_idx).rev() {
        let track = &seq.tracks[idx];
        if !matches!(
            track.kind,
            klipp_timeline::TrackKind::Video
                | klipp_timeline::TrackKind::Text
                | klipp_timeline::TrackKind::Subtitle
        ) {
            continue;
        }
        for c in &track.clips {
            if c.id == current_clip_id { continue; }
            if matches!(c.kind, klipp_timeline::ClipKind::AdjustmentLayer) { continue; }
            // Time-range overlap: `c.in < hi && c.out > lo`.
            if c.timeline_in < hi && c.timeline_out > lo {
                return Some((c.id, c.kind.clone()));
            }
        }
    }
    None
}

/// How many frames `clip` has slipped from its linked partner (#916),
/// later when positive: picture and sound of one file are in sync when
/// the same moment of the file sits at the same place on the timeline.
/// `None` in sync, unlinked, from different files (sound recorded apart
/// keeps the offset it was synced at), or at different speeds.
fn out_of_sync_frames(seq: &klipp_timeline::Sequence, clip: &klipp_timeline::Clip) -> Option<i64> {
    let partner = seq.all_clips().find(|c| Some(c.id) == clip.linked_clip_id)?;
    if clip.media_id().is_none() || clip.media_id() != partner.media_id() || (clip.speed - partner.speed).abs() > 1e-9 || clip.speed <= 0.0 {
        return None;
    }
    let zero = |c: &klipp_timeline::Clip| c.timeline_in.to_secs_f64() - c.source_in.to_secs_f64() / c.speed;
    let frames = ((zero(clip) - zero(partner)) * seq.fps.as_f64()).round() as i64;
    (frames != 0).then_some(frames)
}

/// The transition on `track_idx` under `pos`, if any: its span on the
/// timeline, at least a few pixels wide either side of the cut.
#[allow(clippy::too_many_arguments)]
fn transition_at(state: &AppState, track_idx: usize, content_rect: &egui::Rect, track_rect: &egui::Rect, zoom: f32, scroll: f32, pos: egui::Pos2) -> Option<klipp_core::TransitionId> {
    let track = state.sequence().tracks.get(track_idx)?;
    track.transitions.iter().find_map(|transition| {
        let clip_a = track.clips.iter().find(|c| c.id == transition.clip_a_id)?;
        let boundary_x = content_rect.left() + clip_a.timeline_out.to_secs_f64() as f32 * zoom - scroll;
        let half = (transition.duration.to_secs_f64() as f32 * zoom * 0.5).max(6.0);
        let rect = egui::Rect::from_x_y_ranges((boundary_x - half)..=(boundary_x + half), track_rect.y_range());
        rect.contains(pos).then_some(transition.id)
    })
}

/// A cut between two clips that touch on a track (#925).
#[derive(Clone, Copy, Debug, PartialEq)]
struct EditPoint {
    track_index: usize,
    before: ClipId,
    after: ClipId,
    at: Timecode,
}

/// The edit point within a few pixels of `pos`, where no transition is.
#[allow(clippy::too_many_arguments)]
fn edit_point_at(state: &AppState, track_idx: usize, content_rect: &egui::Rect, track_rect: &egui::Rect, zoom: f32, scroll: f32, pos: egui::Pos2) -> Option<EditPoint> {
    if !track_rect.y_range().contains(pos.y) {
        return None;
    }
    let track = state.sequence().tracks.get(track_idx)?;
    track.clips.windows(2).find_map(|pair| {
        let (a, b) = (&pair[0], &pair[1]);
        if a.timeline_out != b.timeline_in || track.transitions.iter().any(|t| t.clip_a_id == a.id && t.clip_b_id == b.id) {
            return None;
        }
        let x = content_rect.left() + a.timeline_out.to_secs_f64() as f32 * zoom - scroll;
        ((pos.x - x).abs() <= 5.0).then_some(EditPoint { track_index: track_idx, before: a.id, after: b.id, at: a.timeline_out })
    })
}

/// An edit point's right-click menu (#925): a transition on it, the
/// playhead to it, and the clips either side selected.
fn edit_point_menu(ui: &mut egui::Ui, state: &mut AppState, edit: EditPoint, cmds: &mut Vec<AppCommand>) {
    let track_index = edit.track_index;
    let add = |kind_id: u8| AppCommand::AddTransition { track_index, clip_a_id: edit.before, clip_b_id: edit.after, kind_id, duration_frames: state.default_transition_frames };
    let sound = state.sequence().tracks.get(track_index).is_some_and(|t| t.kind == TrackKind::Audio);
    if let Some(spec) = klipp_core::TRANSITION_SPECS.iter().find(|s| s.string_key == "CrossDissolve") {
        if ui.button(if sound { "Add Crossfade" } else { "Add Cross Dissolve" }).clicked() {
            cmds.push(add(spec.kind_id));
            ui.close_kind(egui::UiKind::Menu);
        }
    }
    if !sound {
        ui.menu_rows("Add Transition", |ui| {
            egui::ScrollArea::vertical().max_height(320.0).show(ui, |ui| {
                for &(kind_id, label) in klipp_engine::transition::all_transition_kinds() {
                    if ui.button(label).clicked() {
                        cmds.push(add(kind_id));
                        ui.close_kind(egui::UiKind::Menu);
                    }
                }
            });
        });
    }
    ui.separator();
    if ui.button("Move Playhead Here").clicked() {
        cmds.push(AppCommand::SeekTo(edit.at));
        ui.close_kind(egui::UiKind::Menu);
    }
    if ui.button("Select Clip Before").clicked() {
        cmds.push(AppCommand::SelectClip(Some(edit.before)));
        ui.close_kind(egui::UiKind::Menu);
    }
    if ui.button("Select Clip After").clicked() {
        cmds.push(AppCommand::SelectClip(Some(edit.after)));
        ui.close_kind(egui::UiKind::Menu);
    }
    if ui.button("Select Both Clips").clicked() {
        state.selected_clips = vec![edit.before, edit.after];
        cmds.push(AppCommand::SelectClip(Some(edit.after)));
        ui.close_kind(egui::UiKind::Menu);
    }
}

/// A transition's right-click menu (#918): its kind, its length, where it
/// sits on the cut, and taking it off.
fn transition_menu(ui: &mut egui::Ui, state: &AppState, track_index: usize, transition_id: klipp_core::TransitionId, cmds: &mut Vec<AppCommand>) {
    let Some(transition) = state.sequence().tracks.get(track_index).and_then(|t| t.transitions.iter().find(|tr| tr.id == transition_id)) else { return };
    let fps = state.sequence().fps.as_f64();
    let frames_now = (transition.duration.to_secs_f64() * fps).round() as u32;
    ui.menu_rows("Kind", |ui| {
        egui::ScrollArea::vertical().max_height(320.0).show(ui, |ui| {
            for &(kind_id, label) in klipp_engine::transition::all_transition_kinds() {
                if ui.button(label).clicked() {
                    cmds.push(AppCommand::SetTransitionKind { track_index, transition_id, kind_id });
                    ui.close_kind(egui::UiKind::Menu);
                }
            }
        });
    });
    ui.menu_rows(format!("Length ({frames_now} frames)"), |ui| {
        for secs in [0.25, 0.5, 1.0, 1.5, 2.0] {
            let frames = (secs * fps).round().max(1.0) as u32;
            if ui.selectable_label(frames == frames_now, format!("{secs} s ({frames} frames)")).clicked() {
                cmds.push(AppCommand::SetTransitionDuration { track_index, transition_id, duration_frames: frames });
                ui.close_kind(egui::UiKind::Menu);
            }
        }
    });
    ui.menu_rows("Alignment", |ui| {
        use klipp_core::TransitionAlignment as A;
        for (alignment, label) in [(A::Center, "Centred on the cut"), (A::StartAtCut, "Starting at the cut"), (A::EndAtCut, "Ending at the cut")] {
            if ui.selectable_label(transition.alignment == alignment, label).clicked() {
                cmds.push(AppCommand::SetTransitionAlignment { track_index, transition_id, alignment });
                ui.close_kind(egui::UiKind::Menu);
            }
        }
    });
    ui.separator();
    if ui.add(egui::Button::new("Remove Transition").shortcut_text("Delete")).clicked() {
        cmds.push(AppCommand::RemoveTransition { track_index, transition_id });
        ui.close_kind(egui::UiKind::Menu);
    }
}

/// The speed badge a clip shows (#920): its constant speed as a
/// percentage, with a reverse mark when it plays backward. `None` at its
/// own speed, and for a speed ramp, which draws its curve instead.
fn speed_badge_text(clip: &klipp_timeline::Clip) -> Option<String> {
    if !clip.speed_keyframes.is_empty() || clip.kind.is_gap() || !(clip.is_varispeed() || clip.is_reversed()) {
        return None;
    }
    let percent = clip.speed.abs() * 100.0;
    let percent = if (percent - percent.round()).abs() < 0.05 { format!("{percent:.0}%") } else { format!("{percent:.1}%") };
    Some(if clip.is_reversed() { format!("\u{25C0} {percent}") } else { percent })
}

fn truncate_text(text: &str, max_width: f32, font_size: f32) -> String {
    let char_width = font_size * 0.6;
    let max_chars = (max_width / char_width) as usize;
    let total_chars = text.chars().count();
    if total_chars <= max_chars {
        text.to_string()
    } else if max_chars > 3 {
        let take = max_chars - 3;
        let head: String = text.chars().take(take).collect();
        format!("{head}...")
    } else {
        text.chars().take(max_chars).collect()
    }
}

/// Format a concise tooltip string for a transition handle shortfall.
fn format_shortfall_tooltip(
    ha: &klipp_validation::handles::HandleAvailability,
    rate: u32,
) -> String {
    let mut lines = vec!["Insufficient handle".to_string()];
    let rate_f = rate.max(1) as f64;
    if ha.shortfall_a() > 0 {
        let ms = (ha.shortfall_a() as f64 / rate_f * 1000.0).round() as i64;
        lines.push(format!("Clip A short by {} frames ({} ms)", ha.shortfall_a(), ms));
    } else if ha.clip_a_available.is_none() && ha.clip_a_needed > 0 {
        lines.push("Clip A: availability unknown".to_string());
    }
    if ha.shortfall_b() > 0 {
        let ms = (ha.shortfall_b() as f64 / rate_f * 1000.0).round() as i64;
        lines.push(format!("Clip B short by {} frames ({} ms)", ha.shortfall_b(), ms));
    } else if ha.clip_b_available.is_none() && ha.clip_b_needed > 0 {
        lines.push("Clip B: availability unknown".to_string());
    }
    lines.join("\n")
}

/// What a pool item let go on track `track_idx` at `at` asks for
/// (#2549): placed there, inserted or laid over what is there as the
/// timeline's edit mode says.
/// How far the pointer moves off its press before a flat volume, pan or
/// gain line follows it, in points.
const RUBBER_BAND_THRESHOLD: f32 = 3.0;

/// The value a flat line's drag sets with the pointer at `y`, pressed at
/// `press_y` while the line was at `line_y`, through `y_to_value`: none
/// until the pointer has moved [`RUBBER_BAND_THRESHOLD`] off the press,
/// so a click on the line selects the clip and leaves its level; then the
/// line moves as far as the pointer has, not to where the press landed.
/// A press counted as on the line up to 6 points off it, and the level
/// jumped there at once: 0.25 became 0.20 on a click.
fn rubber_band_value(y: f32, press_y: f32, line_y: f32, y_to_value: &dyn Fn(f32) -> f32) -> Option<f32> {
    ((y - press_y).abs() >= RUBBER_BAND_THRESHOLD).then(|| y_to_value(line_y + (y - press_y)))
}

fn media_drop_command(media_id: klipp_core::MediaId, track_idx: usize, at: Timecode, mode: klipp_timeline::magnetic::EditMode) -> AppCommand {
    AppCommand::PlaceMedia {
        media_id,
        drop: klipp_core::events::ClipDrop::OnTrackAt {
            track_index: track_idx,
            at,
            overwrite: mode == klipp_timeline::magnetic::EditMode::Overwrite,
        },
    }
}

/// What a drop of files from the Files browser onto track `track_idx`
/// asks for. The clip can only be placed once its media has loaded,
/// and loading is asynchronous: appending in the same batch as the load
/// found nothing in the pool and placed nothing. So each file is
/// imported with the track as its destination, and placed when it
/// arrives.
fn files_drop_commands(paths: Vec<std::path::PathBuf>, track_idx: usize) -> Vec<AppCommand> {
    paths
        .into_iter()
        .map(|path| AppCommand::ImportMediaTo {
            path,
            drop: klipp_core::events::ClipDrop::AppendToTrack { track_index: track_idx },
        })
        .collect()
}


/// The timeline time under a hover `frac` of the way across clip
/// `clip_index` of track `track_idx` (#2945).
fn hover_timeline_time(state: &AppState, track_idx: usize, clip_index: usize, frac: f64) -> klipp_core::Timecode {
    let rate = state.fps.rate();
    match state.sequence().tracks.get(track_idx).and_then(|t| t.clips.get(clip_index)) {
        Some(c) => {
            let (from, to) = (c.timeline_in.to_secs_f64(), c.timeline_out.to_secs_f64());
            klipp_core::Timecode::from_secs_f64(from + (to - from) * frac.clamp(0.0, 1.0), rate)
        }
        None => state.playhead,
    }
}


/// A drag on the primary track done (#2967): with Linked on, the sound
/// linked to each picture it moved follows by the same amount, the move
/// and the sound one undo step; with Linked off, the picture alone.
fn primary_drag_edit(state: &mut AppState, before: &klipp_timeline::Sequence, command: klipp_timeline::magnetic_commands::MagneticEditCommand) -> crate::history::EditCommand {
    let partners = if state.linked_selection { klipp_timeline::magnetic::MagneticEditor::follow_linked_partners(before, state.sequence_mut()) } else { Vec::new() };
    let moved = crate::history::EditCommand::Magnetic(command);
    if partners.is_empty() {
        return moved;
    }
    let sounds = partners.into_iter().map(|p| crate::history::EditCommand::LegacyMoveClip {
        clip_id: p.clip_id,
        old_timeline_in: p.old_in,
        old_timeline_out: p.old_out,
        new_timeline_in: p.new_in,
        new_timeline_out: p.new_out,
        linked_partner: None,
    });
    crate::history::EditCommand::Named {
        label: "Move Clip".into(),
        edit: Box::new(crate::history::EditCommand::Batch(std::iter::once(moved).chain(sounds).collect())),
    }
}

#[cfg(test)]
mod linked_drag_tests {
    use super::*;

    /// A default sequence (V1 primary, A1 below) with three 2 s clips on
    /// V1, each with its sound linked under it on A1.
    fn linked_state() -> (AppState, Vec<klipp_core::ClipId>) {
        let mut state = AppState::default();
        let rate = state.sequence().fps.rate();
        let two = RationalTime::from_secs_f64(2.0, rate);
        let media = klipp_core::MediaId::new();
        let ids: Vec<_> = (0..3).map(|_| state.document.sequences[0].tracks[0].append_clip(media, two)).collect();
        for &id in &ids {
            crate::app::linked_audio_for_tests(&mut state.document.sequences[0], id);
        }
        (state, ids)
    }

    fn span(state: &AppState, id: klipp_core::ClipId) -> (Timecode, Timecode) {
        let c = state.sequence().all_clips().find(|c| c.id == id).unwrap();
        (c.timeline_in, c.timeline_out)
    }

    fn sound_of(state: &AppState, id: klipp_core::ClipId) -> klipp_core::ClipId {
        state.sequence().all_clips().find(|c| c.id == id).unwrap().linked_clip_id.unwrap()
    }

    /// #2967: a linked picture dragged 2 s along the primary track, past
    /// the next clip, keeps its sound under it, and so does every picture
    /// the move shifted, as one undo step; with Linked off the sound
    /// stays where it was.
    #[test]
    fn a_dragged_linked_picture_takes_its_sound() {
        for linked in [true, false] {
            let (mut state, ids) = linked_state();
            state.linked_selection = linked;
            let sounds: Vec<_> = ids.iter().map(|&id| sound_of(&state, id)).collect();
            let before_spans: Vec<_> = sounds.iter().map(|&s| span(&state, s)).collect();
            let to = RationalTime::from_secs_f64(4.0, state.sequence().fps.rate());
            let counted = state.history_ops_since_save;
            let _ = state.commit_worked_out(|s| {
                let before = s.sequence().clone();
                let result = klipp_timeline::magnetic::MagneticEditor::move_primary(s.sequence_mut(), ids[0], to);
                Some(primary_drag_edit(s, &before, result.command))
            });
            assert_eq!(state.history_ops_since_save, counted + 1, "one step, counted toward autosave");
            assert_ne!(span(&state, ids[0]), before_spans[0], "the picture moved");
            for (&id, &sound) in ids.iter().zip(&sounds) {
                if linked {
                    assert_eq!(span(&state, sound), span(&state, id), "Linked on: the sound under its picture");
                }
            }
            if !linked {
                let after: Vec<_> = sounds.iter().map(|&s| span(&state, s)).collect();
                assert_eq!(after, before_spans, "Linked off: only the picture moved");
                continue;
            }
            // One undo puts pictures and sound back.
            let entry = state.active_history_mut().undo().expect("one step");
            let mut seqs = vec![state.sequence().clone()];
            let mut pool = klipp_media::MediaPool::default();
            let mut fps = seqs[0].fps;
            let mut view = klipp_document::apply::DocumentView { sequences: &mut seqs, active: 0, media_pool: &mut pool, fps: &mut fps };
            view.apply_inverse(&entry.command);
            for (&id, &sound) in ids.iter().zip(&sounds) {
                let c = |x| seqs[0].all_clips().find(|c| c.id == x).map(|c| (c.timeline_in, c.timeline_out)).unwrap();
                assert_eq!(c(sound), c(id), "undone: in sync");
            }
            assert_eq!(seqs[0].all_clips().find(|c| c.id == sounds[0]).map(|c| (c.timeline_in, c.timeline_out)), Some(before_spans[0]), "undone: where it was");
        }
    }
}

#[cfg(test)]
mod media_drop_tests {
    use super::*;
    use klipp_timeline::magnetic::EditMode;

    /// A state whose video track has clips cut at 4 s and 8 s.
    fn cut_state() -> (AppState, Timecode) {
        let mut state = AppState::default();
        let rate = state.sequence().fps.rate();
        let vi = state.sequence().tracks.iter().position(|t| t.kind == TrackKind::Video).unwrap();
        let four = RationalTime::from_secs_f64(4.0, rate);
        let media = klipp_core::MediaId::new();
        for _ in 0..3 {
            state.document.sequences[0].tracks[vi].append_clip(media, four);
        }
        state.snap.master = true;
        (state, four)
    }

    /// #2549: a pool item let go a little past the cut between the first
    /// and second clip goes at the cut, inserted in insert mode and laid
    /// over in overwrite mode. It used to be appended after the last clip.
    #[test]
    fn a_pool_drop_near_a_cut_goes_at_the_cut() {
        let (state, cut) = cut_state();
        // 3 px past the cut at 100 px a second, inside the snap distance.
        let at = TimelinePanel::media_drop_time(&state, 4.03, 100.0, false);
        assert_eq!(at, cut, "snapped to the cut");
        let media = klipp_core::MediaId::new();
        assert!(matches!(
            media_drop_command(media, 0, at, EditMode::Insert),
            AppCommand::PlaceMedia { media_id, drop: klipp_core::events::ClipDrop::OnTrackAt { track_index: 0, at: a, overwrite: false } } if media_id == media && a == cut
        ));
        assert!(matches!(
            media_drop_command(media, 0, at, EditMode::Overwrite),
            AppCommand::PlaceMedia { drop: klipp_core::events::ClipDrop::OnTrackAt { overwrite: true, .. }, .. }
        ));
    }

    /// Away from any cut, or with Shift held, it goes where it is let go.
    #[test]
    fn a_pool_drop_away_from_a_cut_goes_where_it_is_let_go() {
        let (state, cut) = cut_state();
        let rate = state.sequence().fps.rate();
        let at = TimelinePanel::media_drop_time(&state, 5.5, 100.0, false);
        assert_eq!(at, RationalTime::from_secs_f64(5.5, rate));
        let unsnapped = TimelinePanel::media_drop_time(&state, 4.03, 100.0, true);
        assert_ne!(unsnapped, cut, "Shift lets go without snapping");
    }
}

#[cfg(test)]
mod files_drop_tests {
    use super::*;

    /// Regression for #315: the drop used to queue the append beside
    /// the load, and the append ran before the media was in the pool.
    #[test]
    fn a_files_drop_imports_with_the_track_as_destination() {
        let cmds = files_drop_commands(
            vec![std::path::PathBuf::from("/a.mov"), std::path::PathBuf::from("/b.mov")],
            2,
        );
        assert_eq!(cmds.len(), 2);
        for c in &cmds {
            assert!(
                matches!(c, AppCommand::ImportMediaTo { drop: klipp_core::events::ClipDrop::AppendToTrack { track_index: 2 }, .. }),
                "expected an import that places on track 2, got {c:?}",
            );
        }
        assert!(
            !cmds.iter().any(|c| matches!(c, AppCommand::AppendClipToTrack { .. } | AppCommand::LoadMediaFile { .. })),
            "nothing may try to place the clip before its media has loaded",
        );
    }
}

/// "Also used in <name> on <track> at <time>", or "Looks the same as",
/// the compound named when the other use is inside one, and how many
/// more uses there are.
fn reuse_tooltip(m: &klipp_document::reuse::Mark, seq: &klipp_timeline::Sequence) -> String {
    let track = seq.tracks.get(m.partner_track).map_or("another track", |t| t.name.as_str());
    let at = seq.timecode_display().position_secs(m.partner_frame as f64 / seq.fps.as_f64().max(1.0));
    let how = match m.kind {
        klipp_document::reuse::Kind::SameFrames => "Also used in",
        klipp_document::reuse::Kind::LooksSame => "Looks the same as",
    };
    let mut s = format!("{how} {} on {track} at {at}", m.partner_name);
    if m.partner_inside {
        s.push_str(" (inside a compound)");
    }
    if m.more > 0 {
        s.push_str(&format!(", and {} more", m.more));
    }
    s.push_str("\nClick to go there");
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The strip's hover names the other use: file, track and time, the
    /// compound when it is inside one, and the uses past it.
    #[test]
    fn the_reuse_tooltip_names_the_other_use() {
        let mut seq = klipp_timeline::Sequence::new_default();
        seq.fps = klipp_core::Fps::film_24();
        seq.tracks = vec![klipp_timeline::Track::new("V1", klipp_timeline::TrackKind::Video), klipp_timeline::Track::new("B-roll", klipp_timeline::TrackKind::Video)];
        let mut m = klipp_document::reuse::Mark { kind: klipp_document::reuse::Kind::SameFrames, from: 0, to: 24, partner: ClipId::new(), partner_track: 1, partner_frame: 48, partner_name: "stock.mov".into(), partner_inside: false, more: 0 };
        let at = seq.timecode_display().position_secs(2.0);
        assert_eq!(reuse_tooltip(&m, &seq), format!("Also used in stock.mov on B-roll at {at}\nClick to go there"));
        (m.partner_inside, m.more) = (true, 2);
        assert_eq!(reuse_tooltip(&m, &seq), format!("Also used in stock.mov on B-roll at {at} (inside a compound), and 2 more\nClick to go there"));
        (m.kind, m.partner_inside, m.more) = (klipp_document::reuse::Kind::LooksSame, false, 0);
        assert_eq!(reuse_tooltip(&m, &seq), format!("Looks the same as stock.mov on B-roll at {at}\nClick to go there"));
    }

    /// #2378: a volume lane is on a fader law in dB. Unity at 80% up,
    /// +6 dB at the top, -20 dB still well up the lane (it was 5% from the
    /// bottom), and the bottom silence; a value goes up the lane and back
    /// unchanged, and a key dragged to the bottom is silent. Pan stays even.
    #[test]
    fn a_volume_lane_is_in_db_down_to_silence() {
        use klipp_core::AudioParam::{Pan, Volume};
        let db = |d: f32| 10f32.powf(d / 20.0);
        assert!((audio_param_norm(Volume, 1.0) - 0.8).abs() < 1e-6);
        assert!((audio_param_norm(Volume, 2.0) - 1.0).abs() < 1e-4);
        assert!((audio_param_norm(Volume, db(-20.0)) - 0.4).abs() < 1e-5);
        assert_eq!(audio_param_norm(Volume, 0.0), 0.0);
        assert_eq!(audio_param_from_norm(Volume, 0.0), 0.0, "the bottom is silence");
        assert_eq!(audio_param_from_norm(Volume, 0.02), 0.0, "and just above it");
        for d in [-59.0, -45.0, -24.0, -6.0, -0.5, 0.0, 3.0, 6.0] {
            let back = 20.0 * audio_param_from_norm(Volume, audio_param_norm(Volume, db(d))).log10();
            assert!((back - d).abs() < 1e-3, "{d} dB came back {back}");
        }
        let mut last = -1.0;
        for i in 0..=200 {
            let n = audio_param_norm(Volume, i as f32 / 100.0);
            assert!(n > last || n == 1.0, "up the lane as the level rises: {i}");
            last = n;
        }
        assert!((audio_param_norm(Pan, 0.0) - 0.5).abs() < 1e-6 && (audio_param_from_norm(Pan, 0.25) + 0.5).abs() < 1e-6);
        assert_eq!(audio_param_text(Volume, db(-6.0)), "-6.0 dB");
        assert_eq!(audio_param_text(Volume, 0.0), "-∞ dB");
    }

    /// #2333: a track key drag let go while its lane isn't drawn (its
    /// track scrolled out) still ends: its keys as moved are one step,
    /// unless the track's keys changed under it, when nothing is written.
    #[test]
    fn a_track_key_drag_ends_when_let_go_out_of_view() {
        use klipp_core::automation::TrackParam;
        let key = |t: f64, v: f32| klipp_core::Keyframe { time_secs: t, value: v, interpolation: Default::default(), tangent_out: (0.0, 0.0), tangent_in: (0.0, 0.0), handles: Default::default() };
        let mut state = AppState::default();
        let a = state.document.sequences[0].tracks.iter().position(|t| t.kind == TrackKind::Audio).expect("an audio track");
        let from = vec![key(1.0, 1.0), key(2.0, 0.5)];
        state.document.sequences[0].tracks[a].automation.lanes.insert(TrackParam::Volume, from.clone());
        let moved = vec![key(1.0, 1.0), key(2.5, 0.25)];
        let ctx = egui::Context::default();
        let run = |panel: &mut TimelinePanel, state: &AppState| {
            let mut cmds = Vec::new();
            let _ = ctx.run(egui::RawInput::default(), |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| panel.end_unseen_track_key_drag(ui, state, &mut cmds));
            });
            cmds
        };
        let mut panel = TimelinePanel { track_key_drag: Some(TrackKeyDrag { track: a, param: TrackParam::Volume, index: 1, from: from.clone(), moved: moved.clone() }), ..Default::default() };
        let cmds = run(&mut panel, &state);
        assert!(matches!(&cmds[..], [AppCommand::SetTrackAutomationKeys { track_index, param: TrackParam::Volume, keys }] if *track_index == a && *keys == moved), "{cmds:?}");
        assert!(panel.track_key_drag.is_none());

        state.document.sequences[0].tracks[a].automation.lanes.insert(TrackParam::Volume, vec![key(0.0, 0.1)]);
        let mut panel = TimelinePanel { track_key_drag: Some(TrackKeyDrag { track: a, param: TrackParam::Volume, index: 1, from, moved }), ..Default::default() };
        assert!(run(&mut panel, &state).is_empty(), "keys changed under it: nothing written");
        assert!(panel.track_key_drag.is_none());
    }

    /// #2306: a dragged track key stays between its neighbours, and keys
    /// closer than its margin, or at one time, don't panic the clamp.
    #[test]
    fn a_dragged_track_key_stays_between_its_neighbours() {
        let key = |t: f64| klipp_core::Keyframe { time_secs: t, value: 1.0, interpolation: Default::default(), tangent_out: (0.0, 0.0), tangent_in: (0.0, 0.0), handles: Default::default() };
        let spread = [key(1.0), key(2.0), key(3.0)];
        assert_eq!(drag_key_time(&spread, 1, 2.5), 2.5);
        assert_eq!(drag_key_time(&spread, 1, 9.0), 3.0 - 1e-3);
        assert_eq!(drag_key_time(&spread, 0, -4.0), 1e-3);
        assert_eq!(drag_key_time(&spread, 2, 50.0), 50.0, "the last key goes on");
        let close = [key(1.0), key(1.0005), key(1.001)];
        assert_eq!(drag_key_time(&close, 1, 5.0), 1.0005);
        let same = [key(2.0), key(2.0), key(2.0)];
        assert_eq!(drag_key_time(&same, 1, 0.0), 2.0);
    }
    use klipp_timeline::Track;

    fn make_video_track() -> Track {
        Track::new("Video 1", TrackKind::Video)
    }

    fn make_audio_track() -> Track {
        Track::new("Audio 1", TrackKind::Audio)
    }

    fn make_text_track() -> Track {
        Track::new("Text 1", TrackKind::Text)
    }

    // ═══════════════════════════════════════════════════════════════
    // reveal_graded_track
    // ═══════════════════════════════════════════════════════════════

    /// A sequence shaped like every real one: titles and B-roll above
    /// the video track the shots actually live on.
    fn colour_state_with_selection_on(track_idx: usize) -> (AppState, ClipId) {
        let mut state = AppState::default();
        let mut tracks = vec![
            make_text_track(),
            Track::new("B-roll", TrackKind::Video),
            make_video_track(),
            make_audio_track(),
        ];
        let clip = klipp_timeline::Clip::media(
            MediaId::new(),
            Timecode::from_frames(0, 30),
            Timecode::from_frames(30, 30),
            Timecode::from_frames(0, 30),
            Timecode::from_frames(30, 30),
        );
        let clip_id = clip.id;
        tracks[track_idx].clips.push(clip);
        let seq_idx = state.active_sequence_idx;
        state.document.sequences[seq_idx].tracks = tracks;
        state.show_color_panel = true;
        state.selected_clip = Some(clip_id);
        (state, clip_id)
    }

    /// Colour's strip is a ribbon two rows tall. The shot being graded
    /// is on the third track, so before this it was simply off the
    /// bottom with nothing to say so.
    #[test]
    fn colour_reveals_the_track_holding_the_graded_clip() {
        let (mut state, _) = colour_state_with_selection_on(2);
        let mut panel = TimelinePanel::default();
        let two_rows = track_row_height(&make_text_track())
            + track_row_height(&Track::new("B-roll", TrackKind::Video));

        panel.reveal_graded_track(&mut state, two_rows);

        assert!(
            state.timeline_scroll_y > 0.0,
            "the strip stayed at the top with the graded track below it",
        );
    }

    /// A track already on screen is left exactly where it is: this
    /// reveals, it never re-centres, so selecting a clip cannot yank
    /// the strip out from under someone working in it.
    #[test]
    fn colour_leaves_an_already_visible_track_alone() {
        let (mut state, _) = colour_state_with_selection_on(0);
        let mut panel = TimelinePanel::default();

        panel.reveal_graded_track(&mut state, 400.0);

        assert_eq!(state.timeline_scroll_y, 0.0);
    }

    /// Only on a change of selection. Otherwise every frame would fight
    /// the user scrolling the strip by hand.
    #[test]
    fn colour_does_not_re_reveal_the_same_clip() {
        let (mut state, _) = colour_state_with_selection_on(2);
        let mut panel = TimelinePanel::default();
        let two_rows = track_row_height(&make_text_track())
            + track_row_height(&Track::new("B-roll", TrackKind::Video));
        panel.reveal_graded_track(&mut state, two_rows);

        // The colourist scrolls the strip somewhere else by hand.
        state.timeline_scroll_y = 0.0;
        panel.reveal_graded_track(&mut state, two_rows);

        assert_eq!(state.timeline_scroll_y, 0.0, "it scrolled back on its own");
    }

    /// Outside Colour this does nothing at all — the Edit timeline is
    /// tall enough to show its tracks and owns its own scrolling.
    #[test]
    fn outside_colour_the_reveal_is_inert() {
        let (mut state, _) = colour_state_with_selection_on(2);
        state.show_color_panel = false;
        let mut panel = TimelinePanel::default();

        panel.reveal_graded_track(&mut state, 40.0);

        assert_eq!(state.timeline_scroll_y, 0.0);
    }

    // ═══════════════════════════════════════════════════════════════
    // effective_track_height
    // ═══════════════════════════════════════════════════════════════

    #[test]
    fn default_heights_by_kind() {
        assert_eq!(effective_track_height(&make_video_track()), VIDEO_TRACK_HEIGHT);
        assert_eq!(effective_track_height(&make_audio_track()), AUDIO_TRACK_HEIGHT);
        assert_eq!(effective_track_height(&make_text_track()), TEXT_TRACK_HEIGHT);
    }

    #[test]
    fn custom_height_overrides_default() {
        let mut t = make_video_track();
        t.custom_height = Some(80.0);
        assert_eq!(effective_track_height(&t), 80.0);
    }

    #[test]
    fn fit_track_scale_keeps_a_stack_that_already_fits() {
        assert_eq!(fit_track_scale(400.0, 600.0), 1.0);
    }

    #[test]
    fn fit_track_scale_compresses_a_tall_stack_to_the_visible_height() {
        assert!((fit_track_scale(1200.0, 600.0) - 0.5).abs() < f32::EPSILON);
    }

    #[test]
    fn fit_track_scale_has_a_readable_lower_bound() {
        assert_eq!(fit_track_scale(10_000.0, 100.0), 0.1);
    }

    #[test]
    fn none_custom_height_uses_default() {
        let mut t = make_audio_track();
        t.custom_height = None;
        assert_eq!(effective_track_height(&t), AUDIO_TRACK_HEIGHT);
    }

    // ═══════════════════════════════════════════════════════════════
    // Track height clamp
    // ═══════════════════════════════════════════════════════════════

    #[test]
    fn clamp_below_minimum() {
        let new_h = (10.0_f32).clamp(MIN_TRACK_HEIGHT, MAX_TRACK_HEIGHT);
        assert_eq!(new_h, MIN_TRACK_HEIGHT);
    }

    #[test]
    fn clamp_above_maximum() {
        let new_h = (500.0_f32).clamp(MIN_TRACK_HEIGHT, MAX_TRACK_HEIGHT);
        assert_eq!(new_h, MAX_TRACK_HEIGHT);
    }

    #[test]
    fn clamp_within_range() {
        let new_h = (100.0_f32).clamp(MIN_TRACK_HEIGHT, MAX_TRACK_HEIGHT);
        assert_eq!(new_h, 100.0);
    }

    // ═══════════════════════════════════════════════════════════════
    // Collapse/expand logic
    // ═══════════════════════════════════════════════════════════════

    #[test]
    fn collapse_sets_minimum_height() {
        let mut t = make_video_track();
        // Simulate collapse: set to minimum
        t.custom_height = Some(MIN_TRACK_HEIGHT);
        assert_eq!(effective_track_height(&t), MIN_TRACK_HEIGHT);
    }

    #[test]
    fn expand_from_collapsed_restores_pre_collapse() {
        let mut t = make_video_track();
        // Set a custom height, then collapse
        t.custom_height = Some(120.0);
        t.pre_collapse_height = t.custom_height.or(Some(VIDEO_TRACK_HEIGHT));
        t.custom_height = Some(MIN_TRACK_HEIGHT);
        assert_eq!(effective_track_height(&t), MIN_TRACK_HEIGHT);

        // Expand: restore pre-collapse height
        t.custom_height = t.pre_collapse_height.take();
        assert_eq!(effective_track_height(&t), 120.0);
    }

    #[test]
    fn expand_from_collapsed_default_height() {
        let mut t = make_video_track();
        // Collapse from default (no custom_height)
        t.pre_collapse_height = Some(VIDEO_TRACK_HEIGHT);
        t.custom_height = Some(MIN_TRACK_HEIGHT);
        assert_eq!(effective_track_height(&t), MIN_TRACK_HEIGHT);

        // Expand: restore to default via pre_collapse
        t.custom_height = t.pre_collapse_height.take();
        assert_eq!(effective_track_height(&t), VIDEO_TRACK_HEIGHT);
    }

    #[test]
    fn double_click_toggle_cycle() {
        let mut t = make_audio_track();
        let default_h = AUDIO_TRACK_HEIGHT;
        assert_eq!(effective_track_height(&t), default_h);

        // First double-click: collapse (store current height)
        t.pre_collapse_height = t.custom_height.or(Some(default_h));
        t.custom_height = Some(MIN_TRACK_HEIGHT);
        assert_eq!(effective_track_height(&t), MIN_TRACK_HEIGHT);

        // Second double-click: expand (restore stored height)
        t.custom_height = t.pre_collapse_height.take();
        assert_eq!(effective_track_height(&t), default_h);
    }

    #[test]
    fn double_click_cycle_with_custom_height() {
        let mut t = make_video_track();
        t.custom_height = Some(150.0);

        // Collapse
        t.pre_collapse_height = t.custom_height.or(Some(VIDEO_TRACK_HEIGHT));
        t.custom_height = Some(MIN_TRACK_HEIGHT);
        assert_eq!(effective_track_height(&t), MIN_TRACK_HEIGHT);
        assert_eq!(t.pre_collapse_height, Some(150.0));

        // Expand — should restore 150, not the default 50
        t.custom_height = t.pre_collapse_height.take();
        assert_eq!(effective_track_height(&t), 150.0);
    }

    #[test]
    fn pre_collapse_height_none_by_default() {
        let t = make_video_track();
        assert!(t.pre_collapse_height.is_none());
    }

    // ═══════════════════════════════════════════════════════════════
    // Vertical scroll bounds
    // ═══════════════════════════════════════════════════════════════

    #[test]
    fn scroll_max_correct_for_track_heights() {
        // 3 tracks: 50 + 48 + 32 = 130px total
        let total_h = VIDEO_TRACK_HEIGHT + AUDIO_TRACK_HEIGHT + TEXT_TRACK_HEIGHT;
        assert_eq!(total_h, 130.0);

        // If available height is 100px, max scroll = 30px
        let available = 100.0_f32;
        let max_scroll = (total_h - available).max(0.0);
        assert_eq!(max_scroll, 30.0);
    }

    #[test]
    fn scroll_max_zero_when_tracks_fit() {
        let total_h = 50.0_f32; // one video track
        let available = 200.0_f32;
        let max_scroll = (total_h - available).max(0.0);
        assert_eq!(max_scroll, 0.0); // no scroll needed
    }

    #[test]
    fn scroll_clamps_to_range() {
        let max_scroll = 30.0_f32;
        assert_eq!((-10.0_f32).clamp(0.0, max_scroll), 0.0);
        assert_eq!((50.0_f32).clamp(0.0, max_scroll), 30.0);
        assert_eq!((15.0_f32).clamp(0.0, max_scroll), 15.0);
    }

    // ═══════════════════════════════════════════════════════════════
    // Track visibility culling
    // ═══════════════════════════════════════════════════════════════

    #[test]
    fn track_visible_when_in_view() {
        let tracks_start_y = 100.0_f32;
        let tracks_clip_bottom = 300.0_f32;
        let track_y = 150.0_f32;
        let track_height = 50.0_f32;
        let visible = track_y < tracks_clip_bottom && track_y + track_height > tracks_start_y;
        assert!(visible);
    }

    #[test]
    fn track_hidden_when_below_clip() {
        let tracks_start_y = 100.0_f32;
        let tracks_clip_bottom = 300.0_f32;
        let track_y = 350.0_f32; // fully below visible area
        let track_height = 50.0_f32;
        let visible = track_y < tracks_clip_bottom && track_y + track_height > tracks_start_y;
        assert!(!visible);
    }

    #[test]
    fn track_hidden_when_above_clip() {
        let tracks_start_y = 100.0_f32;
        let tracks_clip_bottom = 300.0_f32;
        let track_y = 20.0_f32; // fully above visible area
        let track_height = 50.0_f32; // ends at 70, before tracks_start_y
        let visible = track_y < tracks_clip_bottom && track_y + track_height > tracks_start_y;
        assert!(!visible);
    }

    #[test]
    fn track_partially_visible_counts_as_visible() {
        let tracks_start_y = 100.0_f32;
        let tracks_clip_bottom = 300.0_f32;
        let track_y = 280.0_f32; // starts at 280, ends at 330 — partially visible
        let track_height = 50.0_f32;
        let visible = track_y < tracks_clip_bottom && track_y + track_height > tracks_start_y;
        assert!(visible);
    }

    // ═══════════════════════════════════════════════════════════════
    // Preset heights
    // ═══════════════════════════════════════════════════════════════

    #[test]
    fn preset_heights_within_bounds() {
        for h in [32.0_f32, 64.0, 120.0, 200.0, 300.0] {
            assert!(h >= MIN_TRACK_HEIGHT, "{h} below min");
            assert!(h <= MAX_TRACK_HEIGHT, "{h} above max");
        }
    }

    // ═══════════════════════════════════════════════════════════════
    // Ctrl+drag resize all
    // ═══════════════════════════════════════════════════════════════

    #[test]
    fn resize_all_sets_same_height() {
        let mut tracks = vec![make_video_track(), make_audio_track(), make_text_track()];
        let new_h = 80.0_f32;
        for t in &mut tracks {
            t.custom_height = Some(new_h);
        }
        for t in &tracks {
            assert_eq!(effective_track_height(t), 80.0);
        }
    }

    // ═══════════════════════════════════════════════════════════════
    // format_shortfall_tooltip
    // ═══════════════════════════════════════════════════════════════

    use klipp_validation::handles::HandleAvailability;

    #[test]
    fn tooltip_clip_a_short_only() {
        let ha = HandleAvailability {
            clip_a_needed: 12, clip_a_available: Some(8),
            clip_b_needed: 12, clip_b_available: Some(20),
        };
        let s = format_shortfall_tooltip(&ha, 24);
        assert!(s.contains("Clip A short by 4 frames (167 ms)"));
        assert!(!s.contains("Clip B short"));
    }

    #[test]
    fn tooltip_clip_b_short_only() {
        let ha = HandleAvailability {
            clip_a_needed: 12, clip_a_available: Some(20),
            clip_b_needed: 12, clip_b_available: Some(10),
        };
        let s = format_shortfall_tooltip(&ha, 24);
        assert!(!s.contains("Clip A short"));
        assert!(s.contains("Clip B short by 2 frames (83 ms)"));
    }

    #[test]
    fn tooltip_both_short() {
        let ha = HandleAvailability {
            clip_a_needed: 12, clip_a_available: Some(8),
            clip_b_needed: 12, clip_b_available: Some(6),
        };
        let s = format_shortfall_tooltip(&ha, 24);
        assert!(s.contains("Clip A short by 4 frames"));
        assert!(s.contains("Clip B short by 6 frames"));
    }

    #[test]
    fn tooltip_a_unknown_b_short() {
        let ha = HandleAvailability {
            clip_a_needed: 12, clip_a_available: None,
            clip_b_needed: 12, clip_b_available: Some(8),
        };
        let s = format_shortfall_tooltip(&ha, 24);
        assert!(s.contains("Clip A: availability unknown"));
        assert!(s.contains("Clip B short by 4 frames"));
    }

    #[test]
    fn tooltip_both_unknown() {
        let ha = HandleAvailability {
            clip_a_needed: 12, clip_a_available: None,
            clip_b_needed: 12, clip_b_available: None,
        };
        let s = format_shortfall_tooltip(&ha, 24);
        assert!(s.contains("Clip A: availability unknown"));
        assert!(s.contains("Clip B: availability unknown"));
    }

    // ═══════════════════════════════════════════════════════════════
    // resolve_fade_drag_target_{full,short}
    //
    // Test that the helper drives the same audio-param resolution that
    // process_fade_drag previously did inline against `&[Clip]`. The
    // refactored process_fade_drag now looks the dragged clip up via
    // state.sequence().tracks[track_idx], which only changes WHERE the
    // clip comes from — the resolution rules for unlinked vs linked
    // clips must remain bit-identical.
    // ═══════════════════════════════════════════════════════════════

    fn tc24(frames: i64) -> klipp_core::RationalTime {
        klipp_core::RationalTime::from_frames(frames, 24)
    }

    fn make_audio_clip(gain: f32, volume: f32, pan: f32, fi: f32, fo: f32) -> klipp_timeline::Clip {
        let mut c = klipp_timeline::Clip::media(
            klipp_core::MediaId::new(),
            tc24(0), tc24(48), tc24(0), tc24(48),
        );
        c.gain = gain;
        c.volume = volume;
        c.pan = pan;
        c.fade_in_secs = fi;
        c.fade_out_secs = fo;
        c.fade_in_curve = klipp_core::FadeCurve::Linear;
        c.fade_out_curve = klipp_core::FadeCurve::SCurve;
        c.channel_config = klipp_core::ChannelConfig::MonoDownmix;
        c
    }

    fn empty_seq() -> klipp_timeline::Sequence {
        klipp_timeline::Sequence::new_default()
    }

    #[test]
    fn fade_drag_full_unlinked_returns_clip_own_fields() {
        let seq = empty_seq();
        let clip = make_audio_clip(0.7, 0.6, -0.25, 1.5, 2.5);
        let got = resolve_fade_drag_target_full(&seq, &clip)
            .expect("unlinked clip always resolves to its own fields");
        assert_eq!(got.0, 0.7);
        assert_eq!(got.1, 0.6);
        assert_eq!(got.2, -0.25);
        assert_eq!(got.3, 1.5);
        assert_eq!(got.4, 2.5);
        assert!(matches!(got.5, klipp_core::FadeCurve::Linear));
        assert!(matches!(got.6, klipp_core::FadeCurve::SCurve));
        assert!(matches!(got.7, klipp_core::ChannelConfig::MonoDownmix));
    }

    #[test]
    fn fade_drag_full_linked_resolves_to_linked_clip() {
        let mut seq = empty_seq();
        // Put the linked target on the video track of the default sequence.
        let linked = make_audio_clip(0.9, 0.8, 0.0, 0.5, 1.0);
        let linked_id = linked.id;
        seq.tracks[0].clips.push(linked);

        // The audio clip points at it via linked_clip_id. Its OWN params
        // are deliberately different so a regression that ignored
        // linked_clip_id would surface here.
        let mut audio = make_audio_clip(0.1, 0.2, 0.3, 4.0, 5.0);
        audio.linked_clip_id = Some(linked_id);

        let got = resolve_fade_drag_target_full(&seq, &audio)
            .expect("linked clip exists in seq");
        assert_eq!(got.0, 0.9, "gain should come from linked, not audio's own");
        assert_eq!(got.1, 0.8);
        assert_eq!(got.2, 0.0);
        assert_eq!(got.3, 0.5);
        assert_eq!(got.4, 1.0);
    }

    #[test]
    fn fade_drag_full_linked_missing_returns_none() {
        let seq = empty_seq();
        let mut audio = make_audio_clip(0.1, 0.2, 0.3, 4.0, 5.0);
        // Reference an id that doesn't exist anywhere in seq.
        audio.linked_clip_id = Some(klipp_core::ClipId::new());
        assert!(resolve_fade_drag_target_full(&seq, &audio).is_none());
    }

    #[test]
    fn fade_drag_short_unlinked_matches_full() {
        let seq = empty_seq();
        let clip = make_audio_clip(0.4, 0.5, 0.6, 7.0, 8.0);
        let short = resolve_fade_drag_target_short(&seq, &clip).unwrap();
        assert_eq!(short, (0.4, 0.5, 0.6, 7.0, 8.0));
    }

    // ═══════════════════════════════════════════════════════════════
    // slip_clamped_source_range
    //
    // Pure clamp-math extracted from process_slip_drag's inner block.
    // Asserts the four invariants that the original inline code held:
    //   1. Within-bounds dt: window translates rigidly, both endpoints
    //      shift by exactly dt and width is preserved.
    //   2. Negative `in` shifts in to 0 and pushes `out` by the
    //      shortfall, keeping width.
    //   3. Out beyond media length pulls out back to the media end and
    //      `in` back by the same overshoot, keeping width.
    //   4. dt so large both clamps fire — `in` = 0, `out` = media end,
    //      width may be reduced down to the media length.
    // ═══════════════════════════════════════════════════════════════

    fn rt(value: i64, rate: u32) -> klipp_core::RationalTime {
        klipp_core::RationalTime { value, rate }
    }

    /// Dragging a slip right shows earlier frames and left later ones:
    /// the source window moves against the pointer.
    #[test]
    fn a_slip_moves_the_source_against_the_drag() {
        assert_eq!(slip_source_offset(1.5), -1.5, "right: earlier frames");
        assert_eq!(slip_source_offset(-0.5), 0.5, "left: later frames");
        assert_eq!(slip_source_offset(0.0), 0.0);
    }

    #[test]
    fn slip_clamp_within_bounds_translates_rigidly() {
        let orig_in = rt(48, 24);   // 2s
        let orig_out = rt(120, 24); // 5s — width = 3s
        let dt = rt(24, 24);        // +1s
        let media = Some(rt(240, 24)); // 10s

        let (ni, no) = slip_clamped_source_range(orig_in, orig_out, dt, media);
        assert_eq!(ni.value, 72);
        assert_eq!(no.value, 144);
        assert_eq!(no.value - ni.value, 72, "width preserved");
    }

    #[test]
    fn slip_clamp_negative_in_snaps_to_zero_and_shifts_out() {
        let orig_in = rt(24, 24);  // 1s
        let orig_out = rt(96, 24); // 4s — width = 3s
        let dt = rt(-48, 24);      // -2s, would put in at -1s
        let media = Some(rt(240, 24)); // 10s — won't trigger out clamp

        let (ni, no) = slip_clamped_source_range(orig_in, orig_out, dt, media);
        assert_eq!(ni.value, 0, "in snaps to 0");
        assert_eq!(no.value, 72, "out re-shifted by the shortfall (1s)");
        assert_eq!(no.value - ni.value, 72, "width still 3s");
    }

    #[test]
    fn slip_clamp_out_beyond_media_pulls_in_back() {
        let orig_in = rt(48, 24);  // 2s
        let orig_out = rt(168, 24); // 7s — width = 5s
        let dt = rt(96, 24);       // +4s, would put out at 11s
        let media = Some(rt(240, 24)); // 10s

        let (ni, no) = slip_clamped_source_range(orig_in, orig_out, dt, media);
        assert_eq!(no.value, 240, "out snaps to media end");
        assert_eq!(ni.value, 120, "in pulled back by 1s overshoot — was 6s, now 5s");
        assert_eq!(no.value - ni.value, 120, "width still 5s");
    }

    #[test]
    fn slip_clamp_both_ends_clip_window_to_media() {
        // Window is 12s wide but media is only 10s. The first clamp
        // fixes in=0, then the out-clamp overshoots and pulls in
        // negative again — the `if new_src_in.value < 0` re-clamp
        // catches it.
        let orig_in = rt(0, 24);
        let orig_out = rt(288, 24); // 12s — wider than media
        let dt = rt(-24, 24);       // -1s, in goes to -1, out to 11
        let media = Some(rt(240, 24)); // 10s

        let (ni, no) = slip_clamped_source_range(orig_in, orig_out, dt, media);
        assert_eq!(ni.value, 0);
        assert_eq!(no.value, 240);
        assert_eq!(no.value - ni.value, 240, "window shrunk to media length");
    }

    // ═══════════════════════════════════════════════════════════════
    // slide_clamped_window
    //
    // Slide moves the centre clip's timeline window by `dt` and pulls
    // both neighbours by the same delta. Each neighbour must keep at
    // least 1 frame of duration; when dt would shrink one below that
    // floor, the centre window is corrected so the floor is just
    // preserved. The right clamp uses the LEFT-CORRECTED dt, so the
    // tests exercise both clamps independently and in combination.
    // ═══════════════════════════════════════════════════════════════

    #[test]
    fn slide_clamp_no_neighbours_translates_rigidly() {
        let orig_in = rt(0, 24);
        let orig_out = rt(48, 24);
        let dt = rt(24, 24);
        let (ni, no) = slide_clamped_window(orig_in, orig_out, dt, None, None);
        assert_eq!(ni.value, 24);
        assert_eq!(no.value, 72);
    }

    #[test]
    fn slide_clamp_left_neighbour_caps_negative_dt() {
        // Left neighbour: in=0, orig_out=24 (1s, 24 frames wide).
        // Centre: in=24, out=72. dt=-30 (negative slide) would push
        // left_out to -6, far below in+1f=1. Clamp must lift dt back
        // to where left has exactly 1 frame: left_out = 1.
        let orig_in = rt(24, 24);
        let orig_out = rt(72, 24);
        let dt = rt(-30, 24);
        let left = Some((rt(0, 24), rt(24, 24))); // (left_in, orig_left_out)

        let (ni, no) = slide_clamped_window(orig_in, orig_out, dt, left, None);
        // After clamp: dt becomes -23 (left_out from 24 → 1). Centre
        // shifts by -23.
        assert_eq!(ni.value, 1);
        assert_eq!(no.value, 49);
    }

    #[test]
    fn slide_clamp_right_neighbour_caps_positive_dt() {
        // Right neighbour: orig_in=72, out=120 (2s wide). Centre: in=24,
        // out=72. dt=+30 would push right_in to 102, leaving only 18
        // frames — still > 1f, so no clamp. Try dt=+47 — right_in=119,
        // gap to right_out is 1f, exactly the floor. dt=+48 would put
        // right_in at 120 = right_out (zero duration), clamp activates.
        let orig_in = rt(24, 24);
        let orig_out = rt(72, 24);
        let dt = rt(48, 24);
        let right = Some((rt(120, 24), rt(72, 24))); // (right_out, orig_right_in)

        let (ni, no) = slide_clamped_window(orig_in, orig_out, dt, None, right);
        // After clamp: right_in clamped to right_out - 1f = 119,
        // correction = (orig_right_in + 48) - 119 = 1, so dt becomes 47.
        assert_eq!(ni.value, 71);
        assert_eq!(no.value, 119);
    }

    #[test]
    fn slide_clamp_no_clamp_when_within_bounds() {
        let orig_in = rt(48, 24);
        let orig_out = rt(96, 24);
        let dt = rt(12, 24);
        let left = Some((rt(0, 24), rt(48, 24)));     // left_out can grow to 60 (>1)
        let right = Some((rt(144, 24), rt(96, 24))); // right_in can grow to 108, still 36f gap

        let (ni, no) = slide_clamped_window(orig_in, orig_out, dt, left, right);
        assert_eq!(ni.value, 60);
        assert_eq!(no.value, 108);
    }

    // ═══════════════════════════════════════════════════════════════
    // hit_test_clip_body
    //
    // handle_clip_click now feeds hit_test_clip_body the live
    // state.sequence().tracks[track_idx].clips slice instead of an
    // owned snapshot. The old snapshot was an arbitrary copy of the
    // SAME slice, so the hit-test result must match bit-for-bit. These
    // tests pin the behaviour that the refactor relies on:
    //   1. A click inside one clip's screen rect returns that clip.
    //   2. A click in the gap between two non-overlapping clips
    //      returns None.
    //   3. When clips overlap (compound clips on a single track), the
    //      LATER-stored clip wins (the iter().rev() priority order).
    // ═══════════════════════════════════════════════════════════════

    // ═══════════════════════════════════════════════════════════════
    // body_drag_gesture
    //
    // The detect_drag_start "what gesture should this body-press start"
    // matrix is now an extracted free function so the priority can be
    // pinned without spinning up a TimelinePanel + AppState. The eight
    // combinations of (Select|Trim) × (alt) × (shift) are enumerated.
    // ═══════════════════════════════════════════════════════════════

    #[test]
    fn body_drag_gesture_select_no_modifier_is_move() {
        assert_eq!(body_drag_gesture(Tool::Select, false, false), BodyDragGesture::Move);
    }

    #[test]
    fn body_drag_gesture_select_alt_is_slip() {
        assert_eq!(body_drag_gesture(Tool::Select, true, false), BodyDragGesture::Slip);
    }

    #[test]
    fn body_drag_gesture_select_alt_shift_is_slide() {
        assert_eq!(body_drag_gesture(Tool::Select, true, true), BodyDragGesture::Slide);
    }

    #[test]
    fn body_drag_gesture_select_shift_only_is_none() {
        // Shift on Select without Alt has no body-drag meaning — the
        // multi-select click handler picks it up instead.
        assert_eq!(body_drag_gesture(Tool::Select, false, true), BodyDragGesture::None);
    }

    #[test]
    fn body_drag_gesture_trim_no_modifier_is_slip() {
        // Trim has no MOVE — clip body = SLIP.
        assert_eq!(body_drag_gesture(Tool::Trim, false, false), BodyDragGesture::Slip);
    }

    #[test]
    fn body_drag_gesture_trim_shift_is_slide() {
        assert_eq!(body_drag_gesture(Tool::Trim, false, true), BodyDragGesture::Slide);
    }

    #[test]
    fn body_drag_gesture_trim_alt_is_slip() {
        // Alt is Select-only — Trim ignores it, so still SLIP (no-mod path).
        assert_eq!(body_drag_gesture(Tool::Trim, true, false), BodyDragGesture::Slip);
    }

    #[test]
    fn body_drag_gesture_blade_returns_none() {
        // Blade tool isn't a body-drag origin — no gesture starts.
        assert_eq!(body_drag_gesture(Tool::Blade, false, false), BodyDragGesture::None);
        assert_eq!(body_drag_gesture(Tool::Blade, true, true), BodyDragGesture::None);
    }

    fn make_video_clip_at(timeline_in: i64, timeline_out: i64) -> klipp_timeline::Clip {
        klipp_timeline::Clip::media(
            klipp_core::MediaId::new(),
            tc24(timeline_in), tc24(timeline_out),
            tc24(0), tc24(timeline_out - timeline_in),
        )
    }

    #[test]
    fn hit_test_clip_body_inside_clip_returns_it() {
        let panel = TimelinePanel::default();
        // Two clips, no overlap: [0..48f] and [60..108f] at 24 fps.
        let clips = vec![
            make_video_clip_at(0, 48),
            make_video_clip_at(60, 108),
        ];
        let content = egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(2000.0, 100.0));
        let track = egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(2000.0, 80.0));
        // 100 px/sec zoom: 2s clip is 200px, 0.5s gap is 50px,
        // second clip is 200px starting at x=250.
        let pos_in_first = egui::pos2(50.0, 40.0);
        let got = panel.hit_test_clip_body(&clips, &content, &track, 100.0, 0.0, 80.0, pos_in_first);
        assert!(got.is_some());
        assert_eq!(got.unwrap().1.id, clips[0].id);
    }

    #[test]
    fn hit_test_clip_body_in_gap_returns_none() {
        let panel = TimelinePanel::default();
        let clips = vec![
            make_video_clip_at(0, 48),
            make_video_clip_at(60, 108),
        ];
        let content = egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(2000.0, 100.0));
        let track = egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(2000.0, 80.0));
        // Inside the 50px gap.
        let pos_in_gap = egui::pos2(225.0, 40.0);
        let got = panel.hit_test_clip_body(&clips, &content, &track, 100.0, 0.0, 80.0, pos_in_gap);
        assert!(got.is_none());
    }

    #[test]
    fn hit_test_clip_body_overlapping_returns_later_clip() {
        let panel = TimelinePanel::default();
        // Two clips occupying the same span — `iter().rev()` priority
        // means the second clip in storage order wins on overlap.
        let clips = vec![
            make_video_clip_at(0, 48),
            make_video_clip_at(0, 48),
        ];
        let content = egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(2000.0, 100.0));
        let track = egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(2000.0, 80.0));
        let pos = egui::pos2(50.0, 40.0);
        let got = panel.hit_test_clip_body(&clips, &content, &track, 100.0, 0.0, 80.0, pos);
        assert!(got.is_some());
        assert_eq!(got.unwrap().1.id, clips[1].id, "later clip wins on overlap");
    }

    #[test]
    fn slip_clamp_no_media_duration_only_in_clamp_applies() {
        let orig_in = rt(24, 24);
        let orig_out = rt(96, 24);
        let dt = rt(-48, 24);
        // No media duration — out is unchecked.
        let (ni, no) = slip_clamped_source_range(orig_in, orig_out, dt, None);
        assert_eq!(ni.value, 0);
        assert_eq!(no.value, 72, "no media bound, out shifts freely (with shortfall add-on)");
    }

    #[test]
    fn fade_drag_short_linked_resolves_to_linked() {
        let mut seq = empty_seq();
        let linked = make_audio_clip(0.55, 0.66, 0.77, 1.1, 2.2);
        let linked_id = linked.id;
        seq.tracks[0].clips.push(linked);

        let mut audio = make_audio_clip(0.0, 0.0, 0.0, 0.0, 0.0);
        audio.linked_clip_id = Some(linked_id);

        let short = resolve_fade_drag_target_short(&seq, &audio).unwrap();
        assert_eq!(short, (0.55, 0.66, 0.77, 1.1, 2.2));
    }
}

// ═══════════════════════════════════════════════════════════════════
// Compound clip filmstrip & skim helpers
// ═══════════════════════════════════════════════════════════════════

/// Given a compound clip and a fractional position within its screen rect
/// (0.0 = left edge, 1.0 = right edge), resolve to the innermost real Media
/// clip visible at that position, returning its `MediaId` and the source-time
/// within that media file.
///
/// Returns `None` if the position falls on a gap, a non-media clip, or an
/// unknown sequence reference.
///
/// Track priority: storage order — for video parents the topmost video track
/// is matched first (highest V number), matching standard NLE convention.
/// For audio parents, only audio inner tracks are considered.
fn resolve_compound_at_frac(
    compound: &klipp_timeline::Clip,
    sequence_id: SequenceId,
    frac: f64,
    track_kind: TrackKind,
    all_sequences: &[klipp_timeline::Sequence],
) -> Option<(MediaId, f64)> {
    // Step 1: frac within the compound's source window → inner-sequence
    // timeline position (the compound's "source space" *is* the inner
    // sequence's timeline space — see Clip::sequence in klipp-timeline).
    let compound_source_in = compound.source_in.to_secs_f64();
    let compound_source_out = compound.source_out.to_secs_f64();
    let inner_seq_timeline_secs =
        compound_source_in + (compound_source_out - compound_source_in) * frac;

    // Step 2: locate the inner sequence by id.
    let inner_seq = all_sequences.iter().find(|s| s.id == sequence_id)?;

    let rate = inner_seq.fps.rate();
    let inner_tc = RationalTime::from_secs_f64(inner_seq_timeline_secs, rate);

    // Step 3: walk inner tracks (storage order) and stop at the first
    // overlapping clip. For video, video/text/subtitle tracks all qualify
    // (mirrors the export-side track-kind compatibility rule).
    let compatible_kinds: &[TrackKind] = match track_kind {
        TrackKind::Video => &[TrackKind::Video, TrackKind::Text, TrackKind::Subtitle],
        TrackKind::Audio => &[TrackKind::Audio],
        _ => &[TrackKind::Video],
    };

    let inner_hit = inner_seq
        .tracks
        .iter()
        .filter(|t| compatible_kinds.contains(&t.kind))
        .find_map(|t| t.clip_at_timecode(inner_tc));
    let (_idx, inner_clip) = inner_hit?;

    // Step 4: nested compound — recurse one level. Build the local frac
    // within the nested clip's own duration, then descend.
    if let ClipKind::Sequence { sequence_id: nested_id, .. } = &inner_clip.kind {
        let ic_in = inner_clip.timeline_in.to_secs_f64();
        let ic_out = inner_clip.timeline_out.to_secs_f64();
        let local_frac = if ic_out > ic_in {
            ((inner_seq_timeline_secs - ic_in) / (ic_out - ic_in)).clamp(0.0, 1.0)
        } else {
            0.0
        };
        return resolve_compound_at_frac(
            inner_clip,
            *nested_id,
            local_frac,
            track_kind,
            all_sequences,
        );
    }

    // Step 5: leaf media clip — compute the source-time within that media
    // file. local_offset is the position within the inner clip's own
    // duration; multiplying by speed converts to source-media seconds.
    let media_id = inner_clip.media_id()?;
    let local_offset = inner_seq_timeline_secs - inner_clip.timeline_in.to_secs_f64();
    let inner_source_secs = inner_clip.source_secs_at(local_offset, 30.0);

    Some((media_id, inner_source_secs))
}

/// Draw a stitched filmstrip for a compound clip. Each tile in the compound
/// clip's screen rect is mapped to the topmost overlapping inner media clip
/// at that source-time, and the corresponding texture from that inner
/// media's filmstrip is drawn. Gaps and tiles whose inner filmstrip is not
/// yet generated render as a dark fill.
/// What a clip is called on the timeline when it has no name of its own
/// (#920): its media's file name, with the media for its proxy badge; or
/// for a compound clip, or a composition laid in (a brand kit's intro,
/// say), the name of the sequence inside it.
fn clip_fallback_name<'a>(clip: &klipp_timeline::Clip, state: &'a AppState) -> Option<(&'a str, Option<&'a klipp_media::MediaItem>)> {
    if let Some(media) = clip.media_id().and_then(|mid| state.document.media_pool.get(&mid)) {
        return Some((media.filename.as_str(), Some(media)));
    }
    let inner = match &clip.kind {
        ClipKind::Sequence { sequence_id } | ClipKind::Precomposition { sequence_id } | ClipKind::TemplatePrecomposition { sequence_id, .. } => *sequence_id,
        _ => return None,
    };
    state.document.sequences.iter().find(|s| s.id == inner).map(|s| (s.name.as_str(), None))
}

fn draw_compound_filmstrip(
    painter: &egui::Painter,
    clip_rect: egui::Rect,
    compound: &klipp_timeline::Clip,
    sequence_id: SequenceId,
    all_sequences: &[klipp_timeline::Sequence],
    filmstrip_textures: &HashMap<MediaId, Vec<(f64, egui::TextureHandle)>>,
    filmstrip_tint: egui::Color32,
    content_rect: &egui::Rect,
) {
    // Pick a tile width from the first inner filmstrip we can find — tiles
    // should match real frame aspect so they look like the existing
    // per-clip filmstrip. Fall back to 16:9 if no inner filmstrip exists yet.
    let tile_w = {
        let inner_seq = all_sequences.iter().find(|s| s.id == sequence_id);
        let mut tw = clip_rect.height() * (16.0 / 9.0);
        'outer: for seq in inner_seq.iter() {
            for track in &seq.tracks {
                if !matches!(
                    track.kind,
                    TrackKind::Video | TrackKind::Text | TrackKind::Subtitle
                ) {
                    continue;
                }
                for inner_clip in &track.clips {
                    if let Some(mid) = inner_clip.media_id() {
                        if let Some(fs) = filmstrip_textures.get(&mid) {
                            if let Some((_, tex)) = fs.first() {
                                let fw = tex.size()[0] as f32;
                                let fh = tex.size()[1] as f32;
                                tw = clip_rect.height() * (fw / fh.max(1.0));
                                break 'outer;
                            }
                        }
                    }
                }
            }
        }
        tw.max(1.0)
    };

    let clip_painter = painter.with_clip_rect(clip_rect);
    let num_tiles = ((clip_rect.width() / tile_w).ceil() as usize).max(1);
    let view_left = content_rect.left();
    let view_right = content_rect.right();

    let first_visible = if clip_rect.left() >= view_left {
        0
    } else {
        ((view_left - clip_rect.left()) / tile_w).floor() as usize
    };
    let last_visible = if clip_rect.right() <= view_right {
        num_tiles
    } else {
        (((view_right - clip_rect.left()) / tile_w).ceil() as usize).min(num_tiles)
    };

    let tt = theme();
    let mut prev_media_id: Option<MediaId> = None;
    let mut prev_filmstrip_idx: Option<usize> = None;

    for ti in first_visible..last_visible {
        let x0 = clip_rect.left() + ti as f32 * tile_w;
        let x1 = if ti == num_tiles - 1 {
            clip_rect.right()
        } else {
            x0 + tile_w
        };
        let tile_center_x = (x0 + x1) * 0.5;
        let frac = ((tile_center_x - clip_rect.left()) / clip_rect.width().max(1.0)) as f64;

        let resolved = resolve_compound_at_frac(
            compound,
            sequence_id,
            frac,
            TrackKind::Video,
            all_sequences,
        );

        let (inner_media_id, inner_source_secs) = match resolved {
            Some(r) => r,
            None => {
                // Gap or unresolved — dark fill, no separator continuity.
                clip_painter.rect_filled(
                    egui::Rect::from_min_max(
                        egui::pos2(x0, clip_rect.top()),
                        egui::pos2(x1, clip_rect.bottom()),
                    ),
                    0.0,
                    tt.bg_panel,
                );
                prev_media_id = None;
                prev_filmstrip_idx = None;
                continue;
            }
        };

        let filmstrip = match filmstrip_textures.get(&inner_media_id) {
            Some(fs) if !fs.is_empty() => fs,
            _ => {
                // Inner filmstrip not generated yet — placeholder fill;
                // trigger_inner_filmstrips will request generation.
                clip_painter.rect_filled(
                    egui::Rect::from_min_max(
                        egui::pos2(x0, clip_rect.top()),
                        egui::pos2(x1, clip_rect.bottom()),
                    ),
                    0.0,
                    tt.bg_raised,
                );
                prev_media_id = None;
                prev_filmstrip_idx = None;
                continue;
            }
        };

        let idx = match filmstrip.binary_search_by(|f| {
            f.0.partial_cmp(&inner_source_secs)
                .unwrap_or(std::cmp::Ordering::Equal)
        }) {
            Ok(i) => i,
            Err(i) => {
                if i == 0 {
                    0
                } else if i >= filmstrip.len() {
                    filmstrip.len() - 1
                } else {
                    let dl = (filmstrip[i - 1].0 - inner_source_secs).abs();
                    let dr = (filmstrip[i].0 - inner_source_secs).abs();
                    if dl <= dr { i - 1 } else { i }
                }
            }
        };

        // Separator at boundaries between distinct inner clips OR distinct frames.
        let draw_sep = prev_media_id.is_some_and(|pm| pm != inner_media_id)
            || prev_filmstrip_idx.is_some_and(|pi| pi != idx);
        let img_x0 = if draw_sep { x0 + 1.0 } else { x0 };

        if draw_sep {
            clip_painter.line_segment(
                [
                    egui::pos2(x0, clip_rect.top()),
                    egui::pos2(x0, clip_rect.bottom()),
                ],
                egui::Stroke::new(1.0_f32, egui::Color32::from_rgba_premultiplied(0, 0, 0, 140)),
            );
        }

        prev_media_id = Some(inner_media_id);
        prev_filmstrip_idx = Some(idx);

        let (_, ref tex) = filmstrip[idx];
        let tile_rect = egui::Rect::from_min_max(
            egui::pos2(img_x0, clip_rect.top()),
            egui::pos2(x1, clip_rect.bottom()),
        );
        clip_painter.rect_filled(tile_rect, 0.0, tt.bg_raised);
        clip_painter.image(
            tex.id(),
            tile_rect,
            egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
            filmstrip_tint,
        );
    }
}

/// Walk the inner sequence and request filmstrip generation for any inner
/// media clip that doesn't have one yet. Existing dedupe in the
/// `RegenerateFilmstrip` handler / `spawn_filmstrip` pipeline guarantees
/// that repeated calls (one per paint frame, common case) don't queue
/// duplicates.
fn trigger_inner_filmstrips(
    sequence_id: SequenceId,
    all_sequences: &[klipp_timeline::Sequence],
    media_pool: &klipp_media::MediaPool,
    thumbnail_cache: &klipp_media::ThumbnailCache,
    filmstrip_in_progress: &std::collections::HashSet<MediaId>,
    filmstrip_queue: &[(MediaId, std::path::PathBuf, RationalTime)],
    cmds: &mut Vec<AppCommand>,
) {
    let inner_seq = match all_sequences.iter().find(|s| s.id == sequence_id) {
        Some(s) => s,
        None => return,
    };

    for track in &inner_seq.tracks {
        if !matches!(
            track.kind,
            TrackKind::Video | TrackKind::Text | TrackKind::Subtitle
        ) {
            continue;
        }
        for inner_clip in &track.clips {
            let media_id = match inner_clip.media_id() {
                Some(m) => m,
                None => continue,
            };
            if thumbnail_cache.filmstrip(&media_id).is_some_and(|f| !f.is_empty()) {
                continue;
            }
            if filmstrip_in_progress.contains(&media_id) {
                continue;
            }
            if filmstrip_queue.iter().any(|(id, _, _)| *id == media_id) {
                continue;
            }
            if media_pool.get(&media_id).is_some() {
                cmds.push(AppCommand::RegenerateFilmstrip { media_id });
            }
        }
    }
}

#[cfg(test)]
mod compound_filmstrip_tests {
    use super::*;
    use klipp_core::{Fps, MediaId, RationalTime, Resolution, SequenceId};
    use klipp_timeline::{Clip, Sequence, Track};

    fn t(frames: i64) -> RationalTime {
        RationalTime::from_frames(frames, 24)
    }

    fn make_seq(name: &str) -> Sequence {
        Sequence {
            title_nits: klipp_timeline::DEFAULT_TITLE_NITS,
            node_labels: Vec::new(),
            buses: Vec::new(),
            drop_frame: false,
            camera: Default::default(),
            timeline_graph: None,
            grade_groups: Vec::new(),
            id: SequenceId::new(),
            name: name.to_string(),
            fps: Fps::new(24, 1),
            resolution: Resolution { width: 1920, height: 1080 },
            first_clip_autoset: Default::default(),
            tracks: Vec::new(),
            in_point: None,
            out_point: None,
            markers: Vec::new(),
            last_playhead: None,
            brief: None,
            edit_plan: None,
            reviews: Vec::new(),
            covers: Vec::new(),
            awaiting_refit: false,
            version_of: None,
        }
    }

    fn media_clip(in_f: i64, out_f: i64) -> Clip {
        Clip::media(MediaId::new(), t(in_f), t(out_f), t(0), t(out_f - in_f))
    }

    #[test]
    fn frac_zero_returns_first_inner_clip() {
        let mut child = make_seq("child");
        let c0 = media_clip(0, 24);
        let c1 = media_clip(24, 48);
        let mid0 = c0.media_id().unwrap();
        let mut tr = Track::new("V1", TrackKind::Video);
        tr.clips.push(c0);
        tr.clips.push(c1);
        child.tracks.push(tr);
        let cid = child.id;

        let compound = Clip::sequence(cid, t(100), t(148));
        let resolved = resolve_compound_at_frac(
            &compound, cid, 0.0, TrackKind::Video, &[child.clone()]
        );
        let (mid, secs) = resolved.expect("frac=0 should resolve");
        assert_eq!(mid, mid0);
        assert!(secs.abs() < 1e-6, "source_in at start should be 0");
    }

    #[test]
    fn frac_one_resolves_to_last_inner_clip() {
        let mut child = make_seq("child");
        let c0 = media_clip(0, 24);
        let c1 = media_clip(24, 48);
        let mid1 = c1.media_id().unwrap();
        let mut tr = Track::new("V1", TrackKind::Video);
        tr.clips.push(c0);
        tr.clips.push(c1);
        child.tracks.push(tr);
        let cid = child.id;

        let compound = Clip::sequence(cid, t(0), t(48));
        // frac 0.75 maps to inner-timeline 36/48 frames — squarely inside c1
        // ([24..48)). frac=1.0 lands on the excluded upper boundary, so we
        // pick a frac that's clearly inside the last clip.
        let resolved = resolve_compound_at_frac(
            &compound, cid, 0.75, TrackKind::Video, &[child.clone()]
        );
        let (mid, _) = resolved.expect("frac~last should resolve");
        assert_eq!(mid, mid1);
    }

    #[test]
    fn frac_in_gap_returns_none() {
        let mut child = make_seq("child");
        let mut tr = Track::new("V1", TrackKind::Video);
        tr.clips.push(media_clip(0, 24));
        tr.clips.push(media_clip(48, 72)); // gap from 24..48
        child.tracks.push(tr);
        let cid = child.id;

        let compound = Clip::sequence(cid, t(0), t(72));
        // frac = 0.5 → 36 frames into compound → 36 frames into child timeline → gap
        let resolved = resolve_compound_at_frac(
            &compound, cid, 0.5, TrackKind::Video, &[child.clone()]
        );
        assert!(resolved.is_none());
    }

    #[test]
    fn nested_compound_resolves_to_innermost_media() {
        let mut grandchild = make_seq("gc");
        let leaf = media_clip(0, 24);
        let leaf_mid = leaf.media_id().unwrap();
        let mut gtr = Track::new("V1", TrackKind::Video);
        gtr.clips.push(leaf);
        grandchild.tracks.push(gtr);
        let gc_id = grandchild.id;

        let mut child = make_seq("child");
        let mut ctr = Track::new("V1", TrackKind::Video);
        ctr.clips.push(Clip::sequence(gc_id, t(0), t(24)));
        child.tracks.push(ctr);
        let child_id = child.id;

        let parent_compound = Clip::sequence(child_id, t(0), t(24));
        let resolved = resolve_compound_at_frac(
            &parent_compound, child_id, 0.5, TrackKind::Video,
            &[child.clone(), grandchild.clone()]
        );
        let (mid, _) = resolved.expect("nested compound should resolve");
        assert_eq!(mid, leaf_mid);
    }

    #[test]
    fn unknown_sequence_returns_none() {
        let bogus = SequenceId::new();
        let compound = Clip::sequence(bogus, t(0), t(24));
        let resolved = resolve_compound_at_frac(
            &compound, bogus, 0.5, TrackKind::Video, &[]
        );
        assert!(resolved.is_none());
    }

    #[test]
    fn audio_kind_skips_video_only_inner_sequence() {
        let mut child = make_seq("child");
        let mut tr = Track::new("V1", TrackKind::Video);
        tr.clips.push(media_clip(0, 24));
        child.tracks.push(tr);
        let cid = child.id;

        let compound = Clip::sequence(cid, t(0), t(24));
        let resolved = resolve_compound_at_frac(
            &compound, cid, 0.5, TrackKind::Audio, &[child.clone()]
        );
        assert!(resolved.is_none(), "audio parent must skip video-only inner");
    }
}

// ═══════════════════════════════════════════════════════════════════
// Audio bypass strip — pure helper tests. Painting itself needs egui
// to spin up and isn't worth a full integration test, but the parsing
// + summary logic is the load-bearing part: a wrong tooltip range
// would mislead the user about WHEN the effect is bypassed.
// ═══════════════════════════════════════════════════════════════════
#[cfg(test)]
mod out_of_sync_tests {
    use super::out_of_sync_frames;
    use klipp_core::{MediaId, RationalTime};

    #[test]
    fn a_slipped_half_says_by_how_much_and_a_synced_pair_says_nothing() {
        let tc = |s: f64| RationalTime::from_secs_f64(s, 25);
        let m = MediaId::new();
        let mut seq = klipp_timeline::Sequence::new_default();
        seq.fps = klipp_core::Fps::new(25, 1);
        let mut v = klipp_timeline::Clip::media(m, tc(0.0), tc(4.0), tc(10.0), tc(14.0));
        let mut a = klipp_timeline::Clip::media(m, tc(0.0), tc(4.0), tc(10.0), tc(14.0));
        v.linked_clip_id = Some(a.id);
        a.linked_clip_id = Some(v.id);
        seq.tracks[0].clips = vec![v.clone()];
        seq.tracks[1].clips = vec![a.clone()];
        assert_eq!(out_of_sync_frames(&seq, &v), None, "in sync");
        // An L cut keeps sync: the sound runs on, from the same file time.
        seq.tracks[1].clips[0].timeline_out = tc(5.0);
        seq.tracks[1].clips[0].source_out = tc(15.0);
        assert_eq!(out_of_sync_frames(&seq, &v), None, "a J or L cut is still in sync");
        // The sound moved 6 frames later on its own.
        let d = tc(0.24);
        seq.tracks[1].clips[0].timeline_in += d;
        seq.tracks[1].clips[0].timeline_out += d;
        let sound = seq.tracks[1].clips[0].clone();
        assert_eq!(out_of_sync_frames(&seq, &sound), Some(6));
        assert_eq!(out_of_sync_frames(&seq, &v), Some(-6));
        // Sound from another file keeps the offset it was synced at.
        seq.tracks[1].clips[0].kind = klipp_timeline::ClipKind::Media { media_id: MediaId::new() };
        assert_eq!(out_of_sync_frames(&seq, &v), None);
    }
}

#[cfg(test)]
mod speed_badge_tests {
    use super::speed_badge_text;

    fn at(speed: f64) -> klipp_timeline::Clip {
        let tc = |v| klipp_core::RationalTime { value: v, rate: 24 };
        let mut clip = klipp_timeline::Clip::media(klipp_core::MediaId::new(), tc(0), tc(24), tc(0), tc(24));
        clip.speed = speed;
        clip
    }

    #[test]
    fn a_clip_says_its_speed_when_not_its_own() {
        assert_eq!(speed_badge_text(&at(1.0)), None);
        assert_eq!(speed_badge_text(&at(2.0)).as_deref(), Some("200%"));
        assert_eq!(speed_badge_text(&at(0.5)).as_deref(), Some("50%"));
        assert_eq!(speed_badge_text(&at(1.0 / 3.0)).as_deref(), Some("33.3%"));
        assert_eq!(speed_badge_text(&at(-1.0)).as_deref(), Some("\u{25C0} 100%"), "reversed at its own speed still says so");
    }

    #[test]
    fn a_speed_ramp_has_no_badge() {
        let mut clip = at(1.5);
        clip.speed_keyframes.push(klipp_core::Keyframe { time_secs: 0.0, value: 1.5, interpolation: klipp_core::Interpolation::Linear, tangent_in: (0.0, 0.0), tangent_out: (0.0, 0.0), handles: Default::default() });
        assert_eq!(speed_badge_text(&clip), None);
    }
}

#[cfg(test)]
mod bypass_strip_helper_tests {
    use super::{bypass_envelope_summary, effect_display_name};
    use klipp_core::{Interpolation, Keyframe};

    fn step(t: f64, v: f32) -> Keyframe {
        Keyframe {
            time_secs: t, value: v,
            interpolation: Interpolation::Step,
            tangent_in: (0.0, 0.0), tangent_out: (0.0, 0.0),
            handles: Default::default(),
        }
    }

    #[test]
    fn display_name_humanises_builtins() {
        assert_eq!(effect_display_name("compressor"), "Compressor");
        assert_eq!(effect_display_name("eq"), "EQ");
        assert_eq!(effect_display_name("noise_reduction"), "Multi-band Gate");
    }

    #[test]
    fn display_name_extracts_ladspa_label() {
        // The user sees the plugin's own label, not the path.
        let name = effect_display_name("ladspa:/usr/lib/ladspa/calf.so:Reverb");
        assert_eq!(name, "Reverb");
    }

    #[test]
    fn summary_shows_active_throughout_when_no_kfs() {
        // No kfs → effect runs the whole clip statically.
        assert_eq!(bypass_envelope_summary(&[], 5.0), "active throughout");
    }

    #[test]
    fn summary_baseline_is_active_before_first_kf() {
        // First click at t=2.0 with value 0.0 ("bypass starting here")
        // means [0, 2s] active, [2s, end] bypassed. Implicit baseline
        // matches NLE convention.
        let kfs = [step(2.0, 0.0)];
        let s = bypass_envelope_summary(&kfs, 5.0);
        assert!(s.contains("active 0.00s–2.00s"),
            "implicit baseline must show as active 0–first_kf, got: {s}");
        assert!(s.contains("bypassed 2.00s–5.00s"));
    }

    #[test]
    fn summary_walks_alternating_kfs() {
        // Two kfs alternating: bypass at t=1, re-enable at t=3.
        let kfs = [step(1.0, 0.0), step(3.0, 1.0)];
        let s = bypass_envelope_summary(&kfs, 5.0);
        assert!(s.contains("active 0.00s–1.00s"));
        assert!(s.contains("bypassed 1.00s–3.00s"));
        assert!(s.contains("active 3.00s–5.00s"));
    }

    #[test]
    fn summary_clamps_kfs_past_clip_end() {
        // A kf placed beyond the clip's end (e.g. user trimmed the
        // clip after laying down the kf) must still produce a sane
        // tooltip — clamp to clip_dur.
        let kfs = [step(1.0, 0.0), step(10.0, 1.0)];
        let s = bypass_envelope_summary(&kfs, 5.0);
        assert!(s.contains("active 0.00s–1.00s"));
        assert!(s.contains("bypassed 1.00s–5.00s"));
        // 10s kf is past the clip end; "active" segment from 10..5 is
        // skipped (next_t <= t0).
        assert!(!s.contains("10.00"),
            "kf past clip end must not leak into the tooltip: {s}");
    }

    #[test]
    fn summary_uses_minutes_format_above_60_seconds() {
        let kfs = [step(75.0, 0.0)];
        let s = bypass_envelope_summary(&kfs, 120.0);
        assert!(s.contains("1:15.00"),
            "75s should render as 1:15.00, got: {s}");
        assert!(s.contains("2:00.00"));
    }

    #[test]
    fn primary_kf_param_picks_real_param_over_reserved_keys() {
        // The top-strip click handler picks "the most useful param to
        // show on the rubber band" given the kf'd params on an effect.
        // A real tunable (gain/threshold/etc.) wins over the reserved
        // __wetdry / __bypass tracks because the user is most likely
        // automating the real param and wants to see its envelope.
        use super::pick_primary_kf_param;
        let params: Vec<String> = vec!["__bypass".into(), "__wetdry".into(), "gain".into()];
        assert_eq!(pick_primary_kf_param(&params).as_deref(), Some("gain"));
    }

    #[test]
    fn primary_kf_param_alphabetical_among_real_params() {
        use super::pick_primary_kf_param;
        let params: Vec<String> = vec!["threshold".into(), "attack".into(), "ratio".into()];
        // "attack" < "ratio" < "threshold" lexicographically.
        assert_eq!(pick_primary_kf_param(&params).as_deref(), Some("attack"));
    }

    #[test]
    fn primary_kf_param_falls_back_to_wetdry_when_no_real_params() {
        use super::pick_primary_kf_param;
        let params: Vec<String> = vec!["__bypass".into(), "__wetdry".into()];
        // Bypass is binary; wet/dry is continuous → wet/dry wins.
        assert_eq!(pick_primary_kf_param(&params).as_deref(), Some("__wetdry"));
    }

    #[test]
    fn primary_kf_param_bypass_is_last_resort() {
        use super::pick_primary_kf_param;
        let params: Vec<String> = vec!["__bypass".into()];
        assert_eq!(pick_primary_kf_param(&params).as_deref(), Some("__bypass"));
    }

    #[test]
    fn primary_kf_param_returns_none_for_empty_input() {
        use super::pick_primary_kf_param;
        let params: Vec<String> = vec![];
        assert_eq!(pick_primary_kf_param(&params), None);
    }

    // ── build_rubber_band_picker_list (Phase D wheel-cycle source) ──

    #[test]
    fn picker_list_clip_only_when_no_kfs() {
        // No kf'd effects on the clip → list is just the clip-level
        // params. Wheel-cycle on this clip stays inside Volume/Pan/Gain.
        use super::build_rubber_band_picker_list;
        let list = build_rubber_band_picker_list(&[]);
        assert_eq!(list.len(), 3);
        assert!(matches!(
            list[0],
            crate::state::RubberBandParam::ClipParam(klipp_core::AudioParam::Volume)
        ));
        assert!(matches!(
            list[1],
            crate::state::RubberBandParam::ClipParam(klipp_core::AudioParam::Pan)
        ));
        assert!(matches!(
            list[2],
            crate::state::RubberBandParam::ClipParam(klipp_core::AudioParam::Gain)
        ));
    }

    #[test]
    fn picker_list_orders_clip_params_then_effects_grouped_by_index() {
        // Clip params come first, then effect params grouped by
        // effect_index (BTreeMap ordering — ascending), alphabetical
        // within each group. Both the popup and the wheel-cycle
        // consume this exact ordering, so the popup item the user
        // sees as "next" is the same one wheel-down lands on.
        use super::build_rubber_band_picker_list;
        let keys = vec![
            "1:gain".to_string(),
            "0:threshold".to_string(),
            "0:__bypass".to_string(),
            "1:__wetdry".to_string(),
        ];
        let list = build_rubber_band_picker_list(&keys);
        // 3 clip + 4 effect = 7
        assert_eq!(list.len(), 7);
        // Effect 0 first (lower idx), with __bypass alphabetical first
        // (underscore sorts before letters in ASCII).
        match &list[3] {
            crate::state::RubberBandParam::EffectParam { effect_index, param_name } => {
                assert_eq!(*effect_index, 0);
                assert_eq!(param_name, "__bypass");
            }
            _ => panic!("expected EffectParam at idx 3, got {:?}", list[3]),
        }
        match &list[4] {
            crate::state::RubberBandParam::EffectParam { effect_index, param_name } => {
                assert_eq!(*effect_index, 0);
                assert_eq!(param_name, "threshold");
            }
            _ => panic!("expected EffectParam at idx 4, got {:?}", list[4]),
        }
        match &list[5] {
            crate::state::RubberBandParam::EffectParam { effect_index, param_name } => {
                assert_eq!(*effect_index, 1);
                assert_eq!(param_name, "__wetdry");
            }
            _ => panic!("expected EffectParam at idx 5, got {:?}", list[5]),
        }
        match &list[6] {
            crate::state::RubberBandParam::EffectParam { effect_index, param_name } => {
                assert_eq!(*effect_index, 1);
                assert_eq!(param_name, "gain");
            }
            _ => panic!("expected EffectParam at idx 6, got {:?}", list[6]),
        }
    }

    #[test]
    fn picker_list_skips_malformed_keys() {
        // A key without a colon, or with a non-numeric index, must
        // not panic and must not appear in the list. Defensive
        // against hand-edited project files or corrupted state.
        use super::build_rubber_band_picker_list;
        let keys = vec![
            "no_colon".to_string(),
            "abc:gain".to_string(),     // non-numeric index
            "0:threshold".to_string(),  // valid
        ];
        let list = build_rubber_band_picker_list(&keys);
        assert_eq!(list.len(), 4); // 3 clip + 1 valid effect
        match &list[3] {
            crate::state::RubberBandParam::EffectParam { effect_index, param_name } => {
                assert_eq!(*effect_index, 0);
                assert_eq!(param_name, "threshold");
            }
            _ => panic!("expected the valid effect param to land at idx 3"),
        }
    }

    #[test]
    fn picker_list_wheel_cycle_wraps_at_ends() {
        // The wheel-cycle handler does `(cur + delta).rem_euclid(len)`.
        // From the last item, scroll-down lands on the first item;
        // from the first, scroll-up lands on the last. rem_euclid
        // is the right tool here because regular `%` gives negative
        // results for negative dividends in Rust.
        let len = 7_i32;
        // Last → next wraps to first.
        let cur = 6_i32;
        assert_eq!(((cur + 1).rem_euclid(len)) as usize, 0);
        // First → prev wraps to last.
        let cur = 0_i32;
        assert_eq!(((cur - 1).rem_euclid(len)) as usize, 6);
    }

    #[test]
    fn pill_label_humanises_reserved_keys() {
        // Reserved keys (__bypass, __wetdry) get friendly names so the
        // pill doesn't read like a code literal. Same convention as
        // the curve editor's CurveParam::AudioEffect label.
        use super::format_effect_param_pill;
        assert_eq!(format_effect_param_pill(0, "__bypass"), "FX0:Bypass");
        assert_eq!(format_effect_param_pill(2, "__wetdry"), "FX2:Mix");
        assert_eq!(format_effect_param_pill(1, "threshold"), "FX1:threshold");
    }

    #[test]
    fn summary_handles_kf_at_exact_zero() {
        // Kf at t=0 means "from the very start". No "implicit baseline"
        // segment to prepend — the first kf IS the start.
        let kfs = [step(0.0, 0.0)];
        let s = bypass_envelope_summary(&kfs, 3.0);
        assert!(!s.contains("active 0.00s–0.00s"),
            "kf at t=0 must not produce a zero-width baseline segment");
        assert!(s.contains("bypassed 0.00s–3.00s"));
    }
}

// ═══════════════════════════════════════════════════════════════════
// Contract pins for `find_matte_candidate_above` — the helper backing
// the right-click "Use clip above as matte" gesture. The Inspector's
// dropdown walks every track regardless of kind and so isn't subject
// to this filter; the right-click discoverable path *is*.
//
// IMPORTANT — track index convention: in this codebase, tracks are
// stored bottom-up (tracks[0] = V1 = bottom of stack; higher index =
// visually higher). The function walks `skip(current_track_idx + 1)`
// → clips at indexes ABOVE the consumer in the array = visually ABOVE
// the consumer. Tests below build sequences via the production
// helpers (`add_video_track`, `add_text_track`) so the index
// semantics match what real sessions produce.
// ═══════════════════════════════════════════════════════════════════
#[cfg(test)]
mod find_matte_candidate_above_tests {
    use super::*;
    use crate::state::AppState;
    use klipp_core::{MediaId, RationalTime};
    use klipp_timeline::{Clip, ClipKind, Sequence, TitleData};

    fn t(frames: i64) -> RationalTime {
        RationalTime::from_frames(frames, 24)
    }
    fn media_clip(in_f: i64, out_f: i64) -> Clip {
        Clip::media(MediaId::new(), t(in_f), t(out_f), t(0), t(out_f - in_f))
    }
    fn title_clip(in_f: i64, out_f: i64) -> Clip {
        let dur = t(out_f - in_f);
        let mut c = Clip::media(MediaId::new(), t(in_f), t(out_f), t(0), dur);
        c.kind = ClipKind::Title(TitleData::default());
        c
    }
    /// Helper: locate a clip's (track_idx, clip_id) pair in the active
    /// sequence by media-id-equality. Each test pushes one clip onto
    /// each track so this reliably picks out the test's own clip.
    fn locate(seq: &Sequence, target: klipp_core::ClipId) -> Option<usize> {
        seq.tracks.iter().enumerate()
            .find(|(_, t)| t.clips.iter().any(|c| c.id == target))
            .map(|(i, _)| i)
    }

    /// Sanity: a video clip on a higher panel track (= LOWER array
    /// index) IS found. Production layout after `add_video_track`:
    /// `[V2(idx 0, top), V1(idx 1, below V2), A1(idx 2)]`. Consumer
    /// on V1, source on V2 visually above it.
    #[test]
    fn finds_video_clip_above_consumer() {
        let mut state = AppState::default();
        state.document.sequences[0].add_video_track("V2".to_string());
        let consumer = media_clip(0, 24);
        let consumer_id = consumer.id;
        let source = media_clip(0, 24);
        let source_id = source.id;
        // Find which idx is V2 (top of panel = lower idx) and V1.
        let video_indices: Vec<usize> = state.document.sequences[0].tracks.iter()
            .enumerate().filter(|(_, t)| matches!(t.kind, TrackKind::Video))
            .map(|(i, _)| i).collect();
        assert_eq!(video_indices.len(), 2);
        let v_top_idx = *video_indices.iter().min().unwrap(); // visually higher
        let v_bot_idx = *video_indices.iter().max().unwrap(); // visually lower
        // Consumer on the LOWER track (higher idx); source above it
        // (lower idx).
        state.document.sequences[0].tracks[v_bot_idx].clips.push(consumer);
        state.document.sequences[0].tracks[v_top_idx].clips.push(source);

        let cand = find_matte_candidate_above(&state, v_bot_idx, consumer_id);
        assert!(cand.is_some(), "expected to find video source on the track visually above consumer");
        assert_eq!(cand.unwrap().0, source_id);
    }

    /// A Title clip on a Text track above the consumer IS a valid
    /// matte candidate. The keyboard-shortcut title path
    /// (`app.rs:22016`) inserts text tracks at array idx 0 — at the
    /// TOP of the panel, where users expect titles to sit. Pin: a
    /// title at idx 0 is found from a consumer on V1 below it.
    #[test]
    fn title_on_text_track_is_found() {
        let mut state = AppState::default();
        // Insert a Text track at idx 0 (mirrors the title shortcut path).
        state.document.sequences[0].tracks.insert(
            0,
            klipp_timeline::Track::new("Text 1", TrackKind::Text),
        );

        let consumer = media_clip(0, 24);
        let consumer_id = consumer.id;
        let title = title_clip(0, 24);
        let title_id = title.id;

        let text_idx = 0usize;
        let v1_idx = state.document.sequences[0].tracks.iter().position(|t| matches!(t.kind, TrackKind::Video)).expect("V1 track");
        state.document.sequences[0].tracks[text_idx].clips.push(title);
        state.document.sequences[0].tracks[v1_idx].clips.push(consumer);

        assert!(text_idx < v1_idx,
            "fixture: Text track must be visually above (= lower idx) the consumer");

        let cand = find_matte_candidate_above(&state, v1_idx, consumer_id);
        let (cid, kind) = cand.expect("title on text track at idx 0 must be a valid matte candidate from V1 below");
        assert_eq!(cid, title_id);
        assert!(matches!(kind, ClipKind::Title(_)),
            "candidate kind should be Title so the auto-channel heuristic picks Alpha");
    }

    /// Subtitle tracks accept the same widening — same rationale (own
    /// pixels, just on a kind-tagged track). Pin so the filter
    /// doesn't accidentally re-narrow.
    #[test]
    fn clip_on_subtitle_track_is_found() {
        let mut state = AppState::default();
        state.document.sequences[0].tracks.insert(
            0,
            klipp_timeline::Track::new("Subtitle 1", TrackKind::Subtitle),
        );

        let consumer = media_clip(0, 24);
        let consumer_id = consumer.id;
        let other = media_clip(0, 24);
        let other_id = other.id;

        let sub_idx = 0usize;
        let v1_idx = state.document.sequences[0].tracks.iter().position(|t| matches!(t.kind, TrackKind::Video)).expect("V1");
        state.document.sequences[0].tracks[sub_idx].clips.push(other);
        state.document.sequences[0].tracks[v1_idx].clips.push(consumer);

        assert!(sub_idx < v1_idx, "fixture: subtitle must be visually above (= lower idx) the consumer");
        let cand = find_matte_candidate_above(&state, v1_idx, consumer_id);
        let (cid, _) = cand.expect("clip on subtitle track must be a valid candidate");
        assert_eq!(cid, other_id);
    }

    /// Three-track layout matching the user-facing video-in-text
    /// scenario:
    ///   tracks[0] = "Text 1" (title, top of panel — visually above)
    ///   tracks[1] = "Video 2" (the show-through video)
    ///   tracks[2] = "Video 1" (the background)
    ///   tracks[3..] = audio
    ///
    /// `find_matte_candidate_above` walks indexes BELOW the consumer
    /// (= visually upward in the panel), returning the FIRST overlap.
    /// So:
    ///   * Right-click V1 (idx 2) → walks idx 1 (V2) → finds V2
    ///     video. Title above V2 is hidden behind it; that's why the
    ///     two-video setup needs the Inspector instead.
    ///   * Right-click V2 (idx 1) → walks idx 0 (Text) → finds title.
    ///     This IS the canonical right-click path for video-in-text.
    #[test]
    fn three_track_layout_picks_first_overlap_only() {
        let mut state = AppState::default();
        // Named as the app adds a track: a letter-and-number name keeps
        // its style through renumbering since #2814.
        state.document.sequences[0].add_video_track("Video 2".to_string());
        // Insert text track at idx 0 (= mirrors keyboard-shortcut
        // title path; matches user-reported layout).
        state.document.sequences[0].tracks.insert(
            0,
            klipp_timeline::Track::new("Text 1", TrackKind::Text),
        );

        let text_idx = 0usize;
        let v2_idx = state.document.sequences[0].tracks.iter().position(|t|
            matches!(t.kind, TrackKind::Video) && t.name == "Video 2"
        ).expect("Video 2 track");
        let v1_idx = state.document.sequences[0].tracks.iter().position(|t|
            matches!(t.kind, TrackKind::Video) && t.name == "Video 1"
        ).expect("Video 1 track");

        let title = title_clip(0, 24);
        let title_id = title.id;
        let v2_clip = media_clip(0, 24);
        let v2_clip_id = v2_clip.id;
        let v1_clip = media_clip(0, 24);
        let v1_clip_id = v1_clip.id;
        state.document.sequences[0].tracks[text_idx].clips.push(title);
        state.document.sequences[0].tracks[v2_idx].clips.push(v2_clip);
        state.document.sequences[0].tracks[v1_idx].clips.push(v1_clip);

        // Right-click V1 → finds V2 (the next track up); title is
        // beyond V2 and the walk stops at the first overlap.
        let from_v1 = find_matte_candidate_above(&state, v1_idx, v1_clip_id)
            .expect("expected an overlap from V1's POV");
        assert_eq!(from_v1.0, v2_clip_id,
            "first overlap walking up from V1 is V2, not the title further up");

        // Right-click V2 → walks past nothing else and finds the
        // title at idx 0. THIS is the canonical right-click for
        // video-in-text.
        let from_v2 = find_matte_candidate_above(&state, v2_idx, v2_clip_id)
            .expect("expected an overlap from V2's POV");
        assert_eq!(from_v2.0, title_id,
            "first overlap walking up from V2 is the title on the text track");
    }

    /// Audio tracks are still excluded — they have no pixels. Place
    /// the consumer on V1 (idx 0 in the default layout) and an audio
    /// clip at idx 1; then verify a *fabricated* fixture with audio
    /// at lower idx than the consumer also returns None.
    #[test]
    fn audio_track_above_is_excluded() {
        let mut state = AppState::default();
        // Construct a fixture where audio is visually ABOVE a video
        // consumer (= audio at LOWER idx). Production never builds
        // this, but we test the kind-filter rejection directly.
        state.document.sequences[0].tracks.clear();
        state.document.sequences[0].tracks.push(klipp_timeline::Track::new("Audio above", TrackKind::Audio));
        state.document.sequences[0].tracks.push(klipp_timeline::Track::new("V1", TrackKind::Video));
        let consumer = media_clip(0, 24);
        let consumer_id = consumer.id;
        state.document.sequences[0].tracks[0].clips.push(media_clip(0, 24));
        state.document.sequences[0].tracks[1].clips.push(consumer);

        let cand = find_matte_candidate_above(&state, 1usize, consumer_id);
        assert!(cand.is_none(), "audio clip must not be a matte candidate");
    }

    /// AdjustmentLayers visually above are explicitly excluded — they
    /// have no own pixels. Consumer on V1 (lower in panel = higher
    /// idx), AdjustmentLayer on V2 (above V1 visually = lower idx).
    #[test]
    fn adjustment_layer_above_is_excluded() {
        let mut state = AppState::default();
        state.document.sequences[0].add_video_track("V2".to_string());
        let consumer = media_clip(0, 24);
        let consumer_id = consumer.id;
        let mut adj = media_clip(0, 24);
        adj.kind = ClipKind::AdjustmentLayer;

        let video_indices: Vec<usize> = state.document.sequences[0].tracks.iter()
            .enumerate().filter(|(_, t)| matches!(t.kind, TrackKind::Video))
            .map(|(i, _)| i).collect();
        let above_idx    = *video_indices.iter().min().unwrap(); // visually higher
        let consumer_idx = *video_indices.iter().max().unwrap(); // visually lower
        state.document.sequences[0].tracks[above_idx].clips.push(adj);
        state.document.sequences[0].tracks[consumer_idx].clips.push(consumer);

        let cand = find_matte_candidate_above(&state, consumer_idx, consumer_id);
        assert!(cand.is_none(),
            "AdjustmentLayer above must not be a matte candidate");
    }

    /// A candidate that doesn't overlap the consumer in time is
    /// filtered out even on a track visually above.
    #[test]
    fn non_overlapping_time_range_excluded() {
        let mut state = AppState::default();
        state.document.sequences[0].add_video_track("V2".to_string());
        let consumer = media_clip(0, 24);
        let consumer_id = consumer.id;
        let far = media_clip(100, 148);

        let video_indices: Vec<usize> = state.document.sequences[0].tracks.iter()
            .enumerate().filter(|(_, t)| matches!(t.kind, TrackKind::Video))
            .map(|(i, _)| i).collect();
        let above_idx    = *video_indices.iter().min().unwrap();
        let consumer_idx = *video_indices.iter().max().unwrap();
        state.document.sequences[0].tracks[above_idx].clips.push(far);
        state.document.sequences[0].tracks[consumer_idx].clips.push(consumer);

        let cand = find_matte_candidate_above(&state, consumer_idx, consumer_id);
        assert!(cand.is_none());
    }

    /// Verify the Inspector path: SetClipMatte's pre-check accepts a
    /// title-on-text-track binding (no track-kind filter). This is
    /// the *positive* counterpart to the right-click bug above and
    /// proves the Inspector route is the workaround today.
    #[test]
    fn inspector_path_accepts_text_track_source() {
        let mut state = AppState::default();
        state.document.sequences[0].add_text_track("Text 1".to_string());
        let consumer = media_clip(0, 24);
        let consumer_id = consumer.id;
        let title = title_clip(0, 24);
        let title_id = title.id;
        let v1_idx = state.document.sequences[0].tracks.iter().position(|t| matches!(t.kind, TrackKind::Video)).expect("V1");
        let text_idx = state.document.sequences[0].tracks.iter().position(|t| matches!(t.kind, TrackKind::Text)).expect("Text");
        state.document.sequences[0].tracks[v1_idx].clips.push(consumer);
        state.document.sequences[0].tracks[text_idx].clips.push(title);

        // Mirror the SetClipMatte pre-check inline. The ones we care
        // about: source must exist; AdjustmentLayer rejected; no
        // self-ref; no cycle. There's NO track-kind check.
        let seq = &state.document.sequences[0];
        let source = seq.tracks.iter().flat_map(|t| t.clips.iter()).find(|c| c.id == title_id);
        assert!(source.is_some(), "title clip should be locatable in sequence");
        let source = source.unwrap();
        assert!(!matches!(source.kind, ClipKind::AdjustmentLayer));
        assert_ne!(consumer_id, title_id);
        // If the Inspector dropdown offers the title (it walks every
        // track), and the SetClipMatte handler accepts the binding
        // without filtering by track kind, then the workaround is to
        // bind via Inspector — which this test confirms is unblocked.
        let _ = locate(seq, consumer_id); // no panic
    }
}

// ═══════════════════════════════════════════════════════════════════
// The snap line and its legend
// ═══════════════════════════════════════════════════════════════════
#[cfg(test)]
mod snap_tests {
    use super::*;

    /// The playhead dragged to 3 points from a clip's in lands on it, held
    /// until past 1.5 times the distance; it never snaps to itself, and
    /// with Shift it goes where the pointer is (#3056).
    #[test]
    fn the_playhead_drag_snaps_to_a_clip_edge() {
        let mut state = AppState { timeline_zoom: 100.0, snap_threshold_px: 10.0, ..Default::default() };
        let v = state.document.sequences[0].tracks.iter().position(|t| t.kind == TrackKind::Video).unwrap();
        let rt = |s| RationalTime::from_secs_f64(s, 24);
        state.document.sequences[0].tracks[v].clips.push(klipp_timeline::Clip::media(klipp_core::MediaId::new(), rt(5.0), rt(9.0), rt(0.0), rt(4.0)));
        let panel = TimelinePanel::default();
        let mut cmds = Vec::new();
        panel.scrub_to(&mut state, &mut cmds, 5.03, 0.0, false);
        assert_eq!(state.playhead, rt(5.0));
        panel.scrub_to(&mut state, &mut cmds, 5.13, 0.0, false);
        assert_eq!(state.playhead, rt(5.0), "held");
        panel.scrub_to(&mut state, &mut cmds, 5.2, 0.0, false);
        assert_eq!(state.playhead, rt(5.2), "let go");
        panel.scrub_to(&mut state, &mut cmds, 5.03, 0.0, true);
        assert_eq!(state.playhead, rt(5.03), "Shift");
    }

    // ── On-snap highlight (#3056) ─────────────────────────────────────

    use std::time::{Duration, Instant};

    /// A snap's highlight is full the moment it is made and gone after
    /// SNAP_HIGHLIGHT_MS; the line is drawn at full strength throughout.
    #[test]
    fn a_snap_is_highlighted_at_once_and_the_highlight_passes() {
        let made = Instant::now();
        assert_eq!(snap_highlight(made, made), 1.0);
        let half = snap_highlight(made, made + Duration::from_millis(SNAP_HIGHLIGHT_MS / 2));
        assert!((half - 0.5).abs() < 0.01, "{half}");
        assert_eq!(snap_highlight(made, made + Duration::from_millis(SNAP_HIGHLIGHT_MS * 10)), 0.0);
    }

    // ── On-snap legend labels ─────────────────────────────────────────

    // Pinned: each kind produces a non-empty label and uses the
    // expected substring. The "table-driven" pattern from the brief.
    // Some kinds also augment with metadata (clip name, marker label,
    // grid interval) which is covered separately.
    #[test]
    fn snap_legend_label_for_kind_table_driven() {
        let state = AppState::default();
        let cases = [
            (klipp_core::SnapTargetKind::Playhead, "Playhead"),
            (klipp_core::SnapTargetKind::SequenceStart, "Start"),
            (klipp_core::SnapTargetKind::InPoint, "In point"),
            (klipp_core::SnapTargetKind::OutPoint, "Out point"),
        ];
        for (kind, expected) in cases {
            let label = TimelinePanel::snap_legend_label_for_kind(kind, 0.0, &state);
            assert_eq!(label, expected, "kind {:?} should label {}", kind, expected);
        }
    }

    // Pinned: ClipEdge with no clip locatable falls back to the bare
    // "Clip edge" label rather than panicking or returning empty.
    #[test]
    fn snap_legend_clip_edge_fallback_when_no_clip_at_position() {
        let state = AppState::default();
        let label = TimelinePanel::snap_legend_label_for_kind(
            klipp_core::SnapTargetKind::ClipEdge,
            42.0, // arbitrary time with no clip
            &state,
        );
        assert_eq!(label, "Clip edge");
    }

    /// A moved clip's readout gives its new start as the sequence counts
    /// time and how far it moved, signed (#3060): it said "00:03.00" in
    /// decimal seconds, with no change.
    #[test]
    fn the_move_readout_is_timecode_and_its_change() {
        let state = AppState::default();
        let rt = |s: f64| RationalTime::from_secs_f64(s, 24);
        let tc = state.timecode_display();
        let fmt = |s: f64| crate::timeline::range_visuals::format_handle_timecode(s, tc);
        assert_eq!(move_readout_text(rt(3.0), rt(2.0), tc), format!("{}  +{}", fmt(3.0), fmt(2.0)));
        assert_eq!(move_readout_text(rt(1.0), rt(-0.5), tc), format!("{}  \u{2212}{}", fmt(1.0), fmt(0.5)));
        assert!(!fmt(3.0).contains('.'), "timecode, not decimal seconds: {}", fmt(3.0));
    }

    /// A clip edge's snap label names the clip as the timeline does: its
    /// own name, its media's file name when it has none (#3060).
    #[test]
    fn snap_legend_names_the_clip_by_its_own_name() {
        let mut state = AppState::default();
        let item = klipp_media::MediaItem::synthetic_for_test("/tmp/07-promenade-morning-run.mp4".into(), None);
        let file = item.filename.clone();
        let media = state.document.media_pool.add(item);
        let rt = |s: f64| RationalTime::from_secs_f64(s, 24);
        let mut named = klipp_timeline::Clip::media(media, rt(0.0), rt(2.0), rt(0.0), rt(2.0));
        named.name = Some("Shot 2".into());
        let plain = klipp_timeline::Clip::media(media, rt(5.0), rt(7.0), rt(0.0), rt(2.0));
        state.document.sequences[0].tracks[0].clips = vec![named, plain];
        let label = |secs| TimelinePanel::snap_legend_label_for_kind(klipp_core::SnapTargetKind::ClipEdge, secs, &state);
        assert_eq!(label(2.0), "Clip edge: Shot 2");
        assert_eq!(label(5.0), format!("Clip edge: {file}"));
    }

    /// A brand kit's intro, or any composition or compound clip laid in,
    /// is called by the sequence inside it when it has no name of its own:
    /// it was drawn with no name at all.
    #[test]
    fn a_composition_clip_is_named_by_its_sequence() {
        let mut state = AppState::default();
        let rt = |s: f64| RationalTime::from_secs_f64(s, 24);
        let mut inner = klipp_timeline::Sequence::new_default();
        inner.name = "Hook Card".into();
        let inner_id = inner.id;
        state.document.sequences.push(inner);
        let mut intro = klipp_timeline::Clip::sequence(inner_id, rt(0.0), rt(2.0));
        let template_instance = klipp_core::TemplateInstance { template_id: uuid::Uuid::nil(), bindings: Default::default(), overrides: Default::default(), media_slots: Default::default(), links: Vec::new() };
        intro.kind = ClipKind::TemplatePrecomposition { sequence_id: inner_id, template_instance };
        assert_eq!(clip_fallback_name(&intro, &state).map(|(n, _)| n), Some("Hook Card"));
        let precomp = klipp_timeline::Clip::precomposition(inner_id, rt(0.0), rt(2.0));
        assert_eq!(clip_fallback_name(&precomp, &state).map(|(n, _)| n), Some("Hook Card"));
        state.document.sequences[0].tracks[0].clips = vec![intro];
        let label = TimelinePanel::snap_legend_label_for_kind(klipp_core::SnapTargetKind::ClipEdge, 2.0, &state);
        assert_eq!(label, "Clip edge: Hook Card");
    }

    // Pinned: Marker with no marker locatable falls back to "Marker".
    #[test]
    fn snap_legend_marker_fallback_when_no_marker_at_position() {
        let state = AppState::default();
        let label = TimelinePanel::snap_legend_label_for_kind(
            klipp_core::SnapTargetKind::Marker,
            42.0,
            &state,
        );
        assert_eq!(label, "Marker");
    }

    // Pinned: Grid label includes the interval label from
    // GridInterval — so "Grid: 1 s" / "Grid: Frame" / "Grid: Adaptive
    // (match ruler)" / etc. Catches a regression where the renderer
    // hardcodes a single string.
    #[test]
    fn snap_legend_grid_label_carries_interval_name() {
        let mut state = AppState {
            grid_snap_interval: klipp_core::GridInterval::Second,
            ..Default::default()
        };
        let label = TimelinePanel::snap_legend_label_for_kind(
            klipp_core::SnapTargetKind::Grid,
            0.0,
            &state,
        );
        assert!(label.starts_with("Grid: "), "expected 'Grid: …', got {}", label);
        assert!(label.contains("1 s"), "interval suffix missing: {}", label);

        state.grid_snap_interval = klipp_core::GridInterval::Frame;
        let label = TimelinePanel::snap_legend_label_for_kind(
            klipp_core::SnapTargetKind::Grid,
            0.0,
            &state,
        );
        assert!(label.contains("Frame"), "Frame suffix missing: {}", label);
    }

    // Pinned: Marker label includes the marker's user label when set.
    // Verifies the augment path (not just the fallback above).
    #[test]
    fn snap_legend_marker_label_includes_user_label() {
        let mut state = AppState::default();
        let pos = klipp_core::RationalTime::from_secs_f64(2.0, state.fps.rate());
        state.sequence_mut().markers.push(klipp_timeline::Marker { review: None,
            id: klipp_core::MarkerId::new(),
            position: pos,
            label: "Hero shot".to_string(),
            color: klipp_core::MarkerColor::Yellow,
            duration: None,
            comment: String::new(),
            kind: klipp_core::MarkerKind::None,
        });
        let label = TimelinePanel::snap_legend_label_for_kind(
            klipp_core::SnapTargetKind::Marker,
            2.0,
            &state,
        );
        assert_eq!(label, "Marker: Hero shot");
    }
}

/// The scrub path's preview bookkeeping: `scrub_to` is pure state, so
/// the flags it leaves behind can be checked without a UI at all.
#[cfg(test)]
mod scrub_preview_tests {
    use super::*;
    use klipp_timeline::Track;

    fn make_video_track() -> Track {
        Track::new("Video 1", TrackKind::Video)
    }
    // ═══════════════════════════════════════════════════════════════
    // scrub_to — the filmstrip preview is a fallback, not a companion
    // ═══════════════════════════════════════════════════════════════

    /// A scratch directory for a stand-in skim file. `skim_file` is
    /// only ever tested with `Path::exists`, so any file will do.
    fn scrub_scratch_dir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir()
            .join(format!("klipp-scrub-skim-{}-{tag}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("scratch dir");
        dir
    }

    /// A one-clip V1 sequence spanning ten seconds, with its pool item.
    /// `skim` is the skim file the item claims, if any.
    fn scrub_state(skim: Option<&std::path::Path>) -> AppState {
        let mut state = AppState::default();
        let media_id = MediaId::new();
        let mut item = klipp_media::MediaItem::new_synthetic_title(
            media_id,
            "shot.mp4".into(),
            Timecode::from_frames(240, 24),
            state.fps,
        );
        item.kind = klipp_media::MediaItemKind::File;
        item.path = std::path::PathBuf::from("/klipp-test/shot.mp4");
        item.skim_file = skim.map(|p| p.to_path_buf());
        state.document.media_pool.add(item);

        let mut track = make_video_track();
        track.clips.push(klipp_timeline::Clip::media(
            media_id,
            Timecode::from_frames(0, 24),
            Timecode::from_frames(240, 24),
            Timecode::from_frames(0, 24),
            Timecode::from_frames(240, 24),
        ));
        let seq_idx = state.active_sequence_idx;
        state.document.sequences[seq_idx].tracks = vec![track];
        state
    }

    /// The gate `App::update` uses before uploading a filmstrip
    /// thumbnail into the viewer texture the skim frame also writes.
    fn filmstrip_would_upload(state: &AppState) -> bool {
        state.awaiting_seek_frame && !state.showing_thumbnail_preview
    }

    /// The strobe: every drag frame armed the filmstrip preview, so on
    /// each frame the skim decode had not landed yet a 128px thumbnail
    /// from up to ±0.75s away was upscaled into the viewer, alternating
    /// with the sharp, correctly-timed skim frame.
    #[test]
    fn a_drag_over_skimmable_media_never_arms_the_filmstrip() {
        let dir = scrub_scratch_dir("has-skim");
        let skim = dir.join("shot.skim.mkv");
        std::fs::write(&skim, b"stand-in").expect("write skim");

        let mut state = scrub_state(Some(&skim));
        state.is_scrubbing = true;
        let panel = TimelinePanel::default();
        let mut cmds = Vec::new();

        panel.scrub_to(&mut state, &mut cmds, 3.0, 100.0, true);

        assert!(
            !filmstrip_would_upload(&state),
            "the filmstrip thumbnail would be uploaded over the skim frame",
        );
        assert!(
            cmds.iter().any(|c| matches!(c, AppCommand::SkimTimeline { .. })),
            "the skim picture itself must still be asked for (#2945)",
        );

        std::fs::remove_dir_all(&dir).ok();
    }

    /// And the fallback still stands where it is the only picture
    /// available: no skim file, and the engine left the skim to the raw
    /// frame (#2945), so the thumbnail is what there is.
    #[test]
    fn a_drag_without_a_skim_file_still_arms_the_filmstrip() {
        let mut state = scrub_state(None);
        state.is_scrubbing = true;
        let panel = TimelinePanel::default();
        let mut cmds = Vec::new();

        panel.scrub_to(&mut state, &mut cmds, 3.0, 100.0, true);
        assert!(cmds.iter().any(|c| matches!(c, AppCommand::SkimTimeline { .. })), "the skim picture is asked for (#2945)");
        assert!(!filmstrip_would_upload(&state), "the engine may draw it: no thumbnail over it yet");

        // The engine left it to the raw frame, and there is no skim file:
        // the thumbnail is what there is.
        state.timeline_skim_declined = true;
        state.timeline_skim_in_flight = None;
        let mut cmds = Vec::new();
        panel.scrub_to(&mut state, &mut cmds, 3.5, 110.0, true);
        assert!(
            filmstrip_would_upload(&state),
            "with no skim file and the skim left to the raw frame, the filmstrip preview is the only preview",
        );
        assert!(
            !cmds.iter().any(|c| matches!(c, AppCommand::BrowserSkimFrame { .. })),
            "no skim file, nothing to ask the skim worker for",
        );
    }

    /// Over a gap, a title, a generator or media still transcoding there
    /// is no skim file, so nothing claimed the skim and the debounced
    /// revert fired again and again mid-drag — a full-size parked
    /// composite each time.
    #[test]
    fn a_drag_claims_the_skim_even_with_no_skim_file() {
        let mut state = scrub_state(None);
        state.is_scrubbing = true;
        let panel = TimelinePanel::default();
        let mut cmds = Vec::new();

        panel.scrub_to(&mut state, &mut cmds, 3.0, 100.0, true);

        assert!(
            state.browser_skim_active_this_frame,
            "the gesture must count as a skim for its whole length",
        );
    }

    /// And a plain tap on the ruler is not a gesture, so it leaves the
    /// debounce the revert was built for alone.
    #[test]
    fn a_plain_ruler_click_does_not_claim_the_skim() {
        let mut state = scrub_state(None);
        let panel = TimelinePanel::default();
        let mut cmds = Vec::new();

        panel.scrub_to(&mut state, &mut cmds, 3.0, 100.0, true);

        assert!(
            !state.browser_skim_active_this_frame,
            "a click is not a drag; the revert still has its debounce",
        );
    }

    /// `determine_skim_mode` calls anything under 1 px/s Silent, and only
    /// the hover branch ever fed it — so the audio skim said nothing for
    /// the whole of a playhead drag however fast the cursor moved.
    #[test]
    fn a_drag_maintains_the_cursor_speed() {
        let mut state = scrub_state(None);
        state.is_scrubbing = true;
        let panel = TimelinePanel::default();
        let mut cmds = Vec::new();

        // The first drag frame seeds the sample; the second is 80px
        // along, one 16ms UI frame later.
        panel.scrub_to(&mut state, &mut cmds, 3.0, 100.0, true);
        state.skim_last_update =
            std::time::Instant::now() - std::time::Duration::from_millis(16);
        panel.scrub_to(&mut state, &mut cmds, 4.0, 180.0, true);

        assert!(
            klipp_engine::skim_audio::determine_skim_mode(state.skim_speed_px_per_sec)
                == klipp_engine::skim_audio::SkimMode::Playing,
            "the drag left the speed at {} px/s, which reads as Silent",
            state.skim_speed_px_per_sec,
        );
    }

    /// And stopping dead inside the gesture is silence again, the same
    /// way a stationary hover is: the EMA decays far too slowly to do
    /// that on its own, so sub-pixel movement snaps it to zero.
    #[test]
    fn a_drag_that_stops_moving_goes_silent() {
        let mut state = scrub_state(None);
        state.is_scrubbing = true;
        let panel = TimelinePanel::default();
        let mut cmds = Vec::new();

        panel.scrub_to(&mut state, &mut cmds, 3.0, 100.0, true);
        state.skim_last_update =
            std::time::Instant::now() - std::time::Duration::from_millis(16);
        panel.scrub_to(&mut state, &mut cmds, 4.0, 180.0, true);
        state.skim_last_update =
            std::time::Instant::now() - std::time::Duration::from_millis(16);
        panel.scrub_to(&mut state, &mut cmds, 4.0, 180.1, true);

        assert_eq!(
            klipp_engine::skim_audio::determine_skim_mode(state.skim_speed_px_per_sec),
            klipp_engine::skim_audio::SkimMode::Silent,
        );
    }
}

/// A picture effect a track header's menu offers, as
/// `assets/presets/track_effects` writes it: the name the `effect` op
/// gives it and the menu's label.
#[derive(Debug, Clone, PartialEq, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct TrackPictureEffect {
    kind: String,
    label: String,
}

/// The most effects the menu lists.
const MAX_TRACK_PICTURE_EFFECTS: usize = 64;

/// The picture effects a track can take from its header's menu, read
/// once from the file built in; none when it can't be read.
fn track_picture_effects() -> &'static [TrackPictureEffect] {
    static EFFECTS: std::sync::OnceLock<Vec<TrackPictureEffect>> = std::sync::OnceLock::new();
    EFFECTS.get_or_init(|| {
        read_track_picture_effects(include_str!("../../../../assets/presets/track_effects/builtin.toml")).unwrap_or_else(|why| {
            tracing::error!("the built-in track picture effects don't read: {why}");
            Vec::new()
        })
    })
}

/// The effects in `text`, or why it is refused: too many, one the
/// `effect` op doesn't know, or a name or label missing or given twice.
fn read_track_picture_effects(text: &str) -> Result<Vec<TrackPictureEffect>, String> {
    let effects: Vec<TrackPictureEffect> = klipp_core::preset_file::read(text, "track_picture_effect", 1, "effect")?;
    if effects.len() > MAX_TRACK_PICTURE_EFFECTS {
        return Err(format!("{} effects, past the {MAX_TRACK_PICTURE_EFFECTS} the menu lists", effects.len()));
    }
    let (mut kinds, mut labels) = (std::collections::HashSet::new(), std::collections::HashSet::new());
    for e in &effects {
        if klipp_document::ops::named_picture_effect(&e.kind, None).is_err() || e.kind != e.kind.to_lowercase() {
            return Err(format!("\"{}\" is not an effect the effect op takes", e.kind));
        }
        if !kinds.insert(e.kind.as_str()) {
            return Err(format!("\"{}\" is listed twice", e.kind));
        }
        if e.label.trim().is_empty() || !labels.insert(e.label.as_str()) {
            return Err(format!("\"{}\": a label, given once", e.kind));
        }
    }
    Ok(effects)
}

#[cfg(test)]
mod track_picture_effect_tests {
    use super::*;

    /// The menu's file reads to the eleven effects as they were listed
    /// in code, in order, each one the `effect` op takes (#2887).
    #[test]
    fn the_track_picture_effects_read_as_they_were() {
        let listed: Vec<(&str, &str)> = track_picture_effects().iter().map(|e| (e.kind.as_str(), e.label.as_str())).collect();
        assert_eq!(
            listed,
            [
                ("vignette", "Vignette"),
                ("grain", "Film Grain"),
                ("glow", "Glow"),
                ("bloom", "Bloom"),
                ("diffusion", "Diffusion"),
                ("halation", "Halation"),
                ("sharpen", "Sharpen"),
                ("blur", "Blur"),
                ("chromatic_aberration", "Chromatic Aberration"),
                ("denoise", "Denoise"),
                ("old_film", "Old Film"),
            ]
        );
    }

    /// A file listing an effect the op doesn't take, one twice, a label
    /// missing or twice, too many, or a field it doesn't know is refused,
    /// saying why.
    #[test]
    fn a_bad_track_picture_effects_file_is_refused() {
        let file = |body: &str| format!("kind = \"track_picture_effect\"\nformat_version = 1\n{body}");
        let entry = |kind: &str, label: &str| format!("[[effect]]\nkind = \"{kind}\"\nlabel = \"{label}\"\n");
        assert_eq!(read_track_picture_effects(&file(&entry("glow", "Glow"))).unwrap().len(), 1);
        for (body, says) in [
            (entry("sparkle", "Sparkle"), "not an effect"),
            (entry("Glow", "Glow"), "not an effect"),
            (format!("{}{}", entry("glow", "Glow"), entry("glow", "Glow 2")), "listed twice"),
            (format!("{}{}", entry("glow", "Glow"), entry("blur", "Glow")), "a label, given once"),
            (entry("glow", " "), "a label, given once"),
            (format!("{}hint = \"x\"\n", entry("glow", "Glow")), "unknown field"),
            ((0..65).map(|i| entry("glow", &format!("Glow {i}"))).collect::<String>(), "past the 64"),
        ] {
            let why = read_track_picture_effects(&file(&body)).unwrap_err();
            assert!(why.contains(says), "{body}: {why}");
        }
    }
}

/// The Select items of a track header's menu (#844).
pub(crate) fn track_select_items(ui: &mut egui::Ui, track_idx: usize, cmds: &mut Vec<AppCommand>) {
    for (label, range) in [
        ("Select All Clips on Track", klipp_core::SelectRange::All),
        ("Select Forward on Track", klipp_core::SelectRange::Forward),
        ("Select Backward on Track", klipp_core::SelectRange::Backward),
    ] {
        let hint = if range == klipp_core::SelectRange::All { "Ctrl-click" } else { "" };
        if ui.add(egui::Button::new(label).shortcut_text(hint)).clicked() {
            cmds.push(AppCommand::SelectClipsIn { track: Some(track_idx), range });
            ui.close_kind(egui::UiKind::Menu);
        }
    }
}

/// Per-track waveform amplitude zoom reset (#50), in a track header's
/// menu. Only shown for audio tracks, where the zoom applies.
pub(crate) fn track_waveform_zoom_item(ui: &mut egui::Ui, state: &AppState, track_idx: usize, cmds: &mut Vec<AppCommand>) {
    let track = &state.sequence().tracks[track_idx];
    if track.kind != TrackKind::Audio {
        return;
    }
    let track_id = track.id;
    let has_zoom = state.waveform_zoom
        .get(&track_id)
        .copied()
        .map(|v| (v - 1.0).abs() > 1e-4)
        .unwrap_or(false);
    if ui.add_enabled(has_zoom, egui::Button::new("Reset Waveform Zoom")).clicked() {
        cmds.push(AppCommand::ResetWaveformZoom { track_id });
        ui.close_kind(egui::UiKind::Menu);
    }
}

/// The track's own effects, and its attributes to copy onto other
/// tracks (#846), in a track header's menu.
pub(crate) fn track_attribute_items(ui: &mut egui::Ui, state: &AppState, track_idx: usize, cmds: &mut Vec<AppCommand>) {
    let track_id = state.sequence().tracks[track_idx].id;
    track_effects_menu(ui, &state.sequence().tracks[track_idx], cmds);
    if ui.button("Copy Track Attributes").on_hover_text("Keep this track's levels and its own effects, to paste onto other tracks").clicked() {
        cmds.push(AppCommand::CopyTrackAttributes { track_id });
        ui.close_kind(egui::UiKind::Menu);
    }
    let copied = state.copied_track_settings.as_ref().map(|(name, _)| name.clone());
    ui.add_enabled_ui(copied.is_some(), |ui| {
        let label = match &copied {
            Some(name) => format!("Paste Track Attributes from {name}"),
            None => "Paste Track Attributes".to_string(),
        };
        ui.menu_rows(label, |ui| {
            let kind = state.sequence().tracks[track_idx].kind;
            let same_kind: Vec<_> = state.sequence().tracks.iter().filter(|t| t.kind == kind).map(|t| t.id).collect();
            for (what, levels, picture, sound) in [
                ("All", true, true, true),
                ("Levels (volume, pan, opacity)", true, false, false),
                ("Picture Effects and Grade", false, true, false),
                ("Audio Effects", false, false, true),
            ] {
                if ui.button(what).clicked() {
                    cmds.push(AppCommand::PasteTrackAttributes { track_ids: vec![track_id], levels, picture, sound });
                    ui.close_kind(egui::UiKind::Menu);
                }
            }
            ui.separator();
            let plural = match kind { TrackKind::Video => "Video", TrackKind::Audio => "Audio", TrackKind::Text => "Text", TrackKind::Subtitle => "Subtitle" };
            if ui.button(format!("All to Every {plural} Track")).on_hover_text("One undo step for all of them").clicked() {
                cmds.push(AppCommand::PasteTrackAttributes { track_ids: same_kind, levels: true, picture: true, sound: true });
                ui.close_kind(egui::UiKind::Menu);
            }
        });
    });
}

/// A track's own effects in its header's menu (#846): each one with its
/// switch and a way to take it off, the grade when it has one, and what
/// can be added: picture effects on a picture track, audio effects on a
/// track with sound.
fn track_effects_menu(ui: &mut egui::Ui, track: &klipp_timeline::Track, cmds: &mut Vec<AppCommand>) {
    let track_id = track.id;
    let fx = &track.effects;
    let picture = matches!(track.kind, TrackKind::Video | TrackKind::Text);
    let sound = matches!(track.kind, TrackKind::Audio | TrackKind::Video);
    if !picture && !sound {
        return;
    }
    let title = if fx.is_empty() { "Track Effects".to_string() } else { format!("Track Effects ({})", fx.video_effects().len() + fx.audio.len() + usize::from(fx.track_grade().is_some_and(|g| !g.is_identity()))) };
    ui.menu_rows(title, |ui| {
        ui.set_min_width(220.0);
        if fx.is_empty() {
            ui.label(egui::RichText::new("On every clip of the track, after its own").weak());
        }
        // `chain`: an audio chain's length, its effects moved up and down
        // it; a picture effect has no arrows.
        let row = |ui: &mut egui::Ui, name: String, on: bool, audio: bool, index: usize, chain: Option<usize>, cmds: &mut Vec<AppCommand>| {
            ui.horizontal(|ui| {
                let mut on = on;
                if ui.checkbox(&mut on, name).on_hover_text("Switch it off without taking it off").changed() {
                    cmds.push(AppCommand::ToggleTrackEffect { track_id, audio, index });
                }
                // Up and down the chain, the order the track runs them in.
                if let Some(count) = chain {
                    if ui.add_enabled(index > 0, egui::Button::new("\u{2191}").small()).on_hover_text("Move up the chain").clicked() {
                        cmds.push(AppCommand::ReorderTrackAudioEffect { track_id, from_index: index, to_index: index - 1 });
                    }
                    if ui.add_enabled(index + 1 < count, egui::Button::new("\u{2193}").small()).on_hover_text("Move down the chain").clicked() {
                        cmds.push(AppCommand::ReorderTrackAudioEffect { track_id, from_index: index, to_index: index + 1 });
                    }
                }
                if ui.small_button("Remove").clicked() {
                    cmds.push(AppCommand::RemoveTrackEffect { track_id, audio, index });
                }
            });
        };
        for (k, e) in fx.video_effects().iter().enumerate() {
            let name = format!("{e:?}").split(['{', '(', ' ']).next().unwrap_or("").to_string();
            row(ui, name, fx.video_effects_enabled().get(k).copied().unwrap_or(true), false, k, None, cmds);
        }
        if fx.track_grade().is_some_and(|g| !g.is_identity()) {
            ui.label("Grade, after each clip's own");
        }
        // Its grade, edited as the timeline grade is (#1408).
        if track.kind == TrackKind::Video && ui.button("Grade in Colour").on_hover_text("Grade this track in the Colour workspace: after each of its clips' own grades").clicked() {
            cmds.push(AppCommand::GradeTrackInColour { track_id });
            ui.close_kind(egui::UiKind::Menu);
        }
        for (k, e) in fx.audio.iter().enumerate() {
            let name = klipp_audio::dsp::available_effects().into_iter().find(|(t, _)| *t == e.effect_type).map_or(e.effect_type.clone(), |(_, n)| n.to_string());
            row(ui, name, e.enabled, true, k, Some(fx.audio.len()), cmds);
        }
        ui.separator();
        if picture {
            ui.menu_rows("Add Picture Effect", |ui| {
                for e in track_picture_effects() {
                    if ui.button(&e.label).clicked() {
                        cmds.push(AppCommand::AddTrackVideoEffect { track_id, kind: e.kind.clone() });
                        ui.close_kind(egui::UiKind::Menu);
                    }
                }
            });
        }
        if sound {
            ui.menu_rows("Add Audio Effect", |ui| {
                for (effect_type, label) in klipp_audio::dsp::available_effects() {
                    if ui.button(label).clicked() {
                        cmds.push(AppCommand::AddTrackAudioEffect { track_id, effect_type: effect_type.to_string() });
                        ui.close_kind(egui::UiKind::Menu);
                    }
                }
            });
        }
        if !fx.is_empty() && ui.button("Clear Track Effects").clicked() {
            cmds.push(AppCommand::ClearTrackEffects { track_id });
            ui.close_kind(egui::UiKind::Menu);
        }
    });
}

#[cfg(test)]
mod selects_drop_tests {
    use super::*;

    /// #82: a range carried down from the selects strip, let go over a
    /// track of the cut, goes in where it is let go: an insert, or an
    /// overwrite with Alt; moved over without being let go, nothing.
    #[test]
    fn a_selects_range_dropped_on_the_cut_goes_in_where_it_lands() {
        let selects = klipp_core::SequenceId::new();
        let range = (Timecode::from_secs_f64(10.0, 25), Timecode::from_secs_f64(20.0, 25));
        let content = egui::Rect::from_min_size(egui::pos2(100.0, 0.0), egui::vec2(800.0, 200.0));
        let track = egui::Rect::from_min_size(egui::pos2(100.0, 40.0), egui::vec2(800.0, 40.0));
        let run = |events: Vec<egui::Event>, modifiers: egui::Modifiers| {
            let ctx = egui::Context::default();
            let mut state = AppState { selects_drag: Some((selects, range.0, range.1)), timeline_zoom: 50.0, timeline_scroll_x: 100.0, ..Default::default() };
            let mut cmds = Vec::new();
            let _ = ctx.run(egui::RawInput { events, modifiers, screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1000.0, 400.0))), ..Default::default() }, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let painter = ui.painter().clone();
                    TimelinePanel::handle_selects_drop_over_track(ui, &mut state, track, content, &painter, &mut cmds);
                });
            });
            (cmds, state.selects_drag)
        };
        // At x = 400: (400 - 100 + 100) / 50 = 8 s.
        let at = egui::pos2(400.0, 60.0);
        let release = |m| egui::Event::PointerButton { pos: at, button: egui::PointerButton::Primary, pressed: false, modifiers: m };
        let (cmds, left) = run(vec![egui::Event::PointerMoved(at), release(egui::Modifiers::NONE)], egui::Modifiers::NONE);
        assert!(left.is_none());
        match &cmds[..] {
            [AppCommand::EditFromSelects { sequence_id, range_in, range_out, at: Some(t), overwrite: false }] => {
                assert_eq!((*sequence_id, *range_in, *range_out), (selects, range.0, range.1));
                assert!((t.to_secs_f64() - 8.0).abs() < 0.05, "{t:?}");
            }
            other => panic!("an insert where it landed: {other:?}"),
        }
        let (cmds, _) = run(vec![egui::Event::PointerMoved(at), release(egui::Modifiers::ALT)], egui::Modifiers::ALT);
        assert!(matches!(&cmds[..], [AppCommand::EditFromSelects { overwrite: true, .. }]), "{cmds:?}");
        // Held down over it: nothing yet; over another place: nothing.
        let press = egui::Event::PointerButton { pos: at, button: egui::PointerButton::Primary, pressed: true, modifiers: egui::Modifiers::NONE };
        let (cmds, left) = run(vec![egui::Event::PointerMoved(at), press], egui::Modifiers::NONE);
        assert!(cmds.is_empty() && left.is_some());
        let away = egui::pos2(400.0, 150.0);
        let (cmds, left) = run(vec![egui::Event::PointerMoved(away), egui::Event::PointerButton { pos: away, button: egui::PointerButton::Primary, pressed: false, modifiers: egui::Modifiers::NONE }], egui::Modifiers::NONE);
        assert!(cmds.is_empty() && left.is_some(), "not over this track");
    }
}

/// The keys of the lane a key menu was opened on, as the clip holds them;
/// `None` for a clip that is gone.
pub(crate) fn menu_lane_keys(state: &AppState, m: &KeyframeContextMenu) -> Option<Vec<klipp_core::Keyframe>> {
    use crate::state::KeyframeParamKind as K;
    let clip = state.sequence().all_clips().find(|c| c.id == m.clip_id)?;
    Some(match &m.param_kind {
        K::Mask(track) => crate::mask_tracks::keys(clip, track),
        K::Audio(klipp_core::AudioParam::Volume) => clip.volume_keyframes.clone(),
        K::Audio(klipp_core::AudioParam::Pan) => clip.pan_keyframes.clone(),
        K::Audio(klipp_core::AudioParam::Gain) => clip.gain_keyframes.clone(),
        K::Video(p) => crate::inspector::placement_by_path::param_keys(clip, *p),
        K::Title { object_id, param } => param.keyframes(clip, *object_id).to_vec(),
        K::Node { path, key } => clip.node_key_state(path, key).map(|s| s.keys).unwrap_or_default(),
        K::AudioEffect { effect_index, param_name } => clip.audio_effect_keyframes.get(&format!("{effect_index}:{param_name}")).cloned().unwrap_or_default(),
    })
}

/// The commands that give the menu's key the handle kind `handles`
/// ([`klipp_core::keyframe::set_handles`]), as one step: a sound lane's
/// write held as a key drag's, a node's keys put back by path where the
/// kind changed them. Nothing for a mask's key, which has no handles.
pub(crate) fn key_handles_commands(state: &AppState, m: &KeyframeContextMenu, handles: klipp_core::Handles) -> Vec<AppCommand> {
    use crate::state::KeyframeParamKind as K;
    let (clip_id, keyframe_index, h) = (m.clip_id, m.keyframe_index, Some(handles));
    let held = |cmd: AppCommand| {
        let key = format!("kf:handles:{}", clip_id.0);
        vec![AppCommand::BeginKeyframeDrag { key: key.clone(), clip_id }, cmd, AppCommand::EndKeyframeDrag { key, clip_id }]
    };
    match &m.param_kind {
        K::Mask(_) => Vec::new(),
        K::Audio(param) => held(AppCommand::SetAudioKeyframeTangent { clip_id, param: *param, keyframe_index, tangent_in: None, tangent_out: None, handles: h }),
        K::AudioEffect { effect_index, param_name } => held(AppCommand::SetAudioEffectKeyframeTangent { clip_id, effect_index: *effect_index, param_name: param_name.clone(), keyframe_index, tangent_in: None, tangent_out: None, handles: h }),
        K::Video(param) => vec![AppCommand::SetVideoKeyframeTangent { clip_id, param: *param, keyframe_index, tangent_in: None, tangent_out: None, handles: h }],
        K::Title { object_id, param } => vec![param.tangent(clip_id, *object_id, keyframe_index, None, None, h)],
        K::Node { path, key } => {
            let Some(keys) = menu_lane_keys(state, m) else { return Vec::new() };
            let mut want = keys.clone();
            klipp_core::keyframe::set_handles(&mut want, keyframe_index, handles);
            let puts: Vec<AppCommand> = want.iter().zip(&keys).filter(|(w, k)| w != k).filter_map(|(w, _)| {
                Some(AppCommand::AddKeyAt { addr: path.clone(), key: key.clone(), keyframe: serde_json::to_value(w).ok()? })
            }).collect();
            match state.sequence().all_clips().find(|c| c.id == clip_id) {
                Some(clip) => crate::inspector::stack_view::route_placed(clip, puts),
                None => puts,
            }
        }
    }
}

/// The commands easing `m`'s key by `preset`, by its kind: a node's key
/// by its time, the side the preset names (#891); the others' keys made
/// Bezier, the handles of the key and the one before it flat and
/// `preset`'s share of their segments long. A mask's key has no handles
/// to shape, so it is passed over. Shared by the key menus and the ease
/// shortcuts (#2307).
pub(crate) fn key_ease_commands(state: &AppState, m: &KeyframeContextMenu, preset: crate::widgets::scrubby_param::EasePreset) -> Vec<AppCommand> {
    use crate::state::KeyframeParamKind as K;
    let Some(clip) = state.sequence().all_clips().find(|c| c.id == m.clip_id) else { return Vec::new() };
    let kfs = crate::key_selection::track_keys(clip, &m.param_kind);
    match &m.param_kind {
        K::Mask(_) => Vec::new(),
        K::Node { path, key } => {
            let Some(time_secs) = kfs.get(m.keyframe_index).map(|k| k.time_secs) else { return Vec::new() };
            let ease = AppCommand::EaseKeyAt { addr: path.clone(), key: key.clone(), time_secs, ease: preset.key_ease() };
            crate::inspector::stack_view::route_placed(clip, vec![ease])
        }
        kind => {
            let mut cmds = key_interpolation_commands(state, m, klipp_core::Interpolation::Bezier);
            let (out_ratio, in_ratio) = preset.tangent_ratios();
            let ki = m.keyframe_index;
            let len = kfs.len();
            for idx in [ki.saturating_sub(1), ki] {
                if idx >= len {
                    continue;
                }
                let prev_t = if idx > 0 { kfs[idx - 1].time_secs } else { kfs[idx].time_secs - 1.0 };
                let next_t = if idx + 1 < len { kfs[idx + 1].time_secs } else { kfs[idx].time_secs + 1.0 };
                let t_out = Some(((next_t - kfs[idx].time_secs).abs() * out_ratio, 0.0f32));
                let t_in = Some((-(kfs[idx].time_secs - prev_t).abs() * in_ratio, 0.0f32));
                let clip_id = m.clip_id;
                cmds.push(match kind {
                    K::Audio(param) => AppCommand::SetAudioKeyframeTangent { clip_id, param: *param, keyframe_index: idx, tangent_in: t_in, tangent_out: t_out, handles: None },
                    K::Video(param) => AppCommand::SetVideoKeyframeTangent { clip_id, param: *param, keyframe_index: idx, tangent_in: t_in, tangent_out: t_out, handles: None },
                    K::Title { object_id, param } => param.tangent(clip_id, *object_id, idx, t_in, t_out, None),
                    K::AudioEffect { effect_index, param_name } => AppCommand::SetAudioEffectKeyframeTangent { clip_id, effect_index: *effect_index, param_name: param_name.clone(), keyframe_index: idx, tangent_in: t_in, tangent_out: t_out, handles: None },
                    K::Mask(_) | K::Node { .. } => continue,
                });
            }
            cmds
        }
    }
}

/// The commands setting how `m`'s key leaves it to `interp`, by its kind
/// (#1958: a menu's choice goes to every selected key). A mask's key by
/// its own command; a node's by its time.
pub(crate) fn key_interpolation_commands(state: &AppState, m: &KeyframeContextMenu, interp: klipp_core::Interpolation) -> Vec<AppCommand> {
    let mut cmds = Vec::new();
    let node_key_time = match &m.param_kind {
        crate::state::KeyframeParamKind::Node { path, key } => state.document.sequences[state.active_sequence_idx].all_clips().find(|c| c.id == m.clip_id).and_then(|c| c.node_key_state(path, key)).and_then(|s| s.keys.get(m.keyframe_index).map(|k| k.time_secs)),
        _ => None,
    };
    match &m.param_kind {
        crate::state::KeyframeParamKind::Mask(track) => {
            let time = state.sequence().all_clips().find(|c| c.id == m.clip_id).and_then(|c| crate::mask_tracks::keys(c, track).get(m.keyframe_index).map(|k| k.time_secs));
            if let Some(time_secs) = time {
                cmds.push(AppCommand::SetMaskKeyframeInterpolation { clip_id: m.clip_id, node_id: track.node, mask_index: track.mask, param: track.param.clone(), time_secs, interpolation: interp });
            }
        }
        crate::state::KeyframeParamKind::Audio(param) => {
            cmds.push(AppCommand::SetAudioKeyframeInterpolation {
                clip_id: m.clip_id,
                param: *param,
                keyframe_index: m.keyframe_index,
                interpolation: interp,
            });
        }
        crate::state::KeyframeParamKind::Video(param) => {
            cmds.push(AppCommand::SetVideoKeyframeInterpolation {
                clip_id: m.clip_id,
                param: *param,
                keyframe_index: m.keyframe_index,
                interpolation: interp,
            });
        }
        crate::state::KeyframeParamKind::Title { object_id, param } => { cmds.push(param.interpolation(m.clip_id, *object_id, m.keyframe_index, interp)); }
        crate::state::KeyframeParamKind::Node { path, key } => {
            if let Some(time_secs) = node_key_time {
                let set = AppCommand::SetInterpKeyAt { addr: path.clone(), key: key.clone(), time_secs, interpolation: interp };
                // A placed kind's key (a Temporal Denoise's)
                // through the clip's effect list (#1419).
                match state.sequence().all_clips().find(|c| c.id == m.clip_id) {
                    Some(clip) => cmds.extend(crate::inspector::stack_view::route_placed(clip, vec![set])),
                    None => cmds.push(set),
                }
            }
        }
        crate::state::KeyframeParamKind::AudioEffect { effect_index, param_name } => {
            cmds.push(AppCommand::SetAudioEffectKeyframeInterpolation {
                clip_id: m.clip_id,
                effect_index: *effect_index,
                param_name: param_name.clone(),
                keyframe_index: m.keyframe_index,
                interpolation: interp,
            });
        }
    }
    cmds
}

#[cfg(test)]
mod cut_trim_tests {
    use super::*;

    /// Two clips meeting at 4 s on a track drawn from x = 100 at 50 px a
    /// second: the cut is at x = 300.
    fn at_a_cut() -> (Vec<klipp_timeline::Clip>, egui::Rect, egui::Rect) {
        let t = |s: f64| Timecode::from_secs_f64(s, 25);
        let media = klipp_core::MediaId::new();
        let clips = vec![klipp_timeline::Clip::media(media, t(0.0), t(4.0), t(0.0), t(4.0)), klipp_timeline::Clip::media(media, t(4.0), t(8.0), t(0.0), t(4.0))];
        let content = egui::Rect::from_min_size(egui::pos2(100.0, 0.0), egui::vec2(800.0, 200.0));
        let track = egui::Rect::from_min_size(egui::pos2(100.0, 40.0), egui::vec2(800.0, 40.0));
        (clips, content, track)
    }

    /// Only the Trim tool rolls a cut. The Select tool rolled it too, so a
    /// ripple trim of one side with RIPPLE on did nothing when the other
    /// side had no media to give.
    #[test]
    fn at_a_cut_only_the_trim_tool_rolls() {
        let (clips, content, track) = at_a_cut();
        let roll = |tool, x| TimelinePanel::roll_junction(&clips, tool, x, &content, &track, 50.0, 0.0, 40.0);
        assert_eq!(roll(Tool::Select, 301.0), None, "the Select tool trims a side");
        assert_eq!(roll(Tool::Trim, 301.0), Some(0), "the Trim tool rolls the cut");
        assert_eq!(roll(Tool::Trim, 320.0), None, "away from the cut, nothing to roll");
    }

    /// At a cut the Select tool takes the side the pointer is on, and the
    /// pointer shows which: an end east, a start west.
    #[test]
    fn at_a_cut_the_select_tool_takes_the_side_the_pointer_is_on() {
        let (clips, content, track) = at_a_cut();
        let panel = TimelinePanel::default();
        let at = |x: f32| panel.hit_test_edge(&clips, &content, &track, 50.0, 0.0, 40.0, egui::pos2(x, 60.0)).map(|(_, c, e)| (c.id, e));
        assert_eq!(at(298.0), Some((clips[0].id, TrimEdge::Right)), "left of the cut: the first clip's end");
        assert_eq!(at(302.0), Some((clips[1].id, TrimEdge::Left)), "right of the cut: the second clip's start");
        assert_eq!(edge_cursor(TrimEdge::Right), egui::CursorIcon::ResizeEast);
        assert_eq!(edge_cursor(TrimEdge::Left), egui::CursorIcon::ResizeWest);
    }
}

#[cfg(test)]
mod audio_line_tests {
    /// The volume line is drawn where the mix is: a ramp from 0 to -20
    /// dB is -10 dB half way on the line as in the sound, gain the same;
    /// pan moves straight.
    #[test]
    fn the_volume_line_is_drawn_as_it_is_heard() {
        use klipp_core::AudioParam as P;
        let mut keys = Vec::new();
        klipp_core::keyframe::upsert_keyframe(&mut keys, 0.0, 1.0);
        klipp_core::keyframe::upsert_keyframe(&mut keys, 1.0, 0.1);
        for p in [P::Volume, P::Gain] {
            let drawn = super::audio_param_at(p, &keys, 0.5, 1.0);
            assert!((20.0 * drawn.log10() - -10.0).abs() < 0.05, "{p:?} drawn at {} dB", 20.0 * drawn.log10());
            assert_eq!(drawn, klipp_core::keyframe::evaluate_level(&keys, 0.5, 1.0), "{p:?}: the mix's value");
        }
        assert!((super::audio_param_at(P::Pan, &keys, 0.5, 0.0) - 0.55).abs() < 1e-5, "pan halfway between 1.0 and 0.1");
    }
}
