"""Check that `EXPLAIN` output has PostgreSQL 18's format.

Plan choice and every figure in a plan are pos3ql's own (PLAN.md, "The
public interface"), so a differential run does not compare plans. It checks
that each plan is laid out as PostgreSQL lays it out: text lines are node
lines (`->  Seq Scan on t  (cost=0.00..1.01 rows=1 width=4)`), subplan
headers or `Label: value` properties; `FORMAT JSON`, `XML` and `YAML` use
only PostgreSQL's node and field names.

The names come from PostgreSQL 18.6's `src/backend/commands/explain.c` and
`explain_format.c` (tag REL_18_6,
<https://github.com/postgres/postgres/blob/REL_18_6/src/backend/commands/explain.c>):
the `pname`/`sname` node names, and the labels passed to `ExplainProperty*`,
`ExplainOpenGroup` and the text-format `appendStringInfo` calls.
"""

import re
import xml.etree.ElementTree


NODE_NAMES = frozenset((
    "Aggregate", "Append", "Bitmap Heap Scan", "Bitmap Index Scan", "BitmapAnd", "BitmapOr",
    "CTE Scan", "Custom Scan", "Foreign Delete", "Foreign Insert", "Foreign Scan",
    "Foreign Update", "Function Scan", "Gather", "Gather Merge", "Group", "GroupAggregate",
    "Hash", "Hash Join", "HashAggregate", "HashSetOp", "Incremental Sort", "Index Only Scan",
    "Index Scan", "Limit", "LockRows", "Materialize", "Memoize", "Merge", "Merge Append",
    "Merge Join", "MixedAggregate", "ModifyTable", "Named Tuplestore Scan", "Nested Loop",
    "ProjectSet", "Recursive Union", "Result", "Sample Scan", "Seq Scan", "SetOp", "Sort",
    "Subquery Scan", "Table Function Scan", "Tid Range Scan", "Tid Scan", "Unique",
    "Values Scan", "WindowAgg", "WorkTable Scan",
))
# A ModifyTable node's text line names its operation, as does each target
# table's line under it.
OPERATIONS = ("Insert", "Update", "Delete", "Merge", "Foreign Insert", "Foreign Update",
              "Foreign Delete", "Foreign Merge")
STRUCTURED_NODES = NODE_NAMES
TEXT_NODES = NODE_NAMES | frozenset(OPERATIONS)

