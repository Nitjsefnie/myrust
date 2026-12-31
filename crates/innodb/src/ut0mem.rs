// Copyright (c) 2014, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/innobase/include/ut0new.h.
//! Memory that the standard library does not give: aligned buffers for direct I/O, address space that costs nothing
//! until it is written to, and the singletons (`buf_pool`, `log_sys`, …).
//!
//! `unsafe` here: every pointer comes from an allocation made in the same type, with the length kept beside it. A
//! [`Global`] is only ever set to a leaked box, so what it hands out lives for ever.

#![allow(unsafe_code)]

use std::alloc::{Layout, alloc_zeroed, dealloc, handle_alloc_error};
use std::ops::{Deref, DerefMut};
use std::ptr::NonNull;
use std::sync::atomic::{AtomicPtr, Ordering::*};

pub const UNIV_SECTOR_ALIGN: usize = 4096;

/// Zeroed bytes at an address that direct I/O accepts
pub struct aligned_buf_t {
    ptr: NonNull<u8>,
    len: usize,
}

unsafe impl Send for aligned_buf_t {}
unsafe impl Sync for aligned_buf_t {}

impl aligned_buf_t {
    fn layout(len: usize) -> Layout {
        Layout::from_size_align(len.max(1), UNIV_SECTOR_ALIGN).expect("a buffer's size")
    }

    pub fn new(len: usize) -> Self {
        let l = Self::layout(len);
        // SAFETY: the layout is not empty.
        let ptr = NonNull::new(unsafe { alloc_zeroed(l) }).unwrap_or_else(|| handle_alloc_error(l));
        aligned_buf_t { ptr, len }
    }
}

/// `buf_frame_copy` to a buffer of its own
pub fn aligned_copy(from: &[u8]) -> aligned_buf_t {
    let mut b = aligned_buf_t::new(from.len());
    b.copy_from_slice(from);
    b
}

impl Drop for aligned_buf_t {
    fn drop(&mut self) {
        // SAFETY: allocated in new() with this layout.
        unsafe { dealloc(self.ptr.as_ptr(), Self::layout(self.len)) }
    }
}

impl Deref for aligned_buf_t {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        // SAFETY: len initialised bytes that this value owns.
        unsafe { std::slice::from_raw_parts(self.ptr.as_ptr(), self.len) }
    }
}

impl DerefMut for aligned_buf_t {
    fn deref_mut(&mut self) -> &mut [u8] {
        // SAFETY: as above, and self is borrowed mutably.
        unsafe { std::slice::from_raw_parts_mut(self.ptr.as_ptr(), self.len) }
    }
}

/// Address space of zeros. The system gives a page of memory when it is first written to.
pub struct os_mem_t {
    ptr: NonNull<u8>,
    len: usize,
}

unsafe impl Send for os_mem_t {}
unsafe impl Sync for os_mem_t {}

impl os_mem_t {
    /// `os_mem_alloc_large`
    pub fn new(len: usize) -> Option<Self> {
        // SAFETY: a new private mapping, no file.
        let p = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_NORESERVE,
                -1,
                0,
            )
        };
        if p == libc::MAP_FAILED {
            return None;
        }
        // SAFETY: the mapping just made. Its frames should not appear in a core dump.
        unsafe { libc::madvise(p, len, libc::MADV_DONTDUMP) };
        NonNull::new(p.cast()).map(|ptr| os_mem_t { ptr, len })
    }

    pub fn as_ptr(&self) -> *mut u8 {
        self.ptr.as_ptr()
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Gives the memory back to the system; the bytes read as zeros afterwards.
    ///
    /// # Safety
    /// Nobody may have a reference into the range, nor count on what it holds.
    pub unsafe fn release(&self, start: usize, len: usize) {
        assert!(start + len <= self.len);
        // SAFETY: inside the mapping; the caller vouches for the contents.
        unsafe { libc::madvise(self.ptr.as_ptr().add(start).cast(), len, libc::MADV_DONTNEED) };
    }
}

impl Drop for os_mem_t {
    fn drop(&mut self) {
        // SAFETY: the mapping made in new().
        unsafe { libc::munmap(self.ptr.as_ptr().cast(), self.len) };
    }
}

/// One of InnoDB's global objects. It is set at startup and taken away at shutdown, but never freed: whoever still has
/// a reference may use it.
pub struct Global<T: 'static>(AtomicPtr<T>);

impl<T: Send + Sync> Global<T> {
    pub const fn new() -> Self {
        Global(AtomicPtr::new(std::ptr::null_mut()))
    }

    pub fn set(&self, v: T) -> &'static T {
        let r: &'static T = Box::leak(Box::new(v));
        self.0.store((&raw const *r).cast_mut(), Release);
        r
    }

    pub fn clear(&self) {
        self.0.store(std::ptr::null_mut(), Release);
    }

    #[inline]
    pub fn try_get(&self) -> Option<&'static T> {
        // SAFETY: null or a leaked box.
        unsafe { self.0.load(Acquire).as_ref() }
    }

    #[inline]
    pub fn get(&self) -> &'static T {
        self.try_get().expect("InnoDB has not been started")
    }
}

impl<T: Send + Sync> Default for Global<T> {
    fn default() -> Self {
        Self::new()
    }
}
