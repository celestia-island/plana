#!/usr/bin/env python3
"""
Convert plana's hand-written ``SyncMessage`` enum into yuuka ``derive_enum!`` DSL.

One-shot migration tool (run 2026-12-31). The DSL in
`packages/state_types/src/gateway/tui_types/message/types/mod.rs` is now the
source of truth; this script is kept so the derivation stays reproducible from
the last hand-written revision:

    git show <base>:packages/state_types/src/gateway/tui_types/message/types/mod.rs > /tmp/base.rs
    python3 scripts/convert_sync_message.py /tmp/base.rs /tmp/dsl.rs
    # the SyncMessage block (yuuka::derive_enum!( ... );) in dsl.rs and in mod.rs is
    # byte-identical; the rest of the file (nested types, test module) is edited by
    # other scripts, so a whole-file diff is not the check.

Mechanical only: every line is either copied verbatim (doc comments, serde
attributes, field types) or rewritten by one fixed rule:

  * the enum head becomes ``pub enum SyncMessage {`` inside ``yuuka::derive_enum!``;
  * the doc block above the old ``#[derive]`` moves below it (yuuka refuses to
    compile attributes written before ``#[derive]``, so they cannot stay there);
  * ``Debug, Clone`` leave the derive list (yuuka always adds them itself);
  * ``super::super::`` paths in the body gain one level, because the generated
    type lives in ``types::__SyncMessage``, and ``super::super::super::<module>::<Type>``
    becomes ``plana_state_sync::<Type>``: the nested types are declared with yuuka in
    the same crate and re-exported at the crate root, which is the path a consumer
    can resolve in the exported helper arms;
  * ``crate::`` field paths become ``plana_state_sync::`` — the enum's field types
    are embedded in the exported ``auto!`` helper macro, where ``crate`` would
    mean the calling crate;
  * a field type naming one of the converted nested types (see nested_types.txt),
    by a bare name or a relative path, becomes its crate-root ``plana_state_sync::``
    name, so the exported helper arms resolve at a consumer's site;
  * ``#[macro_export]`` is added after the derive line: yuuka then exports the
    ``__auto_SyncMessage`` helper macro at the crate root for other crates (the
    hand-written enum had no such macro; nothing on the wire changes);
  * no ``= Default`` tail: the hand-written enum had no ``Default``.

Anything the grammar does not recognise aborts the run, so an unfamiliar shape
never converts silently.
"""
import pathlib
import re
import sys

LIST = pathlib.Path(__file__).resolve().parent.parent / "packages/state_types/src/gateway/tui_types/nested_types.txt"
_names = set()
for _line in LIST.read_text(encoding="utf-8").splitlines():
    _line = _line.split("#", 1)[0].strip()
    if not _line:
        continue
    _rel, _, _ns = _line.partition(":")
    _names.update(n.strip() for n in _ns.split(",") if n.strip())
_names.add("SyncMessage")
_alt = "|".join(re.escape(n) for n in sorted(_names, key=len, reverse=True))
NAME_PAT = re.compile(r"(?<![:A-Za-z0-9_])(?:" + _alt + r")(?![A-Za-z0-9_])")

src_path = pathlib.Path(sys.argv[1])
lines = src_path.read_text(encoding="utf-8").splitlines()

DERIVE = "#[derive(Debug, Clone, Serialize, Deserialize, strum::VariantNames)]"
TAG = '#[serde(tag = "action")]'
HEAD = "pub enum SyncMessage {"

# Locate the enum by its own head line, then require the two attribute lines above it.
head_idx = [k for k, line in enumerate(lines) if line == HEAD]
assert len(head_idx) == 1, head_idx
h = head_idx[0]
assert lines[h - 1] == TAG, lines[h - 1]
assert lines[h - 2] == DERIVE, lines[h - 2]
# The doc comment block above those, if any, stays with the enum.
d = h - 2
while d > 0 and lines[d - 1].lstrip().startswith("///"):
    d -= 1
