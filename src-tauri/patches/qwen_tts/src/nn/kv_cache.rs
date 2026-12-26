//! Key-Value cache for efficient autoregressive generation.
//!
//! The KV-cache stores computed key and value tensors from previous
//! positions, avoiding redundant computation during generation.
//!
//! Reference: transformers DynamicCache (modeling.py:767-786)

use candle_core::{Result, Tensor};

/// Per-layer key-value cache entry.
/// Number of sequence positions a cache buffer grows by when it runs out of room.
const KV_CACHE_GROWTH: usize = 256;

/// Cached keys and values for one layer.
///
/// BookReader patch: keys and values live in buffers preallocated along the sequence dimension
/// and new positions are written in place with `slice_set`, so an append no longer allocates a
/// new tensor and copies the whole history (`Tensor::cat`) on every decode step.
#[derive(Debug)]
pub struct KVCacheEntry {
    key_buf: Tensor,
    value_buf: Tensor,
    len: usize,
}

impl Clone for KVCacheEntry {
    /// Deep-copies the buffers: appends write into them in place, so a shallow clone would let
    /// two caches overwrite each other's positions.
    fn clone(&self) -> Self {
        Self {
            key_buf: self.key_buf.copy().expect("copy kv cache key buffer"),
            value_buf: self.value_buf.copy().expect("copy kv cache value buffer"),
            len: self.len,
        }
    }
}

impl KVCacheEntry {
    pub fn new(key: Tensor, value: Tensor) -> Result<Self> {
        let len = key.dim(2)?;
        let mut entry = Self {
            key_buf: Self::alloc(&key, len)?,
            value_buf: Self::alloc(&value, len)?,
            len: 0,
        };
        entry.append(&key, &value)?;
        Ok(entry)
    }

    fn alloc(like: &Tensor, min_len: usize) -> Result<Tensor> {
        let (b, h, _, d) = like.dims4()?;
        let cap = min_len.div_ceil(KV_CACHE_GROWTH).max(1) * KV_CACHE_GROWTH;
        Tensor::zeros((b, h, cap, d), like.dtype(), like.device())
    }

    fn append(&mut self, new_key: &Tensor, new_value: &Tensor) -> Result<()> {
        let needed = self.len + new_key.dim(2)?;
        if needed > self.key_buf.dim(2)? {
            let key_buf = Self::alloc(&self.key_buf, needed)?;
            let value_buf = Self::alloc(&self.value_buf, needed)?;
            key_buf.slice_set(&self.key_buf, 2, 0)?;
            value_buf.slice_set(&self.value_buf, 2, 0)?;
            self.key_buf = key_buf;
            self.value_buf = value_buf;
        }
        self.key_buf.slice_set(&new_key.contiguous()?, 2, self.len)?;
        self.value_buf.slice_set(&new_value.contiguous()?, 2, self.len)?;
        self.len = needed;
        Ok(())
    }

    /// Cached keys, shape (batch, kv_heads, seq_len, head_dim). A view into the buffer.
    pub fn key(&self) -> Result<Tensor> {
        self.key_buf.narrow(2, 0, self.len)
    }

    /// Cached values, shape (batch, kv_heads, seq_len, head_dim). A view into the buffer.
    pub fn value(&self) -> Result<Tensor> {
        self.value_buf.narrow(2, 0, self.len)
    }

    pub fn seq_len(&self) -> Result<usize> {
        Ok(self.len)
    }

    pub fn update(&mut self, new_key: &Tensor, new_value: &Tensor) -> Result<(Tensor, Tensor)> {
        self.append(new_key, new_value)?;
        Ok((self.key()?, self.value()?))
    }
}

#[derive(Debug, Clone, Default)]
pub struct KVCache {
    /// Per-layer cache entries (layer_idx -> cache entry)
    entries: Vec<Option<KVCacheEntry>>,
    /// Total sequence length cached
    seq_len: usize,
}

impl KVCache {
    /// Create a new empty cache.
    pub fn new() -> Self {
        Self {
            entries: Vec::new(),
            seq_len: 0,
        }
    }

    /// Create a cache with pre-allocated layers.
    pub fn with_num_layers(num_layers: usize) -> Self {
        Self {
            entries: vec![None; num_layers],
            seq_len: 0,
        }
    }

    /// Get the current cached sequence length.
    pub fn seq_len(&self) -> usize {
        self.seq_len
    }

    /// Check if the cache is empty.
    pub fn is_empty(&self) -> bool {
        self.seq_len == 0
    }

    /// Get the cache entry for a specific layer.
    pub fn get(&self, layer_idx: usize) -> Option<&KVCacheEntry> {
        self.entries.get(layer_idx).and_then(|e| e.as_ref())
    }

