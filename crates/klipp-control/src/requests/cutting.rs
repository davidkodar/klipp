//! Cutting requests: selects, music and sound effects, beats, style profiles, cut points and cut preparation (#826).

use crate::poison::Recover;
#[allow(unused_imports)]
use crate::*;

pub(crate) fn respond(
    ctx: &ControlContext,
    cmd: ControlCommand,
    collect: &mut Option<Collected>,
) -> Result<serde_json::Value, String> {
    let in_batch = collect.is_some();

    match cmd {
        ControlCommand::Selects { media_id, min_gap_secs } => {
            if in_batch {
                return read_in_batch("selects");
            }
            let id = klipp_core::MediaId(media_id.parse().map_err(|e| format!("media_id is not a uuid: {e}"))?);
            let pool = ctx.media_pool.read().recovered();
            let item = pool.get(&id).ok_or_else(|| format!("no media item {}", id.0))?;
            let report = klipp_analysis::report::MediaAnalysis::load(&item.path);
            let Some(t) = report.transcript.as_ref() else {
                let state = klipp_analysis::service::status(id).map(|s| format!("{:?}", s.state).to_lowercase()).unwrap_or_else(|| "not asked for".into());
                return Err(format!("{} has no transcript yet (analysis: {state}); analyze it first", item.filename));
            };
            let words: Vec<(f64, f64, String)> = t.words.iter().map(|w| (w.start_secs, w.end_secs, w.text.clone())).collect();
            let dur = item.duration.to_secs_f64();
            // The transcript's language picks its filler words (#2889).
            let lists = klipp_core::lang::words(t.language.as_deref());
            // A take with next to no speech, or words whose times the
            // transcriber lost, is cut by its picture: its shots (#2489).
            let by_picture = speech_too_thin(&words, dur);
            let selects = if by_picture {
                picture_selects(report.shots.as_ref().map(|s| s.boundaries.as_slice()).unwrap_or(&[]), dur)
            } else {
                suggest_selects(&words, min_gap_secs.unwrap_or(0.6).max(0.1), 0.35, lists.as_deref().ok())
            };
            let keep: Vec<&Select> = selects.iter().filter(|s| !s.filler).collect();
            let kept_secs: f64 = keep.iter().map(|s| s.out_secs - s.in_secs).sum();
            let mut text = if by_picture {
                format!("{}: too little speech to cut by ({} words over {:.1} s), so {} selects by picture, one a shot{}. Look at each (contact_sheet, find_shots) and keep what shows the brief.\n", quoted(&item.filename), words.len(), dur, selects.len(), if report.shots.is_none() { "; its shots are not found yet, so the whole take is one: analyze it" } else { "" })
            } else {
                format!("{}: {} selects to keep out of {} runs, {:.1} s of {:.1} s ({:.0}%). Place each keep range, in order, closing the gaps.\n", quoted(&item.filename), keep.len(), selects.len(), kept_secs, dur, if dur > 0.0 { 100.0 * kept_secs / dur } else { 0.0 })
            };
            match &lists {
                Ok(l) => text.push_str(&format!("Filler words read in {}.\n", l.language)),
                Err(why) => text.push_str(&format!("No run was dropped as filler: {why}.\n")),
            }
            for s in &selects {
                let mark = if s.filler { "drop" } else { "keep" };
                let mut line = s.text.clone();
                if line.chars().count() > 80 { line = line.chars().take(79).collect::<String>() + "…"; }
                text.push_str(&format!("  [{mark}] {:.2}-{:.2} s  {}\n", s.in_secs, s.out_secs, quoted(&line)));
            }
            let (text, cut) = cut_to_budget_with(&text, 12_000, "narrow with a larger min_gap_secs");
            Ok(json!({
                "text": text, "cut": cut, "media_id": media_id, "filename": item.filename,
                "selects": selects.iter().map(|s| json!({ "in_secs": s.in_secs, "out_secs": s.out_secs, "text": s.text, "keep": !s.filler })).collect::<Vec<_>>(),
                "kept_secs": kept_secs, "duration_secs": dur, "by": if by_picture { "picture" } else { "speech" },
                "language": lists.as_ref().map(|l| l.language.clone()).ok(),
                "next": "Place each keep range (place with the clip's source in/out at these times), in order, on the timeline; drop the rest. Then cover any jump cuts and check.",
            }))
        }

        ControlCommand::FindMoments { media_id, length, count, include, exclude } => {
            if in_batch {
                return read_in_batch("find_moments");
            }
            let id = klipp_core::MediaId(media_id.parse().map_err(|e| format!("media_id is not a uuid: {e}"))?);
            let pool = ctx.media_pool.read().recovered();
            let item = pool.get(&id).ok_or_else(|| format!("no media item {}", id.0))?;
            let report = klipp_analysis::report::MediaAnalysis::load(&item.path);
            let Some(t) = report.transcript.as_ref() else {
                let state = klipp_analysis::service::status(id).map(|s| format!("{:?}", s.state).to_lowercase()).unwrap_or_else(|| "not asked for".into());
                return Err(format!("{} has no transcript yet (analysis: {state}); analyze it first", item.filename));
            };
            let target = length.unwrap_or(30.0);
            if !(10.0..=90.0).contains(&target) {
                return Err(format!("a length of {target} s: give length from 10 to 90 seconds"));
            }
            let count = count.unwrap_or(5);
            if !(1..=20).contains(&count) {
                return Err(format!("a count of {count}: give count from 1 to 20"));
            }
            let ask = klipp_analysis::shorts::Ask { target_secs: target, min_secs: (target * 0.5).max(8.0), max_secs: (target * 2.0).min(90.0), count, include, exclude };
            // The transcript's language picks the hook words (#2889); with
            // no list for it, moments are found by their shape alone.
            let lists = klipp_core::lang::words(t.language.as_deref());
            let none = klipp_core::lang::Words::none(t.language.as_deref().unwrap_or("?"));
            let found = klipp_analysis::shorts::find(&t.words, &ask, lists.as_deref().unwrap_or(&none));
            let mut text = if found.is_empty() {
                format!("{}: no moment of {:.0}-{:.0} s stands on its own here{}.\n", quoted(&item.filename), ask.min_secs, ask.max_secs, if ask.include.is_empty() && ask.exclude.is_empty() { "" } else { " with those topics" })
            } else {
                format!("{}: {} moments for shorts, best first. Read each, re-rank by what it says, then make_shorts with the ones to keep.\n", quoted(&item.filename), found.len())
            };
            match &lists {
                Ok(l) => text.push_str(&format!("Hooks read in {}.\n", l.language)),
                Err(why) => text.push_str(&format!("Hooks read by their shape alone: {why}.\n")),
            }
            for (k, m) in found.iter().enumerate() {
                let mut hook = m.hook.clone();
                if hook.chars().count() > 90 { hook = hook.chars().take(89).collect::<String>() + "…"; }
                text.push_str(&format!("  {}. {:.2}-{:.2} s ({:.0} s), score {:.2}: {}{}\n", k + 1, m.from_secs, m.to_secs, m.to_secs - m.from_secs, m.score, quoted(&hook), if m.reasons.is_empty() { String::new() } else { format!(" — {}", m.reasons.join(", ")) }));
            }
            let (text, cut) = cut_to_budget_with(&text, 12_000, "ask for fewer");
            Ok(json!({
                "text": text, "cut": cut, "media_id": media_id, "filename": item.filename,
                "moments": found,
                "language": lists.as_ref().map(|l| l.language.clone()).ok(),
                "next": "Look at a moment with klipp_contact_sheet or klipp_frame_at over its range; the full text of each is in moments[].text.",
            }))
        }

        ControlCommand::SearchMusic { query, limit, commercial_only, instrumental, edits_only, licences, listen } => {
            let listen = listen.unwrap_or(Listen::First(0));
            if in_batch {
                return read_in_batch("search_music");
            }
            if !klipp_audio_search::music_available() {
                return Err("music search is not set up: put jamendo_client_id in ~/.config/klipp/keys.toml (or set KLIPP_JAMENDO_CLIENT_ID)".into());
            }
            let licences = licences.iter().map(|l| klipp_audio_search::licence_family(l)).collect::<Result<Vec<_>, _>>()?;
            let mut tracks = klipp_audio_search::search_music_filtered(&query, limit.unwrap_or(12), klipp_audio_search::MusicFilter { commercial_only, instrumental, edits_only, licences })?;
            // Ids asked for by name are heard whether or not the results
            // hold them, after the ranked ones; one the library doesn't
            // know is said, never skipped in silence (#1895).
            let ranked = tracks.len();
            let wanted = listen_ids_outside(&listen, &tracks);
            if !wanted.is_empty() {
                tracks.extend(klipp_audio_search::music_tracks_by_id(&wanted)?);
            }
            let not_found: Vec<String> = listen_ids_outside(&listen, &tracks);
            // The previews asked for heard, side by side, so a candidate is
            // judged before it is imported (#739): the first few, or those
            // named by id (#795).
            let heard = hear_previews(tracks.iter().enumerate().map(|(i, t)| listen.picks(i, &t.id).then(|| t.preview_url.clone())).collect(), listen_to_preview);
            let mut text = format!("{ranked} royalty-free music results for \"{query}\" (Jamendo), best match to the words first:\n");
            if ranked == 0 {
                text.push_str(if klipp_audio_search::music_search_answers_nothing() {
                    "Jamendo's search answered nothing, though its library answers without words: its search isn't working right now, so other words won't help. Try again later, or import a track you have.\n"
                } else {
                    "No track matched these words and filters. Fewer or plainer words (a mood, a genre, an instrument) find more.\n"
                });
            }
            for (i, (t, h)) in tracks.iter().zip(&heard).enumerate() {
                if i == ranked {
                    text.push_str("Asked for by id, outside these results:\n");
                }
                let pace = if t.pace.is_empty() { String::new() } else { format!(", {} pace", t.pace) };
                let no_edits = if klipp_audio_search::forbids_edits(&t.license) { " [no edits: ND forbids cutting, fitting or remixing]" } else { "" };
                let preview_only = if t.download_url.is_empty() { " [preview only: add_music takes the preview MP3]" } else { "" };
                text.push_str(&format!("  {} — {}  ({}, {:.0}s{pace}){}{no_edits}{preview_only}  [{}]\n", t.title, t.artist, t.license, t.duration_secs, if t.commercial_ok { "" } else { " [non-commercial]" }, t.tags.join(", ")));
                match h {
                    Some(Ok(l)) => text.push_str(&format!("      measured (not played): {}\n", l.describe())),
                    Some(Err(e)) => text.push_str(&format!("      not heard: {e}\n")),
                    None => {}
                }
            }
            let results: Vec<serde_json::Value> = tracks.iter().zip(&heard).map(|(t, h)| {
                let mut v = json!({
                    "title": t.title, "artist": t.artist, "track_id": t.id,
                    "duration_secs": t.duration_secs, "license": t.license, "license_url": t.license_url,
                    "commercial_ok": t.commercial_ok, "edits_ok": !klipp_audio_search::forbids_edits(&t.license),
                    "preview_url": t.preview_url, "download_url": t.download_url,
                    "page_url": t.page_url, "tags": t.tags, "pace": t.pace,
                });
                if let Some(Ok(l)) = h {
                    v["heard"] = json!({ "bpm": l.bpm, "beat_confidence": l.beat_confidence, "loudness_db": l.loudness_db, "energy_db": l.energy_db, "shape": l.shape });
                }
                v
            }).collect();
            let (results, by_id) = { let mut r = results; let by_id = r.split_off(ranked.min(r.len())); (r, by_id) };
            if !not_found.is_empty() {
                text.push_str(&format!("No track with id {} in the library: nothing heard for it.\n", not_found.join(", ")));
            }
            let next = if listen.is_none() {
                "Judge candidates before importing: search again with listen: 3 to hear the first three, or listen: [track_id, …] for those you name (tempo, beat, energy over the track). Add one with add_music (copy its title, artist, download_url, license, license_url, page_url). Honour the licence: non-commercial tracks stay out of commercial work, and the credit is kept for you."
            } else {
                "Pick by the brief's energy: a steady or gently building track sits under a calm piece, a driving one under a fast montage. Add one with add_music (copy its title, artist, download_url, license, license_url, page_url). Honour the licence: non-commercial tracks stay out of commercial work, and the credit is kept for you."
            };
            Ok(json!({ "text": text, "results": results, "listened_by_id": by_id, "not_found": not_found, "next": next }))
        }

        ControlCommand::SearchSfx { query, limit, max_secs, commercial_only, listen } => {
            if in_batch {
                return read_in_batch("search_sfx");
            }
            if !klipp_audio_search::sfx_available() {
                return Err("sound-effect search is not set up: put freesound_token in ~/.config/klipp/keys.toml (or set KLIPP_FREESOUND_TOKEN)".into());
            }
            if max_secs.is_some_and(|m| !(m.is_finite() && m > 0.0)) {
                return Err("max_secs is a length in seconds, above zero".into());
            }
            let listen = listen.unwrap_or(Listen::First(0));
            let found = klipp_audio_search::search_sfx_filtered(&query, limit.unwrap_or(12), klipp_audio_search::SfxFilter { max_secs, commercial_only })?;
            let tracks = found.tracks;
            let heard = hear_previews(tracks.iter().enumerate().map(|(i, t)| listen.picks(i, &t.id).then(|| t.preview_url.clone())).collect(), listen_to_sfx);
            let within = max_secs.map(|m| format!(", {m:.1} s or shorter")).unwrap_or_default();
            let cleared = if commercial_only { ", cleared for commercial use" } else { "" };
            let mut text = format!("{} royalty-free sound effects for \"{query}\" (Freesound){within}{cleared}:\n", tracks.len());
            // Freesound matches every word: say when fewer of them found these (#1573).
            if !tracks.is_empty() && found.matched_query != query.trim() {
                text.push_str(&format!("  (nothing matched all of \"{}\"; these match \"{}\")\n", query.trim(), found.matched_query));
            }
            // What add_music would bring: the original when signed in.
            let signed_in = klipp_audio_search::freesound_auth::signed_in().is_some();
            let fetch = if signed_in { "original" } else { "preview" };
            for (t, h) in tracks.iter().zip(&heard) {
                let original = t.original.as_ref().map_or(String::new(), |o| format!("  original {}", o.describe()));
                text.push_str(&format!("  {} — {}  ({}, {:.1}s){}  id {}{original}\n", t.title, t.artist, t.license, t.duration_secs, if t.commercial_ok { "" } else { " [non-commercial]" }, t.id));
                match h {
                    Some(Ok(l)) => text.push_str(&format!("      measured (not played): {}\n", l.describe())),
                    Some(Err(e)) => text.push_str(&format!("      not heard: {e}\n")),
                    None => {}
                }
            }
            let results: Vec<serde_json::Value> = tracks.iter().zip(&heard).map(|(t, h)| {
                let mut v = json!({
                    "title": t.title, "artist": t.artist, "track_id": t.id,
                    "duration_secs": t.duration_secs, "license": t.license, "license_url": t.license_url,
                    "commercial_ok": t.commercial_ok, "preview_url": t.preview_url, "download_url": t.download_url,
                    "page_url": t.page_url, "tags": t.tags,
                    "original": t.original.as_ref().map(|o| json!({ "format": o.kind, "sample_rate": o.sample_rate, "channels": o.channels, "bit_depth": o.bit_depth, "bitrate_kbps": o.bitrate_kbps, "bytes": o.bytes, "described": o.describe() })),
                    "download": fetch,
                });
                if let Some(Ok(l)) = h {
                    v["heard"] = json!({ "secs": l.secs, "peak_secs": l.peak_secs, "loudness_db": l.loudness_db, "peak_db": l.peak_db });
                }
                v
            }).collect();
            let brings = if signed_in {
                "it brings the original recording (signed in to Freesound); quality preview takes the preview instead"
            } else {
                "it brings Freesound's preview MP3, not the original; freesound_sign_in, with the person, brings originals"
            };
            Ok(json!({ "text": text, "results": results, "signed_in": signed_in, "next": format!("Hear candidates with listen (a count, or [track_id, …]): a sound's length and when it peaks say where it goes, the peak on the cut: place it with sync_source_secs set to its heard.peak_secs and at on the cut. Add one with add_music (it takes a sound effect just the same: pass title, artist, preview_url, license, license_url, page_url); {brings}. Its reply measures the file it brought. The credit is kept; honour the licence.") }))
        }

        ControlCommand::AddMusic { title, artist, track_id, download_url, preview_url, license, license_url, page_url, tracks, quality, max_secs } => {
            if in_batch {
                return Err("add_music downloads and imports a file; send it on its own, not in a batch (it takes many at once as tracks)".into());
            }
            if tracks.is_empty() {
                return add_one_track(ctx, MusicPick { title, artist, track_id, download_url, preview_url, license, license_url, page_url, quality, max_secs });
            }
            // Many at once (#1587): each answered on its own, in the order
            // given; one that fails doesn't stop the rest. Fifteen effects
            // took fifteen calls.
            let picks: Vec<MusicPick> = tracks
                .into_iter()
                .map(|mut pick| {
                    pick.quality = pick.quality.or_else(|| quality.clone());
                    pick.max_secs = pick.max_secs.or(max_secs);
                    pick
                })
                .collect();
            let titles: Vec<String> = picks.iter().map(|p| p.title.clone()).collect();
            let mut results = Vec::with_capacity(picks.len());
            let mut failed = 0;
            for (title, added) in titles.into_iter().zip(add_tracks(ctx, picks)) {
                match added {
                    Ok(v) => results.push(json!({ "title": title, "media_id": v["media_id"], "already_imported": v["already_imported"] == true, "job_id": v["job_id"], "attribution": v["attribution"] })),
                    Err(why) => {
                        failed += 1;
                        results.push(json!({ "title": title, "error": why }));
                    }
                }
            }
            let done = results.len() - failed;
            let text = if failed == 0 { format!("{done} track{} added to the media pool", if done == 1 { "" } else { "s" }) } else { format!("{done} of {} tracks added; {failed} could not be", results.len()) };
            Ok(json!({
                "text": text,
                "added": done,
                "failed": failed,
                "results": results,
                "next": "Place each on an audio track (place marks it music, or sfx for an effect) and duck it under any speech. The credits are saved beside the files for your export notes.",
            }))
        }

        ControlCommand::FreesoundSignIn { code, sign_out } => {
            if in_batch {
                return Err("freesound_sign_in waits on the browser; send it on its own".into());
            }
            freesound_sign_in(code.as_deref(), sign_out)
        }

        ControlCommand::Beats { media_id, target_secs, skip_intro, at_secs, track } => {
            if in_batch {
                return read_in_batch("beats");
            }
            let id = klipp_core::MediaId(media_id.parse().map_err(|e| format!("media_id is not a uuid: {e}"))?);
            let (path, filename, has_audio, duration) = {
                let pool = ctx.media_pool.read().recovered();
                let item = pool.get(&id).ok_or_else(|| format!("no media item {}", id.0))?;
                (item.path.clone(), item.filename.clone(), item.has_audio, item.duration.to_secs_f64())
            };
            if !has_audio {
                return Err(format!("{filename} has no sound to find a beat in"));
            }
            if target_secs.is_some_and(|t| !t.is_finite() || t <= 0.0) {
                return Err("target_secs must be a length in seconds above 0".into());
            }
            // Kept in the analysis store too, so the next-step hint can tell
            // whether the cut is on these beats without reading them again.
            let b = klipp_analysis::beats::read_and_cache(std::path::Path::new("ffmpeg"), &path)?;
            let text = if b.confidence < 0.3 {
                format!("{filename}: no clear beat (match {:.0}%). Probably speech or ambience, not music.", b.confidence * 100.0)
            } else {
                format!("{filename}: {:.0} BPM, match {:.0}%, {} beats over the read. Cut or place on a beat time.", b.bpm, b.confidence * 100.0, b.beat_times.len())
            };
            // The grid, not the list: the first beat and the interval say
            // where every beat is, and a few are given to check the drift.
            let first = b.beat_times.first().copied().unwrap_or(0.0);
            let interval: f64 = if b.bpm > 0.0 { 60.0 / b.bpm as f64 } else { 0.0 };
            let first_beats: Vec<f64> = b.beat_times.iter().take(32).map(|t| (t * 1000.0).round() / 1000.0).collect();
            let last = b.beat_times.last().copied().unwrap_or(first);
            let drift = if b.beat_times.len() > 1 && interval > 0.0 { last - (first + interval * (b.beat_times.len() - 1) as f64) } else { 0.0 };
            let text = format!("{text}\nFirst beat at {first:.3} s, then every {interval:.4} s ({:.1} s a bar of four); beat n = {first:.3} + n × {interval:.4}, drifting {drift:+.2} s by the end of the read. The first {} beats: {}", interval * 4.0, first_beats.len(), first_beats.iter().map(|t| format!("{t:.2}")).collect::<Vec<_>>().join(" "));
            let mut v = json!({ "text": text, "media_id": media_id, "bpm": b.bpm, "confidence": b.confidence, "first_beat_secs": first, "beat_interval_secs": interval, "bar_secs": interval * 4.0, "beats_read": b.beat_times.len(), "drift_secs": drift, "first_beats": first_beats, "next": "Cut on beat n = first + n × interval; a shot of two bars is 8 beats. style_profile reads a whole reference at once." });
            // Music: its sections and energy, and a fit to a length (#503).
            if b.confidence >= 0.3 {
                music_shape(&mut v, &path, id, duration, &b, target_secs, skip_intro, at_secs.unwrap_or(0.0), track.as_deref())?;
            } else if target_secs.is_some() {
                return Err(format!("{filename} has no clear beat to fit by bars"));
            }
            Ok(v)
        }

        ControlCommand::StyleProfile { media_id } => {
            if in_batch {
                return read_in_batch("style_profile");
            }
            let id = klipp_core::MediaId(media_id.parse().map_err(|e| format!("media_id is not a uuid: {e}"))?);
            let (path, filename, dur, has_audio, item) = {
                let pool = ctx.media_pool.read().recovered();
                let item = pool.get(&id).ok_or_else(|| format!("no media item {}", id.0))?;
                (item.path.clone(), item.filename.clone(), item.duration.to_secs_f64(), item.has_audio, item.clone())
            };
            let report = klipp_analysis::report::MediaAnalysis::load(&path);
            let Some(shots) = report.shots.as_ref() else {
                let state = klipp_analysis::service::status(id).map(|s| format!("{:?}", s.state).to_lowercase()).unwrap_or_else(|| "not asked for".into());
                return Err(format!("{filename} has no shot analysis yet (analysis: {state}); analyse the reference first, then read its style"));
            };
            let shot_pairs: Vec<(f64, f64)> = shots.shots.iter().map(|s| (s.start_secs, s.end_secs)).collect();
            let sdur = if shots.duration_secs > 0.0 { shots.duration_secs } else { dur };
            let beats = if has_audio {
                klipp_analysis::beats::detect(std::path::Path::new("ffmpeg"), &path, 0.0).unwrap_or(klipp_analysis::beats::BeatData { bpm: 0.0, confidence: 0.0, beat_times: Vec::new() })
            } else {
                klipp_analysis::beats::BeatData { bpm: 0.0, confidence: 0.0, beat_times: Vec::new() }
            };
            let cuts = style_cut_summary(&shot_pairs, &shots.boundaries, sdur, &beats);

            // Look: measure a spread of frames off the file through the scopes.
            let n = 8usize;
            let (mut black, mut mid, mut white, mut sat, mut warm, mut cnt) = (0.0, 0.0, 0.0, 0.0, 0.0, 0.0);
            let mut measures: Vec<klipp_color::measure::FrameMeasure> = Vec::new();
            for i in 0..n {
                let t = (i as f64 + 0.5) / n as f64 * dur;
                if let Ok((data, w, h)) = decode_frame_rgba(&path, t) {
                    let faces: Vec<[f32; 4]> = report.framing.as_ref().and_then(|f| f.people_at(t, 1.5).map(|s| face_or_head_regions(f, s))).unwrap_or_default();
                    measures.push(klipp_color::measure::measure_frame(&data, w, h, &faces));
                    let st = frame_stats(&data, w, h, t);
                    let g = |a: &str, b: &str| st.get(a).and_then(|x| x.get(b)).and_then(|x| x.as_f64()).unwrap_or(0.0);
                    black += g("luma_ire", "black");
                    mid += g("luma_ire", "mid");
                    white += g("luma_ire", "white");
                    sat += st.get("saturation_pct").and_then(|x| x.as_f64()).unwrap_or(0.0);
                    warm += g("rgb_balance", "red") - g("rgb_balance", "blue");
                    cnt += 1.0;
                }
            }
            let look = if cnt > 0.0 {
                let (black, mid, white, sat, warm) = (black / cnt, mid / cnt, white / cnt, sat / cnt, warm / cnt * 100.0);
                let contrast = white - black;
                let tone = if warm > 3.0 { "warm" } else if warm < -3.0 { "cool" } else { "neutral" };
                let punch = if contrast > 75.0 { "high-contrast" } else if contrast < 45.0 { "flat" } else { "medium-contrast" };
                let col = if sat > 45.0 { "saturated" } else if sat < 20.0 { "muted" } else { "natural" };
                json!({ "black_ire": black.round(), "mid_ire": mid.round(), "white_ire": white.round(), "contrast_ire": contrast.round(), "saturation_pct": sat.round(), "warmth": (warm.round()), "summary": format!("{tone}, {punch}, {col}"), "look_target": klipp_color::measure::LookTarget::from_measures(&format!("like {filename}"), &measures) })
            } else {
                json!(null)
            };
            let mut response = style_profile_response(&filename, &media_id, cuts, &beats, look,
                StylePacingInput { shots, motion: report.motion.as_ref(), sheet: report.screen_beatsheet(&item) });
            if report.motion.as_ref().is_none_or(|m| m.overall_mean().is_none())
                && klipp_analysis::service::status(id).is_some_and(|s| matches!(s.state, klipp_analysis::service::State::Queued | klipp_analysis::service::State::Running)) {
                response["next"] = json!("Motion analysis is queued or running; wait for it to finish, then read style_profile again. Do not queue a second analysis.");
                for pointer in ["/text", "/guidance", "/pacing_evidence/guidance"] {
                    if let Some(value)=response.pointer_mut(pointer) {
                        if let Some(text)=value.as_str() {
                            *value=json!(text.replace("Re-analyse the reference and check that its video stream decodes.", "Motion analysis is still in progress; wait for completion.")
                                .replace("Re-analyse the reference to populate missing or outdated analysis.", "Motion analysis is still in progress; wait for completion."));
                        }
                    }
                }
            }
            Ok(response)
        }

        ControlCommand::CutPoints { media_id, near_secs, from_secs, to_secs } => {
            if in_batch {
                return read_in_batch("cut_points");
            }
            let id = klipp_core::MediaId(media_id.parse().map_err(|e| format!("media_id is not a uuid: {e}"))?);
            let pool = ctx.media_pool.read().recovered();
            let item = pool.get(&id).ok_or_else(|| format!("no media item {}", id.0))?;
            let report = klipp_analysis::report::MediaAnalysis::load(&item.path);
            let dur = item.duration.to_secs_f64();
            let (a, b) = (from_secs.unwrap_or(0.0), to_secs.unwrap_or(dur));
            let words: Vec<(f64, f64, String)> = report.transcript.as_ref().map(|t| t.words.iter().map(|w| (w.start_secs, w.end_secs, w.text.clone())).collect()).unwrap_or_default();
            let segments: Vec<(f64, f64, String)> = report.transcript.as_ref().map(|t| t.segments.iter().map(|s| (s.start_secs, s.end_secs, s.text.clone())).collect()).unwrap_or_default();
            let silences: Vec<(f64, f64)> = report.audio.as_ref().map(|au| au.silences.iter().map(|s| (s.start_secs, s.end_secs)).collect()).unwrap_or_default();
            let shots: Vec<f64> = report.shots.as_ref().map(|s| s.boundaries.clone()).unwrap_or_default();
            if words.is_empty() && segments.is_empty() && silences.is_empty() && shots.is_empty() {
                let state = klipp_analysis::service::status(id).map(|s| format!("{:?}", s.state).to_lowercase()).unwrap_or_else(|| "not asked for".into());
                return Err(format!("{} has no transcript, silence or shot analysis yet (analysis: {state}); analyze it, and see analysis_status", item.filename));
            }
            let mut v = cut_points(&words, &segments, &silences, &shots, near_secs, (a, b));
            v["media_id"] = json!(media_id);
            v["filename"] = json!(item.filename);
            v["next"] = json!("Cut on a strength-3 pause where you can; a strength-2 full stop or shot change is clean too. Trim or place to the point's secs. Then check.");
            Ok(v)
        }

        ControlCommand::PrepareCut { from_secs, to_secs, near_secs, intent, max_candidates } => {
            if in_batch { return read_in_batch("prepare_cut"); }
            cut_prep::prepare(ctx, from_secs, to_secs, near_secs, intent, max_candidates)
        }

        _ => Err("internal: a request was routed to the wrong area".into()),
    }
}

