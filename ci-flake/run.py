import json
import pathlib
import re
import subprocess
import sys

part = sys.argv[1]
source = pathlib.Path("drudge/src/store/vector_surreal.rs")
text = source.read_text()


def swap(old, new):
    global text
    assert text.count(old) == 1, (old, text.count(old))
    text = text.replace(old, new)


if part == "old-grid":
    swap(
        "let [x, y, z] = [i % 7, i / 7 % 7, i / 49].map(f32::from);\n                [1.0, off + 0.02 * x, 0.02 * y, 0.02 * z]",
        "let (row, column) = (f32::from(i / 16), f32::from(i % 16));\n                [1.0, off + 2e-3 * column, 2e-3 * row, 0.0]",
    )
    swap(
        '        assert_eq!(paths(&found), ["/n/big.md"]);\n        assert!(found.cut_off',
        '        let seen = client.neighbour_candidates(&asked[..1], 74, 1.0).await.expect("seen");\n'
        '        eprintln!("DIAG paths={:?} cut_off={} returned={} others={}", paths(&found), found.cut_off, seen[0].returned, seen[0].near.len());\n'
        '        assert_eq!(paths(&found), ["/n/big.md"]);\n        assert!(found.cut_off',
    )
elif part == "cap-only":
    swap(
        "rows.first().is_some_and(|n| returned < *n)",
        "rows.first().is_some() && returned >= self.ef() + sources.len()",
    )
elif part == "never-cut":
    swap(
        "rows.first().is_some_and(|n| returned < *n)", "rows.first().is_some_and(|_| returned == usize::MAX)"
    )
elif part == "no-widen":
    swap("if short.is_empty() || k == widest {", "if !short.is_empty() || k <= widest {")
elif part != "fixed":
    raise SystemExit(part)

source.write_text(text)

built = subprocess.run(
    ["cargo", "test", "--manifest-path", "drudge/Cargo.toml", "--lib", "--no-run", "--message-format=json"],
    capture_output=True,
    text=True,
)
assert built.returncode == 0, built.stderr[-4000:]
binary = [
    message["executable"]
    for message in map(json.loads, built.stdout.splitlines())
    if message.get("executable") and message["target"]["name"] == "drudge"
][0]
command = [binary, "neighbour_race", "--ignored"]
if part == "old-grid":
    command.append("--nocapture")
listing = subprocess.run(command + ["--list"], capture_output=True, text=True, cwd="drudge")
assert listing.returncode == 0, listing.stderr[-4000:]
print(listing.stdout)

repeats = 500 if part in ("fixed", "old-grid") else 50
red = {}
diags = {}
messages = {}
for n in range(1, repeats + 1):
    run = subprocess.run(command, capture_output=True, text=True, cwd="drudge")
    out = run.stdout + run.stderr
    summary = re.findall(r"test result: .*", out)
    assert summary and "running 0 tests" not in out, out[-4000:]
    failed = re.findall(r"^    (store::\S+)$", out, re.M)
    for name in failed:
        red[name] = red.get(name, 0) + 1
    for line in re.findall(r"DIAG .*", out):
        diags[line] = diags.get(line, 0) + 1
    for name, detail in re.findall(r"---- (\S+) stdout ----\n(.*?)(?=\n----|\nfailures:|\nnote:)", out, re.S):
        key = name.rsplit("::", 1)[-1] + " | " + re.sub(r"thread .*panicked at \S+\n", "", detail[-400:])
        messages[key] = messages.get(key, 0) + 1
    print(n, run.returncode, summary[-1], failed, flush=True)
    for line in re.findall(r"DIAG .*", out):
        print(n, line, flush=True)
    assert run.returncode == 0 or failed, out[-4000:]

for key, count in messages.items():
    print("MESSAGE", count, key.replace("\n", " / "))

print("PART", part, "RED", red)
print("PART", part, "DIAG", diags)
ok = not red if part == "fixed" else True
raise SystemExit(0 if ok else 1)
