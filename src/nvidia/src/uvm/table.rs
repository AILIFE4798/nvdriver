//! The tables of a `VaSpace`, allocated on first use: a file that never fills one does not pay for it.

use core::ops::{Deref, DerefMut};

use super::va_space::Backend;

/// `N` entries from [`Backend::table`], or none before [`Table::allocate`]; an empty table reads as one with no
/// entry in use.
#[derive(Debug)]
pub(super) struct Table<T: 'static, const N: usize>(&'static mut [T]);

impl<T: 'static, const N: usize> Table<T, N> {
    pub(super) const fn new() -> Self {
        Self(&mut [])
    }

    /// Allocates the `N` entries, each from `fill`, unless they already are. False when there is no memory; the
    /// table stays empty and a later call tries again.
    #[must_use]
    pub(super) fn allocate(&mut self, backend: &mut impl Backend, fill: impl Fn() -> T) -> bool {
        if self.0.is_empty() {
            let Some(entries) = backend.table(N, fill) else {
                return false;
            };
            self.0 = entries;
        }
        true
    }

    /// Gives the entries back, leaving the table empty.
    pub(super) fn free(&mut self, backend: &mut impl Backend) {
        let entries = core::mem::take(&mut self.0);
        if !entries.is_empty() {
            backend.free_table(entries);
        }
    }
}

impl<T, const N: usize> Deref for Table<T, N> {
    type Target = [T];

    fn deref(&self) -> &[T] {
        self.0
    }
}

impl<T, const N: usize> DerefMut for Table<T, N> {
    fn deref_mut(&mut self) -> &mut [T] {
        self.0
    }
}
