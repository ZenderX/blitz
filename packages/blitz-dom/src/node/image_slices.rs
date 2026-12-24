//! Images made for paint: the parts `border-image` cuts out of its source, and the
//! patterns that stand for too many background tiles. They are kept across paints, so
//! that a renderer uploads each once, under one budget for the whole document, and are
//! keyed by what they show, so that every element showing the same shares one.

use std::any::Any;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};

use linebender_resource_handle::Blob;

/// Bytes of pixels a document keeps; the least recently used go first. Twice what one
/// paint makes, so that new images do not push out those the last frame showed.
const BUDGET: usize = 128 << 20;
/// Keys an element remembers before it forgets those already evicted
const REMEMBERED: usize = 64;

/// What a part is made from
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum SliceSource {
    /// A decoded image, by its blob's id
    Image(u64),
    /// A parsed SVG tree, by its address, which the cache keeps alive
    Tree(usize),
    /// A gradient, by a hash of its stops and geometry
    Gradient(u64),
}

/// Everything which decides a part's pixels
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct SliceKey {
    pub source: SliceSource,
    /// The geometry, as the bits of its numbers
    pub part: [u64; 6],
    pub size: [u32; 2],
}

struct Entry {
    data: Blob<u8>,
    used: u64,
    /// The elements which showed it
    owners: BTreeSet<u64>,
    /// Holds the source which the key names by address
    _source: Option<Arc<dyn Any + Send + Sync>>,
}

#[derive(Default)]
struct Entries {
    by_key: BTreeMap<SliceKey, Entry>,
    /// The keys, the least recently used first
    by_use: BTreeMap<u64, SliceKey>,
    bytes: usize,
    clock: u64,
}

impl Entries {
    fn remove(&mut self, key: SliceKey) {
        if let Some(entry) = self.by_key.remove(&key) {
            self.by_use.remove(&entry.used);
            self.bytes -= entry.data.len();
        }
    }

    fn get(&mut self, key: SliceKey, owner: u64) -> Option<Blob<u8>> {
        let entry = self.by_key.get_mut(&key)?;
        self.clock += 1;
        self.by_use.remove(&entry.used);
        entry.used = self.clock;
        self.by_use.insert(entry.used, key);
        entry.owners.insert(owner);
        Some(entry.data.clone())
    }

    fn insert(
        &mut self,
        key: SliceKey,
        owner: u64,
        data: &Blob<u8>,
        source: Option<Arc<dyn Any + Send + Sync>>,
    ) {
        self.remove(key);
        if data.len() > BUDGET {
            return;
        }
        while self.bytes + data.len() > BUDGET {
            let Some((_, &oldest)) = self.by_use.first_key_value() else {
                break;
            };
            self.remove(oldest);
        }
        self.clock += 1;
        self.bytes += data.len();
        self.by_use.insert(self.clock, key);
        self.by_key.insert(
            key,
            Entry {
                data: data.clone(),
                used: self.clock,
                owners: BTreeSet::from([owner]),
                _source: source,
            },
        );
    }
}

/// The parts of every element of one document
#[derive(Default)]
pub struct SliceCache(Mutex<Entries>);

impl SliceCache {
    /// Bytes of pixels held
    pub fn bytes(&self) -> usize {
        self.entries().bytes
    }

