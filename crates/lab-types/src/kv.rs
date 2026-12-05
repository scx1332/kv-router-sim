//! KV block hashing shared by the engine (workers) and routers, so both
//! sides name blocks identically.

use crate::ids::BlockHash;
use xxhash_rust::xxh3::xxh3_64;

/// Hash of one block's tokens alone (position independent).
pub fn local_block_hash(tokens: &[u32]) -> u64 {
    let mut bytes = Vec::with_capacity(tokens.len() * 4);
    for t in tokens {
        bytes.extend_from_slice(&t.to_le_bytes());
    }
    xxh3_64(&bytes)
}

/// Chain a block onto its parent: the result identifies "these tokens after
/// exactly that prefix".
pub fn chain_hash(parent: Option<BlockHash>, local: u64) -> BlockHash {
    match parent {
        None => BlockHash(local),
        Some(p) => {
            let mut bytes = [0u8; 16];
            bytes[..8].copy_from_slice(&p.0.to_le_bytes());
            bytes[8..].copy_from_slice(&local.to_le_bytes());
            BlockHash(xxh3_64(&bytes))
        }
    }
}

/// Sequence hashes for every *full* block of `tokens`. A trailing partial
/// block is not hashed (it cannot be shared until it fills up).
///
/// Two prompts share their first `k` hashes iff they share their first
/// `k * block_size` tokens -- so "longest common prefix of hash lists" is
/// exactly "how much KV cache can be reused".
pub fn compute_block_hashes(tokens: &[u32], block_size: usize) -> Vec<BlockHash> {
    extend_block_hashes(None, tokens, block_size)
}

/// Like `compute_block_hashes`, but continuing a chain that already ends in
/// `parent`. `tokens` must start on a block boundary.
pub fn extend_block_hashes(parent: Option<BlockHash>, tokens: &[u32], block_size: usize) -> Vec<BlockHash> {
    assert!(block_size > 0, "block_size must be > 0");
    let mut out = Vec::with_capacity(tokens.len() / block_size);
    let mut parent = parent;
    for chunk in tokens.chunks_exact(block_size) {
        let h = chain_hash(parent, local_block_hash(chunk));
        out.push(h);
        parent = Some(h);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_prefix_shares_hashes() {
        let a: Vec<u32> = (0..100).collect();
        let mut b = a.clone();
        b[70] = 9999; // diverge inside block 4 (block size 16)
        let ha = compute_block_hashes(&a, 16);
        let hb = compute_block_hashes(&b, 16);
        assert_eq!(ha.len(), 6);
        assert_eq!(ha[..4], hb[..4]);
        assert_ne!(ha[4], hb[4]);
        assert_ne!(ha[5], hb[5], "divergence must propagate down the chain");
    }

    #[test]
    fn extend_matches_full() {
        let t: Vec<u32> = (0..96).collect();
        let full = compute_block_hashes(&t, 32);
        let head = compute_block_hashes(&t[..64], 32);
        let tail = extend_block_hashes(head.last().copied(), &t[64..], 32);
        assert_eq!(full[2..], tail[..]);
    }

    #[test]
    fn same_tokens_different_position_differ() {
        let t = vec![7u32; 64];
        let h = compute_block_hashes(&t, 32);
        assert_ne!(h[0], h[1]);
    }
}
