//! A selection dragged on the gapless primary track (#3060): its primary
//! clips move as one block by the magnetic editor's own edits, the rest
//! of the selection by the drag's offset on their tracks, all one undo
//! step that undoes and redoes to the exact document.
//!
//! In Insert, the block's clips leave gap clips where they were and go
//! in one after another at the slot the drag showed. Where that slot is
//! empty, gap clips or past the track's end, they fill it and nothing
//! moves; where it holds a clip, that is split and what follows rippled
//! on. In Overwrite, each leaves a gap clip and overwrites what is at its
//! start moved by the offset. Gap clips left
//! after the track's last clip are taken off, so the timeline doesn't
//! grow an empty tail.

use crate::history::EditCommand;
use crate::state::AppState;
use klipp_core::{ClipId, RationalTime, Timecode};
use klipp_timeline::magnetic::MagneticEditor;

/// `block` (primary clips and where each started) moved by `delta`, in
/// Insert or `overwrite`; `others` (clips off the primary and where each
/// goes) moved as the document moves them. Refused, nothing changed,
/// when the others' moves can't be made.
pub(crate) fn move_block(state: &mut AppState, block: &[(ClipId, Timecode)], others: &[(ClipId, Timecode, Option<usize>)], delta: RationalTime, overwrite: bool) -> Result<(), String> {
    let Some(p) = state.sequence().primary_track_index() else { return Err("no primary track".into()) };
    let ops = crate::timeline::moves::drag_move_ops(state.sequence(), others, state.linked_selection);
    let other_edits: Vec<EditCommand> = if ops.is_empty() {
        Vec::new()
    } else {
        klipp_document::ops::resolve(state.sequence(), &state.document.media_pool, &ops).map_err(|r| r.why)?.steps.into_iter().map(|s| s.edit).collect()
    };
    let mut block: Vec<(ClipId, Timecode)> = block.iter().copied().filter(|(id, _)| state.sequence().tracks[p].find_clip(*id).is_some()).collect();
    block.sort_by_key(|(_, at)| at.value);
    if block.is_empty() || delta.value == 0 {
        return Ok(());
    }
    let clips: Vec<klipp_timeline::Clip> = block.iter().filter_map(|(id, _)| state.sequence().tracks[p].find_clip(*id).cloned()).collect();
    let before = state.sequence().clone();
    let own_batch = !state.active_history_mut().is_batching();
    if own_batch {
        state.active_history_mut().begin_batch();
    }
    for (id, _) in &block {
        let _ = state.commit_magnetic(|seq| MagneticEditor::lift(seq, *id).command);
    }
    let zero = |at: Timecode| if at.value < 0 { RationalTime { value: 0, rate: at.rate } } else { at };
    if overwrite {
        for (clip, (_, at)) in clips.into_iter().zip(&block) {
            let _ = state.commit_magnetic(|seq| MagneticEditor::overwrite_primary(seq, clip, zero(*at + delta)).command);
        }
    } else if fits_in_empty(&state.sequence().tracks[p], zero(block[0].1 + delta), clips.iter().map(|c| c.duration()).fold(RationalTime { value: 0, rate: delta.rate }, |a, b| a + b)) {
        // Into empty space it fits in: laid there, nothing pushed. A
        // selection moved a second into the gap after it pushed the rest
        // of the timeline on by its own length.
        let mut at = zero(block[0].1 + delta);
        for clip in clips {
            let len = clip.duration();
            let _ = state.commit_magnetic(|seq| MagneticEditor::overwrite_primary(seq, clip, at).command);
            at += len;
        }
    } else {
        let mut at = zero(block[0].1 + delta);
        for clip in clips {
            let len = clip.duration();
            let _ = state.commit_magnetic(|seq| MagneticEditor::insert_primary(seq, clip, at, None, Some(&klipp_timeline::magnetic::PLACED)).command);
            at += len;
        }
    }
    // Gap clips after the last clip: an empty tail, taken off.
    while let Some(last) = state.sequence().tracks[p].clips.last().filter(|c| c.kind.is_gap()).cloned() {
        let position = state.sequence().tracks[p].clips.len() - 1;
        let _ = state.commit(EditCommand::LegacyRemoveClip { clip: last, track_index: p, position });
    }
    if state.linked_selection {
        // Worked out in place; each step sets the sound where it now is.
        for f in MagneticEditor::follow_linked_partners(&before, state.sequence_mut()) {
            let _ = state.commit(EditCommand::LegacyMoveClip { clip_id: f.clip_id, old_timeline_in: f.old_in, old_timeline_out: f.old_out, new_timeline_in: f.new_in, new_timeline_out: f.new_out, linked_partner: None });
        }
    }
    // The caller syncs the engine once the move is done.
    for e in other_edits {
        let _ = state.commit(e);
    }
    if own_batch {
        state.active_history_mut().end_batch_as("Move Clips");
    }
    state.dirty = true;
    Ok(())
}

