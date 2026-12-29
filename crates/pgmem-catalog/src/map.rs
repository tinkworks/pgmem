//! The sorted map a [`crate::Catalog`] keeps its objects in. Copies share what neither has
//! changed, down to a few entries: a copy costs a reference count, a change copies the chunk of
//! entries it falls in, and a comparison passes over the chunks both maps have. A DDL statement
//! copies the catalog, changes a few entries and compares the result with what was there, so
//! with these its cost hardly grows with the number of objects (#435).

use std::borrow::Borrow;
use std::cmp::Ordering;
use std::fmt::{self, Debug};
use std::ops::Index;
use std::sync::Arc;

/// The most entries in a chunk. A change copies one chunk, and the list of all chunks.
const CHUNK: usize = 32;

type Chunk<K, V> = Vec<(K, V)>;

pub(crate) struct Map<K, V> {
    /// The entries in order of their keys. No chunk is empty.
    chunks: Arc<Vec<Arc<Chunk<K, V>>>>,
}

impl<K, V> Clone for Map<K, V> {
    fn clone(&self) -> Map<K, V> {
        Map { chunks: Arc::clone(&self.chunks) }
    }
}

impl<K, V> Default for Map<K, V> {
    fn default() -> Map<K, V> {
        Map { chunks: Arc::default() }
    }
}

impl<K: Debug, V: Debug> Debug for Map<K, V> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_map().entries(self.iter()).finish()
    }
}

impl<K, V> Map<K, V> {
    pub fn iter(&self) -> impl Iterator<Item = (&K, &V)> {
        self.chunks.iter().flat_map(|c| c.iter()).map(|(k, v)| (k, v))
    }

    pub fn keys(&self) -> impl Iterator<Item = &K> {
        self.iter().map(|(k, _)| k)
    }

    pub fn values(&self) -> impl Iterator<Item = &V> {
        self.iter().map(|(_, v)| v)
    }

    pub fn len(&self) -> usize {
        self.chunks.iter().map(|c| c.len()).sum()
    }

    /// Whether the two are copies that nothing changed.
    #[cfg(test)]
    pub fn shares_all(&self, other: &Map<K, V>) -> bool {
        Arc::ptr_eq(&self.chunks, &other.chunks)
    }

    /// Where `key` is, or would be: the chunk, and the place in it.
    fn find<Q: Ord + ?Sized>(&self, key: &Q) -> (usize, Result<usize, usize>)
    where
        K: Borrow<Q>,
    {
        let after = self.chunks.partition_point(|c| c.first().is_some_and(|(k, _)| k.borrow() <= key));
        let chunk = after.saturating_sub(1);
        (chunk, self.chunks.get(chunk).map_or(Err(0), |c| c.binary_search_by(|(k, _)| k.borrow().cmp(key))))
    }

    pub fn get<Q: Ord + ?Sized>(&self, key: &Q) -> Option<&V>
    where
        K: Borrow<Q>,
    {
        let (chunk, at) = self.find(key);
        at.ok().map(|at| &self.chunks[chunk][at].1)
    }

    pub fn contains_key<Q: Ord + ?Sized>(&self, key: &Q) -> bool
    where
        K: Borrow<Q>,
    {
        self.find(key).1.is_ok()
    }

    /// The entries from `key` on.
    pub fn starting_at<'a, Q: Ord + ?Sized>(&'a self, key: &Q) -> impl Iterator<Item = (&'a K, &'a V)> + use<'a, K, V, Q>
    where
        K: Borrow<Q>,
    {
        let (chunk, at) = self.find(key);
        let at = at.unwrap_or_else(|at| at);
        self.chunks[chunk..].iter().flat_map(|c| c.iter()).skip(at).map(|(k, v)| (k, v))
    }
}

impl<K: Ord + Clone, V: Clone> Map<K, V> {
    pub fn get_mut<Q: Ord + ?Sized>(&mut self, key: &Q) -> Option<&mut V>
    where
        K: Borrow<Q>,
    {
        let (chunk, at) = self.find(key);
        let at = at.ok()?;
        Some(&mut Arc::make_mut(&mut Arc::make_mut(&mut self.chunks)[chunk])[at].1)
    }

