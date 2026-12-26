# NativeScript CLI in Rust

A port of the CLI in the root of this repository, matching version 9.2.2. It builds a single `ns` binary. Node.js is still needed for bundling, for hooks and extensions, and for configs that can't be evaluated statically.

## Working on it

```sh
cargo test
cargo build --release   # target/release/ns
```

## Following the JavaScript CLI

The commands and their options come from the JavaScript CLI. After a new release, install it somewhere and regenerate the list:

```sh
node tools/dump-registry.js path/to/node_modules/nativescript > src/registry/table.rs
```

`cargo test` fails for commands that are on the list without an implementation. `assets/man_pages` and `assets/gradle-plugin` are copies of `docs/man_pages` and `vendor/gradle-plugin`, and have to be updated with them.

## Differences

- Extensions run in Node.js with the common services of the CLI. One that uses any other gets an error that names it.
- Project-local copies of the CLI are not delegated to.
