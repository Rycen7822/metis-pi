use metis_session_recall::rerank::{InputLimit, IsaTier, NativeScorer, verify_model_dir};
use std::{fs, path::PathBuf};
use tempfile::tempdir;

fn bundled_model_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../assets/models/fleet-reranker-19m")
        .canonicalize()
        .expect("bundled fleet-reranker-19m directory")
}

#[test]
fn native_scorer_matches_across_all_supported_isa_tiers() {
    let dir = bundled_model_dir();
    let query = "Which database did we migrate the session recall index to?";
    let long_relevant = format!(
        "{} We migrated the durable session recall storage to PostgreSQL with WAL archiving.",
        "Detailed architecture context covering schema migrations and storage engines. ".repeat(8)
    );
    let docs = [
        "We migrated our session store to PostgreSQL for durability.",
        "The weather forecast predicts light rain tomorrow morning.",
        long_relevant.as_str(),
    ];

    let scalar = NativeScorer::load_with_tier(&dir, Some(2), IsaTier::Scalar).expect("scalar tier");
    let ref_scores = scalar.score_pairs(query, &docs, true).expect("scalar scores");
    assert_eq!(ref_scores.len(), 3);
    assert!(ref_scores[0] > ref_scores[1], "relevant doc must outscore distractor");
    assert!(ref_scores[2] > ref_scores[1], "long relevant doc must outscore distractor");

    let hw = IsaTier::detected();
    let mut avx2_scores = Vec::new();
    if hw as i32 >= IsaTier::Avx2 as i32 {
        let avx2 = NativeScorer::load_with_tier(&dir, Some(4), IsaTier::Avx2).expect("avx2 tier");
        avx2_scores = avx2.score_pairs(query, &docs, true).expect("avx2 scores");
    }
    if hw == IsaTier::ArrowLake {
        let arl = NativeScorer::load_with_tier(&dir, Some(4), IsaTier::ArrowLake).expect("arl tier");
        let arl_scores = arl.score_pairs(query, &docs, true).expect("arl scores");
        // Short pairs (<48 tok) use identical FP32 attention and bit-exact dot4 across AVX2 & ArrowLake.
        assert!(
            (avx2_scores[0] - arl_scores[0]).abs() < 1e-5,
            "ARL vs AVX2 short[0] mismatch: {} vs {}",
            avx2_scores[0],
            arl_scores[0]
        );
        assert!(
            (avx2_scores[1] - arl_scores[1]).abs() < 1e-5,
            "ARL vs AVX2 short[1] mismatch: {} vs {}",
            avx2_scores[1],
            arl_scores[1]
        );
        assert!(
            (avx2_scores[2] - arl_scores[2]).abs() < 5e-2,
            "ARL vs AVX2 long[2] drift: {} vs {}",
            avx2_scores[2],
            arl_scores[2]
        );
        assert!(arl_scores[2] > arl_scores[1]);
    }
    if !avx2_scores.is_empty() {
        // Scalar uses non-FMA horizontal sums, so a 1-ULP shift near a .5 int8 rounding boundary
        // can flip a quantized activation by +-1 across 10 layers (~0.01 logit difference).
        for (i, (a, b)) in ref_scores.iter().zip(&avx2_scores).enumerate() {
            assert!(
                (a - b).abs() < 2e-2,
                "AVX2 vs Scalar mismatch at idx {i}: scalar={a} avx2={b}"
            );
        }
    }
}

#[test]
fn native_scorer_enforces_512_token_input_limit_and_verifies_manifest_sha256() {
    let dir = bundled_model_dir();
    let scorer = NativeScorer::load(&dir, Some(2)).expect("auto load");
    let smoke = scorer.smoke_check(&dir).expect("smoke check");
    assert!(smoke.smoke_ok, "bundled model smoke check must pass");

    let huge = "token ".repeat(600);
    let err = scorer
        .score_pairs("query", &[huge.as_str()], true)
        .expect_err("pair exceeding 512 tokens must fail with InputLimit");
    assert!(err.is::<InputLimit>(), "expected InputLimit, got {err}");

    let tmp = tempdir().expect("tempdir");
    for name in ["manifest.json", "config.json", "parameters.json", "tokenizer.json", "tokenizer_config.json"] {
        fs::copy(dir.join(name), tmp.path().join(name)).expect("copy manifest/meta");
    }
    fs::write(tmp.path().join("scorer.fleetbin"), b"tampered-weights").expect("write tampered");
    let err = verify_model_dir(tmp.path()).expect_err("tampered scorer.fleetbin must be rejected");
    assert!(err.to_string().contains("SHA-256 mismatch"), "unexpected error: {err}");
}
