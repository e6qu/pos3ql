-- ANALYZE gathers range and multirange statistics (bounds and length
-- histograms, empty fraction) and distinct statistics for a type with
-- equality but no ordering (cid), as pg_stats shows them.
CREATE TABLE rs (r int4range, m int4multirange, n numrange, c cid, d daterange, t tstzrange);
INSERT INTO rs SELECT int4range(g, g + g % 4), int4multirange(int4range(g, g + 2), int4range(g + 5, NULL)),
       numrange(g / 4.0, g, '[]'), (g % 3)::text::cid,
       daterange(date '2024-01-01' + g, date '2024-01-01' + g * 2),
       tstzrange(timestamptz '2024-01-01 00:00+00' + g * interval '1 hour', NULL)
FROM generate_series(1, 12) g;
INSERT INTO rs VALUES (NULL, '{}', 'empty', '7', 'empty', '(,)');
ALTER TABLE rs ALTER r SET STATISTICS 4, ALTER m SET STATISTICS 4, ALTER n SET STATISTICS 4,
  ALTER c SET STATISTICS 2, ALTER d SET STATISTICS 3, ALTER t SET STATISTICS 3;
ANALYZE rs;
SELECT attname, null_frac, avg_width, n_distinct, most_common_vals, most_common_freqs,
       histogram_bounds, correlation
FROM pg_stats WHERE tablename = 'rs' ORDER BY attname;
SELECT attname, range_empty_frac, range_length_histogram, range_bounds_histogram
FROM pg_stats WHERE tablename = 'rs' ORDER BY attname;
SELECT attname, pg_typeof(range_length_histogram), pg_typeof(range_bounds_histogram)
FROM pg_stats WHERE tablename = 'rs' AND attname IN ('d', 'm') ORDER BY attname;
CREATE TABLE cs (c cid, r int4range);
INSERT INTO cs SELECT (g % 5)::text::cid, int4range(g % 4, g % 4 + 1) FROM generate_series(1, 40) g;
INSERT INTO cs VALUES (NULL, NULL), ('100', 'empty');
ANALYZE cs;
SELECT attname, null_frac, n_distinct, most_common_vals, most_common_freqs, histogram_bounds,
       range_empty_frac, range_length_histogram, range_bounds_histogram
FROM pg_stats WHERE tablename = 'cs' ORDER BY attname;
CREATE TABLE es (r int4range);
INSERT INTO es VALUES ('empty'), ('empty'), (NULL);
ANALYZE es;
SELECT null_frac, n_distinct, most_common_vals, range_empty_frac, range_length_histogram,
       range_bounds_histogram
FROM pg_stats WHERE tablename = 'es';
