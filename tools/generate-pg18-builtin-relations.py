#!/usr/bin/env python3
"""Write the built-in indexes and TOAST tables of PostgreSQL 18.6.

usage: generate-pg18-builtin-relations.py --dsn DSN --mode write|check
       --output src/sql/catalog_builtin_relations.rs

Queries a PostgreSQL 18.6 server for the indexes and TOAST tables initdb
creates (OIDs below 16384): the system catalogs' indexes with the primary-key
and unique constraints that own them, and the TOAST tables (with their
indexes) of the system catalogs and of information_schema's tables, and for
the `pg_depend` rows of those relations, of information_schema's relations,
types and routines, and of the system views' row types and rules, and why
`view_query_is_auto_updatable` refuses a `DELETE` from each built-in view
(tried in a rolled-back subtransaction). It writes them with the SHA-256
digests of the extraction SQL and its `psql -At` output.
Every index is an immediate, valid btree index on plain columns; the generator
fails otherwise. `check` fails when the written file differs from what the
server returns.
"""
import argparse, hashlib, json, subprocess, sys

parser = argparse.ArgumentParser()
parser.add_argument("--dsn", required=True, help="libpq connection string of a PostgreSQL 18.6 server")
parser.add_argument("--mode", choices=("write", "check"), required=True)
parser.add_argument("--output", required=True)
options = parser.parse_args()


def psql(sql):
    return subprocess.run(["psql", "-X", "-At", options.dsn, "-c", sql],
                          capture_output=True, text=True, check=True).stdout


# Deletes from each built-in view in a subtransaction that is always rolled
# back, and returns the DETAIL of the error that refuses it, or NULL when the
# view is automatically updatable.
VIEW_REFUSAL_FUNCTION = (
    "CREATE FUNCTION pg_temp.view_delete_refusal(view regclass) RETURNS text "
    "LANGUAGE plpgsql AS $$ DECLARE detail text; BEGIN "
    "BEGIN EXECUTE format('DELETE FROM %s', view); "
    "RAISE EXCEPTION USING ERRCODE = 'P0001'; "
    "EXCEPTION WHEN object_not_in_prerequisite_state THEN "
    "GET STACKED DIAGNOSTICS detail = PG_EXCEPTION_DETAIL; RETURN detail; "
    "WHEN raise_exception THEN RETURN NULL; END; END $$"
)


def psql_with_view_refusals(sql):
    return subprocess.run(
        ["psql", "-X", "-At", "-q", "-v", "ON_ERROR_STOP=1", options.dsn,
         "-c", "BEGIN", "-c", VIEW_REFUSAL_FUNCTION, "-c", sql, "-c", "ROLLBACK"],
        capture_output=True, text=True, check=True).stdout


version = psql("SHOW server_version").strip()
if not version.startswith("18.6"):
    sys.exit(f"reference server is {version}, not PostgreSQL 18.6")

