# Fuzz targets for `ngx_l402_core`

`ngx_l402_core` holds the module's nginx-free logic. Two of its functions
take input a client or a configured upstream fully controls, and one must
strip a credential from whatever it is given. Each has a target here that
feeds it mutated bytes and holds it to its contract:

- `mcp_classify_body` — the body classifier for older MCP clients
  (`l402_mcp_legacy`): arbitrary bytes must produce a decision, never a
  panic.
- `render_payment_page` — the 402 payment page: arbitrary invoice, macaroon
  and Cashu strings must render a complete page, and no `<` from the
  macaroon, the Cashu request or the mint may reach it raw.
- `redact_redis_url` — credential redaction for logs: whatever follows
  `://` must lose its whole userinfo, down to the last `@`, and keep scheme
  and host.

## Running

From `ngx_l402_core/` (cargo-fuzz finds the `fuzz/` directory itself):

```sh
cargo install cargo-fuzz
cargo +nightly fuzz run mcp_classify_body
```

The `+nightly` matters: the default address-sanitizer build needs a
nightly rustc (`rustup toolchain install nightly`), and plain
`cargo fuzz run` uses the default toolchain. `--sanitizer none` runs the
same targets on stable, with coverage guidance but without memory
checking.

Each `fuzz/corpus/<target>/` holds one committed seed, so a session
starts from a well-formed input instead of spending its first minutes
finding one. A run adds its finds to the corpus directory it was given;
commit a find as a new seed when it is worth keeping, and delete the rest.

The crate is lockless, like `grpc-server`: a fuzz build is never released.
The first build on a checkout picks current dependencies and writes a
`Cargo.lock` that later builds keep. The file is ignored, so it never
reaches the repository, and those versions may be newer than the module
ships with; `cargo update --manifest-path fuzz/Cargo.toml` picks again.

## Adding a target

Add a `[[bin]]` to `Cargo.toml`, write `fuzz_targets/<name>.rs` starting
with `#![no_main]` and one `fuzz_target!`, and seed
`fuzz/corpus/<name>/` with one representative input. Assertions belong
in a target only when they state a real contract of the function;
libFuzzer itself catches the panics.

The targets do not run in CI: a session has no natural end, and on Nostr
each workflow file is one leased sandbox per proposal (see
`.ngit/act/README.md`). A capped run, and further targets for the
directive parsers (`parse_rate_limit`, `McpToolPrice::parse`) and the
mnemonic validation in `wallet_seed`, are future work.
