import collections
import os

out = os.environ["V648_OUT"]


def lines(tag, state):
    with open(f"{out}/{tag}_{state}.txt") as f:
        return f.read().split("\n")


for tag in ("new-noindex", "new-index"):
    for state in range(6):
        old, new = lines("old", state), lines(tag, state)
        bad = [(x, y) for x, y in zip(old, new) if x != y]
        print(f"{tag} state {state}: lines {len(old)}/{len(new)} differing {len(bad)}")
        if not bad:
            continue
        print("  by read:", dict(collections.Counter(x.split()[0] for x, _ in bad)))
        seen = set()
        for x, y in bad:
            head = x.split()[0]
            if head in seen:
                continue
            seen.add(head)
            end = min(len(x), len(y))
            at = next((n for n, (p, q) in enumerate(zip(x, y)) if p != q), end)
            print("  label:", x[:90])
            print("    old:", len(x), x[max(0, at - 100) : at + 200])
            print("    new:", len(y), y[max(0, at - 100) : at + 200])
