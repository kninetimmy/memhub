//! Cache only model results. Eligibility, evidence, dismissal IDs and the
//! action offered to the user are always derived from the live scan.
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use super::Row;
use crate::Result;
use crate::commands::review::ACCEPT_SIMILARITY_RERANK_THRESHOLD;
use crate::fs_identity::{file_info_from_handle, open_direct_file};
use crate::retrieval::{rerank, util::sha256_hex};

#[derive(Default)]
pub(in crate::commands::prune) struct Scorer {
    model: rerank::ScanReranker,
    cache: Option<Cache>,
}

impl Scorer {
    pub(in crate::commands::prune) fn cached(dir: &Path) -> Self {
        let cache = match Cache::load(dir) {
            Ok(cache) => Some(cache),
            Err(e) => {
                log::warn!("Ignoring prune score cache: {e}");
                None
            }
        };
        Self {
            cache,
            ..Self::default()
        }
    }

    pub(in crate::commands::prune) fn finish(self) {
        if let Some(cache) = self.cache
            && let Err(e) = cache.save()
        {
            log::warn!("Could not save prune score cache: {e}");
        }
    }

    pub(super) fn matches<'a>(
        &mut self,
        query: &str,
        candidates: &[&'a Row],
    ) -> Result<Vec<&'a Row>> {
        let mut scores = vec![0.0; candidates.len()];
        let mut missing = Vec::new();
        let mut docs = Vec::new();
        for (index, row) in candidates.iter().enumerate() {
            let doc = row.match_text();
            let key = if let Some(cache) = &mut self.cache {
                // The cross-encoder is asymmetric. Preserve the order and exact text.
                let key = sha256_hex(&serde_json::to_vec(&(query, &doc))?);
                if let Some(&score) = cache.previous.get(&key) {
                    scores[index] = score;
                    cache.remember(key, score);
                    continue;
                }
                Some(key)
            } else {
                None
            };
            missing.push((index, key));
            docs.push(doc);
        }
        for (i, score) in self.model.scores(query, &docs)? {
            let (index, key) = &mut missing[i];
            scores[*index] = score;
            if let (Some(cache), Some(key)) = (&mut self.cache, key.take()) {
                cache.remember(key, score);
            }
        }
        // Keep source order even when cached and newly scored rows interleave.
        Ok(candidates
            .iter()
            .zip(scores)
            .filter_map(|(&row, score)| {
                (score >= ACCEPT_SIMILARITY_RERANK_THRESHOLD).then_some(row)
            })
            .collect())
    }
}

// Bound storage, never the number of pairs checked. The next snapshot drops
// pairs that no longer occur. Bump the format on scoring semantics changes.
const MAX_PAIRS: usize = 100_000;
const MAX_BYTES: u64 = 12 * 1024 * 1024;
const MAGIC: &[u8] = b"memhub-prune-v1\n";
type Scores = HashMap<String, f32>;

struct Cache {
    path: PathBuf,
    model: String,
    previous: Scores,
    current: Scores,
}

impl Cache {
    fn load(dir: &Path) -> io::Result<Self> {
        let path = dir.join("prune-scores.cache");
        let mut cache = Self {
            path,
            model: rerank::model_digest(),
            previous: Scores::new(),
            current: Scores::new(),
        };
        let meta = match fs::symlink_metadata(&cache.path) {
            Ok(meta) => meta,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(cache),
            Err(e) => return Err(e),
        };
        let file = open_direct_file(&cache.path, &meta)?;
        if file_info_from_handle(&file)?.links != 1 || meta.len() > MAX_BYTES {
            return Err(io::Error::other("shared or oversized prune cache"));
        }
        let mut data = Vec::new();
        file.take(MAX_BYTES + 1).read_to_end(&mut data)?;
        let Some(body) = data.strip_prefix(MAGIC) else {
            return Err(io::Error::other("unrecognized file at prune cache path"));
        };
        if let Some((digest, payload)) = body.split_at_checked(64)
            && digest == sha256_hex(payload).as_bytes()
            && let Ok((model, scores)) = serde_json::from_slice::<(String, Scores)>(payload)
            && model == cache.model
            && scores.len() <= MAX_PAIRS
        {
            cache.previous = scores;
        }
        Ok(cache)
    }

    fn remember(&mut self, key: String, score: f32) {
        if self.current.len() < MAX_PAIRS {
            self.current.insert(key, score);
        }
    }

    fn save(self) -> io::Result<()> {
        if self.previous == self.current {
            return Ok(());
        }
        let bytes = serde_json::to_vec(&(self.model, self.current))?;
        let tmp = self
            .path
            .with_extension(format!("{}.tmp", std::process::id()));
        let mut file = File::create_new(&tmp)?;
        let result = (|| {
            file.write_all(MAGIC)?;
            file.write_all(sha256_hex(&bytes).as_bytes())?;
            file.write_all(&bytes)?;
            drop(file);
            fs::rename(&tmp, &self.path)
        })();
        if result.is_err() {
            let _ = fs::remove_file(tmp);
        }
        result
    }
}
