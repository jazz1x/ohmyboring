# Largest connected component of the note-concept graph (C-ONTO1-METRICS1).
# stdin: lines `E|<note>|<concept>` (the `about` edges of scripts/lib/graph-onto.sql); other lines
# are ignored. Output: the note count of the component holding the most notes. Notes without an edge
# never appear here, each is a component of one; doctor adds that floor itself (max with 1 when
# there is any note).
function find(x) { while (p[x] != x) { p[x] = p[p[x]]; x = p[x] } return x }
BEGIN { FS = "|" }
$1 == "E" {
    a = "n" $2; b = "c" $3
    if (!(a in p)) p[a] = a
    if (!(b in p)) p[b] = b
    ra = find(a); rb = find(b)
    if (ra != rb) p[ra] = rb
    isnote[a] = 1
}
END {
    for (a in isnote) { r = find(a); cnt[r]++; if (cnt[r] > best) best = cnt[r] }
    print best + 0
}
