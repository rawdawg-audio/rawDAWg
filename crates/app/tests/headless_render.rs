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
    assert!(root.join("out.wav").is_file() && std::fs::read_dir(root.join("stems")).unwrap().count() > 1);
    let _ = std::fs::remove_dir_all(&root);
}
