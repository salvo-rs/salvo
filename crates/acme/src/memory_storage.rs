//! Process-local storage used when persistence was not requested.

use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, Mutex};

use certon::error::StorageError;
use certon::storage::{KeyInfo, LockToken, Storage};
use jiff::Timestamp;
use salvo_core::async_trait;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

#[derive(Default)]
pub(crate) struct MemoryStorage {
    values: Mutex<HashMap<String, (Vec<u8>, KeyInfo)>>,
    locks: Mutex<LockTable>,
    held: Mutex<HashMap<String, (LockToken, OwnedSemaphorePermit)>>,
}

#[derive(Default)]
struct LockTable {
    entries: HashMap<String, Arc<Semaphore>>,
    cleanup_at: usize,
}

impl LockTable {
    fn semaphore(&mut self, name: &str) -> Arc<Semaphore> {
        if let Some(existing) = self.entries.get(name) {
            return existing.clone();
        }

        // The table mutex serializes lookups with reclamation. Both pending
        // acquisitions and owned permits keep a strong reference to the lock.
        if self.entries.len() >= self.cleanup_at.max(64) {
            self.entries
                .retain(|_, semaphore| Arc::strong_count(semaphore) > 1);
            // Space scans by growth in the live set, as in the TUS memory locker.
            self.cleanup_at = self.entries.len().saturating_mul(2).max(64);
            if self.entries.capacity() > self.cleanup_at.saturating_mul(2) {
                self.entries.shrink_to(self.cleanup_at);
            }
        }
        let semaphore = Arc::new(Semaphore::new(1));
        self.entries.insert(name.to_owned(), semaphore.clone());
        semaphore
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn is_child(key: &str, parent: &str) -> bool {
    parent.is_empty()
        || key
            .strip_prefix(parent)
            .is_some_and(|tail| tail.starts_with('/'))
}

#[async_trait]
impl Storage for MemoryStorage {
    async fn store(&self, key: &str, value: &[u8]) -> certon::Result<()> {
        lock(&self.values).insert(
            key.into(),
            (
                value.to_vec(),
                KeyInfo {
                    key: key.into(),
                    modified: Timestamp::now(),
                    size: value.len() as u64,
                    is_terminal: true,
                },
            ),
        );
        Ok(())
    }

    async fn load(&self, key: &str) -> certon::Result<Vec<u8>> {
        lock(&self.values)
            .get(key)
            .map(|(value, _)| value.clone())
            .ok_or_else(|| StorageError::NotFound(key.into()).into())
    }

    async fn delete(&self, key: &str) -> certon::Result<()> {
        lock(&self.values).retain(|name, _| name != key && !is_child(name, key));
        Ok(())
    }

    async fn exists(&self, key: &str) -> certon::Result<bool> {
        Ok(lock(&self.values)
            .keys()
            .any(|name| name == key || is_child(name, key)))
    }

    async fn list(&self, path: &str, recursive: bool) -> certon::Result<Vec<String>> {
        let mut names = BTreeSet::new();
        for key in lock(&self.values).keys().filter(|key| is_child(key, path)) {
            let tail = if path.is_empty() {
                key.as_str()
            } else {
                &key[path.len() + 1..]
            };
            let mut prefix = path.to_owned();
            for component in tail.split('/') {
                if prefix.is_empty() {
                    prefix.push_str(component);
                } else {
                    prefix.push('/');
                    prefix.push_str(component);
                }
                names.insert(prefix.clone());
                if !recursive {
                    break;
                }
            }
        }
        Ok(names.into_iter().collect())
    }

    async fn stat(&self, key: &str) -> certon::Result<KeyInfo> {
        let values = lock(&self.values);
        if let Some((_, info)) = values.get(key) {
            return Ok(info.clone());
        }
        if values.keys().any(|name| is_child(name, key)) {
            return Ok(KeyInfo {
                key: key.into(),
                modified: Timestamp::now(),
                size: 0,
                is_terminal: false,
            });
        }
        Err(StorageError::NotFound(key.into()).into())
    }

    async fn lock(&self, name: &str) -> certon::Result<LockToken> {
        let semaphore = lock(&self.locks).semaphore(name);
        let permit = semaphore
            .acquire_owned()
            .await
            .map_err(|error| certon::Error::Other(error.to_string()))?;
        let token = LockToken::new();
        lock(&self.held).insert(name.into(), (token.clone(), permit));
        Ok(token)
    }

    async fn unlock(&self, name: &str, token: &LockToken) -> certon::Result<()> {
        let mut held = lock(&self.held);
        if held.get(name).is_some_and(|(owner, _)| owner == token) {
            held.remove(name);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn records_are_atomic_and_prefix_operations_are_component_aware() {
        let storage = MemoryStorage::default();
        storage.store("certs/a/key", b"secret").await.unwrap();
        storage.store("certs/ab/key", b"other").await.unwrap();
        assert_eq!(storage.load("certs/a/key").await.unwrap(), b"secret");
        assert_eq!(
            storage.list("certs", false).await.unwrap(),
            ["certs/a", "certs/ab"]
        );
        assert_eq!(
            storage.list("certs", true).await.unwrap(),
            ["certs/a", "certs/a/key", "certs/ab", "certs/ab/key"]
        );
        assert!(!storage.stat("certs/a").await.unwrap().is_terminal);
        storage.delete("certs/a").await.unwrap();
        assert!(!storage.exists("certs/a").await.unwrap());
        assert!(storage.exists("certs/ab/key").await.unwrap());
    }

    async fn churn(storage: &MemoryStorage) {
        for i in 0..512 {
            let name = format!("temporary-{i}");
            let token = storage.lock(&name).await.unwrap();
            storage.unlock(&name, &token).await.unwrap();
        }
    }

    #[tokio::test]
    async fn idle_locks_are_reclaimed_after_waiter_cancellation() {
        let storage = MemoryStorage::default();
        let first = storage.lock("one").await.unwrap();
        {
            let mut waiter = storage.lock("one");
            tokio::select! {
                biased;
                _ = &mut waiter => panic!("lock was already held"),
                () = std::future::ready(()) => {}
            }
            storage.unlock("one", &first).await.unwrap();
            // Cancel the queued acquisition after it has been woken.
        }
        churn(&storage).await;
        let locks = lock(&storage.locks);
        assert!(!locks.entries.contains_key("one"));
        assert!(locks.entries.len() <= 64);
    }

    #[tokio::test]
    async fn cleanup_preserves_held_and_queued_locks() {
        let storage = MemoryStorage::default();
        let first = storage.lock("one").await.unwrap();
        churn(&storage).await;
        let mut waiter = storage.lock("one");
        tokio::select! {
            biased;
            _ = &mut waiter => panic!("lost the held lock"),
            () = std::future::ready(()) => {}
        }
        storage.unlock("one", &first).await.unwrap();
        churn(&storage).await;
        let second = waiter.await.unwrap();
        storage.unlock("one", &first).await.unwrap();
        assert!(
            storage
                .try_lock("one", std::time::Duration::ZERO)
                .await
                .unwrap()
                .is_none()
        );
        storage.unlock("one", &second).await.unwrap();
    }

    #[tokio::test]
    async fn lock_waiters_do_not_enter_until_unlock() {
        let storage = MemoryStorage::default();
        let first = storage.lock("one").await.unwrap();
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(5), storage.lock("one"))
                .await
                .is_err()
        );
        storage.unlock("one", &first).await.unwrap();
        let second = storage.lock("one").await.unwrap();
        storage.unlock("one", &first).await.unwrap();
        assert!(
            storage
                .try_lock("one", std::time::Duration::ZERO)
                .await
                .unwrap()
                .is_none()
        );
        storage.unlock("one", &second).await.unwrap();
        let third = storage
            .try_lock("one", std::time::Duration::ZERO)
            .await
            .unwrap()
            .unwrap();
        storage.unlock("one", &third).await.unwrap();
    }
}
