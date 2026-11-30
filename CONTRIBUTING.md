
# Contributing
The repository itself is simple to set up. Simply clone the repository and build it with [cargo](https://doc.rust-lang.org/cargo/getting-started/installation.html). 
There are no extra dependencies one needs for building the repository as-is. 

```sh
git clone https://github.com/pc2/sus-compiler.git
```

And build it:
```sh
cargo build
```

To edit the tree-sitter grammar and regenerate [tree-sitter-sus/src/parser.c](./tree-sitter_sus/src/parser.c), you will need [`tree-sitter-cli`](https://docs.rs/tree-sitter-cli/latest/tree_sitter_cli/). 

To avoid headaches due to mismatching versions, we use `tree-sitter-cli v0.27.2`
```sh
cargo install tree-sitter-cli@0.27.2
```

You can use the [tree-sitter-sus/tree.sh](tree-sitter-sus/tree.sh) script to regenerate the parser, and show some useful information about it. 

## Formatting and clippy
We require all contributions to be run through `cargo fmt` and that no warnings remain. 

### VSCode
Add the following to your `.vscode/settings.json`
```json
  "[rust]": {
    "editor.defaultFormatter": "rust-lang.rust-analyzer",
    "editor.formatOnSave": true
  },
  "rust-analyzer.check.command": "clippy"
```

## Behavior-altering changes
To better defend against regressions during development, we require that any change that alters the _behavior_ of the compiler (IE, adding or changing diagnostics, or altering the test files [test.sus](test.sus), [test_old.sus](test_old.sus) and [test_latencies.sus](test_latencies.sus)) also commits the changed effects. 
This can be done by simply re-running 
```sh
./test.sus_regression.sh
```
Afterwards, inspect the changes to [test.sus_output.txt](./test.sus_output.txt) and [test.sus_errors.txt](./test.sus_errors.txt) before committing. 

## LSP changes
The LSP has to cope with a request at any position in any file, including files that don't compile. [examples/lsp_sweep.rs](examples/lsp_sweep.rs) tests this by brute force: it builds the compiler and starts it as LSP server, opens the given files like an editor would, and sends a hover, definition, documentHighlight, references, rename and completion request at the start and end of every semantic token. 
```sh
cargo run --example lsp_sweep -- test.sus test_old.sus test_latencies.sus
```
The arguments are the files to sweep. If a request kills the server it prints `CRASH at <file>:<line>:<column> <request>` together with the panic message, and exits with code 1. It only checks that the LSP doesn't crash, not that its answers are correct. 

The sweep over the three test files takes a few minutes and is not part of CI, so run it yourself after changing the LSP ([src/dev_aid/lsp](src/dev_aid/lsp)), or after adding new syntax that the LSP has to walk over. 

## Debugging
See [https://sus-lang.org/docs/compiler/debug.html](https://sus-lang.org/docs/compiler/debug.html).

## Logging
Rust's builtin `print!` and `println!` macros are banned. That is because other processes, like the LSP, need to access stdout. General prints are done using the `log` crate. (The `trace`, `debug`, `info`, `warn`, `error` macros are imported in prelude). 

Any code within a `crate::debug::is_enabled` block MUST use eprintln, such that we get no confusion from prints not showing up when `--debug` flags are enabled
