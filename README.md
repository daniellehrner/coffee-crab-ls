# Coffee Crab LS

A lightweight Java language server written in Rust. It gives editors (and Claude Code)
IntelliJ-style navigation on large Gradle projects without a JVM-based IDE backend:

- go to definition and declaration, into project sources, generated sources,
  `-sources.jar` files and the JDK
- hover: signature, container and Javadoc rendered as Markdown
- find references, find implementations
- type hierarchy and call hierarchy (incoming and outgoing)
- document symbols and workspace symbols (prefix and CamelHumps: `BCo` finds
  `BuildCommand`)
- diagnostics: syntax errors as you type, unresolved imports and types, unused
  imports, and javac's own errors and warnings shortly after each edit

Completion, rename, code actions, inlay hints and semantic tokens are not implemented
yet.

Everything interactive runs in Rust: tree-sitter parsing, an index of every source
file, and a type checker (overloads, generic inference, lambdas, method references)
that agrees with javac on 99.99 % of the 1.06M member references of the large project
it was developed against. A small JVM worker runs only for what needs javac:
compiler diagnostics and annotation processing (Immutables, Dagger). It starts on
demand and stops when idle.

On a Gradle project with 4,900 source files (816K lines) and 290 library archives, on
a 24-core laptop:

| | |
|---|---|
| ready for navigation (model cached) | 1 to 2 s |
| definition, hover | 1 to 20 ms |
| references to a method with 327 uses | 100 to 200 ms |
| incoming calls (242 callers) | about 40 ms |
| javac diagnostics after an edit (warm) | 0.5 to 1.5 s |
| server memory | about 250 MB, plus the javac worker while it runs (1 GB heap cap) |

## Requirements

- A JDK, 21 or newer, for the project. Coffee Crab LS reads the platform API from
  its `lib/ct.sym` and runs the javac worker with it. It uses `java.home` from the
  configuration, else the Gradle toolchain, else `$JAVA_HOME`, else `java` on the
  `PATH`.
- Gradle projects are imported through the Gradle wrapper (`./gradlew`). Other
  projects fall back to the `src/*/java` layout, without classpath or diagnostics
  beyond syntax.
- Optional: the JDK sources (`src.zip`, e.g. `sudo apt install openjdk-25-source`)
  for JDK Javadoc and source navigation. Without them, Coffee Crab LS shows
  signatures generated from the class files.

## Build

    cargo build --release

The binary is `target/release/coffee-crab-ls`; put it on your `PATH`. It speaks LSP
over stdio.

## How it works

1. **Project model.** On first start, Coffee Crab LS runs `./gradlew` with an init
   script that exports every source set: source roots, compile classpath, annotation processors,
   compiler arguments and release level. The result is cached and re-imported when
   a build file changes.
2. **Annotation processing.** Source sets whose annotation-processor output is
   missing (nothing compiled yet) are processed once by the javac worker, into its
   cache. Your project directory is never written to.
3. **Index.** All sources are parsed in parallel into declaration summaries and an
   identifier index. Libraries are read lazily from their class files.
4. **Requests** run on a thread pool against the shared index, with cancellation.

The cache lives in `$XDG_CACHE_HOME/coffee-crab-ls/` (default
`~/.cache/coffee-crab-ls/`), one directory per project. Logs go to stderr; set the
level with `COFFEE_CRAB_LOG` (e.g. `COFFEE_CRAB_LOG=debug`).

## Configuration

Send settings as `initializationOptions` or with `workspace/didChangeConfiguration`,
at the top level or under a `coffeeCrab` key:

| Setting | Default | |
|---|---|---|
| `java.home` | detected | JDK used for the platform API and the javac worker |
| `gradle.useDaemon` | `false` | use a Gradle daemon for the model import |
| `gradle.extraArgs` | `[]` | extra arguments for `./gradlew` |
| `javac.enabled` | `true` | javac diagnostics and annotation processing |
| `javac.maxHeap` | `"1g"` | heap limit of the javac worker |
| `javac.idleTimeoutMinutes` | `10` | stop the worker after this long without work |
| `diagnostics.unusedImports` | `true` | report unused imports (as faded hints) |

