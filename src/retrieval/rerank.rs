//! ms-marco-MiniLM-L-6-v2 cross-encoder re-ranker.
//!
//! The ONNX model and tokenizer files are bundled into the memhub binary
//! at build time by `build.rs`. The first call to [`rerank`] constructs
//! the fastembed [`TextRerank`] handle (~1–2 s ONNX session init); all
//! subsequent calls reuse it.
//!
//! Selected over BGE-reranker-v2-m3 in the cross-encoder bake-off
//! (decisions 68–70): +17.7pp Recall@1 over baseline, ~15× faster, no
//! keyword-query regressions. Bundled unconditionally; the `[retrieval]
//! use_reranker` config knob gates whether `recall::run` actually calls
//! into this module.

use std::sync::{Mutex, OnceLock};

use fastembed::{
    OnnxSource, RerankInitOptionsUserDefined, TextRerank, TokenizerFiles, UserDefinedRerankingModel,
};

use crate::{MemhubError, Result};

pub const RERANKER_MODEL_NAME: &str = "ms-marco-MiniLM-L-6-v2";

const MODEL_ONNX: &[u8] = include_bytes!(concat!(
    env!("OUT_DIR"),
    "/ms-marco-MiniLM-L-6-v2/model.onnx"
));
const TOKENIZER_JSON: &[u8] = include_bytes!(concat!(
    env!("OUT_DIR"),
    "/ms-marco-MiniLM-L-6-v2/tokenizer.json"
));
const CONFIG_JSON: &[u8] = include_bytes!(concat!(
    env!("OUT_DIR"),
    "/ms-marco-MiniLM-L-6-v2/config.json"
));
const SPECIAL_TOKENS_JSON: &[u8] = include_bytes!(concat!(
    env!("OUT_DIR"),
    "/ms-marco-MiniLM-L-6-v2/special_tokens_map.json"
));
const TOKENIZER_CONFIG_JSON: &[u8] = include_bytes!(concat!(
    env!("OUT_DIR"),
    "/ms-marco-MiniLM-L-6-v2/tokenizer_config.json"
));

static MODEL: OnceLock<Mutex<TextRerank>> = OnceLock::new();

/// Invalidate local scan results when any bundled model input changes.
pub(crate) fn model_digest() -> String {
    use super::util::sha256_hex;
    let assets = [
        MODEL_ONNX,
        TOKENIZER_JSON,
        CONFIG_JSON,
        SPECIAL_TOKENS_JSON,
        TOKENIZER_CONFIG_JSON,
    ];
    sha256_hex(assets.map(sha256_hex).concat().as_bytes())
}

fn shared() -> Result<&'static Mutex<TextRerank>> {
    if let Some(m) = MODEL.get() {
        return Ok(m);
    }
    let model = load(RerankInitOptionsUserDefined::default())?;
    Ok(MODEL.get_or_init(|| Mutex::new(model)))
}

fn load(options: RerankInitOptionsUserDefined) -> Result<TextRerank> {
    let tokenizer_files = TokenizerFiles {
        tokenizer_file: TOKENIZER_JSON.to_vec(),
        config_file: CONFIG_JSON.to_vec(),
        special_tokens_map_file: SPECIAL_TOKENS_JSON.to_vec(),
        tokenizer_config_file: TOKENIZER_CONFIG_JSON.to_vec(),
    };
    let user_model =
        UserDefinedRerankingModel::new(OnnxSource::Memory(MODEL_ONNX.to_vec()), tokenizer_files);
    TextRerank::try_new_from_user_defined(user_model, options)
        .map_err(|e| MemhubError::Rerank(format!("failed to load {RERANKER_MODEL_NAME}: {e}")))
}

/// Score (query, doc) pairs with the bundled cross-encoder and return
/// `(input_index, score)` pairs sorted by descending relevance.
///
/// `docs[i]` is the document originally at input position `i`. The
/// returned `input_index` tells the caller how to reorder them; the
/// `score` is the cross-encoder relevance logit (positive = relevant,
/// negative = irrelevant — see decision 70 follow-up on rerank-score-
/// based nonsense rejection). Empty input returns an empty Vec without
/// loading the model.
pub fn rerank(query: &str, docs: &[String]) -> Result<Vec<(usize, f32)>> {
    if docs.is_empty() {
        return Ok(Vec::new());
    }
    let cell = shared()?;
    let mut model = cell
        .lock()
        .map_err(|e| MemhubError::Rerank(format!("rerank mutex poisoned: {e}")))?;
    score(&mut model, query, docs)
}

fn score(model: &mut TextRerank, query: &str, docs: &[String]) -> Result<Vec<(usize, f32)>> {
    let doc_refs: Vec<&str> = docs.iter().map(String::as_str).collect();
    // Batch size 1 scores each passage on its own. The bundled model is int8
    // dynamic-quantized, so a row's score shifts with the passages sharing its
    // batch (up to ~0.25 logits); one passage per run makes a score independent
    // of the pool, and keeps memory at one passage (a 50-row batch used 4.1 GB).
    let results = model
        .rerank(query, &doc_refs, false, Some(1))
        .map_err(|e| MemhubError::Rerank(format!("rerank failed: {e}")))?;
    Ok(results.into_iter().map(|r| (r.index, r.score)).collect())
}