SQL = {
    "indexes": (
        "SELECT coalesce(jsonb_agg(jsonb_build_array(c.oid::integer, c.relname::text, "
        "c.relnamespace::integer, i.indrelid::integer, i.indisunique, i.indisprimary, "
        "string_to_array(i.indkey::text, ' ')::integer[], "
        "string_to_array(i.indclass::text, ' ')::integer[], "
        "string_to_array(i.indcollation::text, ' ')::integer[], c.relisshared, "
        "pg_catalog.pg_get_indexdef(c.oid), "
        "(SELECT k.oid::integer FROM pg_catalog.pg_constraint k WHERE k.conindid = c.oid), "
        "c.relam::integer, i.indnatts = i.indnkeyatts AND i.indimmediate AND i.indisvalid "
        "AND i.indisready AND i.indislive AND NOT i.indisclustered AND NOT i.indisreplident "
        "AND NOT i.indnullsnotdistinct AND NOT i.indcheckxmin AND i.indexprs IS NULL "
        "AND i.indpred IS NULL AND i.indoption::text ~ '^[0 ]*$') ORDER BY c.oid), '[]') "
        "FROM pg_catalog.pg_class c JOIN pg_catalog.pg_index i ON i.indexrelid = c.oid "
        "WHERE c.oid < 16384"
    ),
    "toast": (
        "SELECT coalesce(jsonb_agg(jsonb_build_array(t.oid::integer, t.relname::text, "
        "o.oid::integer, i.indexrelid::integer, t.relisshared) ORDER BY t.oid), '[]') "
        "FROM pg_catalog.pg_class t JOIN pg_catalog.pg_class o ON o.reltoastrelid = t.oid "
        "JOIN pg_catalog.pg_index i ON i.indrelid = t.oid "
        "WHERE t.relkind = 't' AND t.oid < 16384"
    ),
    "keys": (
        "SELECT coalesce(jsonb_agg(jsonb_build_array(k.oid::integer, k.conname::text, "
        "k.contype::text, k.conindid::integer, k.condeferrable, k.condeferred, k.conenforced, "
        "k.convalidated, k.conislocal, k.coninhcount, k.connoinherit, k.conperiod, "
        "k.conname = x.relname AND (k.contype = 'p') = i.indisprimary AND k.conrelid = i.indrelid "
        "AND array_to_string(k.conkey, ' ') = i.indkey::text) ORDER BY k.oid), '[]') "
        "FROM pg_catalog.pg_constraint k JOIN pg_catalog.pg_index i ON i.indexrelid = k.conindid "
        "JOIN pg_catalog.pg_class x ON x.oid = k.conindid "
        "WHERE k.contype IN ('p', 'u') AND k.oid < 16384"
    ),
    "attributes": (
        "SELECT coalesce(jsonb_agg(jsonb_build_array(a.attrelid::integer, a.attname::text, "
        "a.atttypid::integer, a.attlen, a.attnum, a.atttypmod, a.attndims, t.typbyval, "
        "ascii(a.attalign), ascii(a.attstorage), "
        "CASE WHEN a.attcompression = '' THEN 0 ELSE ascii(a.attcompression) END, "
        "a.attnotnull, a.atthasdef, a.atthasmissing, "
        "CASE WHEN a.attidentity = '' THEN 0 ELSE ascii(a.attidentity) END, "
        "CASE WHEN a.attgenerated = '' THEN 0 ELSE ascii(a.attgenerated) END, "
        "a.attisdropped, a.attislocal, a.attinhcount, a.attcollation::integer, "
        "a.attstattarget) ORDER BY a.attrelid, a.attnum), '[]') "
        "FROM pg_catalog.pg_attribute a JOIN pg_catalog.pg_class c ON c.oid = a.attrelid "
        "JOIN pg_catalog.pg_type t ON t.oid = a.atttypid "
        "WHERE c.oid < 16384 AND c.relkind IN ('i', 't') AND a.attnum <> 0 "
        "AND NOT a.attisdropped"
    ),
    "dependencies": (
        "SELECT coalesce(jsonb_agg(jsonb_build_array(d.classid::integer, d.objid::integer, "
        "d.objsubid, d.refclassid::integer, d.refobjid::integer, d.refobjsubid, d.deptype::text) "
        "ORDER BY d.classid, d.objid, d.objsubid, d.refclassid, d.refobjid, d.refobjsubid, "
        "d.deptype), '[]') "
        "FROM pg_catalog.pg_depend d WHERE d.objid < 16384 AND ("
        "(d.classid = 'pg_catalog.pg_class'::regclass AND EXISTS (SELECT FROM "
        "pg_catalog.pg_class c WHERE c.oid = d.objid AND (c.relkind IN ('i', 't') "
        "OR c.relnamespace = 'information_schema'::regnamespace))) "
        "OR (d.classid = 'pg_catalog.pg_type'::regclass AND EXISTS (SELECT FROM "
        "pg_catalog.pg_type t WHERE t.oid = d.objid "
        "AND t.typnamespace IN ('pg_catalog'::regnamespace, 'information_schema'::regnamespace))) "
        "OR (d.classid = 'pg_catalog.pg_proc'::regclass AND EXISTS (SELECT FROM "
        "pg_catalog.pg_proc p WHERE p.oid = d.objid "
        "AND p.pronamespace = 'information_schema'::regnamespace)) "
        "OR (d.classid = 'pg_catalog.pg_rewrite'::regclass AND EXISTS (SELECT FROM "
        "pg_catalog.pg_rewrite r JOIN pg_catalog.pg_class c ON c.oid = r.ev_class "
        "WHERE r.oid = d.objid "
        "AND c.relnamespace IN ('pg_catalog'::regnamespace, 'information_schema'::regnamespace))))"
    ),
    "view_refusals": (
        "SELECT coalesce(jsonb_agg(jsonb_build_array(c.oid::integer, c.relname::text, "
        "pg_temp.view_delete_refusal(c.oid)) ORDER BY c.oid), '[]') "
        "FROM pg_catalog.pg_class c WHERE c.relkind = 'v' AND c.oid < 16384"
    ),
}
extraction = VIEW_REFUSAL_FUNCTION + "\n" + "\n".join(SQL.values()) + "\n"
outputs = {
    name: (psql_with_view_refusals if name == "view_refusals" else psql)(sql)
    for name, sql in SQL.items()
}
data = {name: json.loads(output) for name, output in outputs.items()}