use klipp_document::ops::MUSIC_JOIN_CROSSFADE_SECS as JOIN_CROSSFADE_SECS;

/// A music track's sections and energy over its whole length, added to
/// a beats read (#503), and with `target` a fit to that length by whole
/// bars, as place ops from `at` on `track`.
#[allow(clippy::too_many_arguments)]
fn music_shape(v: &mut serde_json::Value, path: &std::path::Path, id: klipp_core::MediaId, duration: f64, beats: &klipp_analysis::beats::BeatData, target: Option<f64>, skip_intro: bool, at: f64, track: Option<&str>) -> Result<(), String> {
    use klipp_analysis::music_structure as music;
    const SR: u32 = 22_050;
    let pcm = klipp_analysis::audio_sync::decode_mono_pcm(std::path::Path::new("ffmpeg"), path, SR, 0.0, duration.clamp(1.0, 1800.0))?;
    let Some(shape) = music::analyse(&pcm, SR, beats) else { return Ok(()) };
    let kind = |k: music::SectionKind| serde_json::to_value(k).ok().and_then(|v| v.as_str().map(str::to_string)).unwrap_or_default();
    let said: Vec<String> = shape.sections.iter().map(|s| format!("{} {:.1}-{:.1} s (energy {:.0}%)", kind(s.kind), s.start_secs, s.end_secs, s.energy * 100.0)).collect();
    let mut text = v["text"].as_str().unwrap_or_default().to_string();
    text.push_str(&format!("\nSections, on phrases of four bars: {}.", said.join("; ")));
    v["sections"] = json!(shape.sections);
    v["bar_lines"] = json!(shape.bars.iter().map(|t| (t * 1000.0).round() / 1000.0).collect::<Vec<_>>());
    v["bar_energy"] = json!(shape.energy.iter().map(|e| (e * 100.0).round() / 100.0).collect::<Vec<_>>());
    if let Some(target) = target {
        let from = if skip_intro { music::intro_end(&shape) } else { None };
        let fitted = match from { Some(start) => music::fit_from(&shape, target, start), None => music::fit(&shape, target) };
        let fit = fitted.ok_or_else(|| format!("the track ({duration:.1} s) cannot be fitted to {target:.1} s by whole bars: it needs a first and last phrase and room between"))?;
        match (skip_intro, from) {
            (true, Some(start)) => text.push_str(&format!("\nThe intro (0.0-{start:.1} s) is left out: the fit starts on the music.")),
            (true, None) => text.push_str("\nThe track has no intro section to leave out; fitted from its start."),
            _ => {}
        }
        let track_ref = match track {
            Some(t) => match t.parse::<usize>() {
                Ok(i) => klipp_document::ops::TrackRef::Index(i),
                Err(_) => klipp_document::ops::TrackRef::Kind(t.to_string()),
            },
            None => klipp_document::ops::TrackRef::Kind("audio".into()),
        };
        let ops: Vec<serde_json::Value> = klipp_document::ops::fitted_music_ops(id, track_ref, at, &fit.segments, None)
            .into_iter()
            .map(|op| serde_json::to_value(op).unwrap_or_default())
            .collect();
        let joins = fit.segments.len().saturating_sub(1);
        let how = match fit.bars_changed {
            0 => "already that long".to_string(),
            n if n < 0 => format!("{} bars taken out", -n),
            n => format!("{n} bars repeated"),
        };
        text.push_str(&format!(
            "\nFitted to {:.2} s ({how}{}): play {} back to back. Apply the ops as they are, in one apply: they place it{}.",
            fit.length_secs,
            fit.join_secs.map(|j| format!(", the join at {j:.2} s")).unwrap_or_default(),
            fit.segments.iter().map(|(a, b)| format!("{a:.2}-{b:.2} s")).collect::<Vec<_>>().join(" then "),
            if joins > 0 { format!(" and crossfade {} over {JOIN_CROSSFADE_SECS:.2} s", if joins == 1 { "the join" } else { "each join" }) } else { String::new() }
        ));
        v["fit"] = json!(fit);
        v["ops"] = json!(ops);
        v["next"] = json!("apply the ops as they are, in one apply: they place the fitted track and crossfade its joins");
    }
    v["text"] = json!(text);
    Ok(())
}