LABELS = frozenset((
    "Actual Loops", "Actual Rows", "Actual Startup Time", "Actual Total Time", "Alias",
    "Async Capable", "Average Sort Space Used", "Batches", "Buckets", "Buffers", "CTE Name",
    "Cache Evictions", "Cache Hits", "Cache Key", "Cache Misses", "Cache Mode",
    "Cache Overflows", "Calls", "Command", "Conflict Arbiter Indexes", "Conflict Filter",
    "Conflict Resolution", "Conflicting Tuples", "Constraint Name", "Custom Plan Provider",
    "Deform", "Disabled", "Disk Usage", "Emission", "Evictions", "Exact Heap Blocks",
    "Execution Time", "Expressions", "Filter", "Format", "Full-sort Groups", "Function Call",
    "Function Name", "Functions", "Generation", "Group Count", "Group Key", "Group Keys",
    "Grouping Set", "Grouping Sets", "Hash Batches", "Hash Buckets", "Hash Cond", "Hash Key",
    "Hash Keys", "HashAgg Batches", "Heap Blocks", "Heap Fetches", "Hits", "I/O Timings",
    "Incremental Sort Groups", "Index Cond", "Index Name", "Index Searches", "Inlining",
    "Inner Unique", "Item", "JIT", "Join Filter", "Join Type", "Local Dirtied Blocks",
    "Local Hit Blocks", "Local I/O Read Time", "Local I/O Write Time", "Local Read Blocks",
    "Local Written Blocks", "Lossy Heap Blocks", "Maximum Storage", "Memory",
    "Memory Allocated", "Memory Usage", "Memory Used", "Merge Cond", "Misses", "Node Type",
    "One-Time Filter", "Operation", "Optimization", "Options", "Order By",
    "Original Hash Batches", "Original Hash Buckets", "Output", "Output Volume", "Overflows",
    "Parallel Aware", "Parent Relationship", "Partial Mode", "Peak Memory Usage",
    "Peak Sort Space Used", "Plan", "Plan Rows", "Plan Width", "Planned Partitions",
    "Planning", "Planning Time", "Plans", "Pre-sorted Groups", "Presorted Key", "Query",
    "Query Identifier", "Query Parameters", "Query Text", "Recheck Cond", "Relation Name",
    "Repeatable Seed", "Rows Removed by Conflict Filter", "Rows Removed by Filter",
    "Rows Removed by Index Recheck", "Rows Removed by Join Filter", "Run Condition",
    "Sampling", "Sampling Method", "Sampling Parameters", "Scan Direction", "Schema",
    "Serialization", "Settings", "Shared Dirtied Blocks", "Shared Hit Blocks",
    "Shared I/O Read Time", "Shared I/O Write Time", "Shared Read Blocks",
    "Shared Written Blocks", "Single Copy", "Sort Key", "Sort Method", "Sort Methods Used",
    "Sort Space Disk", "Sort Space Memory", "Sort Space Type", "Sort Space Used",
    "Startup Cost", "Storage", "Strategy", "Subplan Name", "Subplans Removed", "TID Cond",
    "Table Function Call", "Table Function Name", "Target Table", "Target Tables",
    "Temp I/O Read Time", "Temp I/O Write Time", "Temp Read Blocks", "Temp Written Blocks",
    "Time", "Timing", "Total", "Total Cost", "Trigger", "Trigger Name", "Triggers", "Tuples",
    "Tuples Deleted", "Tuples Inserted", "Tuples Skipped", "Tuples Updated",
    "Tuplestore Name", "Utility Statement", "WAL", "WAL Buffers Full", "WAL Bytes", "WAL FPI",
    "WAL Records", "Window", "Worker", "Worker Number", "Workers", "Workers Launched",
    "Workers Planned",
    # postgres_fdw's `postgresExplainForeignScan` and `postgresExplainForeignModify`
    # (contrib/postgres_fdw/postgres_fdw.c, REL_18_6).
    "Batch Size", "Relations", "Remote SQL",
))

# `ExplainXMLTag` writes a label with every character other than a letter or
# digit as `-`.
XML_TAGS = frozenset(re.sub(r"[^A-Za-z0-9]", "-", label) for label in LABELS)
XML_NAMESPACE = "{http://www.postgresql.org/2009/explain}"

NODE_PREFIX = re.compile(r"(?:(?:Partial|Finalize|Simple) )?(?:Parallel )?(?:Async )?")
# A text node line ends with its estimate and its actual figures.
FIGURES = re.compile(
    r"(?:  \(cost=[0-9]+\.[0-9]{2}\.\.[0-9]+\.[0-9]{2} rows=[0-9]+ width=[0-9]+\))?"
    r"(?: \(actual (?:time=[0-9]+\.[0-9]{3}\.\.[0-9]+\.[0-9]{3} )?rows=[0-9]+\.[0-9]{2} loops=[0-9]+\)"
    r"| \(never executed\))?$")
PLAN_NAME = re.compile(r"(?:SubPlan|InitPlan) [0-9]+|CTE .+")
TARGET = re.compile(f"(?:{'|'.join(OPERATIONS)}) on .+")
TRIGGER = re.compile(r"Trigger(?: .+)?: (?:time=[0-9]+\.[0-9]{3} )?calls=[0-9]+")
WORKER = re.compile(r"Worker [0-9]+:  .*")
LABEL = re.compile(r"([A-Za-z][A-Za-z0-9/ \-]*):(?: (.*))?")
# Lines that stand alone: `Planning:`, `JIT:` and rule-rewritten statements.
STANDALONE = frozenset(("Planning:", "Execution:", "JIT:", "Query rewrites to nothing", "NOTIFY",
                        "Utility statements have no plan structure"))


def node_line(text):
    """Whether `text` is a node's name and description, then its figures."""
    rest = text[NODE_PREFIX.match(text).end():]
    if not any(rest == name or rest.startswith(name + " ") for name in TEXT_NODES):
        return False
    description = rest[:FIGURES.search(rest).start()]
    return "(cost=" not in description and "(actual " not in description


