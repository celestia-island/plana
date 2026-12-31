#!/usr/bin/env python3
"""
Serde surface of the nested SyncMessage types, as text.

The 71 types `SyncMessage` references are declared with yuuka (`derive_struct!` /
`derive_enum!`, see scripts/convert_nested_types.py); this script reads each type's
serde surface from the source and freezes it in
`packages/state_types/src/gateway/tui_types/nested_serde_surface.txt`:

  <Kind> <Name> derive=[...] type_attrs=[...]
     <field|variant>: <type> [<attrs>]

The scan accepts the hand-written form (`pub struct X {`) and the DSL form
(`yuuka::derive_struct!(.. pub X {`), folds multi-line attributes, and reads a
variant list written as a macro repetition (`$($name,)*`) from the macro's own
invocation. `Debug`/'Clone' never appear (yuuka adds them), and `Default` is
dropped from a struct's list (yuuka derives it unless `#[no_default]`), so the
surface is the wire-relevant part only. The fixture was produced by this scan on
the hand-written declarations (plana 648476f7) and on the converted tree, and the
two scans were identical.

Usage:
    python3 scripts/scan_nested_serde_surface.py            # print the surface
    python3 scripts/scan_nested_serde_surface.py --check    # diff against the fixture
"""
import pathlib
import re
import sys

ROOT = pathlib.Path(__file__).resolve().parent.parent
LIST = ROOT / "packages/state_types/src/gateway/tui_types/nested_types.txt"
FIXTURE = ROOT / "packages/state_types/src/gateway/tui_types/nested_serde_surface.txt"

DERIVE_RE = re.compile(r"^\s*#\[derive\((.*)\)\]\s*$")
ATTR_START = re.compile(r"^\s*#\[")
DOC_RE = re.compile(r"^\s*///")
HEAD_RE = re.compile(r"^\s*(?:pub\s+)?(?:struct\s+|enum\s+)?(\w+)\s*\{\s*$")


def load_list():
    """file path -> set(type names) from the list file (`path: Name, Name` lines)."""
    by_file = {}
    for line in LIST.read_text(encoding="utf-8").splitlines():
        line = line.split("#", 1)[0].strip()
        if not line:
            continue
        rel, _, names = line.partition(":")
        by_file.setdefault(rel.strip(), set()).update(n.strip() for n in names.split(",") if n.strip())
    return by_file


def fold_attrs(lines):
    i = 0
    while i < len(lines):
        l = lines[i]
        s = l.strip()
        if ATTR_START.match(l):
            chunk = [s]
            depth = s.count("(") - s.count(")") + s.count("[") - s.count("]")
            j = i + 1
            while depth > 0 and j < len(lines):
                t = lines[j].strip()
                depth += t.count("(") - t.count(")") + t.count("[") - t.count("]")
                chunk.append(t)
                j += 1
            yield ("attr", " ".join(chunk))
            i = j
            continue
        yield ("line", l)
        i += 1


def norm_type(ty):
    return ty.strip().rstrip(",").strip()


def scan_file(path, names):
    text = path.read_text(encoding="utf-8")
    lines = text.splitlines()
    out = []
    i = 0
    while i < len(lines):
        m = HEAD_RE.match(lines[i])
        if not m or m.group(1) not in names:
            i += 1
            continue
        name = m.group(1)
        head_line = lines[i].strip()
        kind = "struct"
        if re.match(r"^(pub\s+)?enum\s", head_line):
            kind = "enum"
        else:
            for k in range(i - 1, max(-1, i - 25), -1):
                if "derive_enum!(" in lines[k]:
                    kind = "enum"
                    break
                if "derive_struct!(" in lines[k]:
                    kind = "struct"
                    break
        derives = []
        attrs = []
        k = i - 1
        above = []
        while k >= 0 and (ATTR_START.match(lines[k]) or DOC_RE.match(lines[k])
                          or lines[k].strip().startswith("yuuka::derive_")):
            above.append(lines[k])
            k -= 1
        for kind2, text2 in fold_attrs(list(reversed(above))):
            if kind2 != "attr":
                continue
            if text2.startswith("#[derive"):
                derives = [d.strip() for d in DERIVE_RE.match(text2).group(1).split(",") if d.strip()]
            elif text2 not in ("#[macro_export]", "#[no_default]"):
                attrs.append(text2)
        body = []
        depth = 0
        j = i
        while j < len(lines):
            depth += lines[j].count("{") - lines[j].count("}")
            body.append(lines[j])
            if depth == 0 and j > i:
                break
            j += 1
        fields = []
        pending = []
        inner = body[1:-1]
        if any("$($name,)*" in l for l in inner):
            inv = re.search(r"\bagent_variants!\(\s*([^)]*)\)", text)
            if not inv:
                sys.exit(f"{path}: macro-expanded variants but no agent_variants! invocation")
            for v in re.findall(r"\b[A-Z]\w*\b", inv.group(1)):
                fields.append((v, "", []))
            inner = []
        for kind2, text2 in fold_attrs(inner):
            if kind2 == "attr":
                if text2 != "#[no_default]":
                    pending.append(text2)
                continue
            s = text2.strip()
            if not s or s.startswith("//") or DOC_RE.match(text2):
                continue
            if kind == "struct":
                fm = re.match(r"^(?:pub\s+)?(\w+)\s*:\s*(.+)$", s)
                if fm:
                    fields.append((fm.group(1), norm_type(fm.group(2)), pending))
                    pending = []
                    continue
            else:
                vm = re.match(r"^([A-Z]\w*)\s*(?:\((.*)\))?\s*,?\s*$", s)
                if vm:
                    fields.append((vm.group(1), norm_type(vm.group(2) or "") if vm.group(2) else "", pending))
                    pending = []
                    continue
                vb = re.match(r"^([A-Z]\w*)\s*\{\s*$", s)
                if vb:
                    fields.append((vb.group(1), "{}", pending))
                    pending = []
                    continue
                fm = re.match(r"^(?:pub\s+)?(\w+)\s*:\s*(.+)$", s)
                if fm:
                    fields.append(("  " + fm.group(1), norm_type(fm.group(2)), pending))
                    pending = []
                    continue
        d2 = [d for d in derives if d not in ("Debug", "Clone")]
        if kind == "struct":
            d2 = [d for d in d2 if d != "Default"]
        out.append(f"{kind} {name} derive=[{','.join(sorted(d2))}] type_attrs=[{' | '.join(sorted(attrs))}]")
        for f, ty, a in fields:
            out.append(f"   {f}: {ty} [{' | '.join(sorted(a))}]")
        i = j + 1
    return out


def surface():
    out = []
    for rel, names in sorted(load_list().items()):
        out.append(f"## {rel}")
        out.extend(scan_file(ROOT / rel, names))
    return "\n".join(out) + "\n"


def main():
    text = surface()
    if "--check" in sys.argv[1:]:
        frozen = FIXTURE.read_text(encoding="utf-8")
        if text == frozen:
            print(f"nested serde surface matches {FIXTURE.relative_to(ROOT)}")
            return 0
        import difflib
        sys.stdout.writelines(difflib.unified_diff(frozen.splitlines(True), text.splitlines(True), "fixture", "current"))
        return 1
    sys.stdout.write(text)
    return 0


if __name__ == "__main__":
    sys.exit(main())
