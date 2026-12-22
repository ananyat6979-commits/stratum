# ADR-013: Estimate Cache Reuse From Exact Prefix Blocks

**Status**: Accepted
**Date**: 2026-12-22
**Supersedes**: ADR-008, and the similarity method in ADR-009. The rule in ADR-009 that this signal is computed in the router still stands.

## Context

`cache_hit_prob` compared prompts by hashed character trigrams in 64 buckets. Ordinary paragraphs fill most of those buckets, so unrelated text looked alike. Four unrelated paragraphs scored 0.755 to 0.887 against a hit threshold of 0.6.

The method also measured the wrong property. A backend reuses KV state only for an identical prefix. Two prompts that share most of their letters but differ in the first word share no cached state.

## Decision

Split each prompt into 64-byte blocks. Identify a block by a hash of the prompt from its first byte to the end of that block. Remember up to 4,096 blocks per worker and evict the least recently used one, taking the end of a prompt before its beginning. The score is the fraction of the prompt covered by consecutive remembered blocks.

This follows the block scheme that vLLM documents for [prefix caching](https://github.com/vllm-project/vllm/blob/main/docs/design/prefix_caching.md), using bytes instead of tokens because the gateway has no tokenizer.

The Python prototype and its FAISS and NumPy dependencies are removed. Nothing called them.

## Consequences

- A shared system prompt now attracts requests in proportion to the length it saves.
- A prompt under 64 bytes always scores zero. That covers 26 of the 27 prompts in the Phase 2 experiment, so that workload can hardly show a prefix benefit. A rerun needs prompts with long shared beginnings.
- The index records what the gateway sent and the worker completed. It does not see backend evictions, restarts, or traffic from other clients.
- Prefixes are not separated by model. Serving several models on one worker can overstate reuse.
- vLLM reuses whole blocks of 64 tokens by default. On that backend a match of a few 64-byte blocks may save nothing.
- The 64-byte block and 4,096-block limit are estimates, not tuned values.
