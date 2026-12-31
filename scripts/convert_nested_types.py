#!/usr/bin/env python3
"""
Convert plana's nested `SyncMessage` types into yuuka `derive_struct!` / `derive_enum!`.

Input: a worktree root and the type inventory (`_reports/wire-lowercamel/y1b-types.json`),
which only supplies the list of type names and files; every decision (derive list,
type attributes, fields, Default presence) is re-read from the source text, and the
type is located by its `pub struct Name` / `pub enum Name` line plus brace matching,
never by the inventory's line numbers.

Mechanical rules per type:
  * the type-level doc block above `#[derive(...)]` moves below it (yuuka refuses type
    attributes written before the derive);
  * `Debug` and `Clone` leave the derive list (yuuka always adds them); `Default` leaves
    it on a struct (yuuka derives it itself) and stays on an enum (with its `#[default]`
    variant);
  * `#[macro_export]` goes right after the derive line (cross-crate `auto!`);
  * `#[no_default]` goes on every struct whose source had no `Default` (derive or impl),
    so yuuka does not add a `Default` impl the source never had;
  * field `pub` keywords go (the DSL always generates public fields); variant, field and
    tuple-variant text is copied verbatim except that field types naming converted
    types — by a bare name or `crate::` — become the crate-root `plana_state_sync::`
    path: the field types end up in the exported `auto!` helper macro body, where
    `crate` means the calling crate and a bare name only resolves in the defining
    crate;
  * the body is wrapped in `yuuka::derive_struct!(` / `yuuka::derive_enum!(` ... `);`.

Anything the grammar does not recognise aborts the run.
"""
import json
import pathlib
import re
import sys

root = pathlib.Path(sys.argv[1])
inventory = json.loads(pathlib.Path(sys.argv[2]).read_text(encoding="utf-8"))

TARGET_NAMES = {t["name"] for t in inventory["types"]} | {"SyncMessage"}
_alt = "|".join(sorted((re.escape(n) for n in TARGET_NAMES), key=len, reverse=True))
NAME_PAT = re.compile(r"(?<![:A-Za-z0-9_])(?:" + _alt + r")(?![A-Za-z0-9_])")

def rebase_type_text(text: str) -> str:
    text = text.replace("crate::", "plana_state_sync::")
    return NAME_PAT.sub(lambda m: "plana_state_sync::" + m.group(0), text)

def rebase_field_line(line: str) -> str:
    m = re.match(r"^(\s*(?:pub\s+)?\w+\s*:\s*)(.+?)(,?\s*)$", line)
    if m:
        return m.group(1) + rebase_type_text(m.group(2)) + m.group(3)
    m = re.match(r"^(\s*[A-Z]\w*\s*\()(.*)(\)\s*,?\s*)$", line)
    if m:
        return m.group(1) + rebase_type_text(m.group(2)) + m.group(3)
    return line

DERIVE_RE = re.compile(r"^\s*#\[derive\((.*)\)\]\s*$")
ATTR_RE = re.compile(r"^\s*#\[[^\]]+\]\s*$")  # any attribute line, bare or with arguments
DOC_RE = re.compile(r"^\s*///")
HEAD_RE = re.compile(r"^\s*pub (struct|enum) (\w+)\b")
PUB_FIELD_RE = re.compile(r"^\s+pub \w+\s*:")
UNIT_VARIANT_RE = re.compile(r"^(\s+)([A-Z]\w*)\s*,\s*$")
STRUCT_VARIANT_RE = re.compile(r"^(\s+)([A-Z]\w*)\s*\{\s*$")
TUPLE_VARIANT_RE = re.compile(r"^(\s+)([A-Z]\w*)\s*\(.*")

YUUKA_ALWAYS = {"Debug", "Clone"}


def find_type(lines, name, file_name):
    head = None
    for i, line in enumerate(lines):
        m = HEAD_RE.match(line)
        if m and m.group(2) == name:
            head = i
            break
    if head is None:
        sys.exit(f"{file_name}: no head line for {name}")
    kind = m.group(1)
    # the item starts at the first attribute / doc line of the block above the head
    start = head
    while start > 0 and (DOC_RE.match(lines[start - 1]) or ATTR_RE.match(lines[start - 1])):
        start -= 1
    # body ends at the closing brace at column 0 after the head
    end = None
    for j in range(head + 1, len(lines)):
        if lines[j] == "}":
            end = j
            break
    if end is None:
        sys.exit(f"{file_name}: no closing brace for {name}")
    return start, head, end, kind


def has_default_impl(lines, name):
    pat = re.compile(r"^\s*impl Default for " + re.escape(name) + r"\b")
    return any(pat.search(l) for l in lines)