    /// Update the cache for a specific layer.
    ///
    /// If this is the first update for this layer, creates a new entry.
    /// Otherwise, appends to the existing entry.
    ///
    /// Args:
    ///   layer_idx: The layer index
    ///   key: Key tensor (batch, num_kv_heads, new_len, head_dim)
    ///   value: Value tensor (batch, num_kv_heads, new_len, head_dim)
    ///
    /// Returns:
    ///   The full (key, value) tensors after update
    pub fn update(
        &mut self,
        layer_idx: usize,
        key: &Tensor,
        value: &Tensor,
    ) -> Result<(Tensor, Tensor)> {
        // Ensure we have enough layers
        while self.entries.len() <= layer_idx {
            self.entries.push(None);
        }

        let new_len = key.dim(2)?;

        match &mut self.entries[layer_idx] {
            Some(entry) => {
                let result = entry.update(key, value)?;
                // Update seq_len on first layer update
                if layer_idx == 0 {
                    self.seq_len += new_len;
                }
                Ok(result)
            }
            None => {
                let entry = KVCacheEntry::new(key.clone(), value.clone())?;
                let result = (entry.key()?, entry.value()?);
                self.entries[layer_idx] = Some(entry);
                // Update seq_len on first layer update
                if layer_idx == 0 {
                    self.seq_len = new_len;
                }
                Ok(result)
            }
        }
    }

    /// Clear the cache (e.g., at the start of a new generation).
    pub fn clear(&mut self) {
        for entry in &mut self.entries {
            *entry = None;
        }
        self.seq_len = 0;
    }

    /// Get the cache position for RoPE (next position to fill).
    pub fn cache_position(&self) -> usize {
        self.seq_len
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use candle_core::{Device, IndexOp};

    #[test]
    fn test_kv_cache_basic() -> Result<()> {
        let device = Device::Cpu;
        let mut cache = KVCache::with_num_layers(2);

        assert!(cache.is_empty());
        assert_eq!(cache.seq_len(), 0);

        // First update
        let key1 = Tensor::zeros((1, 4, 5, 64), candle_core::DType::F32, &device)?;
        let value1 = Tensor::zeros((1, 4, 5, 64), candle_core::DType::F32, &device)?;

        let (k, v) = cache.update(0, &key1, &value1)?;
        assert_eq!(k.dims(), &[1, 4, 5, 64]);
        assert_eq!(v.dims(), &[1, 4, 5, 64]);
        assert_eq!(cache.seq_len(), 5);

        // Second update (append)
        let key2 = Tensor::zeros((1, 4, 1, 64), candle_core::DType::F32, &device)?;
        let value2 = Tensor::zeros((1, 4, 1, 64), candle_core::DType::F32, &device)?;

        let (k, v) = cache.update(0, &key2, &value2)?;
        assert_eq!(k.dims(), &[1, 4, 6, 64]);
        assert_eq!(v.dims(), &[1, 4, 6, 64]);
        assert_eq!(cache.seq_len(), 6);

        Ok(())
    }

    #[test]
    fn appends_past_growth_boundary_keep_every_position() -> Result<()> {
        let device = Device::Cpu;
        let mut cache = KVCache::with_num_layers(1);
        let step = |i: usize| Tensor::full(i as f32, (1, 2, 1, 4), &device);
        let prefill = Tensor::arange(0f32, 3.0, &device)?
            .reshape((1, 1, 3, 1))?
            .broadcast_as((1, 2, 3, 4))?
            .contiguous()?;
        cache.update(0, &prefill, &prefill)?;
        let total = KV_CACHE_GROWTH + 10;
        let mut last = None;
        for i in 3..total {
            // Values arrive transposed (non-contiguous) in the real model.
            let v = step(i)?.transpose(1, 3)?.transpose(1, 3)?;
            last = Some(cache.update(0, &step(i)?, &v)?);
        }
        let (k, v) = last.unwrap();
        let expected: Vec<f32> = (0..total).map(|i| i as f32).collect();
        for t in [k, v] {
            assert_eq!(t.dims(), &[1, 2, total, 4]);
            assert_eq!(t.i((0, 1, .., 3))?.to_vec1::<f32>()?, expected);
        }
        assert_eq!(cache.seq_len(), total);

        let mut snapshot = cache.clone();
        let (k_snap, _) = snapshot.update(0, &step(555)?, &step(555)?)?;
        let (k_live, _) = cache.update(0, &step(999)?, &step(999)?)?;
        assert_eq!(k_snap.i((0, 0, total, 0))?.to_scalar::<f32>()?, 555.0);
        assert_eq!(k_live.i((0, 0, total, 0))?.to_scalar::<f32>()?, 999.0);
        Ok(())
    }

    #[test]
    fn test_kv_cache_clear() -> Result<()> {
        let device = Device::Cpu;
        let mut cache = KVCache::with_num_layers(2);

        let key = Tensor::zeros((1, 4, 5, 64), candle_core::DType::F32, &device)?;
        let value = Tensor::zeros((1, 4, 5, 64), candle_core::DType::F32, &device)?;

        cache.update(0, &key, &value)?;
        assert!(!cache.is_empty());

        cache.clear();
        assert!(cache.is_empty());
        assert_eq!(cache.seq_len(), 0);

        Ok(())
    }
}
