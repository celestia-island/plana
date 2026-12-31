#!/usr/bin/env python3
"""
Serde surface of the nested SyncMessage types, as text.

The 71 types SyncMessage references are declared with yuuka (derive_struct! /
derive_enum!, see scripts/convert_nested_types.py); this script reads each type's
serde surface from the source and freezes it in
packages/state_types/src/gateway/tui_types/nested_serde_surface.txt:

  <Kind> <Name> derive=[...] default=<yes|no> type_attrs=[...]
     <field|variant>: <type> [<attrs>]

The scan accepts the hand-written form (pub struct X {) and the DSL form
(yuuka::derive_struct!(.. pub X {), folds multi-line attributes, normalises every
qualified type path to its bare type name, and reads a variant list written as a
macro repetition ($($name,)*) from the macro's own invocation. Debug / Clone never
appear (yuuka adds them), and Default stays out of a struct's derive list; the
separate default= flag records whether the type has a Default impl, so a dropped
#[no_default] (yuuka would add Default) changes the surface. The fixture was
produced by this scan on the hand-written declarations (plana 648476f7) and on the
converted tree, and the two scans were identical.

In --check mode it additionally checks that every listed type is declared inside a
yuuka::derive_struct!/derive_enum! call with #[macro_export] (what the downstream
auto! consumers need).

Usage:
    python3 scripts/scan_nested_serde_surface.py                  # print the surface
    python3 scripts/scan_nested_serde_surface.py --check          # diff against the fixture
    python3 scripts/scan_nested_serde_surface.py --root <tree>    # print the surface of another tree
"""
import pathlib
import re
import sys

REPO = pathlib.Path(__file__).resolve().parent.parent

DERIVE_RE = re.compile(r"^\s*#\[derive\((.*)\)\]\s*$")
ATTR_START = re.compile(r"^\s*#\[")
DOC_RE = re.compile(r"^\s*///")
HEAD_RE = re.compile(r"^\s*(?:pub\s+)?(?:struct\s+|enum\s+)?(\w+)\s*\{\s*$")
PATH_RE = re.compile(r"(?:[A-Za-z_][A-Za-z0-9_]*::)+([A-Za-z_][A-Za-z0-9_]*)")


def load_list(root):
    list_path = root / "packages/state_types/src/gateway/tui_types/nested_types.txt"
    by_file = {}
    for line in list_path.read_text(encoding="utf-8").splitlines():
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
    ty = ty.strip().rstrip(",").strip()
    return PATH_RE.sub(r"\1", ty)


def scan_file(path, names):
    text = path.read_text(encoding="utf-8")
    lines = text.splitlines()
    out = []
    infos = []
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
        has_no_default = False
        has_macro_export = False
        is_yuuka = False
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
            elif text2 == "#[no_default]":
                has_no_default = True
            elif text2 == "#[macro_export]":
                has_macro_export = True
            else:
                attrs.append(text2)
        is_yuuka = any(l.strip().startswith("yuuka::derive_") for l in above)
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
        has_impl_default = re.search(r"^\s*impl\s+Default\s+for\s+" + re.escape(name) + r"\b", text, re.M) is not None
        if kind == "struct":
            has_default = ("Default" in derives) or has_impl_default or (is_yuuka and not has_no_default)
            d2 = [d for d in d2 if d != "Default"]
        else:
            has_default = ("Default" in derives) or has_impl_default
        out.append(f"{kind} {name} derive=[{','.join(sorted(d2))}] default={'yes' if has_default else 'no'} type_attrs=[{' | '.join(sorted(attrs))}]")
        for f, ty, a in fields:
            out.append(f"   {f}: {ty} [{' | '.join(sorted(a))}]")
        infos.append((name, is_yuuka, has_macro_export))
        i = j + 1
    return out, infos


def surface(root):
    out = []
    infos = []
    for rel, names in sorted(load_list(root).items()):
        out.append(f"## {rel}")
        lines, info = scan_file(root / rel, names)
        out.extend(lines)
        infos.extend(info)
    return "\n".join(out) + "\n", infos


def main():
    args = sys.argv[1:]
    root = REPO
    if "--root" in args:
        root = pathlib.Path(args[args.index("--root") + 1]).resolve()
    text, infos = surface(root)

    if "--check" in args:
        problems = []
        for name, is_yuuka, has_macro_export in infos:
            if root == REPO:
                if not is_yuuka:
                    problems.append(f"{name}: not declared inside yuuka::derive_struct!/derive_enum!")
                if not has_macro_export:
                    problems.append(f"{name}: missing #[macro_export]")
        fixture = root / "packages/state_types/src/gateway/tui_types/nested_serde_surface.txt"
        frozen = fixture.read_text(encoding="utf-8")
        if text == frozen and not problems:
            print(f"nested serde surface matches {fixture.relative_to(root)}")
            return 0
        if text != frozen:
            import difflib
            sys.stdout.writelines(difflib.unified_diff(frozen.splitlines(True), text.splitlines(True), "fixture", "current"))
        for p in problems:
            print("contract:", p)
        return 1
    sys.stdout.write(text)
    return 0


if __name__ == "__main__":
    sys.exit(main())
