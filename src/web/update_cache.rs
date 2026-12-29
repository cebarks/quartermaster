use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::Mutex;

use crate::db::mods::InstalledMod;
use crate::forge::{client::ForgeClient, models::UpdatesResponseData};

// The provider takes version labels, but a cache hit must belong to the same
// installed cohort, even if a replacement installation has the same labels.
#[derive(PartialEq, Eq)]
pub(crate) struct UpdateQuery {
    mods: Vec<(i64, String)>,
    installed: Vec<(i64, Option<i64>)>,
    spt_version: String,
}

impl UpdateQuery {
    pub(crate) fn new<'a>(
        installed: impl IntoIterator<Item = &'a InstalledMod>,
        spt_version: &str,
    ) -> Self {
        let (mods, installed) = installed
            .into_iter()
            .filter_map(|m| {
                Some((
                    (m.forge_mod_id?, m.version.clone()),
                    (m.id, m.forge_version_id),
                ))
            })
            .unzip();
        Self {
            mods,
            installed,
            spt_version: spt_version.into(),
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.mods.is_empty()
    }

    pub(crate) async fn fetch(&self, forge: &ForgeClient) -> anyhow::Result<UpdatesResponseData> {
        forge.check_updates(&self.mods, &self.spt_version).await
    }
}

struct CachedUpdates {
    fetched: Instant,
    query: UpdateQuery,
    data: UpdatesResponseData,
}

#[derive(Clone)]
pub struct UpdateCache {
    inner: Arc<Mutex<Option<CachedUpdates>>>,
    ttl: Duration,
}

impl UpdateCache {
    pub fn new(ttl_secs: u64) -> Self {
        Self {
            inner: Arc::new(Mutex::new(None)),
            ttl: Duration::from_secs(ttl_secs),
        }
    }

    pub(crate) fn get(&self, query: &UpdateQuery) -> Option<UpdatesResponseData> {
        self.inner
            .lock()
            .as_ref()
            .filter(|entry| &entry.query == query && entry.fetched.elapsed() < self.ttl)
            .map(|entry| entry.data.clone())
    }

    pub(crate) fn set(&self, query: UpdateQuery, data: UpdatesResponseData) {
        *self.inner.lock() = Some(CachedUpdates {
            fetched: Instant::now(),
            query,
            data,
        });
    }

    pub fn invalidate(&self) {
        let mut guard = self.inner.lock();
        *guard = None;
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::forge::models::UpdatesResponseData;

    fn empty_response() -> UpdatesResponseData {
        UpdatesResponseData {
            spt_version: "4.0.0".to_string(),
            updates: vec![],
            blocked_updates: vec![],
            up_to_date: vec![],
            incompatible_with_spt: vec![],
        }
    }

    fn query(version_id: i64) -> UpdateQuery {
        UpdateQuery {
            mods: vec![(42, "1.0".into())],
            installed: vec![(1, Some(version_id))],
            spt_version: "4.0.0".into(),
        }
    }

    #[test]
    fn cache_miss_when_empty() {
        let cache = UpdateCache::new(300);
        assert!(cache.get(&query(1)).is_none());
    }

    #[test]
    fn cache_hit_after_set() {
        let cache = UpdateCache::new(300);
        cache.set(query(1), empty_response());
        let result = cache.get(&query(1));
        assert!(result.is_some());
        assert_eq!(result.unwrap().spt_version, "4.0.0");
    }

    #[test]
    fn cache_miss_for_a_different_installed_version_id_with_the_same_label() {
        let cache = UpdateCache::new(300);
        cache.set(query(1), empty_response());
        assert!(cache.get(&query(2)).is_none());
    }

    #[test]
    fn cache_miss_after_invalidate() {
        let cache = UpdateCache::new(300);
        cache.set(query(1), empty_response());
        cache.invalidate();
        assert!(cache.get(&query(1)).is_none());
    }
}