indexes, toast, keys = data["indexes"], data["toast"], data["keys"]
for row in indexes:
    if row[12] != 403 or row[13] is not True or len(row[6]) != len(row[7]) != len(row[8]):
        sys.exit(f"built-in index {row[1]} has an unexpected shape: {row}")
if not indexes or not toast or not keys:
    sys.exit("the reference server returned no built-in indexes, TOAST tables or keys")
for row in keys:
    if row[4:] != [False, False, True, True, True, 0, True, False, True]:
        sys.exit(f"built-in key {row[1]} has an unexpected shape: {row}")
index_oids = {row[0] for row in indexes}
for row in toast:
    if row[3] not in index_oids:
        sys.exit(f"TOAST table {row[1]} has no generated index")
for row in data["dependencies"]:
    if row[6] not in ("a", "i", "n"):
        sys.exit(f"unexpected built-in relation dependency {row}")

# PostgreSQL's `view_query_is_auto_updatable` details, by pos3ql's names.
REFUSALS = {
    "Views containing DISTINCT are not automatically updatable.": "Distinct",
    "Views containing GROUP BY are not automatically updatable.": "GroupBy",
    "Views containing HAVING are not automatically updatable.": "Having",
    "Views containing UNION, INTERSECT, or EXCEPT are not automatically updatable.": "SetOperation",
    "Views containing WITH are not automatically updatable.": "With",
    "Views containing LIMIT or OFFSET are not automatically updatable.": "LimitOffset",
    "Views that return aggregate functions are not automatically updatable.": "Aggregate",
    "Views that return window functions are not automatically updatable.": "Window",
    "Views that return set-returning functions are not automatically updatable.": "SetReturning",
    "Views that do not select from a single table or view are not automatically updatable.":
        "NotSingleRelation",
}
for row in data["view_refusals"]:
    if row[2] is not None and row[2] not in REFUSALS:
        sys.exit(f"built-in view {row[1]} is refused for an unexpected reason: {row[2]}")


def bool_text(value):
    return "true" if value else "false"


def slice_text(values):
    return "&[" + ", ".join(str(value) for value in values) + "]"


lines = [
    "//! The indexes and TOAST tables PostgreSQL 18.6's initdb creates, in OID order,",
    "//! and how its built-in views refuse writes.",
    "//! Generated by tools/generate-pg18-builtin-relations.py; do not edit.",
    "//! Extraction SQL SHA256: " + hashlib.sha256(extraction.encode()).hexdigest(),
    "//! Result JSON SHA256: "
    + hashlib.sha256("".join(outputs.values()).encode()).hexdigest(),
    "//! https://github.com/postgres/postgres/blob/REL_18_6/src/include/catalog/pg_class.h",
    "",
    "use super::query::NotAutoUpdatable;",
    "use super::types::Datum;",
    "",
    "/// A built-in btree index: immediate, valid, on plain key columns, with",
    "/// no predicate. `key` is the primary-key or unique constraint that owns",
    "/// it, named as the index.",
    "#[derive(Clone, Copy)]",
    "pub(crate) struct BuiltinIndex {",
    "    pub(crate) oid: i32,",
    "    pub(crate) name: &'static str,",
    "    pub(crate) namespace: i32,",
    "    pub(crate) relation: i32,",
    "    pub(crate) unique: bool,",
    "    pub(crate) primary: bool,",
    "    pub(crate) columns: &'static [i16],",
    "    pub(crate) operator_classes: &'static [i32],",
    "    pub(crate) collations: &'static [i32],",
    "    pub(crate) shared: bool,",
    "    pub(crate) definition: &'static str,",
    "    pub(crate) key: Option<i32>,",
    "}",
    "",
    "/// A built-in TOAST table; its index is among `INDEXES`.",
    "#[derive(Clone, Copy)]",
    "pub(crate) struct BuiltinToast {",
    "    pub(crate) oid: i32,",
    "    pub(crate) name: &'static str,",
    "    pub(crate) owner: i32,",
    "    pub(crate) shared: bool,",
    "}",
    "",
    "#[rustfmt::skip]",
    "pub(crate) const INDEXES: &[BuiltinIndex] = &[",
]
for row in indexes:
    lines.append(
        f"    BuiltinIndex {{ oid: {row[0]}, name: {json.dumps(row[1])}, namespace: {row[2]}, "
        f"relation: {row[3]}, unique: {bool_text(row[4])}, primary: {bool_text(row[5])}, "
        f"columns: {slice_text(row[6])}, operator_classes: {slice_text(row[7])}, "
        f"collations: {slice_text(row[8])}, shared: {bool_text(row[9])}, "
        f"definition: {json.dumps(row[10])}, "
        f"key: {'None' if row[11] is None else f'Some({row[11]})'} }},"
    )
