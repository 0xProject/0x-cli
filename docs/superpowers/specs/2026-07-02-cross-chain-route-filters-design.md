# Cross-Chain Route Filters — Design

**Date:** 2026-07-02
**Command affected:** `0x cross-chain`

## Motivation

The 0x Cross-Chain `getQuotes` endpoint supports optional routing filters that
the CLI does not currently expose:

- `includedBridges` — allow-list of bridge providers.
- `excludedBridges` — block-list of bridge providers (mutually exclusive with
  `includedBridges`).
- `excludedSwapSources` — DEX sources to exclude on **both** legs.

Without these, `0x cross-chain` users cannot pin a preferred bridge or steer
away from a route they distrust. This work adds the three filters as CLI flags.

**Explicitly out of scope** (deferred): custom recipient (`destinationAddress`
override), integrator fees (`feeBps`/`feeRecipient`/`feeToken`), and Solana
`gasPayer`. `destinationAddress` and `solanaEphemeralSignerPubkey` are already
sent by the CLI (auto-resolved / auto-generated) and are not gaps.

## CLI surface

Three new optional flags on `CrossChainArgs`:

| Flag | API param | Meaning |
|------|-----------|---------|
| `--included-bridges <CSV>` | `includedBridges` | Only route through these bridges. |
| `--excluded-bridges <CSV>` | `excludedBridges` | Never route through these bridges. |
| `--excluded-swap-sources <CSV>` | `excludedSwapSources` | Exclude these DEX sources on both legs. |

Semantics:

- Each flag is `Vec<String>` with clap `value_delimiter = ','`. Both
  `--excluded-bridges across,stargate` and repeated
  `--excluded-bridges across --excluded-bridges stargate` work. Omitted → empty
  `Vec` → the query param is **not sent**.
- `--included-bridges` and `--excluded-bridges` are **mutually exclusive**,
  enforced at the clap layer via `conflicts_with`. Supplying both fails as an
  input error (**exit 2**) with a clear message, rather than a round-trip API
  rejection. `--excluded-swap-sources` is independent and combines with either.
- **No client-side validation** of bridge/source names. The provider list
  drifts server-side, so unknown names pass through and the API decides. This
  matches how the CLI already treats token/chain identifiers at its edges.

## Plumbing & API signature refactor

`get_cross_chain_quotes` already carries 11 positional args under
`#[allow(clippy::too_many_arguments)]`. Adding three more same-typed CSV params
would push it to 14 and make the call site a footgun (three adjacent
`Option<&str>`). As a targeted improvement scoped to this work:

- Introduce `CrossChainQuoteParams<'a>` in `src/api/cross_chain.rs` holding the
  request inputs: origin/destination chain, sell/buy token, amount, origin and
  destination addresses, slippage, sort, max_quotes, ephemeral signer pubkey,
  **plus the three new filters**.
- `get_cross_chain_quotes` becomes `&self, params: &CrossChainQuoteParams<'_>`
  and drops the `too_many_arguments` allow.
- Query construction is unchanged in spirit: push
  `("includedBridges", csv)` / `("excludedBridges", csv)` /
  `("excludedSwapSources", csv)` only when the corresponding `Vec` is
  non-empty, joining elements with `","`. The joined `String`s live in locals
  (like the existing `slippage_str`) so the `&str` borrows stay valid.
- `commands/cross_chain/mod.rs::run` joins `args.included_bridges` etc. and
  populates the struct. No change to quote selection, execution, allowance, or
  polling.

The struct is deliberately scoped to this one endpoint — no other command
shares these params, so a shared request-builder would be premature (YAGNI).

## Testing

Following the existing inline `tron_wiring_tests` module and
`tests/cli_output.rs` patterns:

- **Arg parsing** — `--excluded-bridges across,stargate` parses to a 2-element
  `Vec`; repeated flags accumulate; omitted → empty `Vec`.
- **Mutual exclusion** — `--included-bridges` + `--excluded-bridges` together
  fails clap parsing (exit 2), asserted via `try_parse_from`.
- **Query construction** — build `CrossChainQuoteParams` with and without each
  filter; assert the query vector contains `("excludedBridges","across,stargate")`
  when set and omits the key entirely when the `Vec` is empty. Network-free;
  this is the behavior that matters.

No new live-API/integration test — the filters are pure passthrough. The
`test-cross-chain` skill covers manual staging verification if desired.

## Docs

- `0x cross-chain --help` updates automatically from clap doc-comments (written
  as flag help text).
- Update the `0x-trade` skill reference `references/cross-chain.md` with a
  "Route filtering" subsection and the mutual-exclusivity note.
- README: add the three flags only if it enumerates cross-chain flags; if it
  only shows examples, leave it.

## Error handling

No new error codes.

- Mutual exclusion → clap exit 2 (input error).
- Unknown bridge/source names → existing API error / `NO_LIQUIDITY` paths, which
  already handle empty result sets.
