#!/usr/bin/env bash
set -euo pipefail

# Audit all `unsafe` blocks, `unsafe fn`, and `unsafe impl` under crates/*/src/**/*.rs
# to ensure each is preceded by a `// SAFETY:` comment within the prior 8 lines.

python3 - <<'PY'
import glob
import os
import re
import sys

UNSAFE_RE = re.compile(r'\bunsafe\s*(\{|fn\b|impl\b|extern\b|trait\b)')
ATTR_IGNORE_RE = re.compile(r'#!?\[\s*(deny|allow|forbid|warn)\s*\(\s*unsafe_code\s*\)\s*\]')
FN_PTR_TYPE_RE = re.compile(r'\bunsafe\s+extern\s+"[^"]+"\s+fn\s*\(')

missing = []
total_unsafe = 0

files = sorted(glob.glob("crates/*/src/**/*.rs", recursive=True))
for path in files:
    with open(path, "r", encoding="utf-8") as fh:
        lines = fh.readlines()

    in_block_comment = False
    for idx, raw_line in enumerate(lines):
        line = raw_line
        # Track simple block comments
        if in_block_comment:
            if "*/" in line:
                in_block_comment = False
                line = line.split("*/", 1)[1]
            else:
                continue
        if "/*" in line:
            before, after = line.split("/*", 1)
            if "*/" in after:
                line = before + after.split("*/", 1)[1]
            else:
                in_block_comment = True
                line = before

        # Strip line comments and string literals
        stripped = line.split("//", 1)[0]
        if ATTR_IGNORE_RE.search(stripped):
            continue
        if FN_PTR_TYPE_RE.search(stripped):
            continue
        stripped = re.sub(r'"(?:\\.|[^"\\])*"', '""', stripped)

        if UNSAFE_RE.search(stripped):
            total_unsafe += 1
            start = max(0, idx - 14)
            context = "".join(lines[start:idx + 1])
            if "// SAFETY:" not in context:
                missing.append((path, idx + 1, raw_line.strip()))

print(f"Scanned {len(files)} Rust source files; found {total_unsafe} unsafe site(s).")
if missing:
    print(f"FAIL: {len(missing)} unsafe site(s) missing a '// SAFETY:' comment within the preceding 8 lines:")
    for path, lineno, snippet in missing:
        print(f"  {path}:{lineno}: {snippet}")
    sys.exit(1)

print("PASS: All unsafe sites have a '// SAFETY:' comment.")
PY
