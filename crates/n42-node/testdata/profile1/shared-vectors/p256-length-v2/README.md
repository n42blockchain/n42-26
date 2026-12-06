# P256VERIFY length-boundary vectors (v2)

File: p256_length_vectors.json  -  schema [{name, input_hex, expected_output_hex, gas}], gas 6900 for all.

## Method (deterministic, no RNG)
- Curve P-256 (secp256r1), order N.
- d = sha256("n42-p256-length-vector-v1") as big-endian integer, mod N.
- k = sha256("k") as big-endian integer, mod N (fixed nonce, test-only; never reuse for real keys).
- h = sha256("n42 p256 length vector") (the 32-byte message hash fed directly to the precompile).
- R = k*G, r = R.x mod N, s = k^-1 * (h + r*d) mod N, normalised to low-s (s = N - s if s > N/2).
- Public key (x, y) = d*G.
- Signature checked valid with Go crypto/ecdsa.Verify; the bad-sig variant checked invalid with ecdsa.Verify.

Values (hex, 32 bytes each):
- d = f2caabd8bca6dad5ef44d0684b902007632c7e3ad904fbb328845c326e17b2bd
- k = 8254c329a92850f6d539dd376f4816ee2764517da5e0235514af433164480d7a
- h = 7e1a4d52e53ffe2460900ba203101369d7fdfc39da5dedc21258ab4081253700
- r = 7640617e32ab1669d633b7c1edb758002f6966a33e0bd13f6556b739204d2129
- s = 08483a2536af53a10fde1748b3472428bf5ef9a3e3882fbc5c92380ed831e888
- x = 1108338a79e490d16382384e7bb88f7b08efc70cac842a97296e90056325d25d
- y = 37ab5e00f3e95be8cf52b4791d26da082b075799279bbb48f4d5bb1a4217a98d

Input layout (160 bytes): h || r || s || x || y.

## Rule (EIP-7951)
Any input length != 160 returns empty output (no padding, no truncation). Gas is still charged: 6900 regardless of input length or validity.

## Vectors
1. valid_160: full 160-byte valid input -> 32-byte 0x00..01.
2. len_159: first 159 bytes -> empty.
3. len_161_valid_prefix: valid 160 bytes + 0x00 -> empty.
4. len_0: empty input -> empty.
5. valid_160_bad_sig: valid input with the last byte of s XOR 0x01 -> empty (verification fails).

## v2 additions (v1 cases 1-5 are byte-identical to v1; the v1 directory is untouched)
Count: 11 cases, gas 6900 for all. The six new cases use the Wycheproof vector #199 as the valid input
(EcdsaP1363Verify SHA-256 #199, "y-coordinate of the public key has many trailing 0's", from the geth upstream
P256 vectors in internal/vm/testdata/precompiles/p256Verify.json; input starts 2f77668a, 160 bytes, expected 0x..01).
Note: the y coordinate ends in 80 00 00 00, so only the final 3 bytes are zero, not 4.
Below, "W199" is that 160-byte input.
6. wycheproof199_valid_160: W199 -> 32-byte 0x00..01.
7. wycheproof199_trunc_159: first 159 bytes of W199 -> empty. The dropped byte is 0x00, so zero-padding to 160
   bytes turns this back into the valid input; the case therefore detects an implementation that zero-pads short
   input. (Idea credited to n42-26.)
8. len_1: first byte of W199 -> empty.
9. len_156: first 156 bytes of W199 -> empty. (Zero-padding would give y ending 00 00 00 00, not 80 00 00 00,
   so this case does not by itself detect zero-padding.)
10. len_161_append_01: W199 + 0x01 -> empty.
11. len_192_valid_plus_32_zero: W199 + 32 zero bytes -> empty.

## Verification (p256Verify.Run, throwaway worktrees)
- 72084790 (fix/p256-input-length): all 11 cases match.
- 42e5c060 (origin/main): 4 cases differ, each returning 0x..01 instead of empty: len_161_valid_prefix (v1 case 3),
  wycheproof199_trunc_159, len_161_append_01, len_192_valid_plus_32_zero.