/// Download one searched track and import it, its licence and credit
/// kept beside the file.
/// Where a library download goes (#1893): into a saved project's own
/// folder, where a save would bring it (`<project>/media/audio`), its
/// credit beside it, so the project holds it from the start; for a
/// project never saved, the kept folder, from which its first save
/// adopts it.
fn music_destination(project: Option<&std::path::Path>) -> std::path::PathBuf {
    match project {
        Some(dir) => dir.join("media").join("audio"),
        None => klipp_audio_search::download_dir(),
    }
}

/// The ids `listen` names that none of `tracks` has (#1895).
fn listen_ids_outside(listen: &Listen, tracks: &[klipp_audio_search::Track]) -> Vec<String> {
    match listen {
        Listen::Ids(ids) => ids.iter().map(|i| i.trim().to_string()).filter(|i| !i.is_empty() && !tracks.iter().any(|t| t.id == *i)).collect(),
        Listen::First(_) => Vec::new(),
    }
}

fn add_one_track(ctx: &ControlContext, pick: MusicPick) -> Result<serde_json::Value, String> {
    let ready = prepare_track(pick)?;
    let project = ctx.shared.project.lock().recovered().path.clone();
    let path = download_prepared(&ready, project.as_deref())?;
    finish_track(ctx, ready, &path)
}

