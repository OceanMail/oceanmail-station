//! Station #371: smoke test for the pinned `reed-solomon-simd` crate, the
//! erasure code chosen for OCP 0.3 FEC. The encoder and decoder OCP will use
//! are a separate task; this only shows the pinned crate round-trips on the
//! machine running the tests, with the SIMD engine it picks there (Neon on
//! aarch64, AVX2 or SSSE3 on x86_64), and that the SIMD engine's recovery
//! shards are byte for byte the portable engine's. CI runs it on x86_64 and
//! on native aarch64 (`.github/workflows/rust-cross-arch.yml`), next to the
//! crate's own test suite.

use reed_solomon_simd::engine::{DefaultEngine, Engine, NoSimd};
use reed_solomon_simd::rate::{DefaultRateEncoder, RateEncoder};

const ORIGINAL: usize = 8;
const RECOVERY: usize = 4;
const SHARD_BYTES: usize = 256;

fn shards() -> Vec<Vec<u8>> {
    (0..ORIGINAL)
        .map(|i| {
            (0..SHARD_BYTES)
                .map(|j| (i * 31 + j * 7 + (i * j) % 251) as u8)
                .collect()
        })
        .collect()
}

/// The recovery shards `engine` computes for `shards()`.
fn recovery<E: Engine>(engine: E) -> Vec<Vec<u8>> {
    let mut encoder =
        DefaultRateEncoder::new(ORIGINAL, RECOVERY, SHARD_BYTES, engine, None).unwrap();
    for shard in shards() {
        encoder.add_original_shard(shard).unwrap();
    }
    let result = encoder.encode().unwrap();
    result.recovery_iter().map(<[u8]>::to_vec).collect()
}

#[test]
fn round_trip_recovers_lost_original_shards() {
    let original = shards();
    let recovery = reed_solomon_simd::encode(ORIGINAL, RECOVERY, &original).unwrap();
    assert_eq!(recovery.len(), RECOVERY);

    // Lose as many originals as there are recovery shards: 0, 3, 5 and 7.
    let lost = [0, 3, 5, 7];
    let kept = (0..ORIGINAL)
        .filter(|i| !lost.contains(i))
        .map(|i| (i, &original[i]));
    let restored =
        reed_solomon_simd::decode(ORIGINAL, RECOVERY, kept, recovery.iter().enumerate()).unwrap();
    assert_eq!(restored.keys().copied().collect::<Vec<_>>(), lost);
    for (i, shard) in restored {
        assert_eq!(shard, original[i], "restored shard {i}");
    }

    // One more loss than recovery shards cannot be repaired.
    let kept = (1..ORIGINAL - 4).map(|i| (i, &original[i]));
    assert!(
        reed_solomon_simd::decode(ORIGINAL, RECOVERY, kept, recovery.iter().enumerate()).is_err()
    );
}

#[test]
fn simd_engine_matches_the_portable_engine() {
    assert_eq!(recovery(DefaultEngine::new()), recovery(NoSimd::new()));
}

/// On aarch64 the Neon engine itself, not just whatever `DefaultEngine`
/// picks, so a runner without Neon cannot pass this quietly on `NoSimd`.
#[cfg(target_arch = "aarch64")]
#[test]
fn neon_engine_matches_the_portable_engine() {
    use reed_solomon_simd::engine::Neon;
    assert!(std::arch::is_aarch64_feature_detected!("neon"));
    assert_eq!(recovery(Neon::new()), recovery(NoSimd::new()));
}
