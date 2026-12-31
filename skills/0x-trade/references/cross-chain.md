# Cross-chain swaps (bridging)

Swap a token on one chain for a token on another in a single command. Supports EVM↔EVM, EVM↔Solana, and EVM↔Tron. The CLI fetches multiple bridge quotes, executes the origin-chain transaction, and can track the bridge until funds land on the destination.

**Tron:** Tron addresses are base58check (`T…`). A Tron wallet (`wallet.tron` / `ZEROEX_TRON_PRIVATE_KEY`) is required to bridge from or to Tron. Tron is bridging-only — it is not available in `swap`, `price`, or `gasless`.

## Quote + execute

```bash
0x cross-chain --from base --to arbitrum \
  --sell 0x833589fCD6eDb6E08f4c7C32D4f71b54bdA02913 \
  --buy 0xaf88d065e77c8cC2239327C5EDb3A432268e5831 \
  --amount 1000000 \
  --select-quote best-price \
  --yes -o json-envelope
```

- `--select-quote` accepts `best-price`, `fastest`, or a numeric index (`0`, `1`, …).
- `--sort price|speed` (default `price`) orders the fetched quotes; `--max-quotes` (default 3) caps how many are fetched.
- `--sell` is validated against the origin chain's address format, `--buy` against the destination's.

## Route filtering

Steer which bridges and DEX sources the router may use. All three are comma-separated (or repeat the flag) and optional:

- `--included-bridges <a,b>` — only route through these bridge providers.
- `--excluded-bridges <a,b>` — never route through these bridge providers.
- `--excluded-swap-sources <a,b>` — exclude these DEX sources on **both** legs.

`--included-bridges` and `--excluded-bridges` are mutually exclusive — passing both is an input error (exit **2**). Bridge/source names aren't validated client-side; unknown names pass through and the API decides (a filter that removes every route surfaces as `NO_LIQUIDITY`, exit 6).

```bash
0x cross-chain --from base --to arbitrum \
  --sell 0x833589fCD6eDb6E08f4c7C32D4f71b54bdA02913 \
  --buy 0xaf88d065e77c8cC2239327C5EDb3A432268e5831 \
  --amount 1000000 --excluded-bridges across,stargate \
  --select-quote best-price --yes -o json-envelope
```

## The two-step agent pattern

Without `--yes`, the CLI emits the selected quote as a preview envelope and exits **25** — nothing is signed. Use this to show the user the bridge, rate, and ETA before committing:

```bash
# Step 1: preview (exit 25, data has bridge/buy_amount/estimated_time_seconds)
0x cross-chain --from base --to arbitrum ... --select-quote best-price -o json-envelope

# Step 2: user approved → same command + --yes
0x cross-chain --from base --to arbitrum ... --select-quote best-price --yes -o json-envelope
```

With `--dry-run`, the CLI returns **all** fetched quotes in the envelope (exit 30) without selecting or executing — useful for comparing routes.

## Solana-origin routes and the ephemeral signer

Some Solana-origin routes (Circle CCTP: `circle_forwarder_fast`, `circle_forwarder_standard`) require an extra one-shot transaction signer. The CLI handles this automatically: it generates a fresh keypair per quote request, sends its pubkey as `solanaEphemeralSignerPubkey`, and co-signs the selected transaction at submission. No flag exists and no agent action is needed — these routes simply appear in the quote list alongside the others. The keypair is in-memory only and discarded after the command.

## Pre-flight checks

- No route / no liquidity → exit 6, `NO_LIQUIDITY`.
- Insufficient sell-token balance on the origin chain (reported by the quote) → exit 6, `INSUFFICIENT_BALANCE`, before confirmation.
- Origin-chain approvals are handled automatically when the quote flags one.

## Tracking the bridge

`0x cross-chain` tracks the bridge after submitting the origin transaction. A terminal failure exits **11** with the origin hash in `data.origin_tx_hash` and any available failure details. If tracking cannot determine the outcome, the CLI exits **12** with the origin hash in `error.details.tx_hash`. Check the original transfer without resubmitting it.

```bash
0x status <origin_tx_hash> --type cross-chain --chain base --poll -o json-envelope
```

- `--chain` is the **origin** chain.
- Use the same `--profile` as the original transfer. If only the approval was sent, check its hash on the block explorer. Bridge tracking starts with the origin transfer.
- A completed `0x status` lookup exits **0**, even if the bridge failed. Use `data.terminal` and `data.successful` to interpret the bridge outcome. `data.transactions[]` lists per-chain transaction hashes and any explorer links.
- `data.status: bridge_failed` is terminal. Read `data.failure.status` and use `data.failure.reason` when present, with `data.failure_reason` as the legacy fallback. Tell the user what happens to the funds:

| `failure.status` | Meaning | What to do |
|---|---|---|
| `manual_action_required` | Funds are not recovered automatically | Tell the user at once. If `data.failure.recovery.manual_transaction` exists, they submit it (before `recovery.deadline`, if set); otherwise they contact 0x support with the origin tx hash. |
| `refund_pending` | Refund not landed yet | Check `0x status` again later; `--poll` does not wait for it. |
| `refund_succeeded` | Funds returned | Look for the refund hash and explorer link in `data.failure.transactions[]` or under **Refund** in human output. |
| `no_actions_required` / `failed` | Nothing for the user to do | Report the failure and reason. |

Bridges can take minutes. Use `--poll` while the bridge is in progress, and share the quote's `estimated_time_seconds` with the user up front.
