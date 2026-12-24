import pathlib
import sys

SEED = """    for size in [0usize, 1, 32, 33, 64, 65] {
        for i in 0..size {
            let subj = format!("p{size}-{i:03}");
            let note = format!("/v/wiki/prior-{size}.md");
            let preds: &[&str] = if i % 5 == 0 {
                &["state", "other"]
            } else {
                &["state"]
            };
            for pred in preds {
                for (age, hours) in [("oldest", 300i64), ("old", 200), ("now", 100), ("later", 50)] {
                    if (age == "old" || age == "oldest") && i % 3 == 0 {
                        continue;
                    }
                    let vf = now - hours * HOUR - i as i64;
                    let cid = format!("prior-{size}-{i}-{pred}-{age}");
                    let src = if age == "now" {
                        note.clone()
                    } else {
                        format!("/v/wiki/was-{age}.md")
                    };
                    let mut row = json!({"cid": cid, "subject": subj, "predicate": pred,
                        "value": format!("{age} {pred} {i}"), "source_path": src, "kind": "fact",
                        "confidence": "certain", "era": "unanchored", "valid_from_us": vf});
                    if age != "now" {
                        row["superseded_us"] = json!(vf + HOUR);
                    }
                    s.push(format!(
                        "UPSERT type::record('claim_row', {}) CONTENT {row};",
                        json!(cid)
                    ));
                }
            }
        }
    }
"""

QUERY = """    let mut noted: Vec<String> = [0usize, 1, 32, 33, 64, 65]
        .iter()
        .map(|n| format!("/v/wiki/prior-{n}.md"))
        .collect();
    noted.extend((0..docs).map(path));
    noted.push("/v/wiki/absent.md".into());
    noted.push(String::new());
    for p in &noted {
        let v = c.claim_priors(p).await.expect("priors");
        let with = format!("{v:?}").matches("Sealed").count();
        writeln!(out, "priors {p}: n={} with={with} {v:?}", v.len()).unwrap();
    }
"""

file = pathlib.Path(sys.argv[1])
text = file.read_text()
for mark, block in (
    ("    let mut slots: Vec<(String, String)> = Vec::new();\n", SEED),
    ('    let hidden = vec!["company".to_string()];\n', QUERY),
):
    assert text.count(mark) == 1, mark
    text = text.replace(mark, block + mark)
file.write_text(text)
