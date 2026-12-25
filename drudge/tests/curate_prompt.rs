//! `drudge curate` asks the question `scripts/entity_pick.py` was measured with. In a target of its
//! own: a child process started beside the lock tests holds their lock file for a moment.

#![allow(clippy::unwrap_used)]

use std::path::Path;
use std::process::Command;

const PY: &str = "import importlib.util, sys\n\
     spec = importlib.util.spec_from_file_location('entity_pick', sys.argv[1])\n\
     m = importlib.util.module_from_spec(spec)\n\
     spec.loader.exec_module(m)\n\
     text = open(sys.argv[2], encoding='utf-8').read()\n\
     sys.stdout.write(m.build_prompt(m.title_of(text), m.body_of(text)[:m.EXCERPT_CHARS], sys.argv[3].split(', ')))\n";

#[test]
fn the_prompt_is_the_one_entity_pick_builds() {
    let slugs = ["charlie", "alpha", "bravo"];
    let long = "가나다 라마바 ".repeat(400);
    let notes = [
        "---\ntitle: 'A quoted title'\nconcepts: [alpha]\n---\n\nshort body\n".to_owned(),
        format!("---\ntitle: 긴 노트\nconcepts:\n  - alpha\n---\n\n{long}\n"),
        "no frontmatter at all\n".to_owned(),
    ];
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("../scripts/entity_pick.py");
    let dir = tempfile::tempdir().unwrap();
    for (n, text) in notes.iter().enumerate() {
        let path = dir.path().join(format!("{n}.md"));
        std::fs::write(&path, text).unwrap();
        let python = Command::new("python3")
            .args(["-c", PY])
            .args([script.as_os_str(), path.as_os_str()])
            .arg(slugs.join(", "))
            .env("PYTHONDONTWRITEBYTECODE", "1")
            .env("PYTHONIOENCODING", "utf-8")
            .output()
            .unwrap();
        assert!(
            python.status.success(),
            "{}",
            String::from_utf8_lossy(&python.stderr)
        );
        assert_eq!(
            drudge::curate::pick_prompt(text, &slugs),
            String::from_utf8(python.stdout).unwrap()
        );
    }
}
