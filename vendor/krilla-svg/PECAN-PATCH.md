# SVG PDF dependency alignment

Upstream: krilla-svg 0.8.1, MIT OR Apache-2.0, release commit
`3ffdf0588cf98050aad6edba51ca70162e1fb5b5` in LaurenzV/krilla. All published
files are preserved; the published crate ships no license files, so the licenses
and upstream NOTICE are distributed in the project's `licenses/` directory.
`PECAN-PATCH.diff` is the whole difference from the registry release; applying it
with `patch -p1` reproduces this directory.

krilla-svg 0.8.1 requires usvg/resvg 0.47 and fontdb 0.23. The manifest moves them
to usvg/resvg 0.49 and fontdb 0.24, the versions GPUI 0.3.15 uses, so the whole
workspace shares one usvg with Pecan's font fallback and SVGZ budget patch, and
krilla-svg receives the same `usvg::Tree` type that Pecan builds.

usvg 0.49 adds `BlendMode::PlusLighter`. `src/util.rs` maps it to Normal, because
PDF has no plus-lighter blend mode. No other runtime source changes.

PDF export tests and real-document visual checks verify SVG text, mathematics,
diagrams and images after this dependency alignment. Remove this vendor copy
when upstream supports the same rendering versions.
