# Bundled fonts

These are the faces the dashboard embeds at compile time, imported from
`ui/main.slint`, `ui/map.slint`, `ui/about.slint`, `ui/menu.slint`, and
`ui/design/cluster.slint` (`import "../assets/fonts/….ttf"`).

| file | family | source / license |
|---|---|---|
| `Roboto-Regular.ttf` | `Roboto` | Google Roboto, Apache-2.0, subset |
| `Roboto-Light.ttf` | `Roboto Light` | Google Roboto Light, Apache-2.0, subset; clock, road, and captions |
| `Roboto-Medium.ttf` | `Roboto Medium` | Google Roboto Medium, Apache-2.0, subset |
| `Roboto-Bold.ttf` | `Roboto` (bold) | Google Roboto Bold, Apache-2.0, subset |
| `Roboto-Italic.ttf` | `Roboto` (italic) | Google Roboto Italic, Apache-2.0, subset |
| `MaterialSymbolsOutlined-Filled.ttf` | `Material Symbols Outlined` | material-design-icons, Apache-2.0, subset |
| `Roboto-Thin.ttf` | `Roboto Thin` | Google Roboto Thin, Apache-2.0; speed and numeric readouts |

## Subsetting

The Roboto faces are subset with `fontTools`' `pyftsubset` to
`0020-017F,2000-206F,20AC,0394,2264,2265` (Basic Latin, Latin-1 Supplement,
Latin Extended-A, General Punctuation, `€ Δ ≤ ≥`), and the Material Symbols face
to the icon codepoints used by the dashboard.

## Runtime text and glyph coverage

`build.rs` compiles the UI with `EmbedResourcesKind::EmbedFiles`: the faces
above are embedded as **whole font files** and registered with the renderer at
startup (`register_font_from_memory`). A file-embedded face can draw any
character in its own cmap, so bus-supplied text (street names, manoeuvre
instructions, notifications) needs no pre-rasterisation catalog.
`tests/unit.rs::embedded_fonts_cover_the_runtime_repertoire` parses the embedded
faces' cmaps and asserts the dashboard repertoire is covered.

Ceiling: a character outside every embedded face still draws blank. The
repertoire is bounded by the bundled font subsets
(`0020-017F,2000-206F,20AC,0394,2264,2265` for Roboto and the bundled Material
icon codepoints).
