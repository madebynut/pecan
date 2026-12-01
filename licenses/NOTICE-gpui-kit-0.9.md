# GPUI Kit 0.9 dependency license additions

GPUI Kit 0.9.0 uses the matching GPUI 0.3.11 snapshot. The following production dependencies are new to Pecan. Original license files are bundled where the tarball provides them; the objc2 binding uses its declared Apache-2.0 option. Benchmark-only packages in Cargo.lock are not enabled in the production dependency tree. GPUI Kit 0.10.0 with the GPUI 0.3.12 snapshot adds no package to Cargo.lock. GPUI Kit 0.12.0 with the GPUI 0.3.15 snapshot adds the `gpui-fast` crates to Cargo.lock only as an optional backend that Pecan does not enable; its new production dependency, xxhash-rust through notify 9, is listed in NOTICE-reviewed-dependencies.md.

- `icu_locale_fallback-2.4.0-LICENSE.txt`
  Source: registry release icu_locale_fallback-2.4.0/LICENSE
  SHA-256: `f367c1b8e1aa262435251e442901da4607b4650e0e63a026f5044473ecfb90f2`
- `icu_locale_fallback_data-2.4.0-LICENSE.txt`
  Source: registry release icu_locale_fallback_data-2.4.0/LICENSE
  SHA-256: `f367c1b8e1aa262435251e442901da4607b4650e0e63a026f5044473ecfb90f2`
- `icu_segmenter-2.4.0-LICENSE.txt`
  Source: registry release icu_segmenter-2.4.0/LICENSE
  SHA-256: `f367c1b8e1aa262435251e442901da4607b4650e0e63a026f5044473ecfb90f2`
- `icu_segmenter_data-2.4.0-LICENSE.txt`
  Source: registry release icu_segmenter_data-2.4.0/LICENSE
  SHA-256: `f367c1b8e1aa262435251e442901da4607b4650e0e63a026f5044473ecfb90f2`
- `Apache-2.0-objc2-uniform-type-identifiers.txt`
  Source: standard Apache-2.0 text; objc2-uniform-type-identifiers 0.3.2 declares Zlib OR Apache-2.0 OR MIT; upstream README links https://github.com/madsmtm/objc2/blob/main/LICENSE.md
  SHA-256: `d1b0449e5478c574ba4f686c2656df7fe77d66821a61f8b6ed3378a58ed9a811`