/// Whether `track` holds nothing but gap clips from `at` for `len`: the
/// block's clips already lifted, so their own places count as empty.
fn fits_in_empty(track: &klipp_timeline::Track, at: Timecode, len: RationalTime) -> bool {
    let end = at + len;
    track.clips.iter().filter(|c| c.timeline_in < end && c.timeline_out > at).all(|c| c.kind.is_gap())
}

#[cfg(test)]
mod tests {
    use super::*;
    use klipp_timeline::Clip;

    fn t(s: f64) -> RationalTime {
        RationalTime::from_secs_f64(s, 24)
    }

    /// The persona's track, gapless: 0-4, 14-18, 18-22, then A 26-29,
    /// B 29-32 and C 34-37, gap clips between; a clip on V2 selected too.
    fn state() -> (AppState, Vec<ClipId>, ClipId) {
        let mut state = AppState::default();
        state.document.sequences[0].add_video_track("V2".into());
        let p = state.sequence().primary_track_index().unwrap();
        let v2 = state.sequence().tracks.iter().position(|t| t.name == "V2").unwrap();
        let c = |a: f64, b: f64| Clip::media(klipp_core::MediaId::new(), t(a), t(b), t(0.0), t(b - a));
        let clips: Vec<Clip> = [(0.0, 4.0), (14.0, 18.0), (18.0, 22.0), (26.0, 29.0), (29.0, 32.0), (34.0, 37.0)].iter().map(|&(a, b)| c(a, b)).collect();
        let ids = clips.iter().map(|c| c.id).collect();
        state.document.sequences[0].tracks[p].clips = clips;
        state.document.sequences[0].fill_primary_holes();
        let free = c(10.0, 11.0);
        let fid = free.id;
        state.document.sequences[0].tracks[v2].clips.push(free);
        (state, ids, fid)
    }

    fn spans(state: &AppState) -> Vec<(bool, f64, f64)> {
        let p = state.sequence().primary_track_index().unwrap();
        state.sequence().tracks[p].clips.iter().map(|c| (c.kind.is_gap(), c.timeline_in.to_secs_f64(), c.timeline_out.to_secs_f64())).collect()
    }

    fn undo(state: &mut AppState) {
        let entry = state.active_history_mut().undo().expect("a step");
        let _ = klipp_document::apply::DocumentView { sequences: &mut state.document.sequences, active: state.active_sequence_idx, media_pool: &mut state.document.media_pool, fps: &mut state.fps }.apply_inverse(&entry.command);
    }

    fn redo(state: &mut AppState) {
        let entry = state.active_history_mut().redo().expect("a step");
        let _ = klipp_document::apply::DocumentView { sequences: &mut state.document.sequences, active: state.active_sequence_idx, media_pool: &mut state.document.media_pool, fps: &mut state.fps }.apply_forward(&entry.command);
    }

