// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! What the program that holds the store does before each of its writes
//! ([`PageStore::before_each_write`](crate::PageStore::before_each_write)): every thread that writes shares it.

use std::fmt;
use std::sync::{Arc, OnceLock};

type Observer = Box<dyn Fn() + Send + Sync>;

/// Empty until the program gives something to do. Clones share it.
#[derive(Clone, Default)]
pub(crate) struct WriteObserver(Arc<OnceLock<Observer>>);

impl WriteObserver {
    /// Takes `observer` for good; whether there was none before.
    pub(crate) fn take(&self, observer: impl Fn() + Send + Sync + 'static) -> bool {
        self.0.set(Box::new(observer)).is_ok()
    }

    /// Called before each write.
    pub(crate) fn note_write(&self) {
        if let Some(observer) = self.0.get() {
            observer();
        }
    }
}

impl fmt::Debug for WriteObserver {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let is_given = self.0.get().is_some();
        formatter
            .debug_tuple("WriteObserver")
            .field(&is_given)
            .finish()
    }
}