enum_doc = lines[d : h - 2]

end = next(k for k in range(h + 1, len(lines)) if lines[k] == "}")

head = lines[:d]
body = lines[h + 1 : end]
tail = lines[end + 1 :]

UNIT = re.compile(r"^    ([A-Z]\w*),$")
EMPTY = re.compile(r"^    ([A-Z]\w*) \{\},$")
STRUCT = re.compile(r"^    ([A-Z]\w*) \{$")
CLOSE = "    },"
ATTR = re.compile(r"^        #\[serde\(.*\)\]$")
FIELD = re.compile(r"^        (\w+):\s*(.+?),?$")
DOC = re.compile(r"^\s*///")

out: list[str] = []
out.extend(head)
out.append("// Declared with `yuuka::derive_enum!`. The DSL was derived mechanically from")
out.append("// the former hand-written enum by scripts/convert_sync_message.py; the DSL")
out.append("// is the source of truth.")
out.append("yuuka::derive_enum!(")
# yuuka always derives Debug + Clone itself; listing them again conflicts.
out.append("    " + DERIVE.replace("Debug, Clone, ", ""))
# `#[macro_export]` makes yuuka export the `__auto_SyncMessage` helper macro at
# the crate root, so downstream crates can `auto!` the type (y2 / y3).
out.append("    #[macro_export]")
out.append("    " + TAG)
# yuuka refuses to compile type attributes written before #[derive]; the doc block goes after it.
out.extend("    " + line for line in enum_doc)
# `pub enum` makes yuuka emit `pub mod __SyncMessage` + `pub use __SyncMessage::*`,
# so the generated type keeps the original path and visibility.
out.append("    pub enum SyncMessage {")

k = 0
variants = 0
# The generated type lives one module deeper (`types::__SyncMessage::SyncMessage`),
# so every `super::` the hand-written body wrote to reach a sibling of `types`
# needs exactly one more level. Paths inside the body only.
def rebase(line: str) -> str:
    line = line.replace("super::super::", "super::super::super::")
    # `#[macro_export]` puts field types into an exported macro body, where `crate::`
    # means the *calling* crate; the crate's own name is the only self-path that
    # resolves at a consumer's site (clippy::crate_in_macro_def guards this).
    line = line.replace(": crate::", ": plana_state_sync::")
    # The nested types live with yuuka now and are re-exported at the crate root, so a
    # sibling path becomes the crate-root path a consumer can resolve in the exported
    # helper arms.
    line = re.sub(r"super::super::super::\w+::([A-Z]\w*)", r"plana_state_sync::\1", line)
    return NAME_PAT.sub(lambda mm: "plana_state_sync::" + mm.group(0), line)

while k < len(body):
    line = body[k]
    if line.strip() == "" or line.strip().startswith("//"):
        out.append(("    " + line) if line.strip() else line)
        k += 1
        continue
    m = UNIT.match(line)
    if m:
        out.append("        " + m.group(1) + ",")
        variants += 1
        k += 1
        continue
    m = EMPTY.match(line)
    if m:
        out.append("        " + m.group(1) + " {},")
        variants += 1
        k += 1
        continue
    m = STRUCT.match(line)
    if m:
        out.append("        " + m.group(1) + " {")
        variants += 1
        k += 1
        while body[k] != CLOSE:
            inner = body[k]
            if inner.strip() == "" or DOC.match(inner) or ATTR.match(inner):
                out.append("    " + inner)
                k += 1
                continue
            if not FIELD.match(inner):
                sys.exit(f"unrecognised field line: {inner!r}")
            out.append("    " + rebase(inner))
            k += 1
        out.append("        },")
        k += 1
        continue
    sys.exit(f"unrecognised line: {line!r}")

out.append("    }")
out.append(");")
out.extend(tail)

dst = pathlib.Path(sys.argv[2])
dst.write_text("\n".join(out) + "\n", encoding="utf-8")
print(f"converted {variants} variants; written to {dst}")
