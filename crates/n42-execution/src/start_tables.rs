//! Tables that precompiles build at their first use in a process.

use evm2::precompiles::{PrecompileHalt, crypto};

/// Builds the tables of the point-evaluation precompile (0x0a), which take about two
/// seconds. Verifies the proof of the zero polynomial, whose commitment and proof are the
/// point at infinity, on the way a block does.
pub fn build_kzg_tables() -> Result<(), PrecompileHalt> {
    let mut infinity = [0; 48];
    infinity[0] = 0xc0;
    crypto().verify_kzg_proof(&[1; 32], &[0; 32], &infinity, &infinity)
}
