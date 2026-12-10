-- Graph yardsticks A and B (owner decision 2026-12-09). One row: notes|linked|concepts|single.
--   A = linked / notes      notes that share at least one concept with another note (higher is better)
--   B = single / concepts   concepts that sit on exactly one note (lower is better)
-- A note is a document under /vault/wiki/wiki-*; a concept is an `about` edge to concept:* (tool:* tags
-- are left out: they saturate A at 99%). Read-only.
begin transaction read only;
with notes as (
    select distinct 'doc:' || source_path as id from document where source_path like '/vault/wiki/wiki-%'
),
ab as (
    select e.src, e.dst from edge e join notes n on n.id = e.src
    where e.kind = 'about' and e.dst like 'concept:%'
),
per_concept as (select dst, count(distinct src) as k from ab group by dst)
select
    (select count(*) from notes)
    || '|' || (select count(distinct ab.src) from ab join per_concept p using (dst) where p.k >= 2)
    || '|' || (select count(*) from per_concept)
    || '|' || (select count(*) from per_concept where k = 1);
commit;
