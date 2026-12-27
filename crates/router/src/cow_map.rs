//! Copy-on-write shared map (`Arc<BTreeMap<String, Arc<V>>>`) for
//! [`crate::endpoints::ResolverState`] (`11-2`).
//!
//! - `Clone` is `O(1)` (`Arc::clone` only, zero map/value cloning).
//! - `insert` / `remove` check semantic equality (`PartialEq`) BEFORE
//!   `Arc::make_mut`, so no-op watch events perform zero allocations and
//!   return `false` so reflectors skip publishing and downstream reloads.
//! - On a real single-key mutation, unchanged entries copy only an 8-byte
//!   `Arc<V>` handle (zero inner `Vec`/`String`/`IpAddr` cloning), while
//!   untouched sibling maps (`services`/`splits`) stay untouched `Arc`s.
#![forbid(unsafe_code)]

use std::collections::BTreeMap;
use std::sync::Arc;

/// Persistent copy-on-write map with drop-in read/write ergonomics matching
/// `BTreeMap<String, V>`.
#[derive(Debug, PartialEq, Eq)]
pub struct CowMap<V>(Arc<BTreeMap<String, Arc<V>>>);

impl<V> Default for CowMap<V> {
    fn default() -> Self {
        Self(Arc::new(BTreeMap::new()))
    }
}

impl<V> Clone for CowMap<V> {
    #[inline]
    fn clone(&self) -> Self {
        Self(Arc::clone(&self.0))
    }
}

impl<V> CowMap<V> {
    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn contains_key(&self, key: &str) -> bool {
        self.0.contains_key(key)
    }

    pub fn get(&self, key: &str) -> Option<&V> {
        self.0.get(key).map(Arc::as_ref)
    }

    pub fn get_key_value(&self, key: &str) -> Option<(&String, &V)> {
        self.0.get_key_value(key).map(|(k, v)| (k, v.as_ref()))
    }

    pub fn iter(&self) -> impl Iterator<Item = (&String, &V)> {
        self.0.iter().map(|(k, v)| (k, v.as_ref()))
    }

    pub fn keys(&self) -> impl Iterator<Item = &String> {
        self.0.keys()
    }

    pub fn values(&self) -> impl Iterator<Item = &V> {
        self.0.values().map(Arc::as_ref)
    }
}

impl<V: PartialEq + Clone> CowMap<V> {
    /// Insert `v` at `k`. Returns `true` iff the map actually changed
    /// (zero `Arc::make_mut` when `cur == &v`).
    pub fn insert(&mut self, key: String, val: V) -> bool {
        if self.0.get(&key).is_some_and(|cur| cur.as_ref() == &val) {
            return false;
        }
        Arc::make_mut(&mut self.0).insert(key, Arc::new(val));
        true
    }

    /// Remove `key`. Returns `true` iff an entry was present.
    pub fn remove(&mut self, key: &str) -> bool {
        if !self.0.contains_key(key) {
            return false;
        }
        Arc::make_mut(&mut self.0).remove(key).is_some()
    }

    /// Clear all entries. Returns `true` iff the map was non-empty.
    pub fn clear(&mut self) -> bool {
        if self.0.is_empty() {
            return false;
        }
        self.0 = Arc::new(BTreeMap::new());
        true
    }

    /// Mutable access to an entry (used by unit tests mutating fixtures).
    pub fn get_mut(&mut self, key: &str) -> Option<&mut V> {
        if !self.0.contains_key(key) {
            return None;
        }
        Arc::make_mut(&mut self.0).get_mut(key).map(Arc::make_mut)
    }

    /// Replace all entries from `iter`; returns `true` iff the new map differs
    /// semantically from the previous snapshot.
    pub fn replace_from_iter(&mut self, iter: impl IntoIterator<Item = (String, V)>) -> bool {
        let mut next: BTreeMap<String, Arc<V>> = BTreeMap::new();
        for (k, v) in iter {
            if let Some(prev) = self.0.get(&k).filter(|cur| cur.as_ref() == &v) {
                next.insert(k, Arc::clone(prev));
            } else {
                next.insert(k, Arc::new(v));
            }
        }
        if next.len() == self.0.len()
            && next
                .iter()
                .zip(self.0.iter())
                .all(|((k1, v1), (k2, v2))| k1 == k2 && (Arc::ptr_eq(v1, v2) || v1 == v2))
        {
            return false;
        }
        self.0 = Arc::new(next);
        true
    }
}

impl<'a, V> IntoIterator for &'a CowMap<V> {
    type Item = (&'a String, &'a V);
    type IntoIter = std::iter::Map<
        std::collections::btree_map::Iter<'a, String, Arc<V>>,
        fn((&'a String, &'a Arc<V>)) -> (&'a String, &'a V),
    >;

    fn into_iter(self) -> Self::IntoIter {
        self.0.iter().map(|(k, v)| (k, v.as_ref()))
    }
}

impl<V> std::ops::Index<&str> for CowMap<V> {
    type Output = V;

    fn index(&self, key: &str) -> &Self::Output {
        self.0[key].as_ref()
    }
}
