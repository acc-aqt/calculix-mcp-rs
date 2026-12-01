#!/usr/bin/env python3
# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 Carlo Daniel Monjaraz Tec
"""Generate resources/ccx_cards.md (the inp_card_help reference) from the CalculiX manual.

Usage, from the workspace root:
    python3 crates/calculix-mcp/tools/gen_cards.py /path/to/CalculiX.tex 2.24 [source-note]

Takes every keyword subsection (\\subsection{\\label{x}*NAME}) of the "Input deck format" section,
turns its LaTeX into plain Markdown and writes one "## *NAME" section per card. The output is
checked in, so building the server does not need the manual. Text of the manual: (C) Guido Dhondt,
GNU GPL version 2 or later.
"""
import os
import re
import sys

OUT = os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "resources", "ccx_cards.md")

CARD_HEAD = re.compile(r"^\\subsection\{\\label\{([^}]*)\}\s*(\*[^}]+)\}\s*$")


def labels(tex):
    """label -> human title, for \\ref{label}."""
    found = {}
    for m in re.finditer(r"\\(?:sub)*section\*?\{\\label\{([^}]*)\}([^}]*)\}", tex):
        found[m.group(1)] = m.group(2).strip()
    for m in re.finditer(r"\\(?:sub)*section\*?\{([^}]*)\}\s*\\label\{([^}]*)\}", tex):
        found.setdefault(m.group(2), m.group(1).strip())
    return found


def braced(s, i):
    """Index after the {...} group that starts at s[i] == '{'."""
    depth = 0
    for j in range(i, len(s)):
        if s[j] == "{":
            depth += 1
        elif s[j] == "}":
            depth -= 1
            if depth == 0:
                return j + 1
    return len(s)


def unwrap(s, macro, keep):
    """Replace \\macro{a}{b}... by keep(args) everywhere."""
    out, i = [], 0
    pat = "\\" + macro + "{"
    while True:
        k = s.find(pat, i)
        if k < 0:
            out.append(s[i:])
            return "".join(out)
        out.append(s[i:k])
        args, j = [], k + len(pat) - 1
        while j < len(s) and s[j] == "{":
            e = braced(s, j)
            args.append(s[j + 1 : e - 1])
            j = e
        out.append(keep(args))
        i = j


def inline(s, refs):
    s = unwrap(s, "htmlref", lambda a: a[0])
    s = re.sub(r"(Sections?|Figures?|Tables?|Eq(?:uation)?s?\.?)\s*\\ref\{([^}]*)\}",
               lambda m: f'{m.group(1)} "{refs.get(m.group(2), m.group(2))}" of the manual', s)
    s = re.sub(r"\\ref\{([^}]*)\}", lambda m: f'"{refs.get(m.group(1), m.group(1))}"', s)
    s = re.sub(r"(\s+and)?\s*\\cite\{[^}]*\}(-\\cite\{[^}]*\})?", "", s)
    for macro in ("textbf", "emph", "textit", "texttt", "underline", "mbox", "boldsymbol", "mathbf", "text", "bar"):
        s = unwrap(s, macro, lambda a: a[0] if a else "")
    s = re.sub(r"\\(bigskip|medskip|smallskip|noindent|newline|clearpage|newpage|vspace\{[^}]*\}|hspace\{[^}]*\})", "", s)
    s = s.replace("\\_", "_").replace("\\%", "%").replace("\\&", "&").replace("\\#", "#").replace("\\$", "$")
    s = re.sub(r"\\ ", " ", s)
    s = s.replace("``", '"').replace("''", '"').replace("~", " ").replace("\\\\", "")
    s = re.sub(r"\\label\{[^}]*\}", "", s)
    return s


