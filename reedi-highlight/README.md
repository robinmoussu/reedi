reedi-highlight
===============

The syntax highlighting of reedi: the tree-sitter grammars, queries and themes of helix, as a
library. It fetches and builds the grammars, detects the language of a file, and gives the
foreground colors of its text.

It is a fork of helix internals, from [helix](https://github.com/helix-editor/helix) at commit
[ffcec2ede](https://github.com/helix-editor/helix/tree/ffcec2ede):
- `helix-core/src/syntax.rs`, `helix-core/src/syntax/config.rs`: languages and highlighting
- `helix-loader/src/grammar.rs`, `helix-loader/src/lib.rs`, `helix-loader/build.rs`: grammars
  and runtime directories
- `helix-view/src/theme.rs`: themes, foreground colors only
- `runtime/queries`, `runtime/themes` (with the licenses of the themes in
  `runtime/themes/licenses`), `theme.toml`, `base16_theme.toml`: copied unchanged
- `languages.toml`: only the fields that detect the languages and locate their grammars

License: MPL-2.0 (see `LICENSE`), by the helix contributors (see `AUTHORS`).