def convert(lines, start, head, end, kind, name, file_name):
    block = lines[start:end + 1]
    # split: pre-head (docs + attrs), head, body
    pre = block[: head - start]
    docs = [l for l in pre if DOC_RE.match(l)]
    attrs = [l for l in pre if not DOC_RE.match(l)]
    derive_lines = [l for l in attrs if DERIVE_RE.match(l)]
    other_attrs = [l for l in attrs if not DERIVE_RE.match(l)]
    if len(derive_lines) != 1:
        sys.exit(f"{file_name}: {name} has {len(derive_lines)} derive lines")
    derives = [d.strip() for d in DERIVE_RE.match(derive_lines[0]).group(1).split(",")]
    if not all(ATTR_RE.match(a) for a in other_attrs):
        sys.exit(f"{file_name}: {name}: unrecognised pre-head line {[a for a in other_attrs if not ATTR_RE.match(a)]}")
    # an attribute before the derive would be dropped by yuuka: keep order derive-first
    had_default = "Default" in derives or has_default_impl(lines, name)
    derives = [d for d in derives if d not in YUUKA_ALWAYS]
    if kind == "struct" and "Default" in derives:
        derives.remove("Default")
    # enum: keep Default in derives (pairs with #[default] variant)
    new_derive = "    #[derive(" + ", ".join(derives) + ")]"
    out = [f"yuuka::derive_{kind}!("]
    out.append(new_derive)
    if other_attrs:
        out.extend("    " + a.strip() for a in other_attrs)
    if kind == "struct" and not had_default:
        out.append("    #[no_default]")
    out.append("    #[macro_export]")
    out.extend("    " + l.strip() for l in docs)
    # derive_struct!'s DSL names the type without the `struct` keyword
    # (`pub Name { .. }`); derive_enum! keeps `pub enum Name { .. }`.
    out.append("    pub " + ("" if kind == "struct" else "enum ") + name + " {")
    body = lines[head + 1:end]
    # fold multi-line attributes (`#[serde(` ... `)]`) into one logical item so a
    # field attribute spanning lines is recognised as an attribute, not as code
    items = []
    i = 0
    while i < len(body):
        l = body[i]
        s = l.strip()
        if s.startswith("#[") and not s.endswith("]"):
            depth = s.count("(") - s.count(")") + s.count("[") - s.count("]")
            chunk = [l]
            j = i + 1
            while depth > 0 and j < len(body):
                chunk.append(body[j])
                t = body[j].strip()
                depth += t.count("(") - t.count(")") + t.count("[") - t.count("]")
                j += 1
            items.append(chunk)
            i = j
            continue
        items.append([l])
        i += 1
    for chunk in items:
        l = chunk[0]
        s = l.strip()
        if len(chunk) > 1 or not s or s.startswith("//") or DOC_RE.match(l) or ATTR_RE.match(l):
            out.extend("    " + c for c in chunk)
            continue
        m = PUB_FIELD_RE.match(l)
        if m and kind == "struct":
            out.append("    " + rebase_field_line(l.replace("pub ", "", 1)))
            continue
        if kind == "enum" and STRUCT_VARIANT_RE.match(l):
            out.append("    " + l)
            continue
        if kind == "enum" and TUPLE_VARIANT_RE.match(l):
            out.append("    " + rebase_field_line(l))
            continue
        if kind == "enum" and (UNIT_VARIANT_RE.match(l) or l.strip() in ("},", "{") or l.startswith("            ")):
            out.append("    " + l)
            continue
        if re.match(r"^\s+\w+\s*:", l):  # struct-variant field or nested field
            out.append("    " + rebase_field_line(l))
            continue
        sys.exit(f"{file_name}: {name}: unrecognised body line {l!r}")
    out.append("    }")
    out.append(");")
    return out


# group by file, process back-to-front so earlier ranges stay valid
by_file = {}
for t in inventory["types"]:
    if not t.get("convertible", True):
        print(f"skip {t['name']} (converted by hand)")
        continue
    by_file.setdefault(t["file"], []).append(t["name"])

converted = 0
for rel, names in sorted(by_file.items()):
    path = root / rel
    text = path.read_text(encoding="utf-8")
    lines = text.splitlines()
    located = []
    for name in names:
        start, head, end, kind = find_type(lines, name, rel)
        located.append((start, end, head, kind, name))
    for start, end, head, kind, name in sorted(located, key=lambda x: -x[0]):
        new = convert(lines, start, head, end, kind, name, rel)
        lines[start:end + 1] = new
        converted += 1
    path.write_text("\n".join(lines) + "\n", encoding="utf-8")
    print(f"{rel}: {len(names)} types")
print(f"converted {converted} types")
