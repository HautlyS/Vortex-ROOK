//! Image Handler for WASM
//! In-memory image cache for web environment, bounded by total bytes
//! with LRU eviction (same policy as the Tauri image handler).

use std::collections::HashMap;
use std::sync::Mutex;

/// Maximum total cache size in bytes (100MB)
const MAX_CACHE_SIZE: usize = 100 * 1024 * 1024;

pub struct ImageCache {
    cache: HashMap<String, Vec<u8>>,
    total_size: usize,
    access_order: Vec<String>, // least-recently-used first
}

impl ImageCache {
    pub fn new() -> Self {
        Self {
            cache: HashMap::new(),
            total_size: 0,
            access_order: Vec::new(),
        }
    }

    pub fn store(&mut self, id: &str, data: Vec<u8>) {
        // A single image larger than the whole cache can never fit:
        // refuse it instead of evicting everything and exceeding the cap.
        if data.len() > MAX_CACHE_SIZE {
            return;
        }
        if let Some(old) = self.cache.remove(id) {
            self.total_size = self.total_size.saturating_sub(old.len());
            self.access_order.retain(|k| k != id);
        }
        while self.total_size.saturating_add(data.len()) > MAX_CACHE_SIZE
            && !self.access_order.is_empty()
        {
            let oldest = self.access_order.remove(0);
            if let Some(evicted) = self.cache.remove(&oldest) {
                self.total_size = self.total_size.saturating_sub(evicted.len());
            }
        }
        self.total_size += data.len();
        self.access_order.push(id.to_string());
        self.cache.insert(id.to_string(), data);
    }

    pub fn get(&mut self, id: &str) -> Option<&Vec<u8>> {
        // Only hits touch the LRU order; misses must not pollute it.
        if !self.cache.contains_key(id) {
            return None;
        }
        self.access_order.retain(|k| k != id);
        self.access_order.push(id.to_string());
        self.cache.get(id)
    }

    pub fn _remove(&mut self, id: &str) -> bool {
        match self.cache.remove(id) {
            Some(old) => {
                self.total_size = self.total_size.saturating_sub(old.len());
                self.access_order.retain(|k| k != id);
                true
            }
            None => false,
        }
    }

    pub fn clear(&mut self) {
        self.cache.clear();
        self.access_order.clear();
        self.total_size = 0;
    }
}

lazy_static::lazy_static! {
    pub static ref IMAGE_CACHE: Mutex<ImageCache> = Mutex::new(ImageCache::new());
}

pub fn cache_image(id: &str, data: Vec<u8>) {
    if let Ok(mut cache) = IMAGE_CACHE.lock() {
        cache.store(id, data);
    }
}

pub fn get_cached_image(id: &str) -> Option<Vec<u8>> {
    IMAGE_CACHE.lock().ok()?.get(id).cloned()
}

pub fn clear_cache() {
    if let Ok(mut cache) = IMAGE_CACHE.lock() {
        cache.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_miss_does_not_pollute_lru_and_oversized_refused() {
        let mut cache = ImageCache::new();
        cache.store("a", vec![1, 2, 3]);
        assert!(cache.get("missing").is_none());
        assert_eq!(cache.access_order, vec!["a".to_string()]);
        cache.store("huge", vec![0u8; MAX_CACHE_SIZE + 1]);
        assert!(cache.get("huge").is_none());
        assert_eq!(cache.total_size, 3);
    }
}
