"""The string literals of a Rust source file, for the checks of the SQL in them."""

import re
from collections.abc import Iterator

CHAR = re.compile(r"'(\\.|[^\\'])'")
RAW = re.compile(r'b?r(#*)"')


def _string(text: str, start: int) -> tuple[str, int]:
    """The content of the literal whose first character is at `start`, and the
    index of its closing quote. A `\\` continuation joins its lines."""
    j, n, out = start, len(text), []
    while j < n and text[j] != '"':
        if text[j] != "\\" or j + 1 >= n:
            out.append(text[j])
            j += 1
        elif text[j + 1] == "\n":
            j += 2
            while j < n and text[j] in " \t\n":
                j += 1
        else:
            out.append(text[j : j + 2])
            j += 2
    return "".join(out).replace('\\"', '"'), j


def literals(text: str) -> Iterator[tuple[int, str, int, int]]:
    """(line, content, start, end) of each string literal outside comments."""
    i, n, line = 0, len(text), 1
    while i < n:
        c = text[i]
        word_before = i > 0 and (text[i - 1].isalnum() or text[i - 1] == "_")
        if text.startswith("//", i):
            j = text.find("\n", i)
            i = n if j < 0 else j
        elif text.startswith("/*", i):
            j = text.find("*/", i + 2)
            j = n if j < 0 else j + 2
            line += text.count("\n", i, j)
            i = j
        elif char := CHAR.match(text, i):
            line += text.count("\n", i, char.end())
            i = char.end()
        elif not word_before and (raw := RAW.match(text, i)):
            closing = '"' + raw.group(1)
            j = text.find(closing, raw.end())
            j = n if j < 0 else j
            yield line, text[raw.end() : j], i, j + len(closing)
            line += text.count("\n", i, j)
            i = j + len(closing)
        elif c == '"' or text.startswith('b"', i):
            content, j = _string(text, i + (1 if c == '"' else 2))
            yield line, content, i, j + 1
            line += text.count("\n", i, j)
            i = j + 1
        else:
            line += c == "\n"
            i += 1
