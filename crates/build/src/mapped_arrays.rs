//! Big arrays, each in memory mapped for it alone.

use bytemuck::Pod;
use std::ops::{Deref, DerefMut};
use std::ptr::NonNull;

/// An array that gives its memory straight back to the system when it's
/// dropped or shrunk. macOS's allocator can take seconds to reclaim what's
/// freed, and a build lets go of gigabytes from one step to the next: freed
/// that way, they'd still be held while the next step takes its own.
///
/// Pages are only taken as they're written, so `zeroed` costs nothing until
/// it's used.
pub struct Big<T: Pod> {
    ptr: NonNull<T>,
    len: usize,
    /// Bytes mapped, whole pages; 0 when nothing is.
    mapped: usize,
}

// It owns plain data, as a Vec does.
unsafe impl<T: Pod> Send for Big<T> {}
unsafe impl<T: Pod> Sync for Big<T> {}

fn page() -> usize {
    // SAFETY: sysconf only reads a setting.
    unsafe { libc::sysconf(libc::_SC_PAGESIZE) as usize }
}

fn whole_pages(bytes: usize) -> usize {
    bytes.div_ceil(page()) * page()
}

impl<T: Pod> Big<T> {
    /// Room for `cap` items, none there yet.
    pub fn with_capacity(cap: usize) -> Big<T> {
        let bytes = whole_pages(cap.checked_mul(size_of::<T>()).expect("an array too big to map"));
        if bytes == 0 {
            return Big {
                ptr: NonNull::dangling(),
                len: 0,
                mapped: 0,
            };
        }
        // SAFETY: a fresh private, anonymous mapping, owned by this Big alone
        // and unmapped when it's dropped. Its pages read as zeros, which is a
        // valid T (Pod).
        let p = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                bytes,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANON,
                -1,
                0,
            )
        };
        if p == libc::MAP_FAILED {
            panic!("out of memory: {bytes} bytes for an array");
        }
        Big {
            ptr: NonNull::new(p as *mut T).expect("mmap gave a null pointer"),
            len: 0,
            mapped: bytes,
        }
    }

    /// `len` zeros.
    pub fn zeroed(len: usize) -> Big<T> {
        let mut b = Big::with_capacity(len);
        b.len = len;
        b
    }

    /// `len` copies of `v`.
    pub fn filled(len: usize, v: T) -> Big<T> {
        let mut b = Big::zeroed(len);
        b.fill(v);
        b
    }

    pub fn copy_of(items: &[T]) -> Big<T> {
        let mut b = Big::with_capacity(items.len());
        b.extend_from_slice(items);
        b
    }

    pub fn capacity(&self) -> usize {
        self.mapped / size_of::<T>()
    }

    pub fn extend_from_slice(&mut self, items: &[T]) {
        if self.len + items.len() > self.capacity() {
            // Twice the room, in a new mapping; the old one goes back at once.
            let mut b = Big::with_capacity((self.len + items.len()).max(self.capacity() * 2));
            b.extend_from_slice(self);
            *self = b;
        }
        // SAFETY: there's room for them past `len`, and they're plain data.
        unsafe { std::ptr::copy_nonoverlapping(items.as_ptr(), self.ptr.as_ptr().add(self.len), items.len()) };
        self.len += items.len();
    }

    pub fn push(&mut self, v: T) {
        self.extend_from_slice(&[v]);
    }

    /// Keeps the first `len` items and gives back the pages past them.
    pub fn truncate(&mut self, len: usize) {
        self.len = self.len.min(len);
        let keep = whole_pages(self.len * size_of::<T>());
        if keep < self.mapped {
            // SAFETY: whole pages at the end of this Big's own mapping, past
            // every item it still holds.
            unsafe { libc::munmap((self.ptr.as_ptr() as *mut u8).add(keep) as *mut libc::c_void, self.mapped - keep) };
            self.mapped = keep;
            if keep == 0 {
                self.ptr = NonNull::dangling();
            }
        }
    }
}

impl<T: Pod> Drop for Big<T> {
    fn drop(&mut self) {
        if self.mapped > 0 {
            // SAFETY: this Big's own mapping, not used again.
            unsafe { libc::munmap(self.ptr.as_ptr() as *mut libc::c_void, self.mapped) };
        }
    }
}

impl<T: Pod> Deref for Big<T> {
    type Target = [T];
    fn deref(&self) -> &[T] {
        // SAFETY: the first `len` items are in the mapping and set.
        unsafe { std::slice::from_raw_parts(self.ptr.as_ptr(), self.len) }
    }
}

impl<T: Pod> DerefMut for Big<T> {
    fn deref_mut(&mut self) -> &mut [T] {
        // SAFETY: as for deref, and the Big is borrowed mutably.
        unsafe { std::slice::from_raw_parts_mut(self.ptr.as_ptr(), self.len) }
    }
}

impl<'a, T: Pod> IntoIterator for &'a Big<T> {
    type Item = &'a T;
    type IntoIter = std::slice::Iter<'a, T>;
    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

#[cfg(test)]
mod tests {
    use super::Big;

    #[test]
    fn grows_and_shrinks_like_a_vec() {
        let mut b: Big<u32> = Big::with_capacity(3);
        for i in 0..100_000 {
            b.push(i);
        }
        assert_eq!(b.len(), 100_000);
        assert!(b.iter().enumerate().all(|(i, &v)| v == i as u32));
        b.truncate(10);
        assert_eq!(&b[..], &[0, 1, 2, 3, 4, 5, 6, 7, 8, 9]);
        b.truncate(0);
        assert!(b.is_empty());
        b.extend_from_slice(&[7, 8]);
        assert_eq!(&b[..], &[7, 8]);
        assert_eq!(&Big::filled(3, 5u16)[..], &[5, 5, 5]);
        assert!(Big::<i64>::zeroed(1 << 20).iter().all(|&v| v == 0));
        assert!(Big::<u8>::zeroed(0).is_empty());
    }
}
