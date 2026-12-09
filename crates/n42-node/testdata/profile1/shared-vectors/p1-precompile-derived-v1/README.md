# P1 derived precompile vectors v1

Source: gov5 branch origin/test/p1-precompile-vectors, head babac48f (derived cases added in 79b1ba27),
file internal/p1_precompile_vectors_derived_test.go. Dumped by calling the same case builders
(p1pcDerivedKZG/P256/Modexp/Ecrecover/BN254); nothing re-derived by hand.
Verified on origin/main 9608e6c1 (includes the P256 fix; the branch head itself does NOT contain 9608e6c1,
so the test files were overlaid on 9608e6c1): all 39 pass through the P1 EVM path
(direct evm.Call, precompiles.Registry lookup, gas-1 failure, and tx CALL via proxy).

Each case is one mutation of an upstream geth vector, judged by the EIP text alone.

## Files
- derived_vectors.json: array of {name, address, input_hex, expected_output_hex, gas, success}.
  gas = the precompile's required gas (0 for failing cases). success=false: the call fails and consumes all
  gas it was given, empty output. P256 failed verification is success=true with empty output (EIP-7951).
- derived_<precompile>.json: geth format, array of {Input, Expected, Gas, Name, NoBenchmark:false};
  failing cases are {Input, ExpectedError, Name}. The derived test checks only "failure, all gas consumed,
  empty output" and has no error text, so ExpectedError is the generic string
  "precompile call failed: all gas consumed, empty output". Hex has no 0x prefix in geth files and in input_hex.

## Families (39 total)
- pointEvaluation 0x0a, 9 (derived_pointEvaluation.json): EIP-4844 input is versioned_hash|z|y|commitment|proof
  (192 bytes). Control valid case (gas 50000); empty, 191 and 193 bytes fail; version byte 0x00 and 0x02
  (must be 0x01) fail; versioned hash that does not match the commitment (malformed, bit flipped) fails;
  wrong claimed y fails; flipped proof byte fails.
- p256Verify 0x100, 7 (derived_p256Verify.json): EIP-7951 returns empty output with success and 6900 gas for any
  input that is not exactly 160 bytes, and for invalid signatures. Cases: valid control (32-byte output),
  159 bytes of a valid input ending in 0x00 (a length check, not zero padding, makes it empty), empty, 159,
  161 bytes, r=0, public key (0,0).
- modexp 0x05, 7 (derived_modexp.json): EIP-7823 caps base/exp/mod length at 1024 bytes. At the cap (1024) runs,
  priced by EIP-7883, for base, mod and exp (3 success cases); 1025 for base, exp and mod fails (3 cases); a
  base length word of 2^255 with no data fails.
- ecRecover 0x01, 6 (derived_ecRecover.json): invalid signatures return empty output with 3000 gas, never a
  failure. Valid control, empty input, v=29 (only 27/28 valid), v high byte set (v word not 27/28), r=0, s=n.
- bn256Add 0x06, 3 (derived_bn256Add.json): G+G control (gas 150, 2G per EIP-196), point not on curve fails,
  x = field modulus fails (EIP-196 coordinates must be below p).
- bn256ScalarMul 0x07, 3 (derived_bn256ScalarMul.json): G*1 control (gas 6000), point not on curve fails,
  y = field modulus fails.
- bn256Pairing 0x08, 4 (derived_bn256Pairing.json): empty input succeeds with 1 at the Istanbul base price
  (45000); 191 and 193 bytes (not a multiple of 192) fail; G1 y+1 (off curve) fails.
