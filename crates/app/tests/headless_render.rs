//! `--headless-render` from the command line: what a script sees.

use std::path::Path;
use std::process::Command;

/// Issue #110: a render without the project's media succeeded without a word.
#[test]
fn a_render_that_left_sounds_out_says_which_and_exits_3() {
    let root = std::env::temp_dir().join(format!("rawdawg-cli-render-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let project = root.join("miss.rawdawg");
    std::fs::create_dir_all(&project).unwrap();
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/demo-song.rawdawg");
    std::fs::copy(fixture.join("project.json"), project.join("project.json")).unwrap();
    let render = |project: &Path, stems: bool| {
        let mut c = Command::new(env!("CARGO_BIN_EXE_rawdawg"));
        c.arg("--headless-render").arg(project).args(["--mode", "song", "--tail", "0", "--end-tick", "3840", "--output"]).arg(root.join("out.wav"));
        if stems {
            c.arg("--stems").arg(root.join("stems"));
        }
        let out = c.output().unwrap();
        (out.status.code(), String::from_utf8_lossy(&out.stderr).to_string())
    };
    for stems in [false, true] {
        let (code, err) = render(&fixture, stems);
        assert_eq!((code, err.contains("warning:")), (Some(0), false), "{err}");
        let (code, err) = render(&project, stems);
        assert_eq!(code, Some(3), "{err}");
        assert!(err.contains("warning: sample sine_440_48k.wav is missing from the project folder"), "{err}");
    }
    // the pattern has no audio clips: its file lacks nothing (review 6569786974)
    let out = Command::new(env!("CARGO_BIN_EXE_rawdawg"))
        .arg("--headless-render")
        .arg(&project)
        .args(["--mode", "pattern", "--tail", "0", "--output"])
        .arg(root.join("pattern.wav"))
        .output()
        .unwrap();
    assert_eq!((out.status.code(), String::from_utf8_lossy(&out.stderr).contains("warning:")), (Some(0), false), "{out:?}");
    assert!(root.join("out.wav").is_file() && std::fs::read_dir(root.join("stems")).unwrap().count() > 1);
    let _ = std::fs::remove_dir_all(&root);
}

/// Issue #101, ADR 0025: a render left third-party plugins out. With the catalog that has them it
/// plays them (here rawDAWg's own synth, hosted as a CLAP plugin); without it, or in safe mode, it
/// says which it left out and why, and exits 3.
#[test]
fn a_render_plays_the_hosted_plugins_of_its_catalog_and_names_those_it_cannot() {
    let root = std::env::temp_dir().join(format!("rawdawg-cli-hosted-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let (clap_root, home) = (root.join("clap"), root.join("home"));
    std::fs::create_dir_all(&clap_root).unwrap();
    std::fs::create_dir_all(&home).unwrap();
    // our own CLAP module, scanned into a catalog of this test
    assert!(Command::new(env!("CARGO")).args(["build", "-q", "-p", "rawdawg-plugin-clap"]).status().unwrap().success());
    let built = std::env::current_exe().unwrap().parent().unwrap().parent().unwrap().join(if cfg!(windows) { "rawdawg_clap.dll" } else { "librawdawg_clap.so" });
    std::fs::copy(&built, clap_root.join("rawDAWg.clap")).unwrap();
    let catalog = root.join("plugins.json");
    let scan = Command::new(env!("CARGO_BIN_EXE_rawdawg"))
        .args(["--scan-plugins", "--catalog"])
        .arg(&catalog)
        .env("CLAP_PATH", &clap_root)
        .env("HOME", &home)
        .env("LOCALAPPDATA", &home)
        .env("COMMONPROGRAMFILES", &home)
        .output()
        .unwrap();
    assert!(scan.status.success(), "{}", String::from_utf8_lossy(&scan.stderr));
    // the demo, its instruments replaced by the hosted synth
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/demo.rawdawg");
    let mut project = rawdawg_project::load_project_dir(&fixture).unwrap();
    for channel in &mut project.channels {
        channel.instrument = rawdawg_project::Instance::external(rawdawg_project::PluginFormat::Clap, "rawdawg.synth", "rawDAWg Synth", "rawDAWg", "0.1.0", None);
    }
    let dir = root.join("hosted.rawdawg");
    rawdawg_project::persist::save_project_dir(&dir, &project).unwrap();
    let render = |name: &str, with: &[&str]| {
        let out =
            Command::new(env!("CARGO_BIN_EXE_rawdawg")).arg("--headless-render").arg(&dir).args(["--tail", "0", "--output"]).arg(root.join(name)).args(with).output().unwrap();
        let samples: Vec<f32> = hound::WavReader::open(root.join(name)).unwrap().samples::<f32>().map(|s| s.unwrap()).collect();
        (out.status.code(), String::from_utf8_lossy(&out.stderr).to_string(), samples.iter().fold(0.0f32, |m, s| m.max(s.abs())))
    };
    let (code, err, peak) = render("hosted.wav", &["--catalog", catalog.to_str().unwrap()]);
    assert_eq!((code, err.contains("warning:")), (Some(0), false), "{err}");
    assert!(peak > 0.05, "the hosted synth is in the file: peak {peak}");
    let (code, err, peak) = render("safe.wav", &["--catalog", catalog.to_str().unwrap(), "--safe-mode"]);
    assert_eq!((code, peak), (Some(3), 0.0), "{err}");
    assert!(err.contains("warning: plugin ") && err.contains("rawDAWg Synth (Clap) — safe mode"), "{err}");
    let (code, err, peak) = render("unknown.wav", &["--catalog", root.join("none.json").to_str().unwrap()]);
    assert_eq!((code, peak), (Some(3), 0.0), "{err}");
    assert!(err.contains("rawDAWg Synth (Clap) — not in the plugin catalog"), "{err}");
    let _ = std::fs::remove_dir_all(&root);
}

/// Review of 2026-12-31 (6569786974): two renders to the same files left the mix of one with the
/// stems of the other. Here one is this process and the other the program.
#[test]
fn a_render_waits_while_another_process_puts_its_files_in_the_same_folders() {
    use rawdawg_audio_engine::TransportMode;
    use rawdawg_audio_engine::offline::{ExportFormat, ExportStep, OfflineOptions, WavFormat, export_with_stems};
    use std::time::{Duration, Instant};
    let root = std::env::temp_dir().join(format!("rawdawg-cli-two-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let (mix, dir) = (root.join("out.wav"), root.join("stems"));
    std::fs::create_dir_all(&dir).unwrap();
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/demo.rawdawg");
    let project = rawdawg_project::load_project_dir(&fixture).unwrap();
    let count = 1 + project.mixer.channels.len();
    let opts = OfflineOptions { mode: TransportMode::Pattern, tail_seconds: 0.0, project_dir: Some(fixture.clone()), ..Default::default() };
    let mut other = None;
    let (files, _) = export_with_stems(&project, &opts, ExportFormat::Wav(WavFormat::Float32), &mix, &dir, &[], &mut |step| {
        if step != ExportStep::Publishing {
            return true;
        }
        // the other one's files are a second longer
        let mut c = Command::new(env!("CARGO_BIN_EXE_rawdawg"));
        c.arg("--headless-render").arg(&fixture).args(["--mode", "pattern", "--tail", "1", "--output"]).arg(&mix).arg("--stems").arg(&dir);
        let mut child = c.stdout(std::process::Stdio::null()).spawn().unwrap();
        let written = || {
            let in_dir = |d: &Path| std::fs::read_dir(d).unwrap().flatten().filter(|e| e.file_name().to_string_lossy().starts_with(&format!("rawdawg-{}-", child.id()))).count();
            in_dir(&root) + in_dir(&dir)
        };
        let started = Instant::now();
        while written() < count {
            assert!(started.elapsed() < Duration::from_secs(60), "it never wrote its files");
            std::thread::sleep(Duration::from_millis(10));
        }
        std::thread::sleep(Duration::from_millis(500));
        assert!(child.try_wait().unwrap().is_none(), "it waits");
        assert!(!mix.exists());
        other = Some(child);
        true
    })
    .unwrap();
    assert!(other.unwrap().wait().unwrap().success());
    let sizes: std::collections::BTreeSet<u64> = files.iter().map(|f| &f.path).chain([&mix]).map(|f| std::fs::metadata(f).unwrap().len()).collect();
    assert_eq!(sizes.len(), 1, "the mix and the stems of one render");
    assert_eq!(std::fs::read_dir(&dir).unwrap().count(), files.len(), "nothing else is left");
    let _ = std::fs::remove_dir_all(&root);
}

/// Review of 2026-12-31 (6572903255): with the mix in a folder and the stems in the same one by its
/// other name, the stem took the mix's place, and both were reported as written. Here with a real bind
/// mount: run by `cargo xtask verify --suite headless` where this system lets us make one.
#[cfg(target_os = "linux")]
#[test]
#[ignore = "needs a bind mount of RAWDAWG_TEST_BIND/folder on RAWDAWG_TEST_BIND/alias; see xtask verify, HL-14"]
fn a_mix_and_a_stem_that_are_one_file_through_a_bind_mount_are_refused() {
    let root = std::path::PathBuf::from(std::env::var_os("RAWDAWG_TEST_BIND").expect("RAWDAWG_TEST_BIND"));
    let (folder, alias) = (root.join("folder"), root.join("alias"));
    assert_ne!(std::fs::canonicalize(&folder).unwrap(), std::fs::canonicalize(&alias).unwrap(), "paths do not tell them apart");
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/demo.rawdawg");
    let render = |mix: &Path, stems: &Path| {
        let mut c = Command::new(env!("CARGO_BIN_EXE_rawdawg"));
        c.arg("--headless-render").arg(&fixture).args(["--mode", "pattern", "--tail", "0", "--output"]).arg(mix).arg("--stems").arg(stems).output().unwrap()
    };
    let names = || std::fs::read_dir(&folder).unwrap().flatten().map(|e| e.file_name()).collect::<std::collections::BTreeSet<_>>();
    // the mix beside the stems, by the other name: fine, and tells what a stem is called
    let out = render(&folder.join("mix.wav"), &alias);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let before = names();
    let stem = before.iter().find(|n| *n != "mix.wav").unwrap();
    assert!(alias.join("mix.wav").is_file() && before.len() > 2);
    let bytes = std::fs::read(folder.join(stem)).unwrap();
    for (mix, stems) in [(folder.join(stem), alias.clone()), (alias.join(stem), folder.clone())] {
        let out = render(&mix, &stems);
        assert!(!out.status.success() && String::from_utf8_lossy(&out.stderr).contains("two files of this export"), "{out:?}");
        assert!(names() == before && std::fs::read(folder.join(stem)).unwrap() == bytes);
    }
    // in a folder that is still to be made (the program makes the one of the mix)
    let out = render(&folder.join("new").join(stem), &alias.join("new"));
    assert!(!out.status.success() && String::from_utf8_lossy(&out.stderr).contains("two files of this export"), "{out:?}");
    assert_eq!(std::fs::read_dir(folder.join("new")).unwrap().count(), 0);
}

/// Review of 2026-12-31 (6575195531): a stem that is a link to another one of the folder, by the folder's
/// other name. The second was taken for a leftover of the export before and deleted, and the stem led to
/// no file. (By the engine's own call: the app names the earlier stems, the command line does not.)
#[cfg(target_os = "linux")]
#[test]
#[ignore = "needs a bind mount of RAWDAWG_TEST_BIND/folder on RAWDAWG_TEST_BIND/alias; see xtask verify, HL-14"]
fn a_stem_that_is_a_link_through_a_bind_mount_stays() {
    use rawdawg_audio_engine::offline::{ExportFormat, OfflineOptions, WavFormat, export_with_stems};
    use std::os::unix::fs::symlink;
    let root = std::path::PathBuf::from(std::env::var_os("RAWDAWG_TEST_BIND").expect("RAWDAWG_TEST_BIND"));
    let (stems, alias, disk) = (root.join("folder/stems"), root.join("alias/stems"), root.join("disk"));
    [&stems, &disk].iter().for_each(|d| std::fs::create_dir_all(d).unwrap());
    assert!(alias.is_dir() && std::fs::canonicalize(&stems).unwrap() != std::fs::canonicalize(&alias).unwrap(), "paths do not tell them apart");
    let project = rawdawg_project::Project::new_default("mounted", serde_json::json!({}));
    let opts = OfflineOptions { tail_seconds: 0.1, ..Default::default() };
    let export = |old: &[std::path::PathBuf]| export_with_stems(&project, &opts, ExportFormat::Wav(WavFormat::Pcm16), &root.join("mix.wav"), &stems, old, &mut |_| true).unwrap();
    let stem = export(&[]).0[0].path.clone();
    std::fs::remove_file(&stem).unwrap();
    symlink(alias.join("66-Way.wav"), &stem).unwrap();
    symlink(disk.join("kick.wav"), stems.join("66-Way.wav")).unwrap();
    for old in [&stems, &alias] {
        std::fs::write(disk.join("kick.wav"), b"earlier").unwrap();
        std::fs::write(stems.join("77-Gone.wav"), b"earlier").unwrap();
        let old: Vec<_> = std::fs::read_dir(old).unwrap().map(|e| e.unwrap().path()).collect();
        assert!(export(&old).1.still_there.is_empty());
        assert!(stem.is_symlink() && stems.join("66-Way.wav").is_symlink(), "both links stay");
        assert!(std::fs::read(&stem).unwrap().starts_with(b"RIFF") && !disk.join("kick.wav").is_symlink());
        assert!(!stems.join("77-Gone.wav").exists(), "a leftover goes");
    }
    [&stems, &disk].iter().for_each(|d| std::fs::remove_dir_all(d).unwrap());
}