/// How many picks of one `add_music` download at once (#2578): a
/// library's file server sends each at its own slow pace, so four
/// previews one after another took four times one.
const DOWNLOADS_AT_ONCE: usize = 4;

/// The picks of one `add_music` (#1587), each answered on its own and in
/// the order given: each made ready in turn, with any call to the
/// library's API it needs, then up to [`DOWNLOADS_AT_ONCE`] of their
/// files fetched at a time, then each imported in turn.
fn add_tracks(ctx: &ControlContext, picks: Vec<MusicPick>) -> Vec<Result<serde_json::Value, String>> {
    let ready: Vec<Result<ReadyTrack, String>> = picks.into_iter().map(prepare_track).collect();
    let project = ctx.shared.project.lock().recovered().path.clone();
    let paths = each_at_once(&ready, DOWNLOADS_AT_ONCE, |r| r.as_ref().map_err(Clone::clone).and_then(|r| download_prepared(r, project.as_deref())));
    ready.into_iter().zip(paths).map(|(r, path)| finish_track(ctx, r?, &path?)).collect()
}

/// `run` on each of `items`, at most `at_once` at a time, its results in
/// the order of `items`.
fn each_at_once<T: Sync, R: Send>(items: &[T], at_once: usize, run: impl Fn(&T) -> R + Sync) -> Vec<R> {
    let next = std::sync::atomic::AtomicUsize::new(0);
    let done: Vec<std::sync::Mutex<Option<R>>> = items.iter().map(|_| std::sync::Mutex::new(None)).collect();
    std::thread::scope(|s| {
        for _ in 0..at_once.clamp(1, items.len().max(1)) {
            s.spawn(|| loop {
                let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let Some(item) = items.get(i) else { break };
                let r = run(item);
                *done[i].lock().recovered() = Some(r);
            });
        }
    });
    done.into_iter().map(|r| r.into_inner().recovered().expect("each item is run")).collect()
}

