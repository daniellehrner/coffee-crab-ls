# coffee-crab-ls

A Claude Code plugin that connects Coffee Crab LS (`coffee-crab-ls`), a lightweight
Java language server written in Rust, for `.java` files. Claude then gets javac
diagnostics after its edits and symbol navigation (definition, references,
implementations, hover, call and type hierarchies) through the LSP tool.

Build it (`cargo build --release` at the repository root) and put
`target/release/coffee-crab-ls` on the `PATH` of the shell you start `claude` from.
Then load the plugin for a session:

    claude --plugin-dir /path/to/coffee-crab-ls/editors/claude-code/coffee-crab-ls

Disable the `jdtls-lsp` plugin if it is installed: only one server handles `.java`
files.