    fn entries(&self) -> MutexGuard<'_, Entries> {
        // Nothing under the lock can panic between two updates which belong together
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

struct Owner {
    cache: Arc<SliceCache>,
    id: u64,
    keys: Mutex<BTreeSet<SliceKey>>,
}

/// One element's use of its document's [`SliceCache`]. A part is freed with the last
/// element which showed it.
#[derive(Default)]
pub struct ImageSlices(OnceLock<Owner>);

impl ImageSlices {
    /// The pixels `key` names, made by `make` unless `cache` holds them. `source` is
    /// kept with them when the key names it by address.
    pub fn get_or_insert_with(
        &self,
        cache: &Arc<SliceCache>,
        key: SliceKey,
        source: Option<Arc<dyn Any + Send + Sync>>,
        make: impl FnOnce() -> Option<Blob<u8>>,
    ) -> Option<Blob<u8>> {
        static OWNERS: AtomicU64 = AtomicU64::new(0);
        let owner = self.0.get_or_init(|| Owner {
            cache: Arc::clone(cache),
            id: OWNERS.fetch_add(1, Ordering::Relaxed),
            keys: Mutex::default(),
        });
        let held = owner.cache.entries().get(key, owner.id);
        let data = match held {
            Some(data) => data,
            None => {
                let data = make()?;
                owner.cache.entries().insert(key, owner.id, &data, source);
                data
            }
        };
        let mut keys = owner.keys.lock().unwrap_or_else(PoisonError::into_inner);
        if keys.insert(key) && keys.len() > REMEMBERED {
            let entries = owner.cache.entries();
            keys.retain(|key| entries.by_key.contains_key(key));
        }
        Some(data)
    }

    /// Give up every part, as the images they were made from may have gone
    pub(crate) fn clear(&mut self) {
        let Some(owner) = self.0.get_mut() else {
            return;
        };
        let keys = std::mem::take(owner.keys.get_mut().unwrap_or_else(PoisonError::into_inner));
        let mut entries = owner.cache.entries();
        for key in keys {
            let Some(entry) = entries.by_key.get_mut(&key) else {
                continue;
            };
            entry.owners.remove(&owner.id);
            if entry.owners.is_empty() {
                entries.remove(key);
            }
        }
    }
}

impl Drop for ImageSlices {
    fn drop(&mut self) {
        self.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MB: usize = 1 << 20;

    fn key(n: u64) -> SliceKey {
        SliceKey {
            source: SliceSource::Image(n),
            part: [0; 6],
            size: [1, 1],
        }
    }

    /// Asks for part `n` and says whether it had to be made
    fn ask(slices: &ImageSlices, cache: &Arc<SliceCache>, n: u64, len: usize) -> bool {
        let mut made = false;
        slices.get_or_insert_with(cache, key(n), None, || {
            made = true;
            Some(Blob::new(Arc::new(vec![0_u8; len])))
        });
        made
    }

    #[test]
    fn the_least_recently_used_part_goes_first() {
        let cache = Arc::new(SliceCache::default());
        let (a, b) = (ImageSlices::default(), ImageSlices::default());
        assert!(ask(&a, &cache, 0, 48 * MB));
        assert!(ask(&b, &cache, 1, 48 * MB));
        assert!(!ask(&a, &cache, 0, 48 * MB));
        assert!(ask(&b, &cache, 2, 48 * MB));
        assert_eq!(cache.bytes(), 96 * MB);
        assert!(!ask(&a, &cache, 0, 48 * MB), "the part used last stays");
        assert!(ask(&b, &cache, 1, 48 * MB), "the oldest went");
    }

    #[test]
    fn a_part_over_the_budget_is_made_and_not_held() {
        let cache = Arc::new(SliceCache::default());
        let slices = ImageSlices::default();
        assert!(ask(&slices, &cache, 0, BUDGET + 1));
        assert_eq!(cache.bytes(), 0);
    }

    // A thousand boxes showing one image must not hold it a thousand times
    #[test]
    fn elements_share_a_part_and_the_last_one_frees_it() {
        let cache = Arc::new(SliceCache::default());
        let (mut a, b) = (ImageSlices::default(), ImageSlices::default());
        assert!(ask(&a, &cache, 0, MB));
        assert!(!ask(&b, &cache, 0, MB));
        ask(&a, &cache, 1, MB);
        a.clear();
        assert_eq!(cache.bytes(), MB);
        drop(b);
        assert_eq!(cache.bytes(), 0);
    }
}
