//! Big arrays, each in memory mapped for it alone.

use bytemuck::Pod;
use std::ops::{Deref, DerefMut};
use std::ptr::NonNull;
use std::sync::OnceLock;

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

// SAFETY: `Big<T>` uniquely owns its anonymous mapping of `T` values, mirroring
// `Vec<T>`'s `Send`/`Sync` semantics.
unsafe impl<T: Pod + Send> Send for Big<T> {}
// SAFETY: Shared references to `Big<T>` only expose `&[T]`, which is `Sync`
// whenever `T: Sync`.
unsafe impl<T: Pod + Sync> Sync for Big<T> {}

fn page() -> usize {
    static PAGE: OnceLock<usize> = OnceLock::new();
    *PAGE.get_or_init(|| {
        // SAFETY: `sysconf(_SC_PAGESIZE)` reads a process-constant OS parameter.
        let p = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
        assert!(p > 0, "sysconf(_SC_PAGESIZE) returned non-positive {p}");
        p as usize
    })
}

fn whole_pages(bytes: usize) -> usize {
    let p = page();
    bytes.checked_add(p - 1).map(|n| (n / p) * p).expect("array mapping size overflows usize")
}

impl<T: Pod> Big<T> {
    const CHECK_LAYOUT: () = {
        assert!(size_of::<T>() > 0, "Big<T> does not support zero-sized types");
        assert!(align_of::<T>() <= 4096, "Big<T> requires align_of::<T>() <= 4096");
    };

    /// Room for `cap` items, none there yet.
    pub fn with_capacity(cap: usize) -> Big<T> {
        let () = Self::CHECK_LAYOUT;
        let p = page();
        assert!(align_of::<T>() <= p, "Big<T> alignment {} exceeds page size {p}", align_of::<T>());
        let bytes = whole_pages(cap.checked_mul(size_of::<T>()).expect("an array too big to map"));
        if bytes == 0 {
            return Big {
                ptr: NonNull::dangling(),
                len: 0,
                mapped: 0,
            };
        }
        // SAFETY: a fresh private, anonymous mapping, owned by this Big alone
        // and unmapped when it's dropped. `mmap` returns page-aligned memory,
        // which satisfies `align_of::<T>() <= page()`, and zero-filled pages
        // are valid bit patterns for any `T: Pod`.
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
        let () = Self::CHECK_LAYOUT;
        self.mapped / size_of::<T>()
    }

    pub fn extend_from_slice(&mut self, items: &[T]) {
        let needed = self.len.checked_add(items.len()).expect("Big length overflows usize");
        if needed > self.capacity() {
            // Twice the room, in a new mapping; the old one goes back at once.
            let doubled = self.capacity().saturating_mul(2);
            let mut b = Big::with_capacity(needed.max(doubled));
            b.extend_from_slice(self);
            *self = b;
        }
        // SAFETY: `self.len + items.len() <= self.capacity()`, `self.ptr` points
        // into an exclusively owned mapping of `self.mapped` bytes, `items` is a
        // separate non-overlapping slice, and `T: Pod` is `Copy`.
        unsafe { std::ptr::copy_nonoverlapping(items.as_ptr(), self.ptr.as_ptr().add(self.len), items.len()) };
        self.len = needed;
    }

    pub fn push(&mut self, v: T) {
        self.extend_from_slice(&[v]);
    }

    /// Keeps the first `len` items and gives back the pages past them.
    pub fn truncate(&mut self, len: usize) {
        self.len = self.len.min(len);
        let keep = whole_pages(self.len.checked_mul(size_of::<T>()).expect("Big byte length overflows usize"));
        if keep < self.mapped {
            // SAFETY: `keep` and `self.mapped` are page-aligned offsets within
            // this `Big`'s own mapping, strictly past every live item `0..self.len`.
            let rc = unsafe { libc::munmap((self.ptr.as_ptr() as *mut u8).add(keep) as *mut libc::c_void, self.mapped - keep) };
            if rc == 0 {
                self.mapped = keep;
                if keep == 0 {
                    self.ptr = NonNull::dangling();
                }
            } else {
                // Keep `self.mapped` accurate so `Drop` still releases the tail.
                debug_assert_eq!(rc, 0, "munmap failed in Big::truncate: {}", std::io::Error::last_os_error());
            }
        }
    }
}

impl<T: Pod> Drop for Big<T> {
    fn drop(&mut self) {
        if self.mapped > 0 {
            // SAFETY: this `Big`'s own mapping of `self.mapped` bytes, never used again.
            let rc = unsafe { libc::munmap(self.ptr.as_ptr() as *mut libc::c_void, self.mapped) };
            debug_assert_eq!(rc, 0, "munmap failed in Big::drop: {}", std::io::Error::last_os_error());
        }
    }
}

impl<T: Pod> Deref for Big<T> {
    type Target = [T];
    fn deref(&self) -> &[T] {
        // SAFETY: `0..self.len` are initialized `Pod` values within `self.mapped`
        // bytes of `self.ptr` (or `self.len == 0` with a dangling aligned pointer).
        unsafe { std::slice::from_raw_parts(self.ptr.as_ptr(), self.len) }
    }
}

impl<T: Pod> DerefMut for Big<T> {
    fn deref_mut(&mut self) -> &mut [T] {
        // SAFETY: as for `deref`, and `&mut self` guarantees exclusive access.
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

    #[test]
    fn send_sync_alignment_and_page_tail_unmap() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<Big<u64>>();
        assert_send_sync::<Big<[u64; 4]>>();
        let mut b: Big<[u64; 4]> = Big::zeroed(1024);
        assert_eq!(b.as_ptr().align_offset(align_of::<[u64; 4]>()), 0);
        for (i, slot) in b.iter_mut().enumerate() {
            *slot = [i as u64; 4];
        }
        b.truncate(17);
        assert_eq!(b.len(), 17);
        assert_eq!(b[16], [16; 4]);
        b.truncate(0);
        assert!(b.is_empty());
        assert_eq!(b.mapped, 0);
    }

    #[test]
    #[should_panic(expected = "overflow")]
    fn whole_pages_panics_cleanly_on_overflow() {
        let _ = super::whole_pages(usize::MAX);
    }
}
