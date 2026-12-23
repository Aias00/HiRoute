//! Only admitted reviews occupy the registry. A waiter never owns the
//! review future, its permit, or a copy of another caller's bearer.
use super::CacheKey;
use std::{
    collections::{BTreeMap, btree_map::Entry},
    sync::Mutex,
};
use tokio::sync::watch;
use tonic::Status;

#[derive(Default)]
pub(super) struct Flights(Mutex<BTreeMap<CacheKey, watch::Sender<Option<Status>>>>);

pub(super) struct Leader<'a> {
    flights: &'a Flights,
    key: CacheKey,
    failure: Option<Status>,
}

pub(super) struct Waiter(watch::Receiver<Option<Status>>);

impl Flights {
    pub(super) fn subscribe(&self, key: CacheKey) -> Option<Waiter> {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&key)
            .map(|tx| Waiter(tx.subscribe()))
    }

    pub(super) fn start(&self, key: CacheKey) -> Result<Leader<'_>, Waiter> {
        let mut entries = self.0.lock().unwrap_or_else(|e| e.into_inner());
        match entries.entry(key) {
            Entry::Occupied(entry) => Err(Waiter(entry.get().subscribe())),
            Entry::Vacant(entry) => {
                entry.insert(watch::channel(None).0);
                Ok(Leader {
                    flights: self,
                    key,
                    failure: None,
                })
            }
        }
    }
}

impl Leader<'_> {
    pub(super) fn reject(mut self, error: &Status) {
        self.failure = Some(error.clone());
    }
}

impl Drop for Leader<'_> {
    fn drop(&mut self) {
        // Remove before waking anyone. Only callers already waiting see a
        // rejection. No negative entry survives for the next RPC.
        let sender = self
            .flights
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.key);
        if let (Some(sender), Some(error)) = (sender, self.failure.take()) {
            let _ = sender.send(Some(error));
        }
    }
}

impl Waiter {
    pub(super) async fn wait(mut self) -> Result<(), Status> {
        // Success and cancellation both close the channel. Recheck the
        // positive cache (including TTL) or compete to replace a lost leader.
        if self.0.changed().await.is_ok()
            && let Some(error) = self.0.borrow().as_ref()
        {
            return Err(error.clone());
        }
        Ok(())
    }
}
