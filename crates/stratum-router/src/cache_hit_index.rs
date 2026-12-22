//! Per-worker index of prompt prefixes, used to estimate KV cache reuse.
//!
//! A backend can reuse cached state only for a prefix that matches exactly.
//! Similar wording after a difference saves nothing. Prompts are therefore
//! split into fixed blocks, and each block is identified by a hash of the
//! prompt from its first byte to the end of that block. vLLM identifies its
//! cached blocks the same way, by token.
//!
//! `SemanticRouter::route()` only calls `query()`. The gateway records a
//! prompt with `insert()` after the worker completes it. See ADR-009 for why
//! this signal is computed here, and ADR-013 for the matching rule.

use std::collections::{BTreeMap, HashMap};

/// Bytes per block, about 16 tokens of English. A shorter shared prefix scores
/// zero. vLLM's own blocks are larger (64 tokens by default), so there a match
/// of only a few of these blocks may save nothing.
pub const PREFIX_BLOCK_BYTES: usize = 64;

/// Blocks remembered per worker, about 256 KiB of prompt text. This does not
/// track the backend's real capacity, which it does not report.
pub const DEFAULT_MAX_BLOCKS: usize = 4096;

/// Yield one hash per full block, each covering the prompt up to that point.
/// FNV-1a is fixed across processes, unlike the standard library's hasher. A
/// collision can only change a score.
fn prefix_hashes(prompt: &str) -> impl Iterator<Item = u64> + '_ {
    prompt
        .as_bytes()
        .as_chunks::<PREFIX_BLOCK_BYTES>()
        .0
        .iter()
        .scan(0xcbf29ce484222325, |hash: &mut u64, block| {
            for byte in block {
                *hash = (*hash ^ u64::from(*byte)).wrapping_mul(0x100000001b3);
            }
            Some(*hash)
        })
}

/// Recently completed prompt prefixes for one worker, evicting the least
/// recently used block.
pub struct CacheHitIndex {
    max_blocks: usize,
    clock: u64,
    last_used: HashMap<u64, u64>,
    by_age: BTreeMap<u64, u64>,
}

impl CacheHitIndex {
    pub fn new(max_blocks: usize) -> Self {
        Self {
            max_blocks,
            clock: 0,
            last_used: HashMap::new(),
            by_age: BTreeMap::new(),
        }
    }

    pub fn with_defaults() -> Self {
        Self::new(DEFAULT_MAX_BLOCKS)
    }

    /// Record a prompt this worker completed.
    pub fn insert(&mut self, prompt: &str) {
        let hashes: Vec<u64> = prefix_hashes(prompt).take(self.max_blocks).collect();
        // The first block is stamped last. A block is useless once an earlier
        // one is gone, so eviction must take the end of a prompt first.
        for hash in hashes.into_iter().rev() {
            self.clock += 1;
            if let Some(previous) = self.last_used.insert(hash, self.clock) {
                self.by_age.remove(&previous);
            }
            self.by_age.insert(self.clock, hash);
        }
        while self.last_used.len() > self.max_blocks {
            let Some((_, oldest)) = self.by_age.pop_first() else {
                break;
            };
            self.last_used.remove(&oldest);
        }
    }

    /// Fraction of `prompt` covered by a remembered prefix, from 0.0 to 1.0.
    pub fn query(&self, prompt: &str) -> f64 {
        let matched = prefix_hashes(prompt)
            .take_while(|hash| self.last_used.contains_key(hash))
            .count();
        if matched == 0 {
            return 0.0;
        }
        (matched * PREFIX_BLOCK_BYTES) as f64 / prompt.len() as f64
    }

    /// Number of blocks remembered.
    pub fn size(&self) -> usize {
        self.last_used.len()
    }
}

impl Default for CacheHitIndex {
    fn default() -> Self {
        Self::with_defaults()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(block: char, blocks: usize) -> String {
        block.to_string().repeat(blocks * PREFIX_BLOCK_BYTES)
    }

    #[test]
    fn a_shared_prefix_scores_by_the_fraction_it_covers() {
        let mut index = CacheHitIndex::with_defaults();
        index.insert(&(text('s', 3) + &text('a', 1)));
        assert_eq!(index.query(&(text('s', 3) + &text('a', 1))), 1.0);
        assert_eq!(index.query(&(text('s', 3) + &text('b', 1))), 0.75);
        assert_eq!(index.query(&(text('s', 3) + &text('b', 9))), 0.25);
    }

    #[test]
    fn matching_text_after_a_different_start_scores_zero() {
        let mut index = CacheHitIndex::with_defaults();
        index.insert(&(text('a', 1) + &text('s', 8)));
        assert_eq!(index.query(&(text('b', 1) + &text('s', 8))), 0.0);
        assert_eq!(index.query(&text('s', 8)), 0.0);
    }

    #[test]
    fn unrelated_english_paragraphs_score_zero() {
        let paragraphs = [
            "The harbour was quiet at dawn, and the fishing boats had not yet left for the outer reef.",
            "A balanced budget depends on revenue forecasts that hold up when interest rates change quickly.",
            "To repot the fern, loosen the roots gently and use a mix that drains well after watering.",
        ];
        let mut index = CacheHitIndex::with_defaults();
        index.insert(paragraphs[0]);
        assert!(index.query(paragraphs[0]) > 0.0);
        assert_eq!(index.query(paragraphs[1]), 0.0);
        assert_eq!(index.query(paragraphs[2]), 0.0);
    }

    #[test]
    fn a_prompt_shorter_than_one_block_is_never_a_hit() {
        let mut index = CacheHitIndex::with_defaults();
        index.insert("What is 2+2?");
        assert_eq!(index.size(), 0);
        assert_eq!(index.query("What is 2+2?"), 0.0);
        assert_eq!(index.query(""), 0.0);
    }

    #[test]
    fn eviction_drops_the_end_of_the_least_recent_prompt_first() {
        let mut index = CacheHitIndex::new(4);
        index.insert(&text('a', 3));
        index.insert(&text('b', 2));
        assert_eq!(index.size(), 4);
        assert_eq!(index.query(&text('b', 2)), 1.0);
        assert!((index.query(&text('a', 3)) - 2.0 / 3.0).abs() < 1e-9);
    }

    #[test]
    fn reusing_a_prompt_protects_it_from_eviction() {
        let mut index = CacheHitIndex::new(2);
        index.insert(&text('a', 1));
        index.insert(&text('b', 1));
        index.insert(&text('a', 1));
        index.insert(&text('c', 1));
        assert_eq!(index.query(&text('a', 1)), 1.0);
        assert_eq!(index.query(&text('b', 1)), 0.0);
    }

    #[test]
    fn a_prompt_longer_than_the_index_keeps_its_beginning() {
        let mut index = CacheHitIndex::new(2);
        index.insert(&text('a', 8));
        assert_eq!(index.size(), 2);
        assert_eq!(index.query(&text('a', 8)), 0.25);
    }

    #[test]
    fn multibyte_text_split_inside_a_character_does_not_panic() {
        let mut index = CacheHitIndex::with_defaults();
        let prompt = "é".repeat(PREFIX_BLOCK_BYTES) + "x";
        index.insert(&prompt);
        assert!(index.query(&prompt) > 0.9);
    }
}
