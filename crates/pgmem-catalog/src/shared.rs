//! A part of a [`crate::Catalog`] that copies of the catalog share until one of them changes it:
//! what is not a [`crate::map::Map`], which shares its entries too.
//!
//! Every statement copies the catalog, a DDL statement several times, and changes few of its
//! parts or none. A copy costs a reference count for each part; the first change to a part that
//! is shared copies that part (its definitions are behind `Arc`s of their own).

use std::ops::{Deref, DerefMut};
use std::sync::Arc;

#[derive(Debug, Default)]
pub(crate) struct Shared<T>(Arc<T>);

impl<T> Clone for Shared<T> {
    fn clone(&self) -> Shared<T> {
        Shared(Arc::clone(&self.0))
    }
}

impl<T> Shared<T> {
    /// Whether `other` is a copy of this one that nothing changed since.
    pub(crate) fn shares_all(&self, other: &Shared<T>) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl<T> From<T> for Shared<T> {
    fn from(part: T) -> Shared<T> {
        Shared(Arc::new(part))
    }
}

impl<T> Deref for Shared<T> {
    type Target = T;

    fn deref(&self) -> &T {
        &self.0
    }
}

impl<T: Clone> DerefMut for Shared<T> {
    fn deref_mut(&mut self) -> &mut T {
        Arc::make_mut(&mut self.0)
    }
}

impl<T: PartialEq> PartialEq for Shared<T> {
    fn eq(&self, other: &Shared<T>) -> bool {
        Arc::ptr_eq(&self.0, &other.0) || self.0 == other.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copies_share_a_part_until_one_changes_it() {
        let a = Shared::from(vec![1, 2]);
        let mut b = a.clone();
        assert!(std::ptr::eq(&*a, &*b));
        b.push(3);
        assert_eq!((a.as_slice(), b.as_slice()), (&[1, 2][..], &[1, 2, 3][..]));
        assert_ne!(a, b);
        assert_eq!(a, Shared::from(vec![1, 2]));
    }
}
