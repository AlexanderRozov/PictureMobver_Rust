use std::collections::HashMap;
use std::hash::Hash;

/// Thread-safe (when wrapped in a mutex) byte-budgeted LRU cache.
pub struct WeightedLruCache<K: Eq + Hash + Clone, V> {
    map: HashMap<K, (V, i64)>,
    order: Vec<K>, // most-recently used first
    capacity: i64,
    weight: i64,
}

impl<K: Eq + Hash + Clone, V> WeightedLruCache<K, V> {
    pub fn new(capacity: i64) -> Result<Self, String> {
        if capacity <= 0 {
            return Err("capacity must be positive".into());
        }
        Ok(Self {
            map: HashMap::new(),
            order: Vec::new(),
            capacity,
            weight: 0,
        })
    }

    pub fn try_get(&mut self, key: &K) -> Option<V>
    where
        V: Clone,
    {
        let (value, _) = self.map.get(key)?;
        let value = value.clone();
        if let Some(index) = self.order.iter().position(|item| item == key) {
            let key = self.order.remove(index);
            self.order.insert(0, key);
        }
        Some(value)
    }

    pub fn set(&mut self, key: K, value: V, weight: i64) {
        if weight <= 0 {
            return;
        }
        self.remove_core(&key);
        if weight > self.capacity {
            return;
        }
        self.map.insert(key.clone(), (value, weight));
        self.order.insert(0, key);
        self.weight += weight;
        while self.weight > self.capacity {
            if let Some(last) = self.order.last().cloned() {
                self.remove_core(&last);
            } else {
                break;
            }
        }
    }

    pub fn remove(&mut self, key: &K) -> bool {
        self.remove_core(key)
    }

    pub fn clear(&mut self) {
        self.map.clear();
        self.order.clear();
        self.weight = 0;
    }

    pub fn current_weight(&self) -> i64 {
        self.weight
    }

    pub fn capacity(&self) -> i64 {
        self.capacity
    }

    fn remove_core(&mut self, key: &K) -> bool {
        let Some((_, weight)) = self.map.remove(key) else {
            return false;
        };
        if let Some(index) = self.order.iter().position(|item| item == key) {
            self.order.remove(index);
        }
        self.weight -= weight;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn evicts_least_recently_used() {
        let mut cache: WeightedLruCache<String, String> =
            WeightedLruCache::new(100).unwrap();
        cache.set("a".into(), "A".into(), 60);
        cache.set("b".into(), "B".into(), 40);
        assert_eq!(cache.try_get(&"a".into()), Some("A".into()));
        cache.set("c".into(), "C".into(), 40);
        assert_eq!(cache.try_get(&"b".into()), None);
        assert_eq!(cache.try_get(&"a".into()), Some("A".into()));
        assert_eq!(cache.try_get(&"c".into()), Some("C".into()));
    }

    #[test]
    fn clear_removes_all_entries_and_resets_current_weight() {
        let mut cache: WeightedLruCache<String, String> = WeightedLruCache::new(10).unwrap();
        cache.set("a".into(), "A".into(), 4);
        cache.set("b".into(), "B".into(), 3);

        cache.clear();

        assert_eq!(cache.current_weight(), 0);
        assert_eq!(cache.capacity(), 10);
        assert_eq!(cache.try_get(&"a".into()), None);
        assert_eq!(cache.try_get(&"b".into()), None);
    }

    #[test]
    fn oversized_replacement_removes_the_stale_cached_value() {
        let mut cache: WeightedLruCache<String, String> = WeightedLruCache::new(8).unwrap();
        cache.set("same".into(), "old".into(), 4);

        cache.set("same".into(), "new".into(), 9);

        assert_eq!(cache.try_get(&"same".into()), None);
        assert_eq!(cache.current_weight(), 0);
    }

    #[test]
    fn does_not_cache_an_entry_larger_than_the_entire_budget() {
        let mut cache: WeightedLruCache<String, String> = WeightedLruCache::new(8).unwrap();
        cache.set("large".into(), "payload".into(), 9);
        assert_eq!(cache.try_get(&"large".into()), None);
    }
}