/// Exhaustive scans have many independent pairs. Split the CPU budget across
/// two sessions, never a shared quantization batch. Drop both after the scan.
#[derive(Default)]
pub(crate) struct ScanReranker {
    workers: Option<(TextRerank, TextRerank)>,
}

impl ScanReranker {
    /// Unlike recall, the scanner only needs the original index and logit.
    pub(crate) fn scores(&mut self, query: &str, docs: &[String]) -> Result<Vec<(usize, f32)>> {
        if docs.len() < 16 {
            return rerank(query, docs);
        }
        let cpus = std::thread::available_parallelism().map_or(1, usize::from);
        if cpus < 8 {
            return rerank(query, docs);
        }
        self.split_scores(query, docs, cpus / 2)
    }

    fn split_scores(
        &mut self,
        query: &str,
        docs: &[String],
        threads: usize,
    ) -> Result<Vec<(usize, f32)>> {
        if self.workers.is_none() {
            let options = RerankInitOptionsUserDefined::default().with_intra_threads(threads);
            self.workers = Some((load(options.clone())?, load(options)?));
        }
        let (left, right) = self.workers.as_mut().unwrap();
        let (a, b) = docs.split_at(docs.len() / 2);
        std::thread::scope(|scope| {
            let worker =
                std::thread::Builder::new().spawn_scoped(scope, || score(left, query, a))?;
            let second = score(right, query, b);
            let mut first = worker
                .join()
                .map_err(|_| MemhubError::Rerank("prune scoring worker panicked".into()))??;
            first.extend(second?.into_iter().map(|(i, s)| (i + a.len(), s)));
            Ok(first)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scan_preserves_individual_scores_and_indices_across_uneven_halves() {
        let docs: Vec<_> = (0..19)
            .map(|i| format!("{} {i}", "Memory safety in Rust. ".repeat(1 + i * 3)))
            .collect();
        let mut scan = ScanReranker::default();
        for query in ["ownership", "borrowing a value"] {
            let mut expected = rerank(query, &docs).unwrap();
            // Exercise both halves even on two-core CI runners.
            let mut actual = scan.split_scores(query, &docs, 1).unwrap();
            expected.sort_by_key(|s| s.0);
            actual.sort_by_key(|s| s.0);
            assert_eq!(actual.len(), docs.len());
            for ((i, score), (j, original)) in actual.into_iter().zip(expected) {
                assert_eq!(i, j);
                assert!((score - original).abs() < 1e-4, "score for {i}");
            }
        }
    }

    #[test]
    fn rerank_empty_input_returns_empty_without_loading_model() {
        // Important: this must not trigger MODEL init. If it did, the test
        // would pay ~1–2 s of ONNX session setup. The early-return for
        // empty docs guards that.
        let out = rerank("anything", &[]).expect("empty rerank");
        assert!(out.is_empty());
    }

    #[test]
    fn a_rows_score_does_not_depend_on_the_rest_of_the_pool() {
        let docs: Vec<String> = (0..11)
            .map(|i| match i % 3 {
                0 => "Rust is a systems programming language with strong memory safety".to_string(),
                1 => format!(
                    "Cats are domesticated felines kept as household pets. {}",
                    "They sleep for most of the day and hunt at dusk. ".repeat(i % 4 + 1)
                ),
                _ => format!("The borrow checker enforces ownership rules at compile time {i}"),
            })
            .collect();
        assert!(docs.len() > 8);
        let query = "how does rust prevent memory bugs";
        let pooled = rerank(query, &docs).expect("pooled rerank");
        assert_eq!(pooled.len(), docs.len());
        for (i, pooled_score) in pooled {
            let alone = rerank(query, std::slice::from_ref(&docs[i])).expect("single rerank");
            assert!(
                (pooled_score - alone[0].1).abs() < 1e-4,
                "doc {i}: pooled {pooled_score} vs alone {}",
                alone[0].1
            );
        }
    }

    #[test]
    fn rerank_returns_permutation_of_input_indices() {
        let docs = vec![
            "Rust is a systems programming language with strong memory safety".to_string(),
            "Cats are domesticated felines kept as household pets".to_string(),
            "The borrow checker enforces ownership rules at compile time".to_string(),
        ];
        let scored = rerank("how does rust prevent memory bugs", &docs).expect("rerank");
        assert_eq!(scored.len(), docs.len());
        let mut indices: Vec<usize> = scored.iter().map(|(i, _)| *i).collect();
        indices.sort();
        assert_eq!(indices, vec![0, 1, 2], "must be a permutation");
        // The cat doc (index 1) is clearly unrelated; it should not rank #1.
        assert_ne!(scored[0].0, 1, "off-topic doc should not be top-ranked");
        // Scores must be sorted descending — the top is the highest-relevance.
        for w in scored.windows(2) {
            assert!(w[0].1 >= w[1].1, "rerank scores must be descending");
        }
    }
}