def convert(body, refs):
    """LaTeX keyword-section body -> Markdown lines."""
    out = []
    lines = body.split("\n")
    i, list_depth = 0, 0
    while i < len(lines):
        raw = lines[i]
        line = raw.strip()
        if line.startswith("%"):
            i += 1
            continue
        if line.startswith("\\begin{verbatim}"):
            block = []
            i += 1
            while i < len(lines) and not lines[i].strip().startswith("\\end{verbatim}"):
                block.append(lines[i].rstrip())
                i += 1
            while block and not block[0].strip():
                block.pop(0)
            while block and not block[-1].strip():
                block.pop()
            out += ["", "```"] + block + ["```", ""]
            i += 1
            continue
        if re.match(r"\\begin\{(figure|table|equation|eqnarray|align)\*?\}", line):
            kind = re.match(r"\\begin\{(\w+)", line).group(1)
            end = "\\end{" + kind
            caption = None
            body_lines = []
            i += 1
            while i < len(lines) and not lines[i].strip().startswith(end):
                m = re.search(r"\\caption\{(.*)\}", lines[i])
                if m:
                    caption = inline(m.group(1), refs)
                body_lines.append(lines[i].strip())
                i += 1
            i += 1
            if kind in ("equation", "eqnarray", "align"):
                math = " ".join(l for l in body_lines if l and not l.startswith("\\label"))
                out += ["", "$$ " + re.sub(r"\\label\{[^}]*\}", "", math) + " $$", ""]
            else:
                out.append(f"(figure omitted: {caption})" if caption else "(figure omitted)")
            continue
        if re.match(r"\\begin\{(itemize|enumerate|description)\}", line):
            list_depth += 1
            i += 1
            continue
        if re.match(r"\\end\{(itemize|enumerate|description)\}", line):
            list_depth = max(0, list_depth - 1)
            out.append("")
            i += 1
            continue
        if re.match(r"\\begin\{(tabular|longtable|center|table)", line) or re.match(r"\\end\{(tabular|longtable|center|table)", line):
            i += 1
            continue
        if line.startswith("\\hline") or line.startswith("\\caption") or line.startswith("\\epsfig") or line.startswith("\\centering"):
            i += 1
            continue
        if line.startswith("\\subsubsection"):
            title = re.sub(r"\\subsubsection\*?\{(.*)\}", r"\1", line)
            out += ["", "### " + inline(title, refs), ""]
            i += 1
            continue
        if "&" in line and line.rstrip().endswith("\\\\"):
            cells = [inline(c.strip(), refs) for c in line.rstrip()[:-2].split("&")]
            out.append("| " + " | ".join(cells) + " |")
            i += 1
            continue
        if line.startswith("\\item"):
            text = inline(re.sub(r"^\\item(\[[^\]]*\])?\s*", "", line), refs)
            out.append("  " * (list_depth - 1) + "- " + text.strip())
            i += 1
            continue
        text = inline(line, refs).strip()
        if not text:
            out.append("")
        elif out and out[-1] and not out[-1].startswith(("```", "|", "#", "$$", "(figure")) and not (
            out[-1].lstrip().startswith("- ") and list_depth == 0
        ):
            out[-1] = out[-1] + " " + text
        else:
            out.append(text)
        i += 1
    md = "\n".join(out)
    md = re.sub(r"\n{3,}", "\n\n", md).strip()
    return md


def main():
    if len(sys.argv) < 3:
        sys.exit(__doc__)
    tex_path, version = sys.argv[1], sys.argv[2]
    note = sys.argv[3] if len(sys.argv) > 3 else ""
    tex = open(tex_path, encoding="latin-1").read()
    refs = labels(tex)
    start = tex.index("\\section{Input deck format}")
    end = tex.index("\\section", start + 10)
    lines = tex[start:end].split("\n")
    cards, current = [], None
    for line in lines:
        m = CARD_HEAD.match(line.strip())
        if m:
            current = [m.group(2).strip(), []]
            cards.append(current)
        elif current is not None:
            current[1].append(line)
    out = [
        "# CalculiX keyword cards",
        "",
        f"<!-- Generated by crates/calculix-mcp/tools/gen_cards.py from the CalculiX {version} manual (CalculiX.tex){(' ' + note) if note else ''}. "
        "Text of the manual (C) Guido Dhondt, GNU General Public License version 2 or later. Do not edit by hand; regenerate. -->",
        "",
    ]
    for name, body in cards:
        out += [f"## {name}", "", convert("\n".join(body), refs), ""]
    with open(OUT, "w") as f:
        f.write("\n".join(out))
    print(f"{len(cards)} cards -> {os.path.normpath(OUT)} ({os.path.getsize(OUT)} bytes)")


if __name__ == "__main__":
    main()