/// A pick checked and made ready to download: the track, what is brought
/// of it, and the sign-in it is brought with.
struct ReadyTrack {
    track: klipp_audio_search::Track,
    choice: &'static str,
    freesound: bool,
    signed_in: bool,
    bearer: Option<String>,
    max_secs: Option<f64>,
}

/// `pick` checked, and what a download of it needs from the library
/// asked for: an original's details and the sign-in's token.
fn prepare_track(pick: MusicPick) -> Result<ReadyTrack, String> {
    let MusicPick { title, artist, track_id, download_url, preview_url, license, license_url, page_url, quality, max_secs } = pick;
    if max_secs.is_some_and(|s| !(s > 0.0 && s.is_finite())) {
        return Err("max_secs is a length in seconds, above zero".into());
    }
    // A Freesound sound comes as its original when signed in (#1894).
    let freesound = [&page_url, &preview_url].iter().any(|u| u.contains("freesound.org"));
    let signed_in = klipp_audio_search::freesound_auth::signed_in().is_some();
    let choice = download_choice(freesound, signed_in, quality.as_deref())?;
    let source = if freesound { klipp_audio_search::Source::Freesound } else { klipp_audio_search::Source::JamendoMusic };
    // A preview asked for is the preview (#2578): a library track with a
    // download as well came whole, several times the bytes. Left out, a
    // music track still comes as its library offers it.
    let asked_preview = quality.as_deref().map(str::trim) == Some("preview") && !preview_url.is_empty();
    let download_url = if asked_preview { String::new() } else { download_url };
    let mut track = klipp_audio_search::Track {
        source,
        id: track_id, title, artist,
        duration_secs: 0.0, license, license_url,
        commercial_ok: true, preview_url, download_url, page_url, image_url: String::new(), tags: Vec::new(), pace: String::new(), original: None,
    };
    let bearer = if choice == "original" {
        // What the original is, from the library: a pick carries only
        // what a search printed.
        track.original = klipp_audio_search::freesound_sound(&track.id)?.original;
        Some(klipp_audio_search::freesound_auth::access_token()?)
    } else {
        None
    };
    Ok(ReadyTrack { track, choice, freesound, signed_in, bearer, max_secs })
}