Example: `{ "java": { "home": "/usr/lib/jvm/java-25-openjdk-amd64" }, "javac": { "maxHeap": "2g" } }`

## Editor setup

### Neovim (0.11+)

```lua
vim.lsp.config('coffee-crab-ls', {
  cmd = { 'coffee-crab-ls' },
  filetypes = { 'java' },
  root_markers = { 'settings.gradle', 'settings.gradle.kts', 'gradlew', '.git' },
  init_options = { javac = { maxHeap = '1g' } },
})
vim.lsp.enable('coffee-crab-ls')
```

Disable `jdtls` (nvim-jdtls or the `jdtls` config) for the same buffers.

### Helix

In `~/.config/helix/languages.toml`:

```toml
[language-server.coffee-crab-ls]
command = "coffee-crab-ls"

[[language]]
name = "java"
language-servers = ["coffee-crab-ls"]
roots = ["settings.gradle", "settings.gradle.kts", "gradlew"]
```

### Zed

Zed runs Java language servers through its Java extension, which registers its server
as `jdtls`. Overriding that server's binary in `settings.json` should run
`coffee-crab-ls` instead (not tested yet):

```json
{
  "lsp": {
    "jdtls": {
      "binary": { "path": "/path/to/coffee-crab-ls", "arguments": [] }
    }
  }
}
```

### Claude Code

`editors/claude-code/coffee-crab-ls` is a plugin that registers `coffee-crab-ls` for
`.java` files. With `coffee-crab-ls` on the `PATH`:

    claude --plugin-dir /path/to/coffee-crab-ls/editors/claude-code/coffee-crab-ls

Claude then sees javac diagnostics after its edits and can navigate by symbol. Disable
the `jdtls-lsp` plugin if it is installed: only one server handles an extension. To
use the server in every session, add the plugin to a local marketplace instead.

## Command-line tools

Besides the server (`coffee-crab-ls` or `coffee-crab-ls lsp`), the binary has commands
for checking a project from the shell:

| Command | |
|---|---|
| `coffee-crab-ls model <root> [--verbose]` | import (or show the cached) project model |
| `coffee-crab-ls index <root>` | index all sources; timings and memory |
| `coffee-crab-ls generate <root>` | run annotation processing into the cache |
| `coffee-crab-ls parse-check <root>` | files with syntax errors |
| `coffee-crab-ls check-resolution <root> [--module :x]` | how many type and member references resolve |
| `coffee-crab-ls oracle-diff <root> --module :x` | compare symbol resolution with javac, site by site |
| `coffee-crab-ls ide <root> <def\|hover\|refs\|impl\|supertypes\|subtypes\|incoming\|outgoing> <file:line:col>` | run a feature at a position |
| `coffee-crab-ls ide <root> symbols <query>` | workspace symbol search |
| `coffee-crab-ls diagnose <root> [files] [--module :x]` | both diagnostic layers, with timings |

## Development

    cargo test --release                            # unit and fixture tests
    python3 scripts/lsp_smoke.py /path/to/project   # end-to-end over stdio
    COFFEE_CRAB_CORPUS=/path/to/project \
      cargo test --release -p coffee-crab-ide --test corpus -- --ignored

The corpus gate checks that every file parses and that at least 99.9 % of type and
member references resolve (`COFFEE_CRAB_CORPUS_MIN_RATE` changes the threshold). It
needs the project model imported once (`coffee-crab-ls model /path/to/project`).
`scripts/lsp_smoke.py` starts the server, picks positions from the project's sources (an interface with
implementations and a call to one of its methods, a JDK call, a library import),
runs every feature there and checks the diagnostics after edits.

## License

Licensed under the [Apache License, Version 2.0](LICENSE).