    pub fn insert(&mut self, key: K, value: V) -> Option<V> {
        let (chunk, at) = self.find(&key);
        let chunks = Arc::make_mut(&mut self.chunks);
        let last = chunk + 1 >= chunks.len();
        let Some(entries) = chunks.get_mut(chunk) else {
            chunks.push(Arc::new(vec![(key, value)]));
            return None;
        };
        let mut at = match at {
            Ok(at) => return Some(std::mem::replace(&mut Arc::make_mut(entries)[at].1, value)),
            Err(at) => at,
        };
        if entries.len() < CHUNK {
            Arc::make_mut(entries).insert(at, (key, value));
            return None;
        }
        // Keys that only grow, as OIDs do, leave full chunks behind.
        if last && at == CHUNK {
            chunks.push(Arc::new(vec![(key, value)]));
            return None;
        }
        let entries = Arc::make_mut(entries);
        let mut upper = entries.split_off(CHUNK / 2);
        if at > entries.len() {
            at -= entries.len();
            upper.insert(at, (key, value));
        } else {
            entries.insert(at, (key, value));
        }
        chunks.insert(chunk + 1, Arc::new(upper));
        None
    }

    pub fn remove<Q: Ord + ?Sized>(&mut self, key: &Q) -> Option<V>
    where
        K: Borrow<Q>,
    {
        let (chunk, at) = self.find(key);
        let at = at.ok()?;
        let chunks = Arc::make_mut(&mut self.chunks);
        let entries = Arc::make_mut(&mut chunks[chunk]);
        let (_, value) = entries.remove(at);
        let left = entries.len();
        if left == 0 {
            chunks.remove(chunk);
        } else if chunks.get(chunk + 1).is_some_and(|next| left + next.len() <= CHUNK / 2) {
            let next = chunks.remove(chunk + 1);
            Arc::make_mut(&mut chunks[chunk]).extend(next.iter().cloned());
        }
        Some(value)
    }

    /// Keeps the entries `keep` accepts. Chunks that lose none stay shared.
    pub fn retain(&mut self, mut keep: impl FnMut(&K, &V) -> bool) {
        let gone: Vec<K> = self.iter().filter(|(k, v)| !keep(k, v)).map(|(k, _)| k.clone()).collect();
        for k in &gone {
            self.remove(k);
        }
    }

    /// Every value, to change: this copies all of a map that is shared.
    pub fn values_mut(&mut self) -> impl Iterator<Item = &mut V> {
        Arc::make_mut(&mut self.chunks).iter_mut().flat_map(|c| Arc::make_mut(c).iter_mut()).map(|(_, v)| v)
    }
}

impl<K: Ord + Clone, V: Clone> FromIterator<(K, V)> for Map<K, V> {
    fn from_iter<I: IntoIterator<Item = (K, V)>>(entries: I) -> Map<K, V> {
        let mut map = Map::default();
        for (k, v) in entries {
            map.insert(k, v);
        }
        map
    }
}

impl<K: Borrow<Q>, V, Q: Ord + ?Sized> Index<&Q> for Map<K, V> {
    type Output = V;

    fn index(&self, key: &Q) -> &V {
        self.get(key).expect("no entry for the key")
    }
}

/// A place in a map, for a walk that can pass over whole chunks.
struct Cursor<'a, K, V> {
    chunks: &'a [Arc<Chunk<K, V>>],
    at: usize,
}

impl<'a, K, V> Cursor<'a, K, V> {
    fn new(map: &'a Map<K, V>) -> Cursor<'a, K, V> {
        Cursor { chunks: &map.chunks, at: 0 }
    }

    fn peek(&self) -> Option<&'a (K, V)> {
        self.chunks.first()?.get(self.at)
    }

    fn advance(&mut self) {
        self.at += 1;
        if self.chunks.first().is_some_and(|c| self.at >= c.len()) {
            self.skip_chunk();
        }
    }

    fn skip_chunk(&mut self) {
        (self.chunks, self.at) = (self.chunks.get(1..).unwrap_or_default(), 0);
    }

    /// The chunk this is at the start of.
    fn whole(&self) -> Option<&'a Arc<Chunk<K, V>>> {
        self.chunks.first().filter(|_| self.at == 0)
    }
}

