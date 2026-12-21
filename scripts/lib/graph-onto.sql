-- Graph quality yardsticks 3..6 beside A·B (owner decision 2026-12-21, C-ONTO1-METRICS1). Read-only.
-- Output, `psql -qAt`: one summary line, then one line per note->concept edge.
--   S|notes|no_concept|concepts|single|approved|declined
--   E|<note id>|<concept id>
-- Graph: a note is a document under /vault/wiki/wiki-*; a concept is `concept:*`; the edges are the
-- `about` edges note -> concept (tool:* tags are left out, as in A·B). doctor joins the edge lines
-- into connected components (scripts/lib/graph-components.awk).
--   no_concept  notes with no such edge                              (yardstick 1: no_concept / notes)
--   single      concepts that sit on exactly one note                (yardstick 2: single / concepts)
--   approved    owner merges: `concept_merged` events with judge=owner   (yardstick 4: approved /
--   declined    card 거절 presses: `repair_reviewed` kind=concept choice=drop   (approved + declined))
-- Approvals were not recorded before `concept_merged` existed, so both counts start at the first
-- `concept_merged` event. With none yet both are 0 and doctor reads that as "cannot measure".
begin transaction read only;
with notes as (
    select distinct 'doc:' || source_path as id from document where source_path like '/vault/wiki/wiki-%'
),
ab as (
    select distinct e.src, e.dst from edge e join notes n on n.id = e.src
    where e.kind = 'about' and e.dst like 'concept:%'
),
per_concept as (select dst, count(*) as k from ab group by dst),
since as (select min(observed_at) as t from event_log where event_name = 'concept_merged')
-- One statement: a WITH name lives only inside the statement it opens, so the S line and the E lines
-- are two arms of one union (a second `select ... from ab;` died with `relation "ab" does not exist`).
select line from (
select 0 as ord, ''::text as k, 'S'
    || '|' || (select count(*) from notes)
    || '|' || (select count(*) from notes where id not in (select src from ab))
    || '|' || (select count(*) from per_concept)
    || '|' || (select count(*) from per_concept where k = 1)
    || '|' || (select count(*) from event_log, since
               where event_name = 'concept_merged' and attributes->>'judge' = 'owner')
    || '|' || (select count(*) from event_log, since
               where event_name = 'repair_reviewed' and attributes->>'kind' = 'concept'
                 and attributes->>'choice' = 'drop' and observed_at >= since.t)
    as line
union all
select 1, src || '|' || dst, 'E|' || src || '|' || dst from ab
) lines order by ord, k;
commit;
