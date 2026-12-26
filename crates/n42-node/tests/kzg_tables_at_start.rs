//! The tables of precompile 0x0a are built at the node's start, not in the first block
//! that calls it. A process of its own: nothing else has used the precompile before.
//! In this crate, because its dependencies choose the library behind the precompile.

use evm2::{interpreter::GasTracker, precompiles::kzg_point_evaluation};
use std::time::{Duration, Instant};

#[test]
fn the_first_block_that_calls_0x0a_finds_the_tables() {
    let started = Instant::now();
    n42_execution::build_kzg_tables().unwrap();
    println!("at the start: {:?}", started.elapsed());

    // The zero polynomial at 1: commitment and proof are the point at infinity.
    let mut input = vec![0; 192];
    input[..32].copy_from_slice(&alloy_primitives::hex!(
        "010657f37554c781402a22917dee2f75def7ab966d7b770905398eba3c444014"
    ));
    input[63] = 1;
    (input[96], input[144]) = (0xc0, 0xc0);
    let started = Instant::now();
    kzg_point_evaluation::run(&input, &mut GasTracker::new(50_000)).unwrap();
    let call = started.elapsed();
    println!("the first call: {call:?}");
    assert!(call < Duration::from_millis(200), "{call:?}");
}
