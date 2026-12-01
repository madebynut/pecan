# Mixed-script span font fallback and SVGZ budget patch

Upstream: usvg 0.49.0 from the Cargo registry release, under Apache-2.0 OR MIT.
Both licenses and all published files are preserved. `PECAN-PATCH.diff` is the
whole difference from that release; applying it with `patch -p1` reproduces this
directory. The workspace selects this copy through a crates.io patch, so GPUI,
krilla-svg and Pecan share it; upstream dependencies and features are unchanged.

`src/text/layout.rs`: each span still shapes the complete text chunk to preserve
bidi ordering and glyph clusters. Missing-glyph fallback and warnings now consider
only glyphs within that span's byte range. Missing Chinese glyphs belonging to a
neighboring span must not cause a valid English face to be replaced by a font
covering the entire mixed-script chunk. Fallback for missing glyphs inside the
current span keeps the upstream behavior.

The change adds no allocation, font discovery, cache, thread, or rendering engine.
Mermaid retains independent Latin/CJK SVG spans and the existing shared fontdb.
Regression tests inspect the font of each actual positioned glyph, including
mixed labels, multiple lines, bold numbers, flowcharts and sequence diagrams in
both themes, using platform defaults and installed custom families.

`src/parser/mod.rs`: SVGZ decompression stops after 16 MiB + 1 and returns
ElementsLimitReached rather than allocating an unbounded expanded XML buffer.
GPUI enables the `svgz` feature, and its own SVG budget checks only the compressed
input, so this cap is what bounds a gzip bomb in a document image. Ordinary SVGZ
parsing and uncompressed SVG behavior remain unchanged. The application regression
fixture contains a 16 KiB gzip stream expanding just past the budget; it is used
only in tests. Upstream issue: linebender/resvg#1138.

Remove this vendor copy when equivalent fixes are available upstream.
