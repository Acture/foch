# Pre-launch diagnostics

Foch reads a mod's files the way it can: it strips a byte-order mark, it
repairs a broken block, and it reads a windows-1252 script as text. The game
reads the same bytes its own way. A file Foch reads can therefore still be a
file the game does not load, and the difference is in the file itself.

`foch check` reads every mod file the game reads as text and reports what
those files say about themselves, before the game is launched:

- how the file is encoded, judged by the family the game reads it in;
- how its localisation entries are written, when a separator or an escape is
  not one the format defines;
- where its decisions stand in their containers.

The findings name the mod, the file's path in that mod, and the line and
column the problem is at. They appear in the command line's report and in
its structured output alike, as findings of the check result:

```text
[ERROR] prelaunch-script-utf8-bom script file starts with a UTF-8 BOM: ... mod=2976470733 path=common/scripted_effects/governance.txt line=1 col=1 bom=EF BB BF at byte 0; first_token=EF BB BF 72 65 73 65 74
```

## What is reported

| Rule | Family | What the file holds | Severity |
| --- | --- | --- | --- |
| `prelaunch-script-utf8-bom` | script | The file starts with a UTF-8 byte-order mark. Foch strips it before it parses; the game reads a script's bytes as windows-1252, where the mark's three bytes are not a mark but join the first token. | error, strict |
| `prelaunch-script-utf16` | script | The file is UTF-16. The game reads a script's bytes as windows-1252, so its text is not the text Foch reads. | error, strict |
| `prelaunch-localisation-missing-bom` | localisation | The file has no UTF-8 byte-order mark. The game reads localisation as UTF-8, and the mark is what tells it the encoding. | error, strict |
| `prelaunch-localisation-invalid-utf8` | localisation | The file holds bytes that are not valid UTF-8. The bytes are the problem, so the finding does not tell the author to add a mark. | error, strict |
| `prelaunch-localisation-utf16` | localisation | The file is UTF-16, not UTF-8. | error, strict |
| `prelaunch-localisation-duplicate-separator` | localisation | An entry or a language header writes its key separator twice, so the key and version cannot be read as written. A header that does so is not read as a language at all. | error, strict |
| `prelaunch-localisation-escaped-value-end` | localisation | The value ends with a backslash, which escapes the value's own terminator. | error, strict |
| `prelaunch-localisation-invalid-escape` | localisation | The value writes an escape the localisation format does not define. Only a quote and a backslash are escaped. | warning, advisory |
| `prelaunch-decision-unbalanced-structure` | decision | The file's braces do not balance. The finding is at the brace, not at a count of braces. | error, strict |
| `prelaunch-decision-outside-container` | decision | A block stands outside the decision container, so the game's decision reader does not read it as a decision. | error, strict |
| `prelaunch-decision-field-outside-decision` | decision | A field of a decision stands in the container beside the decision it belongs to, which closed before the field. | warning, advisory |

## What is deliberately not reported

A script file's bytes that are not UTF-8 are windows-1252, which is what the
game reads. A translation mod writes its CJK text as escape bytes for its
font patch, and those bytes are text to the game. Foch cannot tell such a
file's bytes from a font patch's escapes, so it does not claim that they are
wrong, does not transcode them, and does not report them. The uncertainty is
left where it is rather than turned into a claim: the check's report counts
those files under `windows_1252_files`, so how many files the playset leaves
open is stated without a verdict about any of them.

A localisation file outside `localisation/` and `common/localisation/` is not
read by the game as localisation, so it is not read as one here either.

## The evidence boundary

A finding states what the file holds. The engine's verdict on a file Foch
reads is not verified here, so the findings that depend on it say what the
game's documented reading of the bytes is, and their confidence says how far
that goes. The findings that rest on Foch's own model of a decision file,
rather than on a byte-level fact, are advisory.

The diagnostics read. A mod's files are the author's, and the only way to
change them is the explicit `foch check --fix` contract, which fixes the
syntax errors Foch repairs by itself. The pre-launch diagnostics do not
repair: no file is rewritten, and no closing brace is ever proposed for
removal.

## The scope

Every mod's own file the game reads as text is read: the `.txt` and `.gui`
script files and the `.yml`/`.yaml` files in the localisation directories.
The base game's files are the game's, and the merge's own validation pass
reads a generated output rather than the author's files, so neither is read
here.
