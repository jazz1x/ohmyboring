CREATE EXTENSION IF NOT EXISTS vector;
CREATE TABLE dead (id int PRIMARY KEY, v vector(64)) WITH (autovacuum_enabled = false);
CREATE INDEX dead_v ON dead USING hnsw (v vector_cosine_ops);
SET enable_seqscan = off;

CREATE FUNCTION unit(seed int) RETURNS vector AS $$
    SELECT array_agg(1.0 + 0.001 * sin(seed * g))::vector(64) FROM generate_series(1, 64) g
$$ LANGUAGE sql IMMUTABLE;

INSERT INTO dead SELECT i, unit(i) FROM generate_series(1, 200) i;
DELETE FROM dead;
INSERT INTO dead SELECT i, unit(i) FROM generate_series(1001, 1004) i;
SELECT 'after delete' AS step, count(*) FROM (SELECT id FROM dead ORDER BY v <=> unit(1) LIMIT 50) t;

TRUNCATE dead;
INSERT INTO dead SELECT i, unit(i) FROM generate_series(1001, 1004) i;
SELECT 'after truncate' AS step, count(*) FROM (SELECT id FROM dead ORDER BY v <=> unit(1) LIMIT 50) t;