/// The entries of `map` that `other` does not have or has otherwise, in order. Chunks that both
/// have are not looked into.
pub(crate) fn unlike<'a, K: Ord, V>(
    map: &'a Map<K, V>,
    other: &'a Map<K, V>,
    same: impl Fn(&V, &V) -> bool + 'a,
) -> impl Iterator<Item = (&'a K, &'a V)> {
    let (mut ours, mut theirs) = (Cursor::new(map), Cursor::new(other));
    if Arc::ptr_eq(&map.chunks, &other.chunks) {
        ours.chunks = &[];
    }
    std::iter::from_fn(move || {
        loop {
            if let (Some(a), Some(b)) = (ours.whole(), theirs.whole())
                && Arc::ptr_eq(a, b)
            {
                ours.skip_chunk();
                theirs.skip_chunk();
                continue;
            }
            let (k, v) = ours.peek()?;
            match theirs.peek().map(|(o, other)| (o.cmp(k), other)) {
                Some((Ordering::Less, _)) => theirs.advance(),
                Some((Ordering::Equal, other)) => {
                    ours.advance();
                    theirs.advance();
                    if !same(v, other) {
                        return Some((k, v));
                    }
                }
                Some((Ordering::Greater, _)) | None => {
                    ours.advance();
                    return Some((k, v));
                }
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::collections::BTreeMap;

    /// A fixed sequence of numbers below `n` (xorshift).
    fn numbers(mut seed: u64) -> impl FnMut(u64) -> u64 {
        move |n| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % n
        }
    }

    fn check(map: &Map<u64, u64>, model: &BTreeMap<u64, u64>) {
        assert!(map.iter().eq(model.iter()));
        assert_eq!(map.len(), model.len());
        assert!(map.chunks.iter().all(|c| (1..=CHUNK).contains(&c.len())));
    }

    /// Random changes to a map and to copies of it do what they do to `BTreeMap`s, and the walk
    /// over two copies finds what a comparison of every entry finds.
    #[test]
    fn it_does_what_a_btreemap_does() {
        for seed in 1..=40 {
            let mut random = numbers(seed);
            let keys = 1 + random(600);
            let mut copies = vec![(Map::default(), BTreeMap::new())];
            for step in 0..1_500 {
                let i = random(copies.len() as u64) as usize;
                let k = random(keys);
                let (map, model) = &mut copies[i];
                match random(100) {
                    0..55 => assert_eq!(map.insert(k, step), model.insert(k, step)),
                    55..90 => assert_eq!(map.remove(&k), model.remove(&k)),
                    90..93 => assert_eq!(map.get_mut(&k).map(|v| *v += 1), model.get_mut(&k).map(|v| *v += 1)),
                    93 => {
                        map.retain(|k, v| (k + v) % 5 != 0);
                        model.retain(|k, v| (k + *v) % 5 != 0);
                    }
                    94 => {
                        map.values_mut().for_each(|v| *v += 1);
                        model.values_mut().for_each(|v| *v += 1);
                    }
                    _ => {
                        let copy = copies[i].clone();
                        if copies.len() < 4 {
                            copies.push(copy);
                        } else {
                            let to = random(4) as usize;
                            copies[to] = copy;
                        }
                    }
                }
                let (map, model) = &copies[i];
                assert_eq!((map.get(&k), map.contains_key(&k)), (model.get(&k), model.contains_key(&k)));
                assert!(map.starting_at(&k).eq(model.range(k..)));
            }
            for (map, model) in &copies {
                check(map, model);
                assert!(model.iter().map(|(k, v)| (*k, *v)).collect::<Map<_, _>>().iter().eq(map.iter()));
                for (other, other_model) in &copies {
                    let expected = model.iter().filter(|(k, v)| other_model.get(k) != Some(v));
                    assert!(unlike(map, other, |a, b| a == b).eq(expected));
                }
            }
        }
    }

    /// A change to a copy leaves the other chunks shared, and a comparison looks at no others.
    #[test]
    fn a_change_costs_a_chunk() {
        let map: Map<u32, u32> = (0..10_000).map(|i| (i, i)).collect();
        assert_eq!(map.chunks.len(), 10_000_usize.div_ceil(CHUNK), "keys in order fill the chunks");
        let mut copy = map.clone();
        assert!(copy.shares_all(&map));
        copy.insert(5_000, 0);
        copy.remove(&7_000);
        copy.insert(10_000, 1);
        copy.retain(|k, _| *k != 9_000);
        let shared = copy.chunks.iter().filter(|c| map.chunks.iter().any(|m| Arc::ptr_eq(m, c))).count();
        assert!(shared >= map.chunks.len() - 4, "{shared} of {} chunks", map.chunks.len());
        let compared = Cell::new(0);
        let same = |a: &u32, b: &u32| {
            compared.set(compared.get() + 1);
            a == b
        };
        assert_eq!(unlike(&map, &copy, same).map(|(k, _)| *k).collect::<Vec<_>>(), [5_000, 7_000, 9_000]);
        assert_eq!(unlike(&copy, &map, same).map(|(k, _)| *k).collect::<Vec<_>>(), [5_000, 10_000]);
        assert!(compared.get() <= 8 * CHUNK, "{} entries compared", compared.get());
    }
}
