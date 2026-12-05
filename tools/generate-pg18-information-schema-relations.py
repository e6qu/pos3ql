#!/usr/bin/env python3
"""Write the catalog rows of PostgreSQL 18.6's information_schema relations.

usage: generate-pg18-information-schema-relations.py --dsn DSN --mode write|check
       --output src/sql/catalog_information_relations.rs

Queries a PostgreSQL 18.6 server for information_schema's 65 views and 4
tables, in OID order: their pg_class identity, their pg_attribute rows, the
pg_type rows of their row types and those types' arrays, each view's
query as pg_get_viewdef prints it, and the rows of the four
tables (sql_features, sql_implementation_info, sql_parts, sql_sizing).

initdb creates information_schema after it imports the platform's collations,
so these OIDs follow the pinned CI reference image (`postgres:18` on Debian
trixie; CONTRIBUTING.md names the digest), where the schema is 13293. The
script refuses another numbering. The file records the SHA-256 digests of the
extraction SQL and its `psql -At` output. `check` fails when the written file
differs from what the server returns.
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


version = psql("SHOW server_version").strip()
if not version.startswith("18.6"):
    sys.exit(f"reference server is {version}, not PostgreSQL 18.6")
if psql("SELECT 'information_schema'::regnamespace::oid").strip() != "13293":
    sys.exit("information_schema is not 13293: use the pinned CI reference image")

relations_sql = (
    "SELECT coalesce(jsonb_agg(jsonb_build_array(c.oid::integer, c.relname::text, c.relkind::text, "
    "c.reltype::integer, t.typarray::integer, c.relnatts, c.relam::integer, c.relacl::text, "
    "coalesce(r.oid::integer, 0), CASE WHEN c.relkind = 'v' THEN pg_get_viewdef(c.oid) END) "
    "ORDER BY c.oid), '[]') "
    "FROM pg_catalog.pg_class c JOIN pg_catalog.pg_type t ON t.oid = c.reltype "
    "LEFT JOIN pg_catalog.pg_rewrite r ON r.ev_class = c.oid "
    "WHERE c.relnamespace = 'information_schema'::regnamespace")
attributes_sql = (
    "SELECT coalesce(jsonb_agg(jsonb_build_array(a.attrelid::integer, a.attname::text, "
    "a.atttypid::integer, a.attlen, a.attnum, a.atttypmod, a.attndims, t.typbyval, "
    "ascii(a.attalign), ascii(a.attstorage), a.attnotnull, a.atthasdef, a.attislocal, "
    "a.attinhcount, a.attcollation::integer) ORDER BY a.attrelid, a.attnum), '[]') "
    "FROM pg_catalog.pg_attribute a JOIN pg_catalog.pg_class c ON c.oid = a.attrelid "
    "JOIN pg_catalog.pg_type t ON t.oid = a.atttypid "
    "WHERE c.relnamespace = 'information_schema'::regnamespace AND a.attnum <> 0")
type_columns = [
    "oid::integer", "typname::text", "typnamespace::integer", "typowner::integer",
    "typlen", "typbyval", "typtype::text", "typcategory::text", "typispreferred",
    "typisdefined", "typdelim::text", "typrelid::integer", "typsubscript::oid::integer",
    "typelem::integer", "typarray::integer", "typinput::oid::integer",
    "typoutput::oid::integer", "typreceive::oid::integer", "typsend::oid::integer",
    "typmodin::oid::integer", "typmodout::oid::integer", "typanalyze::oid::integer",
    "typalign::text", "typstorage::text", "typnotnull", "typbasetype::integer",
    "typtypmod", "typndims", "typcollation::integer", "typdefaultbin::text",
    "typdefault", "typacl::text",
] + [f"{column}::text" for column in ["typsubscript", "typinput", "typoutput", "typreceive",
                                       "typsend", "typmodin", "typmodout", "typanalyze"]]
types_sql = (
    "SELECT coalesce(jsonb_agg(jsonb_build_array(" + ", ".join(type_columns) +
    ") ORDER BY oid), '[]') FROM pg_catalog.pg_type t "
    "WHERE t.typnamespace = 'information_schema'::regnamespace AND (t.typrelid <> 0 OR "
    "EXISTS (SELECT FROM pg_catalog.pg_type e WHERE e.oid = t.typelem AND e.typrelid <> 0))")
TABLES = ("sql_features", "sql_implementation_info", "sql_parts", "sql_sizing")
# json (not jsonb) keeps the columns in their table order.
table_sql = {
    name: f"SELECT coalesce(json_agg(row_to_json(s)), '[]') FROM information_schema.{name} s"
    for name in TABLES
}

sql = "\n".join([relations_sql, attributes_sql, types_sql] + [table_sql[name] for name in TABLES])
outputs = [psql(relations_sql), psql(attributes_sql), psql(types_sql)] + \
    [psql(table_sql[name]) for name in TABLES]
relations, attributes, types = (json.loads(output) for output in outputs[:3])
tables = {name: json.loads(output) for name, output in zip(TABLES, outputs[3:])}
# initdb records its locale as the COLLATING SEQUENCE; pos3ql fills in its
# own database-default collation.
collate = psql("SELECT datcollate FROM pg_database WHERE datname = 'template1'").strip()
for row in tables["sql_implementation_info"]:
    if row["implementation_info_id"] == "10004":
        if row["character_value"] != collate:
            sys.exit(f"COLLATING SEQUENCE {row['character_value']} is not template1's {collate}")
        row["character_value"] = None

views = [row for row in relations if row[2] == "v"]
plain = [row for row in relations if row[2] == "r"]
if len(views) != 65 or [row[1] for row in plain] != list(TABLES):
    sys.exit(f"expected 65 views and the tables {TABLES}; found {len(relations)} relations")
for row in relations:
    if row[7] not in (None, "{postgres=arwdDxtm/postgres,=r/postgres}"):
        sys.exit(f"{row[1]} has an unexpected ACL {row[7]}")
    if (row[2] == "v") != (row[8] != 0):
        sys.exit(f"{row[1]}'s rule does not match its kind")
if len(types) != 2 * len(relations):
    sys.exit(f"expected {2 * len(relations)} row and array types, found {len(types)}")


def text(value):
    return "None" if value is None else "Some(" + json.dumps(value, ensure_ascii=False) + ")"


def char(value):
    return "b" + json.dumps(value).replace('"', "'")


lines = [
    "//! information_schema's relations in PostgreSQL 18.6, in OID order.",
    "//! Generated by tools/generate-pg18-information-schema-relations.py; do not edit.",
    "//! Extraction SQL SHA256: " + hashlib.sha256((sql + "\n").encode()).hexdigest(),
    "//! Result JSON SHA256: " + hashlib.sha256("".join(outputs).encode()).hexdigest(),
    "//! https://github.com/postgres/postgres/blob/REL_18_6/src/backend/catalog/information_schema.sql",
    "",
    "use super::type_rows::BuiltinTypeRow;",
    "use crate::sql::types::Datum;",
    "",
    "/// One information_schema view or table: its `pg_class` identity, the",
    "/// array type of its row type, whether `PUBLIC` may read it, and a view's",
    "/// query as `pg_get_viewdef` prints it (`generate-pg18-rewrite-rules.py`",
    "/// writes its `_RETURN` rule and pretty text).",
    "#[derive(Clone, Copy, Debug)]",
    "pub(crate) struct InformationSchemaRelation {",
    "    pub(crate) oid: i32,",
    "    pub(crate) name: &'static str,",
    "    pub(crate) kind: u8,",
    "    pub(crate) row_type_oid: i32,",
    "    pub(crate) array_type_oid: i32,",
    "    pub(crate) attributes: i16,",
    "    pub(crate) access_method: i32,",
    "    pub(crate) public: bool,",
    "    pub(crate) definition: Option<&'static str>,",
    "}",
    "",
    "#[rustfmt::skip]",
    "pub(crate) const RELATIONS: &[InformationSchemaRelation] = &[",
]
for oid, name, kind, row_type, array_type, natts, am, acl, rule, definition in relations:
    lines.append(
        f"    InformationSchemaRelation {{ oid: {oid}, name: {json.dumps(name)}, kind: {char(kind)}, "
        f"row_type_oid: {row_type}, array_type_oid: {array_type}, attributes: {natts}, "
        f"access_method: {am}, public: {'true' if acl else 'false'}, "
        f"definition: {text(definition)} }},")
lines += ["];", "",
          "/// The relations' `pg_attribute` rows in PostgreSQL's 25-column form.",
          "#[rustfmt::skip]",
          "pub(crate) const ATTRIBUTE_ROWS: &[[Datum<'static>; 25]] = &["]
for (relation, name, type_oid, length, number, modifier, dimensions, by_value, align, storage,
     not_null, has_default, local, inherited, collation) in attributes:
    lines.append(
        f"    [Datum::Oid({relation}), Datum::Text({json.dumps(name)}), Datum::Oid({type_oid}), "
        f"Datum::Int2({length}), Datum::Int2({number}), Datum::Int4({modifier}), "
        f"Datum::Int2({dimensions}), Datum::Bool({'true' if by_value else 'false'}), "
        f"Datum::Char({align}), Datum::Char({storage}), Datum::Char(0), "
        f"Datum::Bool({'true' if not_null else 'false'}), Datum::Bool({'true' if has_default else 'false'}), "
        f"Datum::Bool(false), Datum::Char(0), Datum::Char(0), Datum::Bool(false), "
        f"Datum::Bool({'true' if local else 'false'}), Datum::Int2({inherited}), "
        f"Datum::Oid({collation}), Datum::Null, Datum::Null, Datum::Null, Datum::Null, Datum::Null],")
fields = [
    ("oid", "i32"), ("name", "&'static str"), ("namespace", "i32"), ("owner", "i32"),
    ("len", "i16"), ("by_value", "bool"), ("kind", "u8"), ("category", "u8"),
    ("preferred", "bool"), ("defined", "bool"), ("delimiter", "u8"), ("relation", "i32"),
    ("subscript", "i32"), ("element", "i32"), ("array", "i32"), ("input", "i32"),
    ("output", "i32"), ("receive", "i32"), ("send", "i32"), ("modifier_input", "i32"),
    ("modifier_output", "i32"), ("analyze", "i32"), ("align", "u8"), ("storage", "u8"),
    ("not_null", "bool"), ("base_type", "i32"), ("type_modifier", "i32"),
    ("dimensions", "i32"), ("collation", "i32"),
    ("default_node", "Option"), ("default", "Option"), ("acl", "Option"),
    ("routine_names", "["),
]
lines += ["];", "",
          "/// The `pg_type` rows of the relations' row types and their arrays.",
          "#[rustfmt::skip]",
          "pub(crate) const TYPE_ROWS: &[BuiltinTypeRow] = &["]
for row in types:
    row = row[:len(fields) - 1] + [row[len(fields) - 1:]]
    values = []
    for (name, kind), value in zip(fields, row):
        if kind == "u8":
            values.append(f"{name}: {char(value)}")
        elif kind == "Option":
            values.append(f"{name}: {text(value)}")
        elif kind == "&'static str":
            values.append(f"{name}: {json.dumps(value)}")
        elif kind == "[":
            values.append(f"{name}: [" + ", ".join(json.dumps(v) for v in value) + "]")
        elif kind == "bool":
            values.append(f"{name}: {'true' if value else 'false'}")
        else:
            values.append(f"{name}: {value}")
    lines.append("    BuiltinTypeRow { " + ", ".join(values) + " },")
lines.append("];")
for name in TABLES:
    rows = tables[name]
    columns = list(rows[0])
    lines += ["", f"/// The rows of `information_schema.{name}` ({', '.join(columns)}).",
              "#[rustfmt::skip]",
              f"pub(crate) const {name.upper()}: &[[Option<&str>; {len(columns)}]] = &["]
    for row in rows:
        values = [None if row[column] is None else str(row[column]) for column in columns]
        lines.append("    [" + ", ".join(text(value) for value in values) + "],")
    lines.append("];")
result = "\n".join(lines) + "\n"

if options.mode == "write":
    open(options.output, "w").write(result)
elif open(options.output).read() != result:
    sys.exit(f"{options.output} differs from the reference server")