    /// A, B and C moved 2 s later, with the V2 clip. In Insert they go in
    /// one after another at 28 s, what was after rippled on, their old
    /// places gap clips; in Overwrite each lands 2 s later over what was
    /// there. Both: the primary gapless, no empty tail, the V2 clip 2 s
    /// later, and one undo and one redo to the exact documents.
    #[test]
    fn a_block_moves_in_insert_and_overwrite_and_undoes_exactly() {
        for overwrite in [false, true] {
            let (mut state, ids, fid) = state();
            let original = serde_json::to_value(&state.document.sequences).unwrap();
            let block = [(ids[3], t(26.0)), (ids[4], t(29.0)), (ids[5], t(34.0))];
            move_block(&mut state, &block, &[(fid, t(12.0), None)], t(2.0), overwrite).unwrap();
            assert!(state.sequence().primary_holes().is_none(), "overwrite {overwrite}: gapless");
            #[cfg(debug_assertions)]
            state.sequence().assert_primary_gapless();
            let real: Vec<(f64, f64)> = spans(&state).into_iter().filter(|s| !s.0).map(|s| (s.1, s.2)).collect();
            let want: &[(f64, f64)] = if overwrite {
                &[(0.0, 4.0), (14.0, 18.0), (18.0, 22.0), (28.0, 31.0), (31.0, 34.0), (36.0, 39.0)]
            } else {
                &[(0.0, 4.0), (14.0, 18.0), (18.0, 22.0), (28.0, 31.0), (31.0, 34.0), (34.0, 37.0)]
            };
            assert_eq!(real, want, "overwrite {overwrite}");
            assert!(!spans(&state).last().unwrap().0, "overwrite {overwrite}: no empty tail");
            let p = state.sequence().primary_track_index().unwrap();
            let order: Vec<ClipId> = state.sequence().tracks[p].clips.iter().filter(|c| !c.kind.is_gap()).map(|c| c.id).collect();
            assert_eq!(order, ids, "overwrite {overwrite}: the clips in their order, none lost");
            let free = state.sequence().all_clips().find(|c| c.id == fid).unwrap();
            assert_eq!(free.timeline_in, t(12.0), "overwrite {overwrite}: the V2 clip by the offset");
            let moved = serde_json::to_value(&state.document.sequences).unwrap();
            undo(&mut state);
            assert!(serde_json::to_value(&state.document.sequences).unwrap() == original, "overwrite {overwrite}: one undo, the exact document");
            redo(&mut state);
            assert!(serde_json::to_value(&state.document.sequences).unwrap() == moved, "overwrite {overwrite}: one redo, the moved document");
        }
    }

    /// B (29-32) moved a second later with the V2 clip, into the gap
    /// before C: it fills the gap and C stays at 34. Dragged onto C it
    /// goes in there, C split and its rest pushed on, as an insert does. Each undoes to
    /// the exact document.
    #[test]
    fn a_block_moved_into_empty_space_fills_it_and_pushes_nothing() {
        let (mut state, ids, fid) = state();
        let original = serde_json::to_value(&state.document.sequences).unwrap();
        move_block(&mut state, &[(ids[4], t(29.0))], &[(fid, t(11.0), None)], t(1.0), false).unwrap();
        let real: Vec<(f64, f64)> = spans(&state).into_iter().filter(|s| !s.0).map(|s| (s.1, s.2)).collect();
        assert_eq!(real, [(0.0, 4.0), (14.0, 18.0), (18.0, 22.0), (26.0, 29.0), (30.0, 33.0), (34.0, 37.0)], "B in the gap, C where it was");
        assert!(state.sequence().primary_holes().is_none(), "gapless");
        assert_eq!(state.sequence().all_clips().find(|c| c.id == fid).unwrap().timeline_in, t(11.0), "the V2 clip by the offset");
        undo(&mut state);
        assert!(serde_json::to_value(&state.document.sequences).unwrap() == original, "one undo, the exact document");

        move_block(&mut state, &[(ids[4], t(29.0))], &[], t(6.0), false).unwrap();
        let real: Vec<(f64, f64)> = spans(&state).into_iter().filter(|s| !s.0).map(|s| (s.1, s.2)).collect();
        assert_eq!(real, [(0.0, 4.0), (14.0, 18.0), (18.0, 22.0), (26.0, 29.0), (34.0, 35.0), (35.0, 38.0), (38.0, 40.0)], "onto C: C split at the drop, B in, C's rest pushed on");
    }
}
