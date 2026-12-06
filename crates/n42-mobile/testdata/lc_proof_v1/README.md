# Light client proof v1 vectors (from n42-rs)

Copied byte-for-byte from n42-rs; do not edit here. Regenerate in n42-rs and copy again.

| file | n42-rs path | n42-rs commit | sha256 |
| --- | --- | --- | --- |
| `light_client_proof_v1.json` | `crates/n42/h2-consensus/testdata/light_client_proof_v1.json` | `16b997bd1` (file last changed at `402c96c56`) | `a63436195cc69dab03cb8efb0aa7ec7fa19b76f718695a9656bdc0f0a1865ae7` |
| `light_client_phone_v1.json` | `crates/n42/h2-consensus/testdata/light_client_phone_v1.json` | `16b997bd1` (file last changed at `ec039c126`, contains `da2201bf2`) | `fdf8ca69e8d3a5a186a5701617e7808528eb62d725c740ef3af1363a7fa22871` |

`SHA256SUMS` lists both (`sha256sum -c SHA256SUMS`); the same sums are in n42-rs's `testdata/SHA256SUMS`.
The tests also check them before reading the files.

Spec: n42-rs `docs/spec/LIGHT_CLIENT_PROOF_V1.md`, draft 3 (APPROVED 2026-12-06), sha256 `1807d17642a12d4e2a508f997354e3993e681b7f59217220ed923d8a1df9cff7`.
Generator (n42-rs): `cargo run -p n42-h2-consensus --example light_client_vectors`.

## Status in n42-26 (`cargo test -p n42-mobile --lib lc_proof -- --nocapture`)

- Proof vectors: **48/48** pass through `n42_mobile::verify_lc_proof_v1`, each with its expected section 6 tag; for the
  `ok` cases the final hashes, numbers and every proven state value are compared too.
- Phone vectors: **8/10** pass through test glue built on `verify_lc_proof_v1` (section 5.1 H+1 target, 5.2
  receipts root against header H+1, 5.3 record as the vector states it).
  **Pending step 3**: `accept_tx_root_match` and `refuse_tx_root_mismatch` (the section 5.2 transactions-root rule:
  n42-mobile does not yet recompute the root from the packet's EIP-2718 bytes). They are printed as `PENDING`, not run.
- Receipt vector `receipt_v1_fixed`: the 72-byte message (`receipt::build_signing_message`) and the POP-DST signature
  (verify and re-sign through n42-primitives) pass. **Pending step 3**: n42-26's own `sign_receipt` still signs with
  the NUL DST; it moves to the POP DST in step 3.
