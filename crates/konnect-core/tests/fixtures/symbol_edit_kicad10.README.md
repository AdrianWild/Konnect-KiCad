# Symbol pin and graphic editing fixture

`symbol_edit_kicad10.kicad_sym` exercises the `library_edit` symbol tools
(`add_symbol_pin`, `edit_symbol_pin`, `delete_symbol_pin`,
`list_symbol_graphics`, `add_symbol_graphic`, `delete_symbol_graphic`).

## Provenance

Written by hand as compact S-expressions, then re-saved by KiCad 10.0.7 with
`kicad-cli sym upgrade --force`, so the file is KiCad's own layout. Nothing was
edited after the re-save. It contains no content from KiCad's standard
libraries.

## What it contains

- `GATE2`: two units with a De Morgan alternate (`(body_styles demorgan)`).
  Units 1 and 2 each draw a rectangle (body style 1) or a circle (body style 2)
  with pins numbered 1-3 and 4-6 on both body styles, so a number alone
  matches two pins. Unit 3 carries the power pins 14 and 7 in body style 0
  (shared by both body styles) and a rectangle in body style 1.
- `SINGLE`: one unit. `SINGLE_0_1` draws a rectangle, a two-point polyline and
  a text; `SINGLE_1_1` holds pins 1 and 2 and a hidden `no_connect` pin 3.
- `DERIVED`: `(extends "SINGLE")`, with no drawing of its own.