/// `ready`'s file, downloaded where `project` keeps its music.
fn download_prepared(ready: &ReadyTrack, project: Option<&std::path::Path>) -> Result<std::path::PathBuf, String> {
    let fetch = |dir: &std::path::Path| match &ready.bearer {
        Some(b) => klipp_audio_search::download_original(&ready.track, dir, b),
        None => klipp_audio_search::download_track_up_to(&ready.track, dir, ready.max_secs),
    };
    fetch(&music_destination(project))
        // A project folder that can't be written to (read-only, gone):
        // the kept folder, and the next save adopts from there.
        .or_else(|e| if project.is_some() { fetch(&klipp_audio_search::download_dir()) } else { Err(e) })
}

/// `ready`, downloaded to `path`, measured and imported: the reply.
fn finish_track(ctx: &ControlContext, ready: ReadyTrack, path: &std::path::Path) -> Result<serde_json::Value, String> {
    let ReadyTrack { track, choice, freesound, signed_in, .. } = ready;
    let (title, artist, license) = (track.title.clone(), track.artist.clone(), track.license.clone());
    let download = klipp_audio_search::Download::measure(path, if choice == "original" { "original" } else if freesound || track.download_url.is_empty() { "preview" } else { "download" });
    let mut v = handle(ctx, ControlCommand::import_one(path.to_string_lossy().to_string(), true), &mut None)?;
    v["text"] = json!(format!("Added \"{title}\" by {artist} ({license}) to the media pool as the {}. Place it on an audio track (place marks it music) and duck it under speech.", download.describe(), license = if license.is_empty() { "licence with the file".to_string() } else { license }));
    v["attribution"] = json!(track.attribution());
    v["download"] = json!(download);
    v["next"] = json!(if freesound && !signed_in {
        "Place it on an audio track (place marks it music, or sfx for an effect) and duck it under any speech. This is Freesound's preview; freesound_sign_in brings originals. The credit is saved beside the file for your export notes."
    } else {
        "Place it on an audio track (place marks it music, or sfx for an effect) and duck it under any speech. The credit is saved beside the file for your export notes."
    });
    Ok(v)
}