def text_error(lines):
    """The first line of a text-format plan not in PostgreSQL's layout."""
    for number, line in enumerate(lines, 1):
        text = line.strip()
        if not text or text in STANDALONE:
            continue
        if line.lstrip().startswith("->  "):
            if not node_line(text[4:]):
                return number, line
            continue
        # The first line of each plan is its top node.
        if (number == 1 or not lines[number - 2].strip()) and node_line(text):
            continue
        if any(pattern.fullmatch(text) for pattern in (PLAN_NAME, TARGET, TRIGGER, WORKER)):
            continue
        label = LABEL.fullmatch(text)
        if label and label.group(1) in LABELS:
            continue
        return number, line
    return None


def settings_skipper():
    """A filter that passes over the lines nested under a `Settings` group,
    whose fields are setting names, by their indentation."""
    under = None

    def skip(line, opens_settings):
        nonlocal under
        indent = len(line) - len(line.lstrip(" -"))
        if under is not None and indent > under:
            return True
        under = indent if opens_settings else None
        return False
    return skip


JSON_FIELD = re.compile(r' *"([^"]*)": (.*?),?')
JSON_ITEM = re.compile(r' *(?:[\[\]{}],?|\{|\},?|"(?:[^"\\]|\\.)*",?|\[.*\],?|[-0-9.eE]+,?|true,?|false,?|null,?)')


def json_error(lines):
    """The first line of a `FORMAT JSON` plan with a field PostgreSQL does
    not print. Lines are checked one by one: PostgreSQL 18 prints a JSON
    array element after the objects of `Target Tables` for `MERGE`'s tuple
    counts, so its output does not always parse."""
    skip = settings_skipper()
    for number, line in enumerate(lines, 1):
        field = JSON_FIELD.fullmatch(line)
        if skip(line, field is not None and field.group(1) == "Settings"):
            continue
        if field is None:
            if JSON_ITEM.fullmatch(line) is None:
                return f"line {number}: {line!r}"
            continue
        if field.group(1) not in LABELS:
            return f"line {number}: field {field.group(1)!r}"
        if field.group(1) == "Node Type" and field.group(2).strip('"') not in STRUCTURED_NODES:
            return f"line {number}: node {field.group(2)!r}"
    return None


def xml_error(text):
    try:
        root = xml.etree.ElementTree.fromstring(text)
    except xml.etree.ElementTree.ParseError as error:
        return f"not XML: {error}"
    if root.tag != XML_NAMESPACE + "explain":
        return f"root {root.tag!r}"
    settings = {child for element in root.iter()
                if element.tag == XML_NAMESPACE + "Settings" for child in element}
    for element in root.iter():
        if element is root or element in settings:
            continue
        tag = element.tag.removeprefix(XML_NAMESPACE)
        if tag not in XML_TAGS:
            return f"element {tag!r}"
        if tag == "Node-Type" and element.text not in STRUCTURED_NODES:
            return f"node {element.text!r}"
    return None


YAML_ENTRY = re.compile(r"( *)(?:- )?(?:([A-Za-z][A-Za-z0-9/ \-]*): ?(.*)|(\".*\"|[^:]*))")


def yaml_error(lines):
    skip = settings_skipper()
    for number, line in enumerate(lines, 1):
        match = YAML_ENTRY.fullmatch(line)
        if skip(line, match is not None and match.group(2) == "Settings"):
            continue
        if match is None:
            return f"line {number}: {line!r}"
        label = match.group(2)
        if label is not None and label not in LABELS:
            return f"line {number}: field {label!r}"
        if label == "Node Type" and match.group(3).strip('"') not in STRUCTURED_NODES:
            return f"line {number}: node {match.group(3)!r}"
    return None


def plan_format(values):
    """The format of the plan whose rows hold `values`."""
    first = values[0].lstrip() if values else ""
    if first.startswith("["):
        return "json"
    if first.startswith("<explain"):
        return "xml"
    if first.startswith("- Plan:") or first.startswith("- Query") or first.startswith("- \""):
        return "yaml"
    return "text"


def check(values):
    """`(format, error)` of a plan whose result rows hold `values` (one cell
    each): `error` is None when the plan has PostgreSQL's format."""
    kind = plan_format(values)
    if kind == "text":
        found = text_error(values)
        return kind, None if found is None else f"line {found[0]}: {found[1]!r}"
    text = "\n".join(values)
    if kind == "json":
        return kind, json_error(text.split("\n"))
    if kind == "xml":
        return kind, xml_error(text)
    return kind, yaml_error(text.split("\n"))