lines += ["];", "", "#[rustfmt::skip]", "pub(crate) const TOAST_TABLES: &[BuiltinToast] = &["]
for row in toast:
    lines.append(
        f"    BuiltinToast {{ oid: {row[0]}, name: {json.dumps(row[1])}, owner: {row[2]}, "
        f"shared: {bool_text(row[4])} }},"
    )
lines += [
    "];",
    "",
    "/// Their `pg_attribute` rows, system columns of the TOAST tables included.",
    "#[rustfmt::skip]",
    "pub(crate) const ATTRIBUTE_ROWS: &[[Datum<'static>; 25]] = &[",
]
for a in data["attributes"]:
    stattarget = "Datum::Null" if a[20] is None or a[20] == -1 else f"Datum::Int2({a[20]})"
    lines.append(
        f"    [Datum::Oid({a[0]}), Datum::Text({json.dumps(a[1])}), Datum::Oid({a[2]}), "
        f"Datum::Int2({a[3]}), Datum::Int2({a[4]}), Datum::Int4({a[5]}), Datum::Int2({a[6]}), "
        f"Datum::Bool({bool_text(a[7])}), Datum::Char({a[8]}), Datum::Char({a[9]}), "
        f"Datum::Char({a[10]}), Datum::Bool({bool_text(a[11])}), Datum::Bool({bool_text(a[12])}), "
        f"Datum::Bool({bool_text(a[13])}), Datum::Char({a[14]}), Datum::Char({a[15]}), "
        f"Datum::Bool({bool_text(a[16])}), Datum::Bool({bool_text(a[17])}), Datum::Int2({a[18]}), "
        f"Datum::Oid({a[19]}), {stattarget}, Datum::Null, Datum::Null, Datum::Null, Datum::Null],"
    )
lines += [
    "];",
    "",
    "/// The `pg_depend` rows of these relations, of information_schema's",
    "/// relations, types and routines, and of the system views' row types and",
    "/// rules: `(classid, objid, objsubid, refclassid, refobjid, refobjsubid,",
    "/// deptype)`.",
    "#[rustfmt::skip]",
    "pub(crate) const DEPENDENCIES: &[(i32, i32, i32, i32, i32, i32, u8)] = &[",
]
for d in data["dependencies"]:
    lines.append(f"    ({d[0]}, {d[1]}, {d[2]}, {d[3]}, {d[4]}, {d[5]}, b'{d[6]}'),")
lines += [
    "];",
    "",
    "/// Why PostgreSQL refuses to write through each built-in view, by OID; a",
    "/// view it writes through automatically is absent.",
    "#[rustfmt::skip]",
    "pub(crate) const VIEW_WRITE_REFUSALS: &[(i32, NotAutoUpdatable)] = &[",
]
for row in data["view_refusals"]:
    if row[2] is not None:
        lines.append(f"    ({row[0]}, NotAutoUpdatable::{REFUSALS[row[2]]}), // {row[1]}")
lines.append("];")
text = "\n".join(lines) + "\n"

if options.mode == "write":
    open(options.output, "w").write(text)
elif open(options.output).read() != text:
    sys.exit(f"{options.output} differs from the reference server")
