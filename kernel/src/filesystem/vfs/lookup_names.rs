use alloc::{sync::Arc, vec::Vec};
use hashbrown::HashMap;

use crate::libs::mutex::Mutex;

/// Coordinates concurrent lookups of the same byte name in one directory.
/// The caller retains its own namespace and mutation protection.
#[derive(Debug)]
pub(crate) struct LookupNames(Mutex<ActiveNames>);

#[derive(Debug, Default)]
struct ActiveNames {
    entries: HashMap<Vec<u8>, Arc<Mutex<()>>>,
    spare: Option<(Vec<u8>, Arc<Mutex<()>>)>,
}

impl Default for LookupNames {
    fn default() -> Self {
        Self(Mutex::new(ActiveNames::default()))
    }
}

impl LookupNames {
    pub(crate) fn with<T>(&self, name: &[u8], lookup: impl FnOnce() -> T) -> T {
        let lock = {
            let mut active = self.0.lock();
            match active.entries.get(name) {
                Some(lock) => lock.clone(),
                None => {
                    let (mut key, lock) = active
                        .spare
                        .take()
                        .unwrap_or_else(|| (Vec::new(), Arc::new(Mutex::new(()))));
                    key.extend_from_slice(name);
                    active.entries.insert(key, lock.clone());
                    lock
                }
            }
        };
        let result = {
            let _guard = lock.lock();
            lookup()
        };
        let mut active = self.0.lock();
        // No other participant can register or release its reference between
        // the last-user check and recycling this name's slot.
        if Arc::strong_count(&lock) == 2 {
            let (mut key, spare) = active
                .entries
                .remove_entry(name)
                .expect("registered lookup");
            key.clear();
            active.spare = Some((key, spare));
        }
        drop(lock);
        result
    }
}