#[cfg(test)]
mod parallel_download_tests {
    use super::*;
    use std::io::{Read, Write};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    /// A file server that sends each file slowly, as a library's does,
    /// counts the most downloads it had going at once, and keeps the
    /// request line of each; a path with "missing" in it is not found.
    fn slow_server() -> (String, Arc<AtomicUsize>, Arc<std::sync::Mutex<Vec<String>>>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let (going, most) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
        let (seen, asked) = (most.clone(), Arc::new(std::sync::Mutex::new(Vec::new())));
        let lines = asked.clone();
        std::thread::spawn(move || {
            for s in listener.incoming() {
                let Ok(mut s) = s else { return };
                let (going, most, lines) = (going.clone(), most.clone(), lines.clone());
                std::thread::spawn(move || {
                    let mut req = [0u8; 2048];
                    let n = s.read(&mut req).unwrap_or(0);
                    let line = String::from_utf8_lossy(&req[..n]).lines().next().unwrap_or_default().to_string();
                    lines.lock().unwrap().push(line.clone());
                    if line.contains("missing") {
                        let _ = write!(s, "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                        return;
                    }
                    let now = going.fetch_add(1, Ordering::SeqCst) + 1;
                    most.fetch_max(now, Ordering::SeqCst);
                    let body = vec![0x55u8; 8192];
                    let _ = write!(s, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
                    // A pause before each piece but the first, and the
                    // download counted done with its last byte: the next
                    // of a run one at a time can't overlap it.
                    for (k, piece) in body.chunks(1024).enumerate() {
                        if k > 0 {
                            std::thread::sleep(std::time::Duration::from_millis(75));
                        }
                        let _ = s.write_all(piece);
                    }
                    going.fetch_sub(1, Ordering::SeqCst);
                });
            }
        });
        (base, seen, asked)
    }

    fn pick(base: &str, name: &str) -> MusicPick {
        MusicPick { title: name.into(), artist: "a".into(), track_id: name.into(), preview_url: format!("{base}/{name}.mp3"), license: "CC0".into(), ..Default::default() }
    }

    /// #2578: the files of one add_music come several at once, not one
    /// after another, each answered in the order asked; one not found is
    /// its own failure and the rest still come.
    #[test]
    fn several_picks_download_at_once_and_answer_in_order() {
        let (base, most, _) = slow_server();
        let project = std::env::temp_dir().join(format!("klipp-add-music-at-once-{}", uuid::Uuid::new_v4()));
        let ready: Vec<_> = ["one", "two", "missing", "four", "five"].iter().map(|n| prepare_track(pick(&base, n))).collect();
        let started = std::time::Instant::now();
        let got = each_at_once(&ready, DOWNLOADS_AT_ONCE, |r| r.as_ref().map_err(Clone::clone).and_then(|r| download_prepared(r, Some(&project))));
        let took = started.elapsed();
        let names: Vec<Option<String>> = got.iter().map(|r| r.as_ref().ok().and_then(|p| p.file_name()).map(|n| n.to_string_lossy().into_owned())).collect();
        let _ = std::fs::remove_dir_all(&project);
        assert!(most.load(Ordering::SeqCst) >= 3, "at most {} at once", most.load(Ordering::SeqCst));
        assert!(names[2].is_none(), "the one not found fails: {:?}", got[2]);
        for (i, name) in ["one", "two", "four", "five"].iter().zip([0, 1, 3, 4]).map(|(n, i)| (i, *n)) {
            assert!(names[i].as_deref().is_some_and(|f| f.contains(name)), "answer {i} is {name}'s: {names:?}");
        }
        // Each takes about 0.5 s alone; one after another, four took 2.1 s.
        assert!(took < std::time::Duration::from_millis(1300), "{took:?} for four files");
    }

    /// A library track with a download and a preview: the preview asked
    /// for is the one fetched, and said to be; left to its default, the
    /// track comes as the library offers it, its download.
    #[test]
    fn a_preview_asked_for_fetches_the_preview_url() {
        let (base, _, asked) = slow_server();
        let project = std::env::temp_dir().join(format!("klipp-add-music-preview-{}", uuid::Uuid::new_v4()));
        let song = |quality: Option<&str>| MusicPick { download_url: format!("{base}/whole.mp3"), preview_url: format!("{base}/short.mp3"), quality: quality.map(Into::into), ..pick(&base, "song") };
        let fetched = |quality: Option<&str>| {
            asked.lock().unwrap().clear();
            let ready = prepare_track(song(quality)).unwrap();
            download_prepared(&ready, Some(&project)).unwrap();
            (asked.lock().unwrap().clone(), ready.track.download_url.is_empty())
        };
        let (lines, said_preview) = fetched(Some("preview"));
        assert!(lines.len() == 1 && lines[0].contains("/short.mp3"), "the preview: {lines:?}");
        assert!(said_preview, "and it is said to be the preview");
        let (lines, _) = fetched(None);
        assert!(lines.len() == 1 && lines[0].contains("/whole.mp3"), "left to its default, the download: {lines:?}");
        let _ = std::fs::remove_dir_all(&project);
    }

    /// The order holds however long each one takes.
    #[test]
    fn each_at_once_keeps_the_order() {
        let items: Vec<u64> = (0..9).collect();
        let back = each_at_once(&items, 4, |&n| {
            std::thread::sleep(std::time::Duration::from_millis((9 - n) * 5));
            n * 10
        });
        assert_eq!(back, (0..9).map(|n| n * 10).collect::<Vec<_>>());
        assert!(each_at_once(&Vec::<u64>::new(), 4, |&n| n).is_empty());
    }
}

#[cfg(test)]
mod music_destination_tests {
    use super::*;

    /// #1893: a download for a saved project goes where its save would
    /// have brought it, so the project holds it at once and a save has
    /// nothing to move; one never saved keeps the kept folder.
    #[test]
    fn a_download_goes_where_the_projects_save_would_put_it() {
        let project = std::path::Path::new("/films/From-Source-to-Sea/From-Source-to-Sea.klipp");
        let kept = klipp_audio_search::download_dir();
        let rel = klipp_media::made::made_relative(&kept.join("song.mp3")).expect("the kept folder is made media");
        let adopted = project.join("media").join(rel);
        assert_eq!(Some(music_destination(Some(project)).as_path()), adopted.parent(), "beside what a save adopts");
        assert_eq!(music_destination(None), kept);
    }
}

/// A sign-in in progress: waiting on the browser, or how it ended.
enum SignIn {
    Waiting,
    Done(Result<Option<String>, String>),
}

fn pending_sign_in() -> &'static std::sync::Mutex<Option<SignIn>> {
    static PENDING: std::sync::OnceLock<std::sync::Mutex<Option<SignIn>>> = std::sync::OnceLock::new();
    PENDING.get_or_init(Default::default)
}

/// `freesound_sign_in` (#1894): sign out; finish with a pasted code; or
/// start in the browser, Freesound's redirect taken by a listener on the
/// sign-in's own port, and answer at once. Asked again, how it went.
fn freesound_sign_in(code: Option<&str>, sign_out: bool) -> Result<serde_json::Value, String> {
    use klipp_audio_search::freesound_auth as auth;
    if sign_out {
        auth::sign_out()?;
        *pending_sign_in().lock().unwrap_or_else(|e| e.into_inner()) = None;
        return Ok(json!({ "signed_in": false, "text": "Signed out of Freesound: sounds come as previews." }));
    }
    let client = auth::Client::from_keys().ok_or_else(|| format!(
        "Freesound sign-in needs the person's own API credential: make one at https://freesound.org/apiv2/apply with the callback URL {}, and put freesound_client_id and freesound_client_secret in ~/.config/klipp/keys.toml",
        auth::REDIRECT_URI
    ))?;
    let signed = |name: Option<String>| json!({ "signed_in": true, "username": name, "text": format!("Signed in to Freesound{}: sounds come as their originals.", name.as_ref().map_or(String::new(), |n| format!(" as {n}"))) });
    if let Some(code) = code.filter(|c| !c.trim().is_empty()) {
        let tokens = auth::finish_sign_in(&client, code)?;
        *pending_sign_in().lock().unwrap_or_else(|e| e.into_inner()) = None;
        return Ok(signed(tokens.username));
    }
    let mut pending = pending_sign_in().lock().unwrap_or_else(|e| e.into_inner());
    match pending.take() {
        Some(SignIn::Waiting) => {
            *pending = Some(SignIn::Waiting);
            return Ok(json!({ "signed_in": false, "waiting": true, "text": "Waiting for the approval in the browser.", "next": "Ask the person to approve in the browser, then ask again. If Freesound shows a code instead, pass it as code." }));
        }
        Some(SignIn::Done(Ok(name))) => return Ok(signed(name)),
        Some(SignIn::Done(Err(e))) => return Err(format!("the Freesound sign-in did not finish: {e}. If Freesound showed a code, pass it as code; else ask again to start over")),
        None => {}
    }
    if let Some(t) = auth::signed_in() {
        return Ok(signed(t.username));
    }
    let state = auth::new_state();
    let url = client.authorize_url(&state);
    // Listening before the browser opens, so the redirect can't come back
    // to nobody.
    *pending = Some(SignIn::Waiting);
    drop(pending);
    let (ready_tx, ready_rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let outcome = auth::await_redirect_signalling(&state, std::time::Duration::from_secs(300), || { let _ = ready_tx.send(()); })
            .and_then(|code| auth::finish_sign_in(&client, &code))
            .map(|t| t.username);
        *pending_sign_in().lock().unwrap_or_else(|e| e.into_inner()) = Some(SignIn::Done(outcome));
    });
    let listening = ready_rx.recv_timeout(std::time::Duration::from_secs(2)).is_ok();
    let opened = auth::open_browser(&url).is_ok();
    Ok(json!({
        "signed_in": false, "waiting": listening, "url": url, "redirect_uri": auth::REDIRECT_URI, "browser_opened": opened,
        "text": if opened { "The Freesound approval page is open in the browser." } else { "Open this page in a browser to approve the sign-in." },
        "next": "Ask the person to approve the sign-in, then freesound_sign_in again to see it finished. If Freesound shows a code instead of coming back, pass it as code.",
    }))
}

