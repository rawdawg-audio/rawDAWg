//! T-DATA: autosave ring and recovery candidates, Save As (assets copied, collisions
//! refused, source untouched), advisory lock, asset relink with reference rewriting and
//! undo, migrations hook, moved-folder reload.

use rawdawg_project::lock::{LockInfo, ProjectLock, is_live};
use rawdawg_project::persist::{AUTOSAVE_KEEP, clear_autosaves, migrate_json};
use rawdawg_project::{Asset, AssetKind, Clip, ClipContent, Command, History, Project, Track, autosave, load_project_dir, recovery_candidates, save_as, save_project_dir};
use rawdawg_types::units::{Db, Tick};
use rawdawg_types::{AssetId, ClipId, TrackId};

fn tmp(tag: &str) -> std::path::PathBuf {
    let d = std::env::temp_dir().join(format!("rawdawg-persist-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn wav(path: &std::path::Path, seed: u32) {
    let spec = hound::WavSpec { channels: 1, sample_rate: 48_000, bits_per_sample: 16, sample_format: hound::SampleFormat::Int };
    let mut w = hound::WavWriter::create(path, spec).unwrap();
    for i in 0..4800u32 {
        w.write_sample(((i.wrapping_mul(seed) % 2000) as i16) - 1000).unwrap();
    }
    w.finalize().unwrap();
}

#[test]
fn autosave_ring_keeps_the_newest_and_recovery_offers_work_the_saved_project_lacks() {
    let root = tmp("autosave");
    let dir = root.join("A.rawdawg");
    let mut p = Project::new_default("auto", serde_json::json!({}));
    p.revision = 5;
    save_project_dir(&dir, &p).unwrap();
    assert!(recovery_candidates(&dir).is_empty());
    // the save was a minute ago (file times, not sleeps: they are coarse)
    let set_saved = |dir: &std::path::Path, offset_s: i64| {
        let (now, by) = (std::time::SystemTime::now(), std::time::Duration::from_secs(offset_s.unsigned_abs()));
        let t = if offset_s >= 0 { now + by } else { now - by };
        std::fs::File::options().write(true).open(dir.join("project.json")).unwrap().set_modified(t).unwrap();
    };
    set_saved(&dir, -60);
    // a session that reopened the project: revisions from 1 again (as earlier versions did),
    // each autosave with more work
    for r in 1..=(AUTOSAVE_KEEP as u64 + 3) {
        p.revision = r;
        p.name = format!("auto {r}");
        autosave(&dir, &p).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    let files = std::fs::read_dir(dir.join("recovery/autosave")).unwrap().count();
    assert_eq!(files, AUTOSAVE_KEEP, "ring pruned to the newest {AUTOSAVE_KEEP}");
    let cands = recovery_candidates(&dir);
    assert_eq!(cands.len(), AUTOSAVE_KEEP, "written after the save, so offered whatever their revision: {cands:?}");
    assert_eq!(cands[0].revision, AUTOSAVE_KEEP as u64 + 3, "newest first");
    assert!(cands.windows(2).all(|w| w[0].saved_unix_ms >= w[1].saved_unix_ms));
    assert_eq!(cands[0].dir, dir);
    let recovered = load_project_dir(&dir).unwrap();
    assert_eq!(recovered.revision, 5, "the saved manifest is untouched by autosaves");
    let from_auto = rawdawg_project::persist::parse_project(&std::fs::read(&cands[0].path).unwrap()).unwrap();
    assert_eq!(from_auto.revision, AUTOSAVE_KEEP as u64 + 3);
    clear_autosaves(&dir);
    assert!(recovery_candidates(&dir).is_empty());
    // an autosave with nothing the saved project lacks is not offered
    p.name = "auto".into();
    p.revision = 9;
    autosave(&dir, &p).unwrap();
    assert!(recovery_candidates(&dir).is_empty(), "same content, only bookkeeping differs");
    // an older autosave (written before the manifest, lower revision) is not offered either
    clear_autosaves(&dir);
    p.name = "older work".into();
    p.revision = 3;
    autosave(&dir, &p).unwrap();
    let mut saved = load_project_dir(&dir).unwrap();
    saved.name = "saved later".into();
    saved.revision = 7;
    save_project_dir(&dir, &saved).unwrap();
    set_saved(&dir, 60);
    assert!(recovery_candidates(&dir).is_empty(), "the save came after it");
    // a folder with autosaves but no manifest (a never-saved project): every autosave counts
    let unsaved = root.join("unsaved.rawdawg");
    // (made first, as the app's working folder is: autosave never makes a project folder)
    std::fs::create_dir_all(&unsaved).unwrap();
    autosave(&unsaved, &p).unwrap();
    assert_eq!(recovery_candidates(&unsaved).len(), 1);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn recovery_offers_any_change_of_the_work_and_never_saved_folders_their_newest_snapshot() {
    use rawdawg_project::persist::{highest_autosave_revision, latest_snapshot};
    let root = tmp("anychange");
    let dir = root.join("A.rawdawg");
    let mut p = Project::new_default("song", serde_json::json!({}));
    p.tracks.push(Track { id: TrackId::new(), name: "Track 1".into(), color: None, mute: false, solo: false, height: None, mixer_id: None });
    p.revision = 2;
    save_project_dir(&dir, &p).unwrap();
    // muting a track, routing a channel or turning master protection off is work too
    let edits: [fn(&mut Project); 3] = [|q| q.tracks[0].mute = true, |q| q.channels[0].mixer_id = q.mixer.master_id, |q| q.mixer.master_protection = false];
    for (i, edit) in edits.iter().enumerate() {
        clear_autosaves(&dir);
        let mut q = p.clone();
        edit(&mut q);
        q.revision = 3 + i as u64;
        autosave(&dir, &q).unwrap();
        assert_eq!(recovery_candidates(&dir).len(), 1, "edit {i} is offered");
    }
    assert_eq!(highest_autosave_revision(&dir), 5);
    // by time alone (an autosave with the saved revision): a second's margin around the save
    clear_autosaves(&dir);
    let mut q = p.clone();
    q.tracks[0].solo = true;
    autosave(&dir, &q).unwrap();
    // the save's time set against the autosave's own stamp (not against the clock now: on a slow
    // machine the time between the two calls would eat into the margin)
    let save_time = |t: std::time::SystemTime| std::fs::File::options().write(true).open(dir.join("project.json")).unwrap().set_modified(t).unwrap();
    save_time(std::time::SystemTime::now() - std::time::Duration::from_secs(3600));
    let stamped = recovery_candidates(&dir).first().expect("written an hour after the save").saved_unix_ms;
    let saved_before = |ms: u64| save_time(std::time::UNIX_EPOCH + std::time::Duration::from_millis(stamped - ms));
    saved_before(500);
    assert!(recovery_candidates(&dir).is_empty(), "written within a second of the save: taken as the same moment");
    saved_before(1_500);
    assert_eq!(recovery_candidates(&dir).len(), 1, "written well after the save");
    autosave(&dir, &Project { revision: 40, ..p.clone() }).unwrap();
    assert_eq!(highest_autosave_revision(&dir), 40, "read from the names");
    // a never-saved folder: the newest of its autosaves and its working manifest
    let unsaved = root.join("u.rawdawg");
    assert!(latest_snapshot(&unsaved).is_none());
    std::fs::create_dir_all(&unsaved).unwrap();
    let mut w = p.clone();
    w.name = "early".into();
    autosave(&unsaved, &w).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(5));
    w.name = "imported".into();
    save_project_dir(&unsaved, &w).unwrap();
    let after = std::time::SystemTime::now() + std::time::Duration::from_secs(5);
    std::fs::File::options().write(true).open(unsaved.join("project.json")).unwrap().set_modified(after).unwrap();
    let snap = latest_snapshot(&unsaved).unwrap();
    assert!(!snap.autosave && snap.dir == unsaved, "the manifest is newer: {snap:?}");
    assert_eq!(rawdawg_project::persist::load_candidate(&snap).unwrap().name, "imported");
    std::fs::File::options().write(true).open(unsaved.join("project.json")).unwrap().set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(60)).unwrap();
    let snap = latest_snapshot(&unsaved).unwrap();
    assert!(snap.autosave, "the autosave is newer: {snap:?}");
    assert_eq!(rawdawg_project::persist::load_candidate(&snap).unwrap().name, "early");
    // an unreadable newest autosave falls back to the next readable version
    std::fs::write(unsaved.join("recovery/autosave/9999999999999-00000001.json"), b"{ broken").unwrap();
    assert_eq!(rawdawg_project::persist::load_candidate(&latest_snapshot(&unsaved).unwrap()).unwrap().name, "early");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn save_as_copies_referenced_assets_refuses_collisions_and_leaves_the_source_alone() {
    let root = tmp("saveas");
    let src = root.join("Src.rawdawg");
    let mut p = Project::new_default("song", serde_json::json!({}));
    save_project_dir(&src, &p).unwrap();
    let w = root.join("one.wav");
    wav(&w, 7);
    let asset = rawdawg_project::assets::import_asset(&src, &w).unwrap();
    p.assets.push(asset.clone());
    // an asset entry whose file is missing is carried as a placeholder, not an error
    p.assets.push(Asset {
        id: AssetId::from_hex(&"ab".repeat(32)).unwrap(),
        path: format!("assets/sha256/{}.wav", "ab".repeat(32)),
        kind: AssetKind::Audio,
        source_name: "gone.wav".into(),
        original_rate_hz: None,
        channels: None,
        frames: None,
        bytes: 0,
    });
    save_project_dir(&src, &p).unwrap();
    let src_manifest = std::fs::read(src.join("project.json")).unwrap();
    let dst = root.join("Copy.rawdawg");
    save_as(Some(&src), &dst, &p).unwrap();
    assert!(dst.join(&asset.path).is_file(), "referenced asset copied");
    let reloaded = load_project_dir(&dst).unwrap();
    assert_eq!(reloaded.project_id, p.project_id);
    assert_eq!(reloaded.assets.len(), 2);
    assert_eq!(std::fs::read(src.join("project.json")).unwrap(), src_manifest, "source manifest untouched");
    // the copy is independent: changing it does not touch the source
    let mut copy = reloaded.clone();
    copy.name = "changed".into();
    save_project_dir(&dst, &copy).unwrap();
    assert_eq!(load_project_dir(&src).unwrap().name, "song");
    // collisions: a non-empty folder is refused and left alone
    let marker = dst.join("project.json");
    let before = std::fs::read(&marker).unwrap();
    assert!(matches!(save_as(Some(&src), &dst, &p), Err(rawdawg_project::PersistError::Collision(_))));
    assert_eq!(std::fs::read(&marker).unwrap(), before);
    // an unsaved project (no source folder) saves without assets to copy
    let fresh = root.join("Fresh.rawdawg");
    save_as(None, &fresh, &Project::new_default("fresh", serde_json::json!({}))).unwrap();
    assert!(fresh.join("project.json").is_file());
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn moved_project_folder_loads_identically_with_portable_paths() {
    let root = tmp("move");
    let src = root.join("Here.rawdawg");
    let mut p = Project::new_default("portable", serde_json::json!({}));
    save_project_dir(&src, &p).unwrap();
    let w = root.join("two.wav");
    wav(&w, 11);
    let asset = rawdawg_project::assets::import_asset(&src, &w).unwrap();
    p.assets.push(asset.clone());
    let tid = TrackId::new();
    p.tracks.push(Track { id: tid, name: "A".into(), color: None, mute: false, solo: false, height: None, mixer_id: None });
    p.clips.push(Clip {
        split_from: None,
        id: ClipId::new(),
        track_id: tid,
        start_tick: Tick(0),
        length_ticks: Tick(960),
        muted: false,
        content: ClipContent::Audio {
            asset_id: asset.id.clone(),
            source_offset_frames: 0,
            source_length_frames: 4800,
            gain_db: Db(0.0),
            fade_in_frames: 0,
            fade_out_frames: 0,
            playback_rate: 1.0,
            fade_in_offset_frames: 0,
            fade_out_offset_frames: 0,
        },
    });
    save_project_dir(&src, &p).unwrap();
    let json = String::from_utf8(std::fs::read(src.join("project.json")).unwrap()).unwrap();
    assert!(!json.contains('\\') && !json.contains(root.to_string_lossy().as_ref()), "no absolute or backslash paths in the manifest");
    // move the whole folder somewhere else
    let moved = root.join("elsewhere").join("There.rawdawg");
    std::fs::create_dir_all(moved.parent().unwrap()).unwrap();
    std::fs::rename(&src, &moved).unwrap();
    let q = load_project_dir(&moved).unwrap();
    assert_eq!(q, p, "model identical after the move");
    assert!(rawdawg_project::assets::asset_path(&moved, &q.assets[0]).unwrap().is_file(), "asset resolves relative to the new folder");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn lock_is_advisory_detects_stale_holders_and_can_be_taken_over() {
    let root = tmp("lock");
    let dir = root.join("L.rawdawg");
    save_project_dir(&dir, &Project::new_default("l", serde_json::json!({}))).unwrap();
    let lock = ProjectLock::acquire(&dir, false).unwrap();
    assert!(dir.join("recovery/lock.json").is_file());
    // our own pid is never "live" for a second acquire in the same process: reacquire works
    let again = ProjectLock::acquire(&dir, false);
    assert!(again.is_ok(), "same process re-acquires");
    drop(again);
    drop(lock);
    // a foreign live-looking lock (another host, fresh) is reported as held
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as u64;
    let foreign = LockInfo { pid: 1, host: "other-machine".into(), acquired_unix_ms: now };
    std::fs::write(dir.join("recovery/lock.json"), serde_json::to_vec(&foreign).unwrap()).unwrap();
    assert!(is_live(&foreign));
    assert!(matches!(ProjectLock::acquire(&dir, false), Err(rawdawg_project::lock::LockError::Held(_))));
    let taken = ProjectLock::acquire(&dir, true).unwrap();
    assert_eq!(ProjectLock::read(&dir).unwrap(), taken.info);
    drop(taken);
    assert!(ProjectLock::read(&dir).is_none(), "released on drop");
    // a stale lock (very old) is reclaimed without force
    let stale = LockInfo { pid: 1, host: "other-machine".into(), acquired_unix_ms: now.saturating_sub(7 * 3600 * 1000) };
    std::fs::write(dir.join("recovery/lock.json"), serde_json::to_vec(&stale).unwrap()).unwrap();
    assert!(!is_live(&stale));
    assert!(ProjectLock::acquire(&dir, false).is_ok());
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn relink_with_different_content_rewrites_every_reference_and_undoes() {
    let root = tmp("relink");
    let dir = root.join("R.rawdawg");
    let mut p = Project::new_default("r", serde_json::json!({}));
    save_project_dir(&dir, &p).unwrap();
    let (a, b) = (root.join("a.wav"), root.join("b.wav"));
    wav(&a, 3);
    wav(&b, 5);
    let old = rawdawg_project::assets::import_asset(&dir, &a).unwrap();
    let new = rawdawg_project::assets::import_asset(&dir, &b).unwrap();
    assert_ne!(old.id, new.id);
    p.assets.push(old.clone());
    let tid = TrackId::new();
    p.tracks.push(Track { id: tid, name: "A".into(), color: None, mute: false, solo: false, height: None, mixer_id: None });
    p.clips.push(Clip {
        split_from: None,
        id: ClipId::new(),
        track_id: tid,
        start_tick: Tick(0),
        length_ticks: Tick(960),
        muted: false,
        content: ClipContent::Audio {
            asset_id: old.id.clone(),
            source_offset_frames: 0,
            source_length_frames: 4800,
            gain_db: Db(0.0),
            fade_in_frames: 0,
            fade_out_frames: 0,
            playback_rate: 1.0,
            fade_in_offset_frames: 0,
            fade_out_offset_frames: 0,
        },
    });
    // sampler state and a convolution insert reference the same asset
    p.channels[0].instrument = rawdawg_project::Instance::native(rawdawg_types::ids::native_types::SAMPLER, serde_json::json!({ "asset_id": old.id.to_string(), "name": "s" }));
    let master = p.mixer.master_id;
    let conv = rawdawg_project::Instance::native("native.fx.convolution", serde_json::json!({ "version": 1, "params": {}, "ir_asset": old.id.to_string() }));
    p.mixer.channels.iter_mut().find(|m| m.id == master).unwrap().inserts.push(conv);
    let mut history = History::new();
    history.apply(&mut p, Command::ReplaceAsset { old: old.id.clone(), new: new.clone() }).unwrap();
    let refs = |p: &Project| {
        let clip = matches!(&p.clips[0].content, ClipContent::Audio { asset_id, .. } if *asset_id == new.id);
        let sampler = p.channels[0].instrument.state["asset_id"] == serde_json::json!(new.id.to_string());
        let ir = p.mixer.channels.iter().find(|m| m.id == master).unwrap().inserts[0].state["ir_asset"] == serde_json::json!(new.id.to_string());
        (clip, sampler, ir)
    };
    assert_eq!(refs(&p), (true, true, true), "clip, instrument and insert references rewritten");
    assert_eq!(p.assets[0].id, new.id);
    rawdawg_project::validate(&p).unwrap();
    history.undo(&mut p).unwrap();
    assert_eq!(refs(&p), (false, false, false));
    assert_eq!(p.assets[0].id, old.id);
    assert!(history.apply(&mut p, Command::ReplaceAsset { old: new.id.clone(), new: old.clone() }).is_err(), "unknown old id is refused");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn relinking_to_a_sound_the_project_has_leaves_one_entry_and_undoes_exactly() {
    // issue #111: the asset list held the same id twice (nothing could be saved), and Undo gave
    // one sample's clips to the other
    let asset = |name: &str, digit: &str| rawdawg_project::Asset {
        id: rawdawg_types::AssetId::from_hex(&digit.repeat(64)).unwrap(),
        path: format!("assets/sha256/{}.wav", digit.repeat(64)),
        kind: rawdawg_project::AssetKind::Audio,
        source_name: name.into(),
        original_rate_hz: Some(48_000),
        channels: Some(1),
        frames: Some(4800),
        bytes: 9644,
    };
    let (kick, snare, new) = (asset("kick.wav", "1"), asset("snare.wav", "2"), asset("new.wav", "3"));
    let mut p = Project::new_default("r", serde_json::json!({}));
    p.assets = vec![kick.clone(), snare.clone()];
    let sampler = |a: &rawdawg_project::Asset| rawdawg_project::Instance::native(rawdawg_types::ids::native_types::SAMPLER, serde_json::json!({ "asset_id": a.id.to_string() }));
    p.channels[0].instrument = sampler(&kick);
    let master = p.mixer.master_id;
    p.mixer.channels.iter_mut().find(|m| m.id == master).unwrap().inserts.push(sampler(&snare));
    let start = p.clone();
    let mut history = History::new();
    history.apply(&mut p, Command::ReplaceAsset { old: kick.id.clone(), new: new.clone() }).unwrap();
    let first = p.clone();
    history.apply(&mut p, Command::ReplaceAsset { old: snare.id.clone(), new: new.clone() }).unwrap();
    rawdawg_project::validate(&p).unwrap();
    let both = p.clone();
    assert_eq!(p.assets.iter().map(|a| &a.id).collect::<Vec<_>>(), [&new.id], "one entry");
    let of = |p: &Project| {
        let insert = &p.mixer.channels.iter().find(|m| m.id == master).unwrap().inserts[0];
        [p.channels[0].instrument.state["asset_id"].clone(), insert.state["asset_id"].clone()]
    };
    assert_eq!(of(&p), [new.id.to_string(), new.id.to_string()]);
    // twice, so that a Redo's own undo is exact too
    for _ in 0..2 {
        history.undo(&mut p).unwrap();
        assert_eq!(p, first);
        history.undo(&mut p).unwrap();
        assert_eq!(p, start);
        history.redo(&mut p).unwrap();
        assert_eq!(p, first);
        history.redo(&mut p).unwrap();
        assert_eq!(p, both);
    }
}

#[test]
fn a_mixer_channel_takes_no_more_effects_than_a_project_can_hold() {
    // issue #114: the 33rd was accepted, and nothing could be saved or played after it
    let mut p = Project::new_default("i", serde_json::json!({}));
    let mixer_id = p.mixer.master_id;
    let insert = || Command::AddInsert { mixer_id, instance: rawdawg_project::Instance::native("native.fx.gain", serde_json::Value::Null), index: None };
    let mut history = History::new();
    let max = rawdawg_project::validate::Limits::default().max_inserts;
    for _ in 0..max {
        history.apply(&mut p, insert()).unwrap();
    }
    rawdawg_project::validate(&p).unwrap();
    let full = p.clone();
    let refused = history.apply(&mut p, insert()).unwrap_err().to_string();
    assert_eq!(refused, "Master holds 32 effects already, the most a mixer channel can");
    assert_eq!(p, full);
    // one taken away comes back
    let last = p.mixer.channels.iter().find(|m| m.id == mixer_id).unwrap().inserts[max - 1].id;
    history.apply(&mut p, Command::RemoveInsert { mixer_id, instance_id: last }).unwrap();
    history.undo(&mut p).unwrap();
    assert_eq!(p, full);
}

#[test]
fn older_manifests_are_migrated_in_memory_and_newer_ones_refused() {
    let p = Project::new_default("m", serde_json::json!({}));
    let mut v: serde_json::Value = serde_json::from_slice(&rawdawg_project::persist::project_to_json(&p)).unwrap();
    v["schema_version"] = serde_json::json!(0);
    v.as_object_mut().unwrap().remove("revision");
    let bytes = serde_json::to_vec(&v).unwrap();
    let (migrated, from) = migrate_json(&bytes).unwrap();
    assert_eq!(from, 0);
    assert_eq!(migrated["schema_version"], serde_json::json!(rawdawg_project::SCHEMA_VERSION));
    assert_eq!(migrated["revision"], serde_json::json!(0));
    let parsed = rawdawg_project::persist::parse_project(&bytes).unwrap();
    assert_eq!(parsed.name, "m");
    v["schema_version"] = serde_json::json!(99);
    assert!(rawdawg_project::persist::parse_project(&serde_json::to_vec(&v).unwrap()).is_err());
}

#[test]
fn saved_projects_carry_an_association_marker_that_resolves_to_the_folder() {
    let dir = std::env::temp_dir().join(format!("rawdawg-marker-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let proj = dir.join("Song.rawdawg");
    let p = rawdawg_project::Project::new_default("Song", serde_json::json!({}));
    rawdawg_project::persist::save_project_dir(&proj, &p).unwrap();
    let marker = proj.join(rawdawg_project::persist::PROJECT_MARKER);
    assert!(marker.is_file(), "save writes project.rawdawg");
    assert_eq!(rawdawg_project::persist::resolve_project_dir(&marker).unwrap(), proj);
    assert_eq!(rawdawg_project::load_project_dir(&marker).unwrap().project_id, p.project_id, "opening the marker opens the project");
    // a stray file with the marker name but no sibling project.json is not a project
    let stray = dir.join("elsewhere");
    std::fs::create_dir_all(&stray).unwrap();
    std::fs::write(stray.join(rawdawg_project::persist::PROJECT_MARKER), "x").unwrap();
    assert!(rawdawg_project::persist::resolve_project_dir(&stray.join(rawdawg_project::persist::PROJECT_MARKER)).is_err());
    // any other file name is rejected
    std::fs::write(proj.join("other.rawdawg"), "x").unwrap();
    assert!(rawdawg_project::persist::resolve_project_dir(&proj.join("other.rawdawg")).is_err());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn floats_in_saved_state_round_trip_exactly() {
    // fuzz regression: without exact float parsing, a stored value such as a waveform sample
    // changed by one ulp on every save/load
    let x: f64 = "-0.45211684703826244".parse().unwrap();
    let text = serde_json::to_string(&serde_json::json!({ "v": x })).unwrap();
    let back: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!(back["v"].as_f64().unwrap().to_bits(), x.to_bits(), "{text}");
    // and a broad sweep: f32-derived and arbitrary finite f64 values
    let mut state = 0x9E37_79B9_7F4A_7C15u64;
    for i in 0..20_000 {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        let v = if i % 2 == 0 { f64::from(f32::from_bits(state as u32)) } else { f64::from_bits(state) };
        if !v.is_finite() {
            continue;
        }
        let t = serde_json::to_string(&serde_json::json!(v)).unwrap();
        let b: serde_json::Value = serde_json::from_str(&t).unwrap();
        assert_eq!(b.as_f64().unwrap().to_bits(), v.to_bits(), "{v:e} → {t}");
    }
    // a whole project with such a value survives two save/load cycles unchanged
    let mut p = rawdawg_project::Project::new_default("floats", serde_json::json!({}));
    p.channels[0].instrument.state = serde_json::json!({ "cycle": [x, 0.09655909240245819, 1e-300, -2.5e-7] });
    let once = rawdawg_project::persist::parse_project(&rawdawg_project::persist::project_to_json(&p)).unwrap();
    let twice = rawdawg_project::persist::parse_project(&rawdawg_project::persist::project_to_json(&once)).unwrap();
    assert_eq!(once, p);
    assert_eq!(twice, once);
}