/// Which file an import fetches (#1894): a Freesound sound's original
/// when signed in or asked for, its preview when asked or signed out; a
/// music library's track as it offers it. Asking for an original that
/// can't be had is refused, never quietly a preview.
fn download_choice(freesound: bool, signed_in: bool, asked: Option<&str>) -> Result<&'static str, String> {
    match (asked.map(str::trim), freesound) {
        (Some("original"), false) => Err("only a Freesound sound comes as an original; leave quality out for a music track".into()),
        (Some("original"), true) if !signed_in => Err("an original needs a Freesound sign-in: freesound_sign_in, then add it again (or quality preview for the preview)".into()),
        (Some("original"), true) => Ok("original"),
        (Some("preview"), _) => Ok("preview"),
        (None, true) if signed_in => Ok("original"),
        (None, _) => Ok("preview"),
        (Some(other), _) => Err(format!("quality is original or preview, not {other:?}")),
    }
}

#[cfg(test)]
mod download_choice_tests {
    use super::*;

    /// #1894: the original when signed in or asked, the preview when asked
    /// or signed out; an original that can't be had is refused, never a
    /// quiet preview.
    #[test]
    fn an_import_fetches_the_original_only_where_it_can() {
        assert_eq!(download_choice(true, true, None), Ok("original"));
        assert_eq!(download_choice(true, false, None), Ok("preview"));
        assert_eq!(download_choice(true, true, Some("preview")), Ok("preview"));
        assert!(download_choice(true, false, Some("original")).unwrap_err().contains("freesound_sign_in"));
        assert!(download_choice(false, true, Some("original")).unwrap_err().contains("only a Freesound sound"));
        assert_eq!(download_choice(false, true, None), Ok("preview"), "music: as the library offers it");
        assert!(download_choice(true, true, Some("lossless")).is_err());
    }
}

#[cfg(test)]
mod listen_by_id_tests {
    use super::*;

    /// #1895: an id asked for by name that the results don't hold is
    /// fetched on its own and heard, or said not found; ids the results
    /// hold, and a listen by count, ask for nothing more.
    #[test]
    fn an_id_outside_the_results_is_asked_for() {
        let track = |id: &str| klipp_audio_search::Track {
            source: klipp_audio_search::Source::JamendoMusic, id: id.into(), title: "t".into(), artist: "a".into(), duration_secs: 60.0,
            license: "CC BY".into(), license_url: String::new(), commercial_ok: true, preview_url: "https://p".into(),
            download_url: String::new(), page_url: String::new(), image_url: String::new(), tags: vec![], pace: String::new(), original: None,
        };
        let results = [track("1167648")];
        let ids = Listen::Ids(vec!["1439448".into(), " 1167648 ".into()]);
        assert_eq!(listen_ids_outside(&ids, &results), ["1439448"], "the one the window missed");
        assert!(listen_ids_outside(&Listen::First(3), &results).is_empty());
        let fetched = [track("1167648"), track("1439448")];
        assert!(listen_ids_outside(&ids, &fetched).is_empty(), "fetched: nothing left unfound");
    }
}
